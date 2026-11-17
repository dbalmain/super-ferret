//! M2 storage histories. Equality checks compare complete Bloom bytes, so a
//! false positive cannot hide a filter belonging to another DocId/version.

use super::*;

const PUBLICATION: [Point; 10] = [
    Point::TermSynced,
    Point::TrigramSynced,
    Point::FilterSynced,
    Point::TermRenamed,
    Point::PairRenamed,
    Point::FilterRenamed,
    Point::SegmentWritten,
    Point::ManifestSynced,
    Point::ManifestRenamed,
    Point::ManifestDirectorySynced,
];

/// An unrelated I/O failure must not count as exercising a crash point.
fn crashed_at<T>(result: Result<T, Error>, point: Point) {
    let error = result.err().unwrap();
    let Error::Io(error) = error else {
        panic!("{point:?}: {error}");
    };
    assert_eq!(
        error
            .get_ref()
            .and_then(|e| e.downcast_ref::<InjectedStop>())
            .map(|stop| stop.0),
        Some(point)
    );
}

fn expected(bytes: &[u8]) -> PairFilter {
    PairFilter::extract(bytes, &mut ferret_text::Scratch::default(), &mut Vec::new()).unwrap()
}

/// At a crash boundary absence is safe; a present stale filter is not.
fn correct_or_absent(view: &View, corpus: &Corpus) {
    for doc in 0..corpus.words.len() as u32 {
        if let Some(filter) = view.pair_filter(doc).unwrap() {
            assert_eq!(filter, expected(&corpus.text(doc)), "DocId {doc}");
        }
    }
}

fn required(view: &View, corpus: &Corpus, docs: impl IntoIterator<Item = u32>) {
    for doc in docs {
        assert_eq!(
            view.pair_filter(doc).unwrap(),
            Some(expected(&corpus.text(doc))),
            "DocId {doc}"
        );
        let mut keys = Vec::new();
        ferret_text::pair_keys(
            &corpus.text(doc),
            &mut ferret_text::Scratch::default(),
            |k| keys.push(k),
        );
        for key in keys {
            assert_eq!(view.pair_contains(doc, key).unwrap(), Some(true));
        }
    }
}

/// A logical document changes from old bytes (DocId 1) to new bytes (DocId
/// 7) between follows. The host's immutable-content identity allocates the
/// new id. TrigramSynced crashes between the content write and pair write.
#[test]
fn changed_content_between_follows_never_reuses_old_pair_filter() {
    for point in PUBLICATION {
        let dir = Dir::new(&format!("changed-content-{point:?}"));
        let corpus = Corpus {
            words: vec![
                vec![0, 1],
                vec![2, 3, 4],
                vec![],
                vec![7],
                vec![8, 9],
                vec![1, 8],
                vec![4, 10],
                vec![11, 12, 13],
            ],
        };
        assert_ne!(expected(&corpus.text(1)), expected(&corpus.text(7)));
        let old = Catalog::new(7, &[]);
        let current = Catalog::new(8, &[1]);
        let mut writer = open_writer(&dir.0, &old.view()).unwrap();
        follow_all(&mut writer, &old, &corpus, &Budget::unbounded()).unwrap();
        let pin = writer.view();
        stop_at(point);
        crashed_at(
            follow_all(&mut writer, &current, &corpus, &Budget::unbounded()),
            point,
        );
        drop(writer);
        let mut writer = open_writer(&dir.0, &current.view()).unwrap();
        correct_or_absent(&writer.view(), &corpus);
        let reader = View::open(&dir.0, &current.view()).unwrap().unwrap();
        correct_or_absent(&reader, &corpus);
        required(&pin, &corpus, 0..7);
        follow_all(&mut writer, &current, &corpus, &Budget::unbounded()).unwrap();
        required(&writer.view(), &corpus, 0..8);
        assert_eq!(dir.files(), named(&writer.view()));
    }
}

