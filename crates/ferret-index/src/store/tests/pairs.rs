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
        let mut writer = IndexWriter::open(&dir.0, &old.view()).unwrap();
        follow_all(&mut writer, &old, &corpus, &Budget::unbounded()).unwrap();
        let pin = writer.view();
        stop_at(point);
        crashed_at(
            follow_all(&mut writer, &current, &corpus, &Budget::unbounded()),
            point,
        );
        drop(writer);
        let mut writer = IndexWriter::open(&dir.0, &current.view()).unwrap();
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
    let mut writer = IndexWriter::open(&dir.0, &catalog.view()).unwrap();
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
        let mut writer = IndexWriter::open(&dir.0, &catalog.view()).unwrap();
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
            let mut writer = IndexWriter::open(&dir.0, &catalog.view()).unwrap();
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
            let mut writer = IndexWriter::open(&dir.0, &live.view()).unwrap();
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
    let mut writer = IndexWriter::open(&dir.0, &catalog.view()).unwrap();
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
    let mut serial = IndexWriter::open(&one.0, &catalog.view()).unwrap();
    follow_all(&mut serial, &catalog, &corpus, &Budget::unbounded()).unwrap();
    let mut parallel = IndexWriter::open(&many.0, &catalog.view()).unwrap();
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
    let mut writer = IndexWriter::open(&dir.0, &before.view()).unwrap();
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
    let mut writer = IndexWriter::open(&dir.0, &after.view()).unwrap();
    correct_or_absent(&writer.view(), &corpus);
    follow_all(&mut writer, &after, &corpus, &Budget::unbounded()).unwrap();
    required(&writer.view(), &corpus, 0..20);
}

#[test]
fn missing_and_other_version_pair_files_are_absent_but_swapped_files_are_refused() {
    for mode in 0..4 {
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
        if mode >= 2 {
            assert!(View::open(&dir.0, &catalog.view()).is_err());
        } else {
            let view = View::open(&dir.0, &catalog.view()).unwrap().unwrap();
            for doc in entries[0].first..=entries[0].last {
                assert!(view.pair_filter(doc).unwrap().is_none());
            }
            required(&view, &corpus, entries[1].first..=entries[1].last);
        }
    }
}

#[test]
fn retry_inserts_filters_into_a_range_dropped_by_merge() {
    let dir = Dir::new("pairs-retry-gap");
    let corpus = Corpus::new(732, 6);
    let mut catalog = Catalog::new(6, &[]);
    catalog.unreadable.extend(0..6);
    let mut writer = IndexWriter::open(&dir.0, &catalog.view()).unwrap();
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
    let mut writer = IndexWriter::open(&dir.0, &catalog.view()).unwrap();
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
    let mut writer = IndexWriter::open(&dir.0, &catalog.view()).unwrap();
    follow_all(&mut writer, &catalog, &corpus, &Budget::unbounded()).unwrap();
    let entry = writer.view().manifest.segments[0];
    drop(writer);
    fs::remove_file(dir.0.join(entry.pair_file_name())).unwrap();
    let mut writer = IndexWriter::open(&dir.0, &catalog.view()).unwrap();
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
