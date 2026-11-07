//! Walking configured roots.
//!
//! [`walk()`] and [`walk_parallel`] visit one root and report each entry
//! [`ferret_policy`] decides, with the `lstat` fields the catalog will store.
//! The root is opened by the path the user named; every operation below it is
//! relative to a directory handle, so a name swapped for a symlink cannot
//! redirect the walk (D21).
//!
//! [`index()`] turns walks into a published catalog generation: it takes the
//! writer lock, walks the roots that need it with a visitor that carries,
//! sniffs and hashes content on the worker (D26, D31, D33), retains checked
//! old scopes under typed coverage faults, and commits trustworthy changes.
//! This crate knows nothing about queries or index formats.

pub mod content;
mod coverage;
mod index;
mod observe;
pub mod reconcile;
mod refresh;
mod walk;
pub mod watch;

pub use content::Documents;
pub use index::{
    Counts, CoverageContext, CoverageFault, FailedRoot, IndexError, IndexOptions, Published,
    Refresh, Report, RootChange, index, index_change, index_change_then, open_or_create, recrawl,
    session_change,
};
pub use observe::ContentFault;
pub use refresh::{
    RefreshOutcome, RefreshReason, RefreshReport, RefreshRequest, RefreshScope, RenameHint, refresh,
};

pub use walk::{
    Boundary, Decided, Event, EventVisitor, FaultContext, IoOp, Listed, Stat, WalkOptions,
    WorkTree, WorkTreeKind, default_workers, load_grep_policy, load_policy, probe_root, walk,
    walk_parallel,
};

/// Locks `mutex`, taking the guard even if a panicking holder poisoned it,
/// as every lock in this crate does.
pub(crate) fn lock<T>(mutex: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[cfg(test)]
mod tests;

/// Lowers the calling Linux index thread alone. Intake must be spawned before
/// lowering its parent; query and socket threads retain their normal priority.
///
/// `FERRET_INDEX_NICE` sets the nice taken, 19 by default; 0 leaves the thread
/// at its caller's. Test fixtures set 0: at nice 19 a fixture's daemon makes
/// almost no progress while other work loads the machine, and its deadlines
/// then measure the load rather than the daemon.
pub fn lower_index_priority() -> std::io::Result<()> {
    let nice = std::env::var("FERRET_INDEX_NICE")
        .ok()
        .and_then(|value| value.parse::<i32>().ok())
        .filter(|nice| (0..=19).contains(nice))
        .unwrap_or(19);
    // Not left to lower_thread_to: an inherited nice can be negative.
    if nice == 0 {
        return Ok(());
    }
    lower_thread_to(nice)
}
/// Never raises priority: a thread already nicer than `nice` keeps its own,
/// since an unprivileged raise fails with EACCES and would end the caller.
fn lower_thread_to(nice: i32) -> std::io::Result<()> {
    let tid = Some(rustix::thread::gettid());
    if nice <= rustix::process::getpriority_process(tid)? {
        return Ok(());
    }
    rustix::process::setpriority_process(tid, nice).map_err(Into::into)
}
/// Additional checkpoint space available to this uid, excluding reserved
/// blocks.
pub fn available_disk(path: &std::path::Path) -> std::io::Result<u64> {
    let stat = rustix::fs::statvfs(path)?;
    Ok(stat.f_bavail.saturating_mul(stat.f_frsize))
}