/// Filters follow the same live mask as postings, even on a single-input
/// purge. A missing source file remains absent in the merged output.
#[test]
fn merge_carries_every_surviving_pair_filter_and_preserves_absence() {
    let dir = Dir::new("pairs-merge");
    let corpus = Corpus::new(40, 40);
    let mut writer = four_segments(&dir, &corpus);
    let pin = writer.view();
    let catalog = Catalog::new(40, &[1, 3, 11, 27]);
    writer
        .merge_all(&catalog.view(), &Budget::unbounded())
        .unwrap();
    required(&writer.view(), &corpus, catalog.live.range(0, 40));
    for dead in [1, 3, 11, 27] {
        assert!(writer.view().pair_filter(dead).unwrap().is_none());
    }
    required(&pin, &corpus, 0..40);
    let entry = writer.view().manifest.segments[0];
    fs::remove_file(dir.0.join(entry.pair_file_name())).unwrap();
    drop(writer);
    let mut writer = open_writer(&dir.0, &catalog.view()).unwrap();
    assert!(!writer.reset_at_open());
    for doc in 0..40 {
        assert!(writer.view().pair_filter(doc).unwrap().is_none());
    }
    writer
        .merge_all(&catalog.view(), &Budget::unbounded())
        .unwrap();
    for doc in 0..40 {
        assert!(writer.view().pair_filter(doc).unwrap().is_none());
    }
}

#[test]
fn merge_crash_points_keep_correct_filters_or_absence() {
    for point in PUBLICATION
        .into_iter()
        .chain([Point::MergeMidway, Point::Retired])
    {
        let dir = Dir::new(&format!("pairs-merge-crash-{point:?}"));
        let corpus = Corpus::new(64, 40);
        let mut writer = four_segments(&dir, &corpus);
        let catalog = Catalog::new(40, &[3, 9, 19, 31]);
        stop_at(point);
        crashed_at(
            writer.merge_all(&catalog.view(), &Budget::unbounded()),
            point,
        );
        drop(writer);
        let mut writer = open_writer(&dir.0, &catalog.view()).unwrap();
        correct_or_absent(&writer.view(), &corpus);
        required(&writer.view(), &corpus, catalog.live.range(0, 40));
        writer
            .merge_all(&catalog.view(), &Budget::unbounded())
            .unwrap();
        required(&writer.view(), &corpus, catalog.live.range(0, 40));
        assert_eq!(dir.files(), named(&writer.view()));
    }
}

/// Both temporary-batch and final-replacement crashes must reach their exact
/// injected point. An owning segment is rewritten by recovery; its recovered
/// entry must replace absence while its retained dead/dormant entries keep
/// their bytes.
#[test]
fn retry_rewrites_owner_with_recovered_and_retained_pair_filters() {
    for replacement in [false, true] {
        for point in PUBLICATION
            .into_iter()
            .chain([Point::Retired, Point::MergeMidway])
        {
            let dir = Dir::new(&format!("pairs-retry-{replacement}-{point:?}"));
            let corpus = Corpus::new(71, 9);
            let mut catalog = Catalog::new(9, &[]);
            catalog.unreadable.extend([2, 5]);
            let mut writer = open_writer(&dir.0, &catalog.view()).unwrap();
            follow_all(&mut writer, &catalog, &corpus, &Budget::unbounded()).unwrap();
            let pin = writer.view();
            let live = Catalog::new(9, &[0, 8]);
            let armed = AtomicBool::new(false);
            let stop = STOP.with_borrow(Arc::clone);
            let replacement_number = pin.manifest.next_number + 1;
            let pace = |_| {
                if replacement
                    && dir.0.join(format!("tmp-{replacement_number}.seg")).exists()
                    && !armed.swap(true, Ordering::SeqCst)
                {
                    *stop.lock().unwrap() = Some(point);
                }
                Ok(())
            };
            let budget = Budget {
                pace: &pace,
                ..Budget::unbounded()
            };
            if !replacement {
                stop_at(point);
            }
            crashed_at(
                writer.retry_unreadable(&live.view(), &budget, &mut |doc, bytes| {
                    bytes.extend_from_slice(&corpus.text(doc));
                    Ok(())
                }),
                point,
            );
            assert!(!replacement || armed.load(Ordering::SeqCst));
            drop(writer);
            let mut writer = open_writer(&dir.0, &live.view()).unwrap();
            correct_or_absent(&writer.view(), &corpus);
            for doc in [2, 5] {
                if writer.view().manifest.unreadable.contains(&doc) {
                    assert!(writer.view().pair_filter(doc).unwrap().is_none());
                } else {
                    required(&writer.view(), &corpus, [doc]);
                }
                assert!(pin.pair_filter(doc).unwrap().is_none());
            }
            writer
                .retry_unreadable(&live.view(), &Budget::unbounded(), &mut |doc, bytes| {
                    bytes.extend_from_slice(&corpus.text(doc));
                    Ok(())
                })
                .unwrap();
            required(&writer.view(), &corpus, 0..9);
            // Dormant revival is read-free: the dead ids retained by restore
            // can become live again with their unchanged content identity.
            required(&writer.view(), &corpus, [0, 8]);
            assert_eq!(dir.files(), named(&writer.view()));
        }
    }
}

