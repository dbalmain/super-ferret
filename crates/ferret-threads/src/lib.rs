//! The layer every worker pool stands on (D151): starting threads when the
//! system may refuse them, poison-tolerant locks, guards that run on drop or
//! on panic, and [`fan_out`]. Nothing here schedules; each pool keeps its own
//! queue (docs/WORKERS.md).
//!
//! A refused thread is never a panic. [`spawn`] returns the refusal,
//! [`spawn_up_to`] stops at the first and reports a [`Shortfall`], and
//! [`fork`] runs its work on the calling thread instead. Each notes it, so a
//! pass that runs under [`noting`] gets back the first shortfall any of its
//! threads met, to report once (D152 B). A pool stops at its first refused
//! start: the next would most likely be refused too.
//!
//! Every thread started here inherits its starter's context: the [`noting`]
//! collector and the test [`Hooks`].

use std::cell::RefCell;
use std::io;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::{Scope, ScopedJoinHandle};

#[cfg(test)]
mod tests;

// ── locks and guards ──

/// Locks `mutex`, taking the guard even if a panicking holder poisoned it.
/// The caller owns the consistency of what it guards: this helper cannot
/// know whether a holder panicked halfway through an update. Most pools
/// hold their locks only over their own bookkeeping, but some call user
/// code under one (extraction pulls from its document iterator under the
/// claims lock; the find scheduler calls `lend` under its queue lock), and
/// such a caller must leave its state valid at every point user code can
/// panic.
pub fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Waits on `signal`, tolerating poison as [`lock`] does.
pub fn wait<'a, T>(signal: &Condvar, guard: MutexGuard<'a, T>) -> MutexGuard<'a, T> {
    signal.wait(guard).unwrap_or_else(PoisonError::into_inner)
}

/// Runs `f` when the returned guard drops, however its scope ends.
pub fn on_drop(f: impl FnOnce()) -> impl Drop {
    Guard {
        run: Some(f),
        only_unwinding: false,
    }
}

/// Runs `f` when the returned guard drops while its thread unwinds: a
/// panicking worker wakes its siblings before the scope joins them.
pub fn on_panic(f: impl FnOnce()) -> impl Drop {
    Guard {
        run: Some(f),
        only_unwinding: true,
    }
}

struct Guard<F: FnOnce()> {
    run: Option<F>,
    only_unwinding: bool,
}

impl<F: FnOnce()> Drop for Guard<F> {
    fn drop(&mut self) {
        if (!self.only_unwinding || std::thread::panicking())
            && let Some(run) = self.run.take()
        {
            run();
        }
    }
}

// ── starting threads ──

/// Threads the system refused to start: the work went on with `running` of
/// the `asked` threads. From [`spawn_up_to`] these count only the threads
/// started; a pool whose calling thread also works adds it.
#[derive(Debug)]
pub struct Shortfall {
    pub running: usize,
    pub asked: usize,
    /// The first refusal.
    pub cause: io::Error,
}

/// Starts `work` on `scope` as a thread named `name`, or returns the
/// refusal, noted for [`noting`]: a real one (`EAGAIN` under
/// `RLIMIT_NPROC`), or one the [`Hooks`] ask for. The process's first start
/// reserves the descriptor table. The thread inherits this one's context.
pub fn spawn<'s, R: Send + 's>(
    scope: &'s Scope<'s, '_>,
    name: &str,
    work: impl FnOnce() -> R + Send + 's,
) -> io::Result<ScopedJoinHandle<'s, R>> {
    start(scope, name, work).inspect_err(|cause| {
        note(Shortfall {
            running: 0,
            asked: 1,
            cause: copy(cause),
        });
    })
}

/// [`spawn`], without noting a refusal.
fn start<'s, R: Send + 's>(
    scope: &'s Scope<'s, '_>,
    name: &str,
    work: impl FnOnce() -> R + Send + 's,
) -> io::Result<ScopedJoinHandle<'s, R>> {
    let context = Context::current();
    if context.hooks().is_some_and(|hooks| hooks.refuses(name)) {
        return Err(rustix::io::Errno::AGAIN.into());
    }
    reserve_descriptor_table();
    // The one sanctioned start (clippy.toml).
    #[allow(clippy::disallowed_methods)]
    std::thread::Builder::new()
        .name(name.into())
        .spawn_scoped(scope, move || {
            let _context = context.enter();
            work()
        })
}

