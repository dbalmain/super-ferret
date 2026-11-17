//! Sharing a walk's directory jobs between workers: each keeps a local LIFO
//! stack and hands its oldest job to an idle worker, and open directory
//! descriptors in queued jobs stay within [`MAX_OPEN_JOBS`].

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Condvar, Mutex};

use ferret_threads::{on_panic, wait};

use super::*;
use crate::lock;

const MAX_OPEN_JOBS: usize = 128;

pub(super) struct Shared<D> {
    jobs: Mutex<Vec<Job<D>>>,
    ready: Condvar,
    idle: AtomicUsize,
    outstanding: AtomicUsize,
    open_jobs: AtomicUsize,
    cancelled: AtomicBool,
}

impl<D> Shared<D> {
    pub(super) fn new(root: Job<D>) -> Self {
        Self {
            jobs: Mutex::new(vec![root]),
            ready: Condvar::new(),
            idle: AtomicUsize::new(0),
            outstanding: AtomicUsize::new(1),
            open_jobs: AtomicUsize::new(1),
            cancelled: AtomicBool::new(false),
        }
    }

    fn take(&self) -> Option<Job<D>> {
        let mut jobs = lock(&self.jobs);
        loop {
            if self.cancelled.load(Ordering::Acquire) {
                return None;
            }
            if let Some(job) = jobs.pop() {
                self.release_open(&job);
                return Some(job);
            }
            if self.outstanding.load(Ordering::Acquire) == 0 {
                return None;
            }
            // Mark idle while holding the queue lock, before wait releases it.
            self.idle.fetch_add(1, Ordering::SeqCst);
            while jobs.is_empty()
                && !self.cancelled.load(Ordering::Acquire)
                && self.outstanding.load(Ordering::Acquire) != 0
            {
                jobs = wait(&self.ready, jobs);
            }
            self.idle.fetch_sub(1, Ordering::SeqCst);
        }
    }

    fn reserve_or_spill(&self, parent: &mut Job<D>) {
        let reserved = self
            .open_jobs
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |open| {
                (open < MAX_OPEN_JOBS).then_some(open + 1)
            });
        if reserved.is_err() {
            parent.dir.take();
        }
    }

    fn release_open(&self, job: &Job<D>) {
        if job.dir.is_some() {
            self.open_jobs.fetch_sub(1, Ordering::AcqRel);
        }
    }

    fn share_oldest(&self, local: &mut VecDeque<Job<D>>) {
        if local.is_empty() || self.idle.load(Ordering::SeqCst) == 0 {
            return;
        }
        let mut jobs = lock(&self.jobs);
        // Nearest the root is likely to expose the most independent work.
        let Some(oldest) = local.pop_front() else {
            return;
        };
        jobs.push(oldest);
        if self.idle.load(Ordering::SeqCst) != 0 {
            self.ready.notify_one();
        }
    }

    fn finish_one(&self) {
        if self.outstanding.fetch_sub(1, Ordering::AcqRel) == 1 {
            // Synchronize with a worker about to wait, or it can miss this
            // wake.
            let _jobs = lock(&self.jobs);
            self.ready.notify_all();
        }
    }
}

/// A worker on a thread of its own. Its panic cancels the walk and wakes the
/// other workers before the scope joins them.
pub(super) fn run_guarded<V: EventVisitor>(
    mut walker: Walker<'_, V>,
    shared: &Shared<V::Dir>,
) -> V {
    let _panic = on_panic(|| {
        shared.cancelled.store(true, Ordering::Release);
        let _jobs = lock(&shared.jobs);
        shared.ready.notify_all();
    });
    walker.visit.worker_started();
    run_worker(walker, shared)
}

pub(super) fn run_worker<V: EventVisitor>(mut walker: Walker<'_, V>, shared: &Shared<V::Dir>) -> V {
    let mut local = VecDeque::new();
    let Some(mut current) = shared.take() else {
        return walker.visit;
    };
    loop {
        if shared.cancelled.load(Ordering::Acquire) {
            return walker.visit;
        }
        match walker.process(current) {
            Some((mut parent, child)) => {
                if parent.next != parent.children.entries.len() {
                    shared.outstanding.fetch_add(1, Ordering::AcqRel);
                    shared.reserve_or_spill(&mut parent);
                    local.push_back(parent);
                    shared.share_oldest(&mut local);
                }
                current = child;
            }
            None => {
                shared.finish_one();
                shared.share_oldest(&mut local);
                if let Some(job) = local.pop_back() {
                    shared.release_open(&job);
                    current = job;
                } else if let Some(job) = shared.take() {
                    current = job;
                } else {
                    return walker.visit;
                }
            }
        }
    }
}