#[test]
fn reader_distinguishes_missing_entry_from_present_empty() {
    let dir = Dir::new("pairs-absent-empty");
    let catalog = Catalog::new(6, &[]);
    let corpus = Corpus {
        words: vec![
            vec![0, 1],
            vec![2, 3],
            vec![],
            vec![4],
            vec![5, 6],
            vec![7, 8],
        ],
    };
    let mut failed = Catalog::new(6, &[]);
    failed.unreadable.insert(1);
    let mut writer = open_writer(&dir.0, &catalog.view()).unwrap();
    follow_all(&mut writer, &failed, &corpus, &Budget::unbounded()).unwrap();
    drop(writer);
    let view = View::open(&dir.0, &catalog.view()).unwrap().unwrap();
    for doc in [1, 6, 100] {
        assert_eq!(view.pair_filter(doc).unwrap(), None);
        assert_eq!(view.pair_contains(doc, 0).unwrap(), None);
        assert!(PairFilter::allows(
            view.pair_filter(doc).unwrap().as_ref(),
            [0]
        ));
    }
    for doc in [2, 3] {
        assert_eq!(view.pair_filter(doc).unwrap(), Some(expected(b"")));
        assert_eq!(view.pair_contains(doc, 0).unwrap(), Some(false));
    }
    required(&view, &corpus, [0, 2, 3, 4, 5]);
}

#[test]
fn pair_files_are_identical_with_one_or_many_readers() {
    let corpus = Corpus::new(97, 64);
    let catalog = Catalog::new(64, &[3, 9]);
    let one = Dir::new("pairs-one-reader");
    let many = Dir::new("pairs-many-readers");
    let mut serial = open_writer(&one.0, &catalog.view()).unwrap();
    follow_all(&mut serial, &catalog, &corpus, &Budget::unbounded()).unwrap();
    let mut parallel = open_writer(&many.0, &catalog.view()).unwrap();
    let read = |doc, bytes: &mut Vec<u8>| {
        bytes.extend_from_slice(&corpus.text(doc));
        Ok(())
    };
    let (mut a, mut b) = (read, read);
    parallel
        .follow_with(&catalog.view(), &Budget::unbounded(), &mut [&mut a, &mut b])
        .unwrap();
    let a = serial.view().manifest.segments[0];
    let b = parallel.view().manifest.segments[0];
    assert_eq!(
        fs::read(one.0.join(a.pair_file_name())).unwrap(),
        fs::read(many.0.join(b.pair_file_name())).unwrap()
    );
    required(&parallel.view(), &corpus, catalog.live.range(0, 64));
}

/// Ordinary pair-write errors use the writer's existing pace/fault path:
/// failed output is swept, the writer is poisoned, and reopen retries safely.
#[test]
fn failed_pair_write_is_retried_without_reusing_an_old_filter() {
    let dir = Dir::new("pairs-failed-write");
    let corpus = Corpus::new(113, 20);
    let before = Catalog::new(10, &[]);
    let after = Catalog::new(20, &[3]);
    let mut writer = open_writer(&dir.0, &before.view()).unwrap();
    follow_all(&mut writer, &before, &corpus, &Budget::unbounded()).unwrap();
    let old = writer.view();
    let number = old.manifest.next_number;
    let pace = |_| {
        if dir.0.join(format!("tmp-{number}.pair")).exists() {
            Err(io::Error::other("pair write failed"))
        } else {
            Ok(())
        }
    };
    let budget = Budget {
        pace: &pace,
        ..Budget::unbounded()
    };
    assert!(follow_all(&mut writer, &after, &corpus, &budget).is_err());
    assert!(matches!(
        follow_all(&mut writer, &after, &corpus, &budget),
        Err(Error::Poisoned)
    ));
    assert_eq!(dir.files(), named(&old));
    drop(writer);
    let mut writer = open_writer(&dir.0, &after.view()).unwrap();
    correct_or_absent(&writer.view(), &corpus);
    follow_all(&mut writer, &after, &corpus, &Budget::unbounded()).unwrap();
    required(&writer.view(), &corpus, 0..20);
}