/// The threads [`spawn_up_to`] started, and the shortfall if it stopped.
pub struct Started<'s, R> {
    pub handles: Vec<ScopedJoinHandle<'s, R>>,
    pub refused: Option<Shortfall>,
}

/// Starts each of `works` on a thread named `name`, in order, stopping at
/// the first refusal, which it notes for [`noting`]. Works after it are never
/// made.
pub fn spawn_up_to<'s, R: Send + 's, F: FnOnce() -> R + Send + 's>(
    scope: &'s Scope<'s, '_>,
    name: &str,
    works: impl ExactSizeIterator<Item = F>,
) -> Started<'s, R> {
    let asked = works.len();
    let mut handles = Vec::with_capacity(asked);
    for work in works {
        match start(scope, name, work) {
            Ok(handle) => handles.push(handle),
            Err(cause) => {
                let refused = Shortfall {
                    running: handles.len(),
                    asked,
                    cause,
                };
                note(Shortfall {
                    cause: copy(&refused.cause),
                    ..refused
                });
                return Started {
                    handles,
                    refused: Some(refused),
                };
            }
        }
    }
    Started {
        handles,
        refused: None,
    }
}

/// `work` on a new thread of `scope`, or on this one, now, if the system
/// refuses it; the refusal is noted for [`noting`].
pub fn fork<'s, R: Send + 's>(
    scope: &'s Scope<'s, '_>,
    name: &str,
    work: impl FnOnce() -> R + Send + 's,
) -> Forked<'s, R> {
    // A refused start drops its closure, so the work waits in a slot the
    // caller can take it back from.
    let slot = Arc::new(Mutex::new(Some(work)));
    let taken = Arc::clone(&slot);
    let started = spawn(scope, name, move || {
        let work = lock(&taken).take();
        work.map(|work| work())
    });
    Forked(match started {
        Ok(handle) => Fork::Thread(handle),
        Err(_) => {
            let work = lock(&slot).take();
            Fork::Ran(work.map(|work| work()))
        }
    })
}

/// Work [`fork`] started: on its own thread, or already run.
pub struct Forked<'s, R>(Fork<'s, R>);

enum Fork<'s, R> {
    Thread(ScopedJoinHandle<'s, Option<R>>),
    Ran(Option<R>),
}

impl<R> Forked<'_, R> {
    /// The work's result, re-raising its panic.
    pub fn join(self) -> R {
        let result = match self.0 {
            Fork::Thread(handle) => handle
                .join()
                .unwrap_or_else(|panic| std::panic::resume_unwind(panic)),
            Fork::Ran(result) => result,
        };
        result.unwrap_or_else(|| {
            unreachable!("the work waits until its thread or the caller runs it")
        })
    }
}

/// Grows the process's descriptor table to 1024 slots, once, before the first
/// worker shares it. Growing a table that several threads share waits out an
/// RCU grace period while every other opener waits on the resize, and a deep
/// tree's held directory chains (D21) reach a few hundred descriptors, so the
/// repeated growth can cost 46–49 ms of a 520 ms index grep at 32 threads
/// on a 300k-file tree. Growing it is cheap while the process has one thread. A
/// host calls this before its first thread; every [`spawn`] calls it too.
/// Best effort: under a low open-file limit, or with no descriptor 2 to
/// duplicate, the table grows normally.
pub fn reserve_descriptor_table() {
    static RESERVED: std::sync::Once = std::sync::Once::new();
    RESERVED.call_once(grow_descriptor_table);
}

fn grow_descriptor_table() {
    use std::os::fd::AsFd;
    let limit = rustix::process::getrlimit(rustix::process::Resource::Nofile)
        .current
        .unwrap_or(u64::MAX);
    let Ok(top) = i32::try_from(limit.saturating_sub(1).min(1023)) else {
        return;
    };
    // Dropped at once: the table keeps its size after the slot is freed.
    let _ = rustix::io::fcntl_dupfd_cloexec(io::stderr().as_fd(), top);
}

