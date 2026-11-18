//! Content follow at writer idle boundaries and an independently paced merge.
//! The writer owns the worker's lifetime: teardown cancels and joins it before
//! Engine releases the catalog lock. Watch refreshes never cancel a merge.

use std::io;
#[cfg(debug_assertions)]
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{Scope, ScopedJoinHandle};
use std::time::{Duration, Instant};

use ferret_catalog::bulk::{Control, Limiter};

use super::{Host, Operation};
use crate::engine::{Engine, Pass};
use crate::lock;

/// The merge worker, started on the writer loop's scope so that a turn can
/// keep its handle for the next.
#[derive(Default)]
pub(super) struct State<'s> {
    merge: Option<ScopedJoinHandle<'s, io::Result<()>>>,
    cancelled: Arc<AtomicBool>,
}
impl Drop for State<'_> {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Release);
        if let Some(merge) = self.merge.take() {
            let _ = merge.join();
        }
    }
}

fn urgent(host: &Host) -> bool {
    host.stop.load(Ordering::Acquire)
        || host.writer_pending.load(Ordering::Acquire) != 0
        || host.scheduler.status().paused.is_some()
        || lock(&host.lifecycle).draining
}

pub(super) fn turn<'s>(
    host: &Arc<Host>,
    engine: &Arc<Engine>,
    state: &mut State<'s>,
    scope: &'s Scope<'s, '_>,
) -> io::Result<Duration> {
    if let Some(merge) = state.merge.take_if(|merge| merge.is_finished()) {
        merge
            .join()
            .map_err(|_| io::Error::other("content merge panicked"))??;
    }
    if let Some(wait) = follow(host, engine)? {
        return Ok(wait);
    }
    if state.merge.is_some() {
        return Ok(Duration::from_millis(100));
    }
    start_merge(host, engine, state, scope)
}

/// Follows the catalog into the content index for one bounded slice. Returns
/// how long to wait before the next turn, or None once it is caught up and a
/// merge may start.
fn follow(host: &Arc<Host>, engine: &Arc<Engine>) -> io::Result<Option<Duration>> {
    let started = Instant::now();
    let should_interrupt = || {
        urgent(host)
            || lock(&host.writer_status)
                .watch
                .as_ref()
                .and_then(|w| w.next_due())
                .is_some_and(|due| due <= Instant::now())
    };
    #[cfg(debug_assertions)]
    let checks = std::sync::atomic::AtomicU64::new(0);
    let stopped = || {
        #[cfg(debug_assertions)]
        {
            let checks = checks.fetch_add(1, Ordering::Relaxed) + 1;
            content_checkpoint(host, "follow", checks, &should_interrupt);
        }
        should_interrupt() || started.elapsed() >= Duration::from_millis(100)
    };
    if stopped() {
        return Ok(Some(Duration::from_secs(1)));
    }
    let limiter = host.scheduler.limiter();
    let pace = |bytes: usize| paced(&limiter, bytes, &|| false);
    let budget = ferret_index::Budget {
        bytes: 256 << 10,
        buffer: 1 << 20,
        segments: 1,
        pace: &pace,
        stopped: &stopped,
    };
    let operation = Operation::start(host, "follow");
    let followed = engine
        .try_follow_content(&budget, limiter.clone())
        .map_err(io::Error::other)?;
    drop(operation);
    let Some(followed) = followed else {
        return Ok(Some(Duration::from_millis(100)));
    };
    if stopped() || followed.remaining > 0 {
        return Ok(Some(Duration::ZERO));
    }
    Ok(None)
}

/// Charges `bytes` of index-file transfer to the shared background pacer in
/// 64 KiB steps. A step that `interrupted` stops fails with `Cancelled`.
/// Only a merge can be interrupted (by a stop or urgent work); a follow or a
/// retry slice is already bounded and finishes the transfer it started.
fn paced(limiter: &Limiter, bytes: usize, interrupted: &dyn Fn() -> bool) -> io::Result<()> {
    for chunk in (0..bytes).step_by(64 << 10) {
        if interrupted() {
            return Err(io::Error::other(ferret_index::Error::Cancelled));
        }
        limiter.transfer((bytes - chunk).min(64 << 10), || Ok(()))?;
    }
    Ok(())
}

/// Starts a background merge when the scheduler admits one, returning how long
/// to wait before the next turn.
///
/// A refused start is noted for the turn's `background_pass`, which warns
/// once, and leaves the merge pending: the next turn after the delay selects
/// it again. Running it on this thread instead would hold refreshes behind
/// the whole merge (D114).
fn start_merge<'s>(
    host: &Arc<Host>,
    engine: &Arc<Engine>,
    state: &mut State<'s>,
    scope: &'s Scope<'s, '_>,
) -> io::Result<Duration> {
    let pin = engine.pin();
    let Some((memory, disk)) = pin.content().and_then(|v| v.merge_resources(pin.live())) else {
        return Ok(Duration::from_secs(3600));
    };
    if let Err(reason) = host.scheduler.admit_merge(pin.catalog(), memory, disk) {
        lock(&host.writer_status).blocked = Some(reason);
        return Ok(Duration::from_secs(1));
    }
    lock(&host.writer_status).blocked = None;
    state.cancelled.store(false, Ordering::Release);
    let cancelled = state.cancelled.clone();
    let host = host.clone();
    let engine = engine.clone();
    let operation = MergeOperation::start(&host);
    let started = ferret_threads::spawn(scope, "ferret-merge", move || {
        let _operation = operation;
        ferret_crawl::lower_index_priority(crate::environment::get().nice())?;
        super::background_pass(|| {
            merge(&host, &engine, &pin, &|| cancelled.load(Ordering::Acquire))
        })
    });
    match started {
        Ok(merge) => {
            state.merge = Some(merge);
            Ok(Duration::from_millis(100))
        }
        // The refused closure took the operation with it, so the status no
        // longer reports a merge running.
        Err(_) => Ok(Duration::from_secs(1)),
    }
}