/// A pair file that failed at open stays counted while its segment is
/// published, through a follow that appends another, and stops being
/// counted once a merge retires the segment.
#[test]
fn a_bad_pair_file_is_counted_until_a_merge_retires_its_segment() {
    let dir = Dir::new("pairs-bad-until-merge");
    let corpus = Corpus::new(119, 50);
    let writer = four_segments(&dir, &corpus);
    let path = dir
        .0
        .join(writer.view().manifest.segments[0].pair_file_name());
    drop(writer);
    // The last byte is in Sums, which open verifies.
    let mut bytes = fs::read(&path).unwrap();
    *bytes.last_mut().unwrap() ^= 1;
    fs::write(&path, bytes).unwrap();
    let catalog = Catalog::new(50, &[]);
    let mut writer = open_writer(&dir.0, &Catalog::new(40, &[]).view()).unwrap();
    assert_eq!(writer.view().degraded_pairs(), 1);
    follow_all(&mut writer, &catalog, &corpus, &Budget::unbounded()).unwrap();
    assert_eq!(writer.view().manifest.segments.len(), 5);
    assert_eq!(writer.view().degraded_pairs(), 1);
    writer
        .merge_all(&catalog.view(), &Budget::unbounded())
        .unwrap();
    assert_eq!(writer.view().manifest.segments.len(), 1);
    assert_eq!(writer.view().degraded_pairs(), 0);
}

/// A merge whose pair write fails with I/O fails: I/O is not a failed
/// check, so it must not be swallowed into an absent filter and published.
#[test]
fn failed_merge_pair_write_fails_the_merge_and_keeps_the_old_view() {
    let dir = Dir::new("pairs-failed-merge-write");
    let corpus = Corpus::new(117, 40);
    let catalog = Catalog::new(40, &[]);
    let mut writer = four_segments(&dir, &corpus);
    let old = writer.view();
    let number = old.manifest.next_number;
    let pace = |_| {
        if dir.0.join(format!("tmp-{number}.pair")).exists() {
            Err(io::Error::other("pair write failed"))
        } else {
            Ok(())
        }
    };
    let budget = Budget {
        pace: &pace,
        ..Budget::unbounded()
    };
    assert!(writer.merge_all(&catalog.view(), &budget).is_err());
    assert_eq!(writer.view().manifest, old.manifest);
    assert_eq!(writer.view().degraded_pairs(), 0);
    drop(writer);
    let writer = open_writer(&dir.0, &catalog.view()).unwrap();
    assert_eq!(writer.view().manifest.segments, old.manifest.segments);
    assert_eq!(writer.view().degraded_pairs(), 0);
    required(&writer.view(), &corpus, 0..40);
}