/// The cores this process may run on, or what [`Hooks::with_cores`] says, so
/// that a parallel path runs in a test on a machine with one.
pub fn cores() -> usize {
    Context::current()
        .hooks()
        .and_then(|hooks| hooks.cores)
        .unwrap_or_else(|| std::thread::available_parallelism().map_or(1, |n| n.get()))
}

// ── fan-out ──

/// Runs `work` on each of `items` and returns the results in `items`'
/// order, on the calling thread and up to `threads - 1` helpers named `name`.
///
/// Each item is claimed once, in order, by whichever thread gets to it. A
/// helper that cannot be started leaves its share to the threads that did,
/// the calling thread at least, so the results never depend on how many
/// threads ran. With one thread, or one item, nothing is spawned.
pub fn fan_out<I: Send, T: Send>(
    name: &str,
    items: Vec<I>,
    threads: usize,
    work: impl Fn(I) -> T + Sync,
) -> Vec<T> {
    let helpers = threads.min(items.len()).saturating_sub(1);
    if helpers == 0 {
        return items.into_iter().map(work).collect();
    }
    let slots: Vec<Mutex<(Option<I>, Option<T>)>> = items
        .into_iter()
        .map(|item| Mutex::new((Some(item), None)))
        .collect();
    let next = AtomicUsize::new(0);
    let run = || {
        while let Some(slot) = slots.get(next.fetch_add(1, Ordering::Relaxed)) {
            let item = lock(slot).0.take();
            if let Some(item) = item {
                let done = work(item);
                lock(slot).1 = Some(done);
            }
        }
    };
    std::thread::scope(|scope| {
        let run = &run;
        spawn_up_to(scope, name, (0..helpers).map(|_| run));
        run();
    });
    // The scope has joined every helper, and re-raised any panic, so every
    // item has run.
    slots
        .into_iter()
        .map(|slot| {
            let (_, done) = slot.into_inner().unwrap_or_else(PoisonError::into_inner);
            done.unwrap_or_else(|| unreachable!("every item runs"))
        })
        .collect()
}

// ── context: what a started thread inherits ──

/// Runs `f`, returning with its result the first [`Shortfall`] noted while it
/// ran, on this thread or on any thread started from it through this crate.
///
/// The collector is fixed when a thread starts: a thread inherits the one
/// its starter had then, so a thread already running when `noting` begins
/// elsewhere does not report into it (a long-lived worker wraps each job in
/// its own `noting`). An inner `noting` replaces the outer collector for its
/// extent: what it collects comes back through its own result and is not
/// seen by the outer one. Every thread `f` starts must finish inside `f`,
/// as a scope's threads do; a refusal noted after `noting` returns lands in
/// a collector already drained, and is lost.
pub fn noting<R>(f: impl FnOnce() -> R) -> (R, Option<Shortfall>) {
    let refusals = Arc::new(Mutex::new(None));
    let result = {
        let _context = Context {
            refusals: Some(Arc::clone(&refusals)),
            ..Context::current()
        }
        .enter();
        f()
    };
    let first = lock(&refusals).take();
    (result, first)
}

/// Keeps `shortfall` in this thread's collector, unless it holds one
/// already.
fn note(shortfall: Shortfall) {
    if let Some(refusals) = Context::current().refusals {
        lock(&refusals).get_or_insert(shortfall);
    }
}

/// A copy of a refusal, for a second owner.
fn copy(cause: &io::Error) -> io::Error {
    match cause.raw_os_error() {
        Some(code) => io::Error::from_raw_os_error(code),
        None => io::Error::new(cause.kind(), cause.to_string()),
    }
}

