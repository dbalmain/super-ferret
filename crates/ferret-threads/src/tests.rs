use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use super::*;

#[test]
fn guards_run_on_drop_and_on_panic_only_while_unwinding() {
    let ran = AtomicUsize::new(0);
    {
        let _drop = on_drop(|| {
            ran.fetch_add(1, Ordering::Relaxed);
        });
        let _panic = on_panic(|| {
            ran.fetch_add(10, Ordering::Relaxed);
        });
    }
    assert_eq!(ran.load(Ordering::Relaxed), 1);
    let unwound = std::panic::catch_unwind(|| {
        let _panic = on_panic(|| {
            ran.fetch_add(10, Ordering::Relaxed);
        });
        panic!("worker");
    });
    assert!(unwound.is_err());
    assert_eq!(ran.load(Ordering::Relaxed), 11);
}

#[test]
fn a_poisoned_lock_is_still_taken() {
    let mutex = Mutex::new(1);
    let _ = std::panic::catch_unwind(|| {
        let _held = mutex.lock();
        panic!("holder");
    });
    assert!(mutex.is_poisoned());
    assert_eq!(*lock(&mutex), 1);
}

/// A refused fork runs its work on the caller, and the pass hears of it once
/// however many forks were refused.
#[test]
fn a_refused_fork_runs_here_and_is_noted() {
    let here = std::thread::current().id();
    let (ran_on, shortfall) = noting(|| {
        let _hooks = Arc::new(Hooks::refusing("test-fork", 0)).set();
        std::thread::scope(|scope| {
            let first = fork(scope, "test-fork", || std::thread::current().id());
            let second = fork(scope, "test-fork", || 2);
            assert_eq!(second.join(), 2);
            first.join()
        })
    });
    assert_eq!(ran_on, here);
    let shortfall = shortfall.unwrap();
    assert_eq!((shortfall.running, shortfall.asked), (0, 1));
    let (on_thread, none) = noting(|| {
        std::thread::scope(|scope| fork(scope, "test-fork", || std::thread::current().id()).join())
    });
    assert_ne!(on_thread, here);
    assert!(none.is_none());
}

/// A bare start's refusal is noted too, and refusing one kind of thread
/// leaves the others alone.
#[test]
fn a_refused_spawn_is_noted_and_other_names_start() {
    let ((refused, other), shortfall) = noting(|| {
        let _hooks = Arc::new(Hooks::refusing("test-refused", 0)).set();
        std::thread::scope(|scope| {
            let refused = spawn(scope, "test-refused", || ()).is_err();
            (refused, spawn(scope, "test-other", || ()).is_ok())
        })
    });
    assert!(refused && other);
    let shortfall = shortfall.unwrap();
    assert_eq!(shortfall.cause.raw_os_error(), Some(11));
}

/// Hooks and the collector reach a thread started from a started thread, so
/// a fork inside a pool's worker is refused and noted like the pool's own.
#[test]
fn context_is_inherited_by_started_threads() {
    let hooks = Arc::new(Hooks::refusing("test-inner", 1));
    let (forked, shortfall) = noting(|| {
        let _hooks = hooks.set();
        std::thread::scope(|scope| {
            let started = spawn_up_to(
                scope,
                "test-pool",
                std::iter::once(|| {
                    std::thread::scope(|inner| {
                        let pool = spawn_up_to(inner, "test-inner", (0..3).map(|i| move || i));
                        (
                            pool.handles.len(),
                            pool.refused.map(|s| (s.running, s.asked)),
                        )
                    })
                }),
            );
            assert!(started.refused.is_none());
            started
                .handles
                .into_iter()
                .map(|h| h.join().unwrap())
                .collect::<Vec<_>>()
        })
    });
    assert_eq!(forked, [(1, Some((1, 3)))]);
    assert_eq!(hooks.asked(), 1 + 2);
    let shortfall = shortfall.unwrap();
    assert_eq!((shortfall.running, shortfall.asked), (1, 3));
    // The hooks were this thread's only while set.
    std::thread::scope(|scope| assert!(spawn(scope, "test-inner", || ()).is_ok()));
}

#[test]
fn fan_out_gives_the_same_results_with_helpers_refused() {
    let items: Vec<u32> = (0..100).collect();
    let squares: Vec<u32> = items.iter().map(|i| i * i).collect();
    for refuse_from in [None, Some(0), Some(1), Some(3)] {
        let hooks = Arc::new(Hooks::refusing(
            "test-fan",
            refuse_from.unwrap_or(usize::MAX),
        ));
        let _hooks = hooks.set();
        let (out, shortfall) = noting(|| fan_out("test-fan", items.clone(), 8, |i| i * i));
        assert_eq!(out, squares, "{refuse_from:?}");
        assert_eq!(shortfall.is_some(), refuse_from.is_some());
        assert_eq!(hooks.asked(), refuse_from.map_or(7, |from| from + 1));
    }
    let hooks = Arc::new(Hooks::default());
    let _hooks = hooks.set();
    assert_eq!(fan_out("test-fan", vec![3], 8, |i: u32| i), [3]);
    assert_eq!(hooks.asked(), 0, "one item starts nothing");
}

#[test]
fn cores_follow_the_hooks() {
    let hooks = Arc::new(Hooks::default().with_cores(7));
    let _hooks = hooks.set();
    assert_eq!(cores(), 7);
}