#[test]
/// Option B of the open-time question: missing, obsolete, swapped (range or
/// same-range digest) and checksum-corrupt pair files are all absent, and
/// none resets the content index. Their neighbours keep their filters.
fn missing_obsolete_swapped_and_corrupt_pair_files_are_absent_without_a_reset() {
    for mode in 0..5 {
        let dir = Dir::new(&format!("pairs-version-{mode}"));
        let corpus = Corpus::new(54, 40);
        let catalog = Catalog::new(40, &[]);
        let writer = four_segments(&dir, &corpus);
        let entries = writer.view().manifest.segments.clone();
        let path = dir.0.join(entries[0].pair_file_name());
        drop(writer);
        match mode {
            0 => fs::remove_file(&path).unwrap(),
            1 => {
                let mut bytes = fs::read(&path).unwrap();
                bytes[12..16].copy_from_slice(&(ferret_text::PAIR_VERSION + 1).to_le_bytes());
                let sum = crate::segment::checksum(&bytes[..crate::segment::HEAD - 16]);
                bytes[crate::segment::HEAD - 16..crate::segment::HEAD].copy_from_slice(&sum);
                fs::write(&path, bytes).unwrap();
            }
            2 => {
                fs::copy(dir.0.join(entries[1].pair_file_name()), &path).unwrap();
            }
            4 => {
                // The last byte is in Sums, which open verifies.
                let mut bytes = fs::read(&path).unwrap();
                *bytes.last_mut().unwrap() ^= 1;
                fs::write(&path, bytes).unwrap();
            }
            _ => {
                let other = Dir::new("pairs-same-range-swap");
                let shifted = Corpus {
                    words: corpus
                        .words
                        .iter()
                        .map(|words| words.iter().map(|w| (w + 1) % WORDS.len()).collect())
                        .collect(),
                };
                let other_writer = four_segments(&other, &shifted);
                let other_entry = other_writer.view().manifest.segments[0];
                let other_path = other.0.join(other_entry.pair_file_name());
                assert_eq!(
                    fs::metadata(&other_path).unwrap().len(),
                    fs::metadata(&path).unwrap().len()
                );
                fs::copy(other_path, &path).unwrap();
            }
        }
        // Missing and obsolete files are expected states, not degraded ones.
        let degraded = usize::from(mode >= 2);
        let view = View::open(&dir.0, &catalog.view()).unwrap().unwrap();
        assert_eq!(view.degraded_pairs(), degraded, "mode {mode}");
        for doc in entries[0].first..=entries[0].last {
            assert!(view.pair_filter(doc).unwrap().is_none(), "mode {mode}");
        }
        required(&view, &corpus, entries[1].first..=entries[1].last);
        let writer = open_writer(&dir.0, &catalog.view()).unwrap();
        assert!(!writer.reset_at_open(), "mode {mode}");
        assert_eq!(writer.view().manifest.segments, entries, "mode {mode}");
        assert_eq!(writer.view().degraded_pairs(), degraded, "mode {mode}");
    }
}

/// Flips the first filter byte of `entry`'s pair file: open reads only the
/// resident sections, so the damage is met by the first filter read. The
/// result is the first DocId with a non-empty filter, which owns that byte
/// (empty filters read no chunk).
fn corrupt_first_chunk(dir: &Dir, entry: &SegmentEntry, corpus: &Corpus) -> u32 {
    let path = dir.0.join(entry.pair_file_name());
    let mut bytes = fs::read(&path).unwrap();
    bytes[crate::segment::HEAD] ^= 1;
    fs::write(&path, bytes).unwrap();
    (entry.first..=entry.last)
        .find(|&doc| !expected(&corpus.text(doc)).is_empty())
        .unwrap()
}

/// A corrupt filter chunk makes its documents absent in merge and retry
/// output instead of aborting them, which would fail on every attempt.
#[test]
fn merge_and_retry_complete_over_a_corrupt_chunk_with_its_documents_absent() {
    let dir = Dir::new("pairs-corrupt-merge");
    let corpus = Corpus::new(61, 40);
    let catalog = Catalog::new(40, &[]);
    let writer = four_segments(&dir, &corpus);
    let entry = writer.view().manifest.segments[0];
    drop(writer);
    let damaged = corrupt_first_chunk(&dir, &entry, &corpus);
    let mut writer = open_writer(&dir.0, &catalog.view()).unwrap();
    assert!(!writer.reset_at_open());
    assert_eq!(writer.view().degraded_pairs(), 0, "open reads no chunk");
    assert_eq!(writer.view().pair_filter(damaged).unwrap(), None);
    assert_eq!(writer.view().degraded_pairs(), 1);
    writer
        .merge_all(&catalog.view(), &Budget::unbounded())
        .unwrap();
    assert_eq!(writer.view().manifest.segments.len(), 1);
    assert_eq!(writer.view().degraded_pairs(), 0, "the merge retired it");
    assert_eq!(writer.view().pair_filter(damaged).unwrap(), None);
    correct_or_absent(&writer.view(), &corpus);
    required(&writer.view(), &corpus, 10..40);

    let dir = Dir::new("pairs-corrupt-retry");
    let corpus = Corpus::new(62, 9);
    let mut catalog = Catalog::new(9, &[]);
    catalog.unreadable.insert(5);
    let mut writer = open_writer(&dir.0, &catalog.view()).unwrap();
    follow_all(&mut writer, &catalog, &corpus, &Budget::unbounded()).unwrap();
    let entry = writer.view().manifest.segments[0];
    drop(writer);
    let damaged = corrupt_first_chunk(&dir, &entry, &corpus);
    assert_ne!(damaged, 5);
    let mut writer = open_writer(&dir.0, &catalog.view()).unwrap();
    writer
        .retry_unreadable(&catalog.view(), &Budget::unbounded(), &mut |doc, bytes| {
            bytes.extend_from_slice(&corpus.text(doc));
            Ok(())
        })
        .unwrap();
    assert!(writer.view().manifest.unreadable.is_empty());
    assert_eq!(writer.view().degraded_pairs(), 0, "the retry rewrote it");
    assert_eq!(writer.view().pair_filter(damaged).unwrap(), None);
    correct_or_absent(&writer.view(), &corpus);
    required(&writer.view(), &corpus, [5]);
}