/// Test control of thread starts: set on a thread with [`Hooks::set`], and
/// inherited by every thread started from it through this crate. In debug
/// builds `FERRET_TEST_REFUSE_THREADS=NAME=K` is the process's default,
/// [`Hooks::refusing`]`(NAME, K)`, so the CLI's tests can refuse one kind
/// of thread at a time.
#[derive(Debug, Default)]
pub struct Hooks {
    /// Threads named this start until this many have; later ones are
    /// refused, as under `RLIMIT_NPROC`.
    refuse: Option<(String, usize)>,
    cores: Option<usize>,
    /// Thread starts asked for, of any name, refused or not.
    asked: AtomicUsize,
    /// Starts asked for of the refused name.
    named: AtomicUsize,
}

impl Hooks {
    /// Hooks that start the first `started` threads named `name` and
    /// refuse the rest.
    pub fn refusing(name: &str, started: usize) -> Self {
        Self {
            refuse: Some((name.to_owned(), started)),
            ..Self::default()
        }
    }

    /// These hooks, with [`cores`] reporting `cores`.
    pub fn with_cores(self, cores: usize) -> Self {
        Self {
            cores: Some(cores),
            ..self
        }
    }

    /// Thread starts asked for so far, of any name, refused or not.
    pub fn asked(&self) -> usize {
        self.asked.load(Ordering::Relaxed)
    }

    /// Makes these the hooks of this thread, and of the threads it starts,
    /// until the guard drops. The guard is not `Send`: it restores this
    /// thread's hooks.
    ///
    /// ```compile_fail
    /// let hooks = std::sync::Arc::new(ferret_threads::Hooks::default());
    /// fn send(_: impl Send) {}
    /// send(hooks.set());
    /// ```
    pub fn set(self: &Arc<Self>) -> impl Drop + use<> {
        Context {
            hooks: Some(Arc::clone(self)),
            ..Context::current()
        }
        .enter()
    }

    /// Counts a start of a thread named `name`, and says whether to refuse
    /// it.
    fn refuses(&self, name: &str) -> bool {
        self.asked.fetch_add(1, Ordering::Relaxed);
        self.refuse.as_ref().is_some_and(|(refused, started)| {
            refused == name && self.named.fetch_add(1, Ordering::Relaxed) >= *started
        })
    }

    /// `FERRET_TEST_REFUSE_THREADS`, read once.
    #[cfg(debug_assertions)]
    fn from_env() -> Option<&'static Arc<Self>> {
        static HOOKS: std::sync::OnceLock<Option<Arc<Hooks>>> = std::sync::OnceLock::new();
        HOOKS
            .get_or_init(|| {
                let value = std::env::var("FERRET_TEST_REFUSE_THREADS").ok()?;
                let (name, started) = value.rsplit_once('=')?;
                Some(Arc::new(Self::refusing(name, started.parse().ok()?)))
            })
            .as_ref()
    }
}

#[derive(Clone, Default)]
struct Context {
    hooks: Option<Arc<Hooks>>,
    refusals: Option<Arc<Mutex<Option<Shortfall>>>>,
}

thread_local! {
    static CONTEXT: RefCell<Context> = RefCell::default();
}

impl Context {
    fn current() -> Self {
        CONTEXT.with(|context| context.borrow().clone())
    }

    /// The hooks set on this thread, or the process's default.
    fn hooks(&self) -> Option<&Hooks> {
        #[cfg(debug_assertions)]
        if self.hooks.is_none() {
            return Hooks::from_env().map(|hooks| &**hooks);
        }
        self.hooks.as_deref()
    }

    /// Makes this the thread's context until the guard drops, then restores
    /// the one it replaced.
    fn enter(self) -> Entered {
        Entered {
            previous: Some(CONTEXT.with(|context| context.replace(self))),
            _thread: std::marker::PhantomData,
        }
    }
}

/// A context [`Context::enter`] replaced, put back on drop. Not `Send`: it
/// restores this thread's context, so it must drop on this thread.
struct Entered {
    previous: Option<Context>,
    _thread: std::marker::PhantomData<*const ()>,
}

impl Drop for Entered {
    fn drop(&mut self) {
        let previous = self.previous.take().unwrap_or_default();
        CONTEXT.with(|context| *context.borrow_mut() = previous);
    }
}