struct MergeOperation(Arc<Host>);
impl MergeOperation {
    fn start(host: &Arc<Host>) -> Self {
        lock(&host.writer_status).merge_running = true;
        Self(host.clone())
    }
}
impl Drop for MergeOperation {
    fn drop(&mut self) {
        lock(&self.0.writer_status).merge_running = false;
        self.0.writer_send.wake();
        super::super::wake_listener(&self.0);
    }
}

fn merge(
    host: &Host,
    engine: &Engine,
    pin: &crate::engine::QuerySession,
    stopped: &(dyn Fn() -> bool + Sync),
) -> io::Result<()> {
    let should_interrupt = || stopped() || urgent(host);
    #[cfg(debug_assertions)]
    let checks = std::sync::atomic::AtomicU64::new(0);
    let interrupted = || {
        #[cfg(debug_assertions)]
        {
            let checks = checks.fetch_add(1, Ordering::Relaxed) + 1;
            content_checkpoint(host, "merge", checks, &should_interrupt);
        }
        should_interrupt()
    };
    let limiter = host.scheduler.limiter();
    let pace = |bytes: usize| paced(&limiter, bytes, &should_interrupt);
    let budget = ferret_index::Budget {
        bytes: u64::MAX,
        buffer: 1 << 20,
        segments: 1,
        pace: &pace,
        stopped: &interrupted,
    };
    match engine.merge_content(Some(pin), &budget) {
        Ok(_) | Err(crate::engine::Error::Content(ferret_index::Error::Cancelled)) => Ok(()),
        Err(error) => Err(io::Error::other(error)),
    }
}

/// Deterministic integration barrier on production cancellation checkpoints.
/// Commands, battery, drain and teardown release it through the real predicate.
#[cfg(debug_assertions)]
fn content_checkpoint(host: &Host, phase: &str, checks: u64, interrupted: &dyn Fn() -> bool) {
    let Some(gate) = crate::environment::get()
        .content_test_gate
        .as_deref()
        .map(PathBuf::from)
    else {
        return;
    };
    let held = gate.join(phase);
    if !held.exists() || checks < 10 {
        return;
    }
    if phase == "merge" {
        let written = std::fs::read_dir(host.index.join(crate::engine::CONTENT_DIR))
            .ok()
            .is_some_and(|entries| {
                entries.filter_map(Result::ok).any(|entry| {
                    entry.file_name().to_string_lossy().starts_with("tmp-")
                        && entry.path().extension().is_some_and(|e| e == "seg")
                        && entry.metadata().is_ok_and(|m| m.len() > 0)
                })
            });
        if !written {
            return;
        }
    }
    let _ = std::fs::write(gate.join(format!("{phase}.reached")), b"checkpoint");
    while held.exists() && !interrupted() {
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// A backstop retries once, with the same shared pacer as other background
/// content work. Busy merges and cooperative pauses leave it for a full pass.
pub(super) fn retry_backstop(host: &Host, engine: &Engine) -> Result<(), crate::engine::Error> {
    let limiter = host.scheduler.limiter();
    let stopped = || urgent(host);
    let pace = |bytes: usize| paced(&limiter, bytes, &|| false);
    let budget = ferret_index::Budget {
        pace: &pace,
        stopped: &stopped,
        ..ferret_index::Budget::unbounded()
    };
    match engine.try_retry_content(&budget, limiter.clone()) {
        Err(crate::engine::Error::Content(ferret_index::Error::Cancelled)) => Ok(()),
        result => result,
    }
}

/// An explicit command's content pass, in the engine's order. No byte
/// pacing. Drain and shutdown stop it. If documents remain, that is a content
/// error: the catalog change is already published, and the reply tells the
/// user to run `ferret index` again. A finished follow is success even when
/// the same check also fired. A merge this makes due stays on the background
/// merge worker.
///
/// Debug builds share [`content_checkpoint`] on the `explicit` phase, which
/// is not the background `follow` gate, with one counter for the command.
pub(super) fn follow_explicit(host: &Host, engine: &Engine, pass: Pass) -> Result<(), String> {
    let should_interrupt = || host.stop.load(Ordering::Acquire) || lock(&host.lifecycle).draining;
    #[cfg(debug_assertions)]
    let checks = std::sync::atomic::AtomicU64::new(0);
    let stopped = || {
        #[cfg(debug_assertions)]
        {
            let checks = checks.fetch_add(1, Ordering::Relaxed) + 1;
            content_checkpoint(host, "explicit", checks, &should_interrupt);
        }
        should_interrupt()
    };
    let pace = |_bytes: usize| Ok(());
    let budget = ferret_index::Budget {
        bytes: u64::MAX,
        buffer: ferret_index::BUFFER,
        segments: 1,
        pace: &pace,
        stopped: &stopped,
    };
    engine
        .complete_content(pass, &budget)
        .map_err(|error| match error {
            crate::engine::Error::Content(ferret_index::Error::Cancelled) => {
                "interrupted (daemon stopping); run ferret index again".to_owned()
            }
            other => other.to_string(),
        })
}