#[test]
fn retry_inserts_filters_into_a_range_dropped_by_merge() {
    let dir = Dir::new("pairs-retry-gap");
    let corpus = Corpus::new(732, 6);
    let mut catalog = Catalog::new(6, &[]);
    catalog.unreadable.extend(0..6);
    let mut writer = open_writer(&dir.0, &catalog.view()).unwrap();
    follow_all(&mut writer, &catalog, &corpus, &Budget::unbounded()).unwrap();
    writer
        .merge_all(&catalog.view(), &Budget::unbounded())
        .unwrap();
    assert!(writer.view().manifest.segments.is_empty());
    writer
        .retry_unreadable(
            &catalog.view(),
            &Budget {
                buffer: 1,
                ..Budget::unbounded()
            },
            &mut |doc, bytes| {
                bytes.extend_from_slice(&corpus.text(doc));
                Ok(())
            },
        )
        .unwrap();
    required(&writer.view(), &corpus, 0..6);
    drop(writer);
    required(
        &View::open(&dir.0, &catalog.view()).unwrap().unwrap(),
        &corpus,
        0..6,
    );
}

#[test]
fn over_bound_filter_is_absent_and_merge_carries_neighbor_filters() {
    let dir = Dir::new("pairs-bound");
    let catalog = Catalog::new(3, &[]);
    let mut huge = Vec::new();
    for mut value in 0..crate::pair::storage::MAX_PAIRS + 8 {
        for _ in 0..6 {
            huge.push(b'a' + (value % 26) as u8);
            value /= 26;
        }
        huge.push(b' ');
    }
    let read = |doc, bytes: &mut Vec<u8>| {
        bytes.extend_from_slice(if doc == 1 { &huge } else { b"amber basalt" });
        Ok(())
    };
    let mut writer = open_writer(&dir.0, &catalog.view()).unwrap();
    writer
        .follow(&catalog.view(), &Budget::unbounded(), &mut { read })
        .unwrap();
    assert_eq!(writer.view().pair_filter(1).unwrap(), None);
    assert_eq!(writer.view().pair_contains(1, 0).unwrap(), None);
    writer
        .merge_all(&catalog.view(), &Budget::unbounded())
        .unwrap();
    assert_eq!(writer.view().pair_filter(1).unwrap(), None);
    for doc in [0, 2] {
        assert_eq!(
            writer.view().pair_filter(doc).unwrap(),
            Some(expected(b"amber basalt"))
        );
    }
}

#[test]
fn retry_with_missing_owner_filter_recovers_new_entry_and_keeps_others_absent() {
    let dir = Dir::new("pairs-retry-missing");
    let corpus = Corpus::new(102, 3);
    let mut catalog = Catalog::new(3, &[]);
    catalog.unreadable.insert(1);
    let mut writer = open_writer(&dir.0, &catalog.view()).unwrap();
    follow_all(&mut writer, &catalog, &corpus, &Budget::unbounded()).unwrap();
    let entry = writer.view().manifest.segments[0];
    drop(writer);
    fs::remove_file(dir.0.join(entry.pair_file_name())).unwrap();
    let mut writer = open_writer(&dir.0, &catalog.view()).unwrap();
    writer
        .retry_unreadable(&catalog.view(), &Budget::unbounded(), &mut |doc, bytes| {
            bytes.extend_from_slice(&corpus.text(doc));
            Ok(())
        })
        .unwrap();
    required(&writer.view(), &corpus, [1]);
    for doc in [0, 2] {
        assert_eq!(writer.view().pair_filter(doc).unwrap(), None);
    }
}

