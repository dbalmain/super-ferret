//! Tests use the production intake seam, real kernel watches and real crawl
//! publication. Shared FD admission respects the existing descriptor tests.
#![allow(clippy::disallowed_methods)] // tests start plain threads
use std::fs;
use std::sync::RwLockReadGuard;

use ferret_catalog::WriterSession;

use super::failures::EXACT_FAILURES;
use super::*;
use crate::{IndexOptions, Refresh, RefreshScope, index};

struct Tree {
    _fds: RwLockReadGuard<'static, ()>,
    path: PathBuf,
    watch: Arc<Watch>,
    writer: WriterSession,
}
impl Tree {
    fn new(name: &str, scopes: usize, bytes: usize) -> Self {
        let fds = crate::tests::FDS
            .read()
            .unwrap_or_else(|error| panic!("FD admission: {error:?}"));
        let path =
            std::env::temp_dir().join(format!("ferret-intake-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(path.join("root/a")).unwrap_or_else(|error| panic!("root: {error:?}"));
        fs::create_dir_all(path.join("root/b")).unwrap_or_else(|error| panic!("root: {error:?}"));
        fs::write(path.join("root/a/old"), b"old")
            .unwrap_or_else(|error| panic!("file: {error:?}"));
        let watch = Arc::new(
            Watch::new(Config {
                watch_cap: 100,
                scopes,
                bytes,
            })
            .unwrap_or_else(|error| panic!("inotify: {error:?}")),
        );
        let options = IndexOptions {
            watch: Some(watch.clone()),
            workers: 1,
            ..IndexOptions::default()
        };
        index(
            &path.join("index"),
            &[path.join("root")],
            Refresh::All,
            &options,
        )
        .unwrap_or_else(|error| panic!("index: {error:?}"));
        let writer = WriterSession::open(&path.join("index"))
            .unwrap_or_else(|error| panic!("writer: {error:?}"));
        Self {
            _fds: fds,
            path,
            watch,
            writer,
        }
    }
    fn descriptor(&self, suffix: &str) -> i32 {
        self.watch
            .state
            .lock()
            .unwrap_or_else(|error| panic!("state: {error:?}"))
            .descriptors
            .iter()
            .find(|(_, d)| {
                d.iter()
                    .any(|d| d.path() == self.path.join("root").join(suffix))
            })
            .map(|(&wd, _)| wd)
            .unwrap_or_else(|| panic!("installed descriptor"))
    }
    fn due(&self) -> Burst {
        self.watch
            .state
            .lock()
            .unwrap_or_else(|error| panic!("state: {error:?}"))
            .first = Some(Instant::now() - MAX_AGE);
        self.watch.take().unwrap_or_else(|| panic!("due burst"))
    }
}
impl Drop for Tree {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

#[test]
fn crawl_arms_all_directories_before_observation_and_ignores_its_reads() {
    let tree = Tree::new("arm-and-mask", 100, 1 << 20);
    assert_eq!(tree.watch.status().installed, 4);
    fs::read(tree.path.join("root/a/old")).unwrap_or_else(|error| panic!("own read: {error:?}"));
    tree.watch
        .drain()
        .unwrap_or_else(|error| panic!("drain: {error:?}"));
    assert_eq!(
        tree.watch.status().pending,
        0,
        "access/open/read-close must not enqueue work"
    );
    fs::write(tree.path.join("root/a/new"), b"new")
        .unwrap_or_else(|error| panic!("create: {error:?}"));
    tree.watch
        .drain()
        .unwrap_or_else(|error| panic!("real kernel events: {error:?}"));
    let request = tree.due().request(&tree.writer.view());
    assert!(
        request
            .scopes
            .iter()
            .any(|s| matches!(s, RefreshScope::Entry { basename, .. } if basename == b"new"))
    );
}

#[test]
fn debounce_is_trailing_but_maximum_age_cannot_be_postponed() {
    let tree = Tree::new("debounce", 100, 1 << 20);
    let wd = tree.descriptor("a");
    tree.watch.event(wd, ReadFlags::MODIFY, 0, b"old");
    assert!(tree.watch.take().is_none());
    {
        let mut state = tree
            .watch
            .state
            .lock()
            .unwrap_or_else(|error| panic!("state: {error:?}"));
        state.last = Some(Instant::now() - Duration::from_millis(201));
    }
    let burst = tree
        .watch
        .take()
        .unwrap_or_else(|| panic!("trailing deadline"));
    tree.watch.finish(burst, true);
    tree.watch.event(wd, ReadFlags::MODIFY, 0, b"old");
    let burst = tree.due();
    assert_eq!(burst.reason(), RefreshReason::Burst);
}

#[test]
fn cookie_pair_survives_create_and_close_write_coalescing() {
    let tree = Tree::new("cookie-pair", 100, 1 << 20);
    let a = tree.descriptor("a");
    let b = tree.descriptor("b");
    tree.watch.event(a, ReadFlags::CREATE, 0, b"old");
    tree.watch.event(a, ReadFlags::MOVED_FROM, 8, b"old");
    tree.watch.event(b, ReadFlags::MOVED_TO, 8, b"new");
    tree.watch.event(b, ReadFlags::CLOSE_WRITE, 0, b"new");
    let request = tree.due().request(&tree.writer.view());
    assert_eq!(request.rename_hints.len(), 1);
    assert_eq!(request.rename_hints[0].old_name, b"old");
    assert_eq!(request.rename_hints[0].new_name, b"new");
}

#[test]
fn wrong_duplicate_and_unpaired_cookies_keep_all_observations() {
    let tree = Tree::new("wrong-cookies", 100, 1 << 20);
    let wd = tree.descriptor("a");
    tree.watch.event(wd, ReadFlags::MOVED_FROM, 7, b"old");
    tree.watch.event(wd, ReadFlags::MOVED_FROM, 8, b"old");
    tree.watch.event(wd, ReadFlags::MOVED_TO, 8, b"new");
    tree.watch.event(wd, ReadFlags::MOVED_TO, 9, b"unpaired");
    let request = tree.due().request(&tree.writer.view());
    assert_eq!(request.scopes.len(), 3);
    assert!(request.rename_hints.is_empty());
}

#[test]
fn both_pending_bounds_and_kernel_loss_clear_hints() {
    for (name, scopes, bytes) in [("scope-bound", 1, 1 << 20), ("byte-bound", 100, 1)] {
        let tree = Tree::new(name, scopes, bytes);
        let wd = tree.descriptor("a");
        tree.watch.event(wd, ReadFlags::MOVED_FROM, 3, b"old");
        tree.watch.event(wd, ReadFlags::MOVED_TO, 3, b"new");
        assert_eq!(tree.watch.status().backstop, Some(RefreshReason::Overflow));
        let request = tree
            .watch
            .take()
            .unwrap_or_else(|| panic!("overflow due immediately"))
            .request(&tree.writer.view());
        assert_eq!(request.reason, RefreshReason::Overflow);
        assert!(request.rename_hints.is_empty());
    }
    let tree = Tree::new("kernel-loss", 100, 1 << 20);
    tree.watch.event(-1, ReadFlags::QUEUE_OVERFLOW, 0, &[]);
    assert_eq!(tree.watch.status().pending, 1);
}

#[test]
fn loss_marker_survives_failure_and_new_loss_during_success() {
    let tree = Tree::new("loss-watermark", 100, 1 << 20);
    tree.watch.event(-1, ReadFlags::QUEUE_OVERFLOW, 0, &[]);
    let first = tree.watch.take().unwrap_or_else(|| panic!("loss"));
    tree.watch.finish(first, false);
    assert_eq!(tree.watch.status().backstop, Some(RefreshReason::Overflow));
    let second = tree.watch.take().unwrap_or_else(|| panic!("retry"));
    tree.watch.event(-1, ReadFlags::QUEUE_OVERFLOW, 0, &[]);
    tree.watch.finish(second, true);
    assert_eq!(tree.watch.status().backstop, Some(RefreshReason::Overflow));
    let third = tree.watch.take().unwrap_or_else(|| panic!("new loss"));
    tree.watch.finish(third, true);
    assert_eq!(tree.watch.status().backstop, None);
}

#[test]
fn arrivals_during_backstop_are_kept_for_the_next_burst() {
    let tree = Tree::new("concurrent-arrival", 100, 1 << 20);
    tree.watch.backstop(RefreshReason::Backstop);
    let burst = tree.watch.take().unwrap_or_else(|| panic!("backstop"));
    tree.watch
        .event(tree.descriptor("a"), ReadFlags::CREATE, 0, b"late");
    tree.watch.finish(burst, true);
    let request = tree.due().request(&tree.writer.view());
    assert_eq!(request.reason, RefreshReason::Burst);
    assert!(
        matches!(&request.scopes[0], RefreshScope::Entry { basename, .. } if basename == b"late")
    );
}

#[test]
fn ambiguous_ignored_or_descriptor_reuse_becomes_complete_loss() {
    let tree = Tree::new("descriptor-lifetime", 100, 1 << 20);
    let wd = tree.descriptor("a");
    tree.watch.event(wd, ReadFlags::MODIFY, 0, b"old");
    tree.watch.event(wd, ReadFlags::IGNORED, 0, &[]);
    assert_eq!(tree.watch.status().backstop, Some(RefreshReason::Overflow));
    tree.watch.event(wd, ReadFlags::CREATE, 0, b"reuse");
    let request = tree
        .watch
        .take()
        .unwrap_or_else(|| panic!("loss"))
        .request(&tree.writer.view());
    assert_eq!(request.reason, RefreshReason::Overflow);
    assert!(request.scopes.is_empty());
}

#[test]
fn queued_locators_survive_compaction_without_saved_numeric_ids() {
    let mut tree = Tree::new("epoch-locators", 100, 1 << 20);
    tree.watch
        .event(tree.descriptor("a"), ReadFlags::MODIFY, 0, b"old");
    let burst = tree.due();
    let before = tree.writer.view().generation();
    tree.writer
        .compact()
        .unwrap_or_else(|error| panic!("compact: {error:?}"));
    let request = burst.request(&tree.writer.view());
    assert_ne!(request.expected_generation, before);
    crate::refresh(&mut tree.writer, request, &IndexOptions::default())
        .unwrap_or_else(|error| panic!("real producer accepts re-resolved scope: {error:?}"));
}

#[test]
fn proven_occurrences_share_one_descriptor_without_polling() {
    let mut tree = Tree::new("alias-fallback", 100, 1 << 20);
    let root = tree.path.join("root");
    let alias = tree.path.join("alias");
    std::os::unix::fs::symlink(&root, &alias).unwrap_or_else(|error| panic!("alias: {error:?}"));
    let directory =
        fs::File::open(&alias).unwrap_or_else(|error| panic!("alias handle: {error:?}"));
    use std::os::fd::AsFd;
    tree.watch.arm(&alias, Path::new(""), directory.as_fd());
    tree.watch.arm(&root, Path::new(""), directory.as_fd());
    assert_eq!(tree.watch.status().backstop, None);
    assert!(!tree.watch.status().uncovered);
    let wd = tree.descriptor("");
    {
        let state = tree
            .watch
            .state
            .lock()
            .unwrap_or_else(|error| panic!("state: {error:?}"));
        assert_eq!(state.descriptors[&wd].len(), 2);
    }
    crate::session_change(
        &mut tree.writer,
        crate::RootChange {
            add: std::slice::from_ref(&alias),
            remove: &[],
        },
        Refresh::All,
        &IndexOptions {
            watch: Some(tree.watch.clone()),
            workers: 1,
            ..IndexOptions::default()
        },
    )
    .unwrap();
    tree.watch.event(wd, ReadFlags::MODIFY, 0, b"through-bind");
    let request = tree.due().request(&tree.writer.view());
    assert_eq!(
        request.scopes.len(),
        2,
        "one physical event must retain both occurrences"
    );
    assert!(
        request.scopes.iter().all(
            |s| matches!(s, RefreshScope::Entry { basename, .. } if basename == b"through-bind")
        )
    );
}

#[test]
fn an_external_policy_parent_attributes_event_refreshes_its_root() {
    use std::os::unix::fs::PermissionsExt;
    let tree = Tree::new("policy-parent-attributes", 100, 1 << 20);
    let outside = tree.path.join("outside");
    fs::create_dir(&outside).unwrap();
    fs::write(outside.join("ignore"), "").unwrap();
    tree.watch
        .policy_path(&tree.path.join("root"), &outside.join("ignore"));
    fs::set_permissions(&outside, fs::Permissions::from_mode(0o000)).unwrap();
    tree.watch.drain().unwrap();
    fs::set_permissions(&outside, fs::Permissions::from_mode(0o700)).unwrap();
    let burst = tree
        .watch
        .take()
        .unwrap_or_else(|| panic!("policy parent attrib must schedule work"));
    assert!(matches!(
        &burst.request(&tree.writer.view()).scopes[0],
        RefreshScope::Root(_)
    ));
}

#[test]
fn a_fifo_policy_parent_neither_blocks_nor_loses_coverage() {
    let tree = Tree::new("policy-fifo-parent", 100, 1 << 20);
    let root = tree.path.join("root");
    let outside = tree.path.join("outside");
    fs::create_dir(&outside).unwrap();
    let fifo = outside.join("fifo");
    crate::tests::mkfifo(&fifo);
    let (done, finished) = std::sync::mpsc::channel();
    let watch = tree.watch.clone();
    let (r, rules) = (root.clone(), fifo.join("rules"));
    std::thread::spawn(move || {
        watch.policy_path(&r, &rules);
        let _ = done.send(());
    });
    if finished.recv_timeout(Duration::from_secs(5)).is_err() {
        // Release the blocked reader so the thread does not outlive the test.
        let _ = rustix::fs::open(
            &fifo,
            OFlags::WRONLY | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        );
        panic!("policy_path blocked opening a FIFO as a parent");
    }
    assert_eq!(
        tree.watch.status().failed,
        0,
        "a FIFO parent is not a failure"
    );
    tree.watch.drain().unwrap();
    assert_eq!(tree.watch.status().pending, 0);
    fs::remove_file(&fifo).unwrap();
    fs::create_dir(&fifo).unwrap();
    tree.watch.drain().unwrap();
    assert!(
        tree.watch.status().pending > 0,
        "the directory replacing the FIFO must be noticed"
    );
}

#[test]
fn unreliable_filesystem_magic_keeps_successfully_watched_roots_in_the_poll_set() {
    let tree = Tree::new("network-poll", 100, 1 << 20);
    for magic in [
        0x6969, 0xff534d42, 0x517b, 0xfe534d42, 0x01021997, 0x65735546,
    ] {
        assert!(policy::unreliable(magic));
    }
    for magic in [0xef53, 0x9123683e, 0x58465342, 0x01021994, 0x794c7630] {
        assert!(!policy::unreliable(magic));
    }
    tree.watch
        .state
        .lock()
        .unwrap()
        .unreliable
        .insert(tree.path.join("root"));
    tree.watch.reconcile(&tree.writer.view());
    assert_eq!(
        tree.watch.polling_roots(&tree.writer.view()),
        [tree.path.join("root")]
    );
}

/// A stale work tree's gitdir is missing several components deep. The crawl
/// registers it as a policy input, so the repository coming back, which starts
/// with its first missing directory, refreshes the root that ignored it.
#[test]
fn a_missing_gitdir_reappearing_refreshes_its_root() {
    let tree = Tree::new("policy-missing-gitdir", 100, 1 << 20);
    let root = tree.path.join("root");
    tree.watch.reconcile(&tree.writer.view());
    let outside = tree.path.join("outside");
    fs::create_dir(&outside).unwrap();
    tree.watch
        .policy_path(&root, &outside.join("gone/.git/worktrees/x"));
    tree.watch.reconcile(&tree.writer.view());
    tree.watch.drain().unwrap();
    fs::create_dir_all(outside.join("gone/.git/worktrees/x")).unwrap();
    tree.watch.drain().unwrap();
    let burst = tree.due();
    assert!(
        matches!(&burst.request(&tree.writer.view()).scopes[0], RefreshScope::Root(path) if path == &root)
    );
}

#[test]
fn a_complete_root_retires_old_policy_inputs_but_partial_work_keeps_them() {
    let tree = Tree::new("policy-retirement", 100, 1 << 20);
    let root = tree.path.join("root");
    tree.watch.reconcile(&tree.writer.view());
    let outside = tree.path.join("outside");
    fs::create_dir(&outside).unwrap();
    let old = outside.join("old-rules");
    fs::write(&old, "").unwrap();
    tree.watch.policy_path(&root, &old);
    tree.watch.reconcile(&tree.writer.view());
    fs::write(&old, "one\n").unwrap();
    tree.watch.drain().unwrap();
    let first = tree.due();
    assert!(
        matches!(&first.request(&tree.writer.view()).scopes[0], RefreshScope::Root(path) if path == &root)
    );
    tree.watch.finish(first, true);
    tree.watch.begin_policy_root(&root);
    tree.watch.policy_path(&root, &outside.join("new-rules"));
    tree.watch.reconcile(&tree.writer.view());
    tree.watch.drain().unwrap();
    fs::write(&old, "two\n").unwrap();
    tree.watch.drain().unwrap();
    assert_eq!(
        tree.watch.status().pending,
        0,
        "an old dependency cannot cause refresh forever"
    );
    fs::write(outside.join("new-rules"), "three\n").unwrap();
    tree.watch.drain().unwrap();
    assert!(tree.watch.status().pending > 0);
}

#[test]
fn a_deferred_burst_keeps_its_oldest_age_when_collapsed_to_a_complete_backstop() {
    let watch = Watch::new(Config {
        scopes: 2,
        bytes: 1024,
        watch_cap: 10,
    })
    .unwrap_or_else(|e| panic!("fixture: {e:?}"));
    watch.backstop(RefreshReason::Backstop);
    let first = Instant::now() - Duration::from_secs(10);
    watch
        .state
        .lock()
        .unwrap_or_else(|e| panic!("fixture: {e:?}"))
        .first = Some(first);
    let burst = watch.take().unwrap_or_else(|| panic!("missing burst"));
    watch.finish(burst, false);
    assert_eq!(
        watch
            .state
            .lock()
            .unwrap_or_else(|e| panic!("fixture: {e:?}"))
            .first,
        Some(first)
    );
    assert!(
        watch
            .status()
            .oldest
            .is_some_and(|age| age >= Duration::from_secs(10))
    );
    assert_eq!(watch.status().backstop, Some(RefreshReason::Backstop));
}

/// Another root's counted failures must not keep a repaired root polling.
#[test]
fn a_repaired_root_stops_polling_while_another_stays_over_the_bound() {
    let mut tree = Tree::new("failure-two-roots", 100, 1 << 20);
    let root = tree.path.join("root");
    let wide = root.join("wide");
    for i in 0..150 {
        fs::create_dir_all(wide.join(i.to_string()))
            .unwrap_or_else(|error| panic!("fixture: {error:?}"));
    }
    let other = tree.path.join("zother");
    for i in 0..EXACT_FAILURES + 100 {
        fs::create_dir_all(other.join(i.to_string()))
            .unwrap_or_else(|error| panic!("fixture: {error:?}"));
    }
    let options = IndexOptions {
        watch: Some(tree.watch.clone()),
        workers: 1,
        ..IndexOptions::default()
    };
    let roots = [root.clone(), other.clone()];
    crate::recrawl(&mut tree.writer, &roots, Refresh::All, &options)
        .unwrap_or_else(|error| panic!("over the cap: {error:?}"));
    tree.watch.reconcile(&tree.writer.view());
    assert_eq!(tree.watch.polling_roots(&tree.writer.view()), roots);

    fs::remove_dir_all(&wide).unwrap_or_else(|error| panic!("fixture: {error:?}"));
    tree.watch
        .drain()
        .unwrap_or_else(|error| panic!("drain: {error:?}"));
    crate::recrawl(
        &mut tree.writer,
        &roots,
        Refresh::Only(std::slice::from_ref(&root)),
        &options,
    )
    .unwrap_or_else(|error| panic!("root repaired: {error:?}"));
    tree.watch.reconcile(&tree.writer.view());
    assert_eq!(
        tree.watch.polling_roots(&tree.writer.view()),
        std::slice::from_ref(&other)
    );
}

#[test]
fn failures_past_the_exact_bound_are_counted_and_retired_by_a_complete_observation() {
    let mut tree = Tree::new("failure-bound", 100, 1 << 20);
    let root = tree.path.join("root");
    let many = root.join("many");
    for i in 0..EXACT_FAILURES + 100 {
        fs::create_dir_all(many.join(i.to_string()))
            .unwrap_or_else(|error| panic!("fixture: {error:?}"));
    }
    let options = IndexOptions {
        watch: Some(tree.watch.clone()),
        workers: 1,
        ..IndexOptions::default()
    };
    crate::recrawl(
        &mut tree.writer,
        std::slice::from_ref(&root),
        Refresh::All,
        &options,
    )
    .unwrap_or_else(|error| panic!("over the cap: {error:?}"));
    tree.watch.reconcile(&tree.writer.view());
    let failed = tree.watch.status().failed;
    assert!(
        failed > EXACT_FAILURES + 100,
        "every failure counts: {failed}"
    );
    let kept = tree
        .watch
        .state
        .lock()
        .unwrap_or_else(|error| panic!("state: {error:?}"))
        .failures
        .values()
        .map(Failures::exact)
        .sum::<usize>();
    assert!(
        kept <= EXACT_FAILURES,
        "only a bounded set is kept by key: {kept}"
    );
    assert_eq!(
        tree.watch.polling_roots(&tree.writer.view()),
        std::slice::from_ref(&root)
    );

    fs::remove_dir_all(&many).unwrap_or_else(|error| panic!("fixture: {error:?}"));
    tree.watch
        .drain()
        .unwrap_or_else(|error| panic!("drain: {error:?}"));
    crate::recrawl(
        &mut tree.writer,
        std::slice::from_ref(&root),
        Refresh::All,
        &options,
    )
    .unwrap_or_else(|error| panic!("under the cap: {error:?}"));
    tree.watch.reconcile(&tree.writer.view());
    assert_eq!(tree.watch.status().failed, 0);
    assert!(tree.watch.polling_roots(&tree.writer.view()).is_empty());
}

/// Coverage lost with no key survives a scoped refresh and is retired only by
/// a complete observation of its root.
#[test]
fn a_lost_watch_is_retired_only_by_a_complete_observation() {
    let mut tree = Tree::new("lost-retirement", 100, 1 << 20);
    let root = tree.path.join("root");
    let options = IndexOptions {
        watch: Some(tree.watch.clone()),
        workers: 1,
        ..IndexOptions::default()
    };
    tree.watch.gap(&root);
    tree.watch.reconcile(&tree.writer.view());
    assert_eq!(
        tree.watch.polling_roots(&tree.writer.view()),
        std::slice::from_ref(&root)
    );

    fs::write(root.join("a/old"), b"scoped").unwrap_or_else(|error| panic!("file: {error:?}"));
    tree.watch
        .event(tree.descriptor("a"), ReadFlags::MODIFY, 0, b"old");
    let request = tree.due().request(&tree.writer.view());
    assert!(!request.scopes.is_empty());
    crate::refresh(&mut tree.writer, request, &options)
        .unwrap_or_else(|error| panic!("scoped: {error:?}"));
    tree.watch.reconcile(&tree.writer.view());
    assert_eq!(
        tree.watch.polling_roots(&tree.writer.view()),
        std::slice::from_ref(&root),
        "a scoped refresh cannot prove the lost watch came back"
    );

    crate::recrawl(
        &mut tree.writer,
        std::slice::from_ref(&root),
        Refresh::All,
        &options,
    )
    .unwrap_or_else(|error| panic!("complete: {error:?}"));
    tree.watch.reconcile(&tree.writer.view());
    assert!(tree.watch.polling_roots(&tree.writer.view()).is_empty());
}

#[test]
fn a_lost_watch_outlasts_a_failed_complete_observation_and_its_repairs() {
    use std::os::unix::fs::MetadataExt;
    let mut tree = Tree::new("lost-epoch", 100, 1 << 20);
    let root = tree.path.join("root");
    let options = IndexOptions {
        watch: Some(tree.watch.clone()),
        workers: 1,
        ..IndexOptions::default()
    };
    tree.watch.gap(&root);
    tree.watch.reconcile(&tree.writer.view());

    // A complete observation begins, a watch fails during it, and it aborts.
    tree.watch.begin_policy_root(&root);
    fs::create_dir(root.join("a/new")).unwrap_or_else(|error| panic!("new: {error:?}"));
    let new = fs::metadata(root.join("a/new")).unwrap_or_else(|error| panic!("new: {error:?}"));
    fail(
        &mut tree
            .watch
            .state
            .lock()
            .unwrap_or_else(|error| panic!("state: {error:?}")),
        &root,
        Failed::<fn() -> PathBuf>::Directory((new.dev(), new.ino())),
    );
    tree.watch.abort_policy_roots();
    tree.watch.reconcile(&tree.writer.view());

    // A scoped refresh installs that watch.
    tree.watch.event(
        tree.descriptor("a"),
        ReadFlags::CREATE | ReadFlags::ISDIR,
        0,
        b"new",
    );
    let request = tree.due().request(&tree.writer.view());
    crate::refresh(&mut tree.writer, request, &options)
        .unwrap_or_else(|error| panic!("scoped: {error:?}"));
    assert_eq!(
        tree.watch.status().failed,
        1,
        "the scoped refresh repaired the new failure; only the loss remains"
    );
    tree.watch.reconcile(&tree.writer.view());
    assert_eq!(
        tree.watch.polling_roots(&tree.writer.view()),
        std::slice::from_ref(&root),
        "repairing the aborted observation's failure cannot retire the older loss"
    );

    crate::recrawl(
        &mut tree.writer,
        std::slice::from_ref(&root),
        Refresh::All,
        &options,
    )
    .unwrap_or_else(|error| panic!("complete: {error:?}"));
    tree.watch.reconcile(&tree.writer.view());
    assert!(tree.watch.polling_roots(&tree.writer.view()).is_empty());
}

/// A `.ferretignore` that links to itself once recursed without end while
/// its link chain was watched, overflowing ferretd's command thread. The walk
/// faults the root (ELOOP), and registering the input must return.
#[test]
fn a_self_linked_policy_input_is_a_bounded_failure() {
    let tree = Tree::new("self-linked-policy", 16, 1 << 20);
    let looped = tree.path.join("looped");
    fs::create_dir_all(&looped).unwrap_or_else(|error| panic!("root: {error:?}"));
    std::os::unix::fs::symlink(".ferretignore", looped.join(".ferretignore"))
        .unwrap_or_else(|error| panic!("link: {error:?}"));
    let parent = fs::File::open(&looped).unwrap_or_else(|error| panic!("parent: {error:?}"));
    use std::os::fd::AsFd;
    tree.watch
        .policy_input(&looped, parent.as_fd(), OsStr::new(".ferretignore"));
    let failed = tree
        .watch
        .state
        .lock()
        .unwrap_or_else(|error| panic!("state: {error:?}"))
        .failures
        .contains_key(&looped);
    assert!(failed, "an unresolvable input is a recorded failure");
}

/// A policy input that links through a symlink being replaced dangles for a
/// moment (remove, then link again). A refresh in that gap once recorded the
/// input as a watch failure and left the root polling, so the new link was
/// not seen until the backstop. It is an absent input: the link's return
/// refreshes the root, and nothing is recorded as failed.
#[test]
fn a_dangling_policy_link_is_watched_where_its_target_will_appear() {
    let tree = Tree::new("policy-dangling-link", 100, 1 << 20);
    let root = tree.path.join("root");
    let outside = tree.path.join("outside");
    fs::create_dir_all(outside.join("policy")).unwrap();
    fs::write(outside.join("policy/ignore"), b"old\n").unwrap();
    std::os::unix::fs::symlink(outside.join("link/ignore"), root.join(".ferretignore")).unwrap();
    tree.watch.reconcile(&tree.writer.view());
    let parent = fs::File::open(&root).unwrap_or_else(|error| panic!("parent: {error:?}"));
    use std::os::fd::AsFd;
    tree.watch
        .policy_input(&root, parent.as_fd(), OsStr::new(".ferretignore"));
    let failed = tree
        .watch
        .state
        .lock()
        .unwrap_or_else(|error| panic!("state: {error:?}"))
        .failures
        .contains_key(&root);
    assert!(!failed, "a dangling policy link is absent, not failed");
    tree.watch.reconcile(&tree.writer.view());
    tree.watch.drain().unwrap();
    std::os::unix::fs::symlink(outside.join("policy"), outside.join("link")).unwrap();
    tree.watch.drain().unwrap();
    let burst = tree.due();
    assert!(
        matches!(&burst.request(&tree.writer.view()).scopes[0], RefreshScope::Root(path) if path == &root)
    );
}