/// The `.pair` files in `dir`.
fn pair_files(dir: &Dir) -> Vec<String> {
    let mut names: Vec<String> = dir
        .files()
        .into_iter()
        .filter(|name| name.ends_with(".pair"))
        .collect();
    names.sort_unstable();
    names
}

/// D150 C: a writer as opened writes no pair file. Follow, retry and merge
/// all leave none, every entry says so, every document reads as absent,
/// and nothing is counted degraded; the postings are the same as with them.
#[test]
fn pair_files_are_off_until_the_writer_is_told() {
    let dir = Dir::new("pairs-off");
    let corpus = Corpus::new(50, 40);
    let mut catalog = Catalog::new(40, &[5]);
    catalog.unreadable.insert(12);
    let mut writer = IndexWriter::open(&dir.0, &catalog.view()).unwrap();
    follow_all(&mut writer, &catalog, &corpus, &budget(40)).unwrap();
    catalog.unreadable.clear();
    let recovered = writer
        .retry_unreadable(&catalog.view(), &Budget::unbounded(), &mut |doc, bytes| {
            bytes.extend_from_slice(&corpus.text(doc));
            Ok(())
        })
        .unwrap();
    assert_eq!(recovered, 1);
    let before_merge = writer.view().manifest().segments.len();
    assert!(before_merge > 1, "several segments");
    writer
        .merge_all(&catalog.view(), &Budget::unbounded())
        .unwrap();
    for view in [
        writer.view(),
        Arc::new(View::open(&dir.0, &catalog.view()).unwrap().unwrap()),
    ] {
        assert!(pair_files(&dir).is_empty());
        assert!(view.manifest().segments.iter().all(|s| !s.has_pair_file()));
        for doc in 0..40 {
            assert_eq!(view.pair_filter(doc).unwrap(), None, "DocId {doc}");
        }
        assert_eq!(view.degraded_pairs(), 0);
        assert_eq!(dir.files(), named(&view));
        assert_eq!(answers(&view, &catalog), catalog.truth(&corpus));
    }
}

/// D150 C, on to off: the filters already written stay and are read, but
/// no new segment gets a file, and a retry or merge that rewrites a segment
/// writes its replacement without one, dropping its filters with it.
#[test]
fn turning_pair_files_off_keeps_existing_ones_until_their_segment_is_rewritten() {
    let dir = Dir::new("pairs-on-off");
    let corpus = Corpus::new(51, 60);
    let mut first = Catalog::new(30, &[]);
    first.unreadable.insert(4);
    let mut writer = open_writer(&dir.0, &first.view()).unwrap();
    follow_all(&mut writer, &first, &corpus, &budget(60)).unwrap();
    let on = writer.view().manifest().segments.clone();
    assert!(on.len() > 2 && on.iter().all(SegmentEntry::has_pair_file));
    drop(writer);

    let second = Catalog::new(60, &[]);
    let mut writer = IndexWriter::open(&dir.0, &second.view()).unwrap();
    follow_all(&mut writer, &second, &corpus, &budget(60)).unwrap();
    let view = writer.view();
    for entry in &view.manifest().segments {
        assert_eq!(entry.has_pair_file(), entry.last < 30, "{entry:?}");
    }
    required(&view, &corpus, (0..30).filter(|&d| d != 4));
    for doc in 30..60 {
        assert_eq!(view.pair_filter(doc).unwrap(), None, "DocId {doc}");
    }
    assert_eq!(pair_files(&dir).len(), on.len());

    // The retry rewrites DocId 4's owner without a pair file: the owner's
    // other documents lose their filters with it, which is safe (absent).
    let owner = *on.iter().find(|s| (s.first..=s.last).contains(&4)).unwrap();
    writer
        .retry_unreadable(&second.view(), &Budget::unbounded(), &mut |doc, bytes| {
            bytes.extend_from_slice(&corpus.text(doc));
            Ok(())
        })
        .unwrap();
    let view = writer.view();
    for doc in owner.first..=owner.last {
        assert_eq!(view.pair_filter(doc).unwrap(), None, "DocId {doc}");
    }
    required(
        &view,
        &corpus,
        (0..30).filter(|&d| d < owner.first || d > owner.last),
    );
    assert_eq!(pair_files(&dir).len(), on.len() - 1);

    writer
        .merge_all(&second.view(), &Budget::unbounded())
        .unwrap();
    assert!(pair_files(&dir).is_empty());
    assert_eq!(dir.files(), named(&writer.view()));
    assert_eq!(answers(&writer.view(), &second), second.truth(&corpus));
}

/// D150 C, off to on: segments written while off stay without a pair file
/// and no document is read again for one. New segments get files, and a
/// merge with at least one input holding a file writes one, carrying the
/// filters it has and leaving the rest absent.
#[test]
fn turning_pair_files_on_covers_new_segments_without_reading_old_documents() {
    let dir = Dir::new("pairs-off-on");
    let corpus = Corpus::new(52, 60);
    let first = Catalog::new(30, &[]);
    let mut writer = IndexWriter::open(&dir.0, &first.view()).unwrap();
    follow_all(&mut writer, &first, &corpus, &budget(60)).unwrap();
    assert!(pair_files(&dir).is_empty());
    let off = writer.view().manifest().segments.len();
    drop(writer);

    let second = Catalog::new(60, &[]);
    let mut writer = open_writer(&dir.0, &second.view()).unwrap();
    let asked = follow_all(&mut writer, &second, &corpus, &budget(60)).unwrap();
    assert!(
        asked.iter().all(|&doc| doc >= 30),
        "old documents are not read"
    );
    let view = writer.view();
    for entry in &view.manifest().segments {
        assert_eq!(entry.has_pair_file(), entry.first >= 30, "{entry:?}");
    }
    for doc in 0..30 {
        assert_eq!(view.pair_filter(doc).unwrap(), None, "DocId {doc}");
    }
    required(&view, &corpus, 30..60);

    // A merge of old with new segments carries the new filters and builds
    // none for the old documents.
    let plan = writer
        .prepare_merge(&second.view(), &Budget::unbounded(), true)
        .unwrap()
        .unwrap();
    assert!(plan.entries().len() > off);
    writer
        .merge_selected(&second.view(), &Budget::unbounded(), plan)
        .unwrap();
    let view = writer.view();
    assert_eq!(view.manifest().segments.len(), 1);
    assert!(view.manifest().segments[0].has_pair_file());
    for doc in 0..30 {
        assert_eq!(view.pair_filter(doc).unwrap(), None, "DocId {doc}");
    }
    required(&view, &corpus, 30..60);
    assert_eq!(dir.files(), named(&view));
    assert_eq!(answers(&view, &second), second.truth(&corpus));
}

/// A store built off and switched on, then merged before it indexes
/// anything new: no input has a pair file, so the merge writes none, reads
/// no document, and answers as before.
#[test]
fn merging_only_segments_without_pair_files_writes_none_with_the_setting_on() {
    let dir = Dir::new("pairs-on-merge-none");
    let corpus = Corpus::new(53, 40);
    let catalog = Catalog::new(40, &[]);
    let mut writer = IndexWriter::open(&dir.0, &catalog.view()).unwrap();
    follow_all(&mut writer, &catalog, &corpus, &budget(10)).unwrap();
    assert!(writer.view().manifest().segments.len() > 1);
    let before = answers(&writer.view(), &catalog);
    drop(writer);

    let mut writer = open_writer(&dir.0, &catalog.view()).unwrap();
    let plan = writer
        .prepare_merge(&catalog.view(), &Budget::unbounded(), true)
        .unwrap()
        .unwrap();
    writer
        .merge_selected(&catalog.view(), &Budget::unbounded(), plan)
        .unwrap();
    let view = writer.view();
    assert_eq!(view.manifest().segments.len(), 1);
    assert!(!view.manifest().segments[0].has_pair_file());
    assert!(pair_files(&dir).is_empty());
    assert_eq!(dir.files(), named(&view));
    assert_eq!(answers(&view, &catalog), before);
    assert_eq!(before, catalog.truth(&corpus));
}
