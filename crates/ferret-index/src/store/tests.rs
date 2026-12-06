//! Every test drives the real [`IndexWriter`] against a generated corpus,
//! and judges it two ways: against the words the generator put in each
//! document (`truth`), and against a clean rebuild of the same catalog view
//! in a fresh directory. Crashes are injected at [`Point`]s through
//! [`STOP`], which fails the operation there as a crash would stop it.
#![allow(clippy::disallowed_methods)] // tests start plain threads

use std::collections::BTreeSet;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use super::paced::{PacedInput, RECENT_PAGES};
use super::*;
use crate::manifest;
use crate::segment::{CHUNK, Hit, ReadAt, Section};

const WORDS: [&str; 16] = [
    "amber", "basalt", "cobalt", "dune", "ember", "fjord", "garnet", "heath", "iris", "jade",
    "kelp", "loam", "marl", "nacre", "ochre", "peat",
];

/// Seeded xorshift64*, matching the idiom in `segment/tests.rs`.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
}

/// The writer these histories drive, with pair files on so that every
/// crash, merge and retry history covers the third file too. The off
/// default (D150 C) has its own histories in `pairs.rs`.
fn open_writer(dir: &Path, catalog: &CatalogView) -> Result<IndexWriter, Error> {
    let mut writer = IndexWriter::open(dir, catalog)?;
    writer.set_pair_filters(true);
    Ok(writer)
}

/// A scratch index directory, removed on drop.
struct Dir(PathBuf);

impl Dir {
    fn new(name: &str) -> Self {
        let path = std::env::temp_dir().join(format!("ferret-index-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        Self(path)
    }

    /// Every file in the directory.
    fn files(&self) -> BTreeSet<String> {
        fs::read_dir(&self.0)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect()
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Generated documents: `words[doc]` are the vocabulary indexes in it.
struct Corpus {
    words: Vec<Vec<usize>>,
}

impl Corpus {
    fn new(seed: u64, docs: usize) -> Self {
        let mut rng = Rng(seed);
        let words = (0..docs)
            .map(|_| {
                let count = rng.below(7); // some documents are empty
                (0..count).map(|_| rng.below(WORDS.len())).collect()
            })
            .collect();
        Self { words }
    }

    fn text(&self, doc: u32) -> Vec<u8> {
        let words: Vec<&str> = self.words[doc as usize].iter().map(|&w| WORDS[w]).collect();
        words.join(" ").into_bytes()
    }
}

/// One catalog view as the host would describe it.
struct Catalog {
    incarnation: [u8; 16],
    live: DocSet,
    /// Documents the host's reader cannot read.
    unreadable: BTreeSet<u32>,
}

impl Catalog {
    fn new(bound: u32, dead: &[u32]) -> Self {
        Self {
            incarnation: [9; 16],
            live: DocSet::new(bound, (0..bound).filter(|d| !dead.contains(d))),
            unreadable: BTreeSet::new(),
        }
    }

    fn view(&self) -> CatalogView<'_> {
        CatalogView {
            incarnation: self.incarnation,
            live: &self.live,
        }
    }

    /// Per word, the live readable documents that hold it.
    fn truth(&self, corpus: &Corpus) -> Vec<Vec<u32>> {
        (0..WORDS.len())
            .map(|w| {
                self.live
                    .range(0, self.live.bound())
                    .filter(|d| !self.unreadable.contains(d))
                    .filter(|&d| corpus.words[d as usize].contains(&w))
                    .collect()
            })
            .collect()
    }
}

/// A budget of `bytes` per pass, unpaced.
fn budget(bytes: u64) -> Budget<'static> {
    Budget {
        bytes,
        ..Budget::unbounded()
    }
}

/// Follows until covered; returns every document the reader was asked for.
fn follow_all(
    writer: &mut IndexWriter,
    catalog: &Catalog,
    corpus: &Corpus,
    budget: &Budget,
) -> Result<Vec<u32>, Error> {
    let mut asked = Vec::new();
    loop {
        let followed = writer.follow(&catalog.view(), budget, &mut |doc, bytes| {
            asked.push(doc);
            if catalog.unreadable.contains(&doc) {
                return Err(Fault::Unreadable);
            }
            bytes.extend_from_slice(&corpus.text(doc));
            Ok(())
        })?;
        if followed.stopped == Stopped::Covered {
            return Ok(asked);
        }
    }
}

/// Per word, the view's documents, unfiltered: what the segments hold.
fn raw(view: &View) -> Vec<Vec<u32>> {
    WORDS
        .iter()
        .map(|w| view.lookup(w.as_bytes()).unwrap())
        .collect()
}

/// Per word, the view's documents that are live in `catalog`: a query's
/// answer.
fn answers(view: &View, catalog: &Catalog) -> Vec<Vec<u32>> {
    raw(view)
        .into_iter()
        .map(|docs| {
            docs.into_iter()
                .filter(|&d| catalog.live.contains(d))
                .collect()
        })
        .collect()
}

/// The answers of a fresh index over `catalog`, built in one pass.
fn rebuild(name: &str, catalog: &Catalog, corpus: &Corpus) -> Vec<Vec<u32>> {
    let dir = Dir::new(&format!("{name}-clean"));
    let mut writer = open_writer(&dir.0, &catalog.view()).unwrap();
    follow_all(&mut writer, catalog, corpus, &Budget::unbounded()).unwrap();
    answers(&writer.view(), catalog)
}

/// The files a view's manifest names, plus the manifest itself.
fn named(view: &View) -> BTreeSet<String> {
    let mut files: BTreeSet<String> = view
        .manifest()
        .segments
        .iter()
        .flat_map(|entry| {
            let pair = entry.has_pair_file().then(|| entry.pair_file_name());
            [entry.file_name(), entry.trigram_file_name()]
                .into_iter()
                .chain(pair)
        })
        .collect();
    files.insert(manifest::FILE.to_owned());
    files
}

fn stop_at(point: Point) {
    STOP.with_borrow(|stop| *stop.lock().unwrap() = Some(point));
}

#[test]
fn a_clean_build_answers_every_word() {
    let dir = Dir::new("clean");
    let corpus = Corpus::new(1, 300);
    let catalog = Catalog::new(300, &[7, 8, 150, 299]);
    let mut writer = open_writer(&dir.0, &catalog.view()).unwrap();
    let asked = follow_all(&mut writer, &catalog, &corpus, &Budget::unbounded()).unwrap();
    let view = writer.view();
    assert_eq!(asked, catalog.live.range(0, 300).collect::<Vec<_>>());
    // Dead documents were never read, so the segments hold only live ones.
    assert_eq!(raw(&view), catalog.truth(&corpus));
    assert!(view.uncovered_set(&catalog.live).is_empty());
    assert_eq!(view.manifest().segments.len(), 1);
    assert_eq!(
        (view.manifest().frontier, view.manifest().high_water),
        (300, 300)
    );
    assert_eq!(dir.files(), named(&view));
}

/// Covers the first 40 documents, then crashes at `point` while covering
/// the next 40; reopens and checks the state, then finishes and compares
/// with a clean rebuild.
fn crash_while_following(name: &str, point: Point) -> (Manifest, Manifest) {
    let dir = Dir::new(name);
    let corpus = Corpus::new(2, 80);
    let first = Catalog::new(40, &[3]);
    let mut writer = open_writer(&dir.0, &first.view()).unwrap();
    follow_all(&mut writer, &first, &corpus, &Budget::unbounded()).unwrap();
    let before = writer.view().manifest().clone();

    let second = Catalog::new(80, &[3, 41]);
    stop_at(point);
    assert!(follow_all(&mut writer, &second, &corpus, &Budget::unbounded()).is_err());
    assert!(matches!(
        follow_all(&mut writer, &second, &corpus, &Budget::unbounded()),
        Err(Error::Poisoned)
    ));
    drop(writer);

    let mut writer = open_writer(&dir.0, &second.view()).unwrap();
    let after = writer.view().manifest().clone();
    assert_eq!(
        dir.files(),
        named(&writer.view()),
        "unnamed files are removed on open"
    );
    follow_all(&mut writer, &second, &corpus, &Budget::unbounded()).unwrap();
    let clean = rebuild(name, &second, &corpus);
    assert_eq!(answers(&writer.view(), &second), clean);
    assert_eq!(clean, second.truth(&corpus));
    assert_trigrams(&writer.view(), &second, &corpus);
    (before, after)
}

#[test]
fn a_crash_after_the_segment_write_keeps_the_old_manifest() {
    let (before, after) = crash_while_following("crash-segment", Point::SegmentWritten);
    assert_eq!(
        after, before,
        "the renamed segment is an orphan, removed on open"
    );
}

#[test]
fn a_crash_after_the_manifest_rename_keeps_the_new_manifest() {
    let (before, after) = crash_while_following("crash-manifest", Point::ManifestRenamed);
    assert_eq!(after.sequence, before.sequence + 1);
    assert_eq!((after.segments.len(), after.frontier), (2, 80));
}

#[test]
fn a_crash_mid_merge_keeps_the_inputs() {
    let dir = Dir::new("crash-merge");
    let corpus = Corpus::new(3, 120);
    let catalog = Catalog::new(120, &[]);
    let mut writer = open_writer(&dir.0, &catalog.view()).unwrap();
    follow_all(&mut writer, &catalog, &corpus, &budget(150)).unwrap();
    let before = writer.view().manifest().clone();
    assert!(
        before.segments.len() > 5,
        "{} segments",
        before.segments.len()
    );

    let catalog = Catalog::new(120, &[0, 33, 119]);
    stop_at(Point::MergeMidway);
    assert!(
        writer
            .merge_all(&catalog.view(), &Budget::unbounded())
            .is_err()
    );
    assert!(
        dir.files().iter().any(|f| f.starts_with("tmp-")),
        "a crash left partial output for recovery"
    );
    drop(writer);

    let mut writer = open_writer(&dir.0, &catalog.view()).unwrap();
    assert_eq!(writer.view().manifest(), &before);
    assert_eq!(dir.files(), named(&writer.view()));
    let clean = rebuild("crash-merge", &catalog, &corpus);
    assert_eq!(answers(&writer.view(), &catalog), clean);

    writer
        .merge_all(&catalog.view(), &Budget::unbounded())
        .unwrap();
    assert_eq!(writer.view().manifest().segments.len(), 1);
    assert_eq!(raw(&writer.view()), clean, "the merge purged the dead");
    assert_eq!(dir.files(), named(&writer.view()));
}

#[test]
fn a_document_dies_and_another_is_born_between_passes() {
    let dir = Dir::new("churn-pair");
    let corpus = Corpus::new(4, 40);
    let first = Catalog::new(30, &[]);
    let mut writer = open_writer(&dir.0, &first.view()).unwrap();
    follow_all(&mut writer, &first, &corpus, &Budget::unbounded()).unwrap();

    let second = Catalog::new(40, &[4, 17]);
    let asked = follow_all(&mut writer, &second, &corpus, &Budget::unbounded()).unwrap();
    assert_eq!(
        asked,
        (30..40).collect::<Vec<_>>(),
        "only the born are read"
    );
    let view = writer.view();
    assert_eq!(answers(&view, &second), second.truth(&corpus));
    assert_eq!(
        answers(&view, &second),
        rebuild("churn-pair", &second, &corpus)
    );
    assert!(view.uncovered_set(&second.live).is_empty());
}

#[test]
fn a_tokenizer_version_change_rebuilds_through_coverage() {
    let dir = Dir::new("tokenizer");
    let corpus = Corpus::new(5, 50);
    let catalog = Catalog::new(50, &[9]);
    let mut writer = open_writer(&dir.0, &catalog.view()).unwrap();
    follow_all(&mut writer, &catalog, &corpus, &budget(100)).unwrap();
    drop(writer);

    let mut manifest = Manifest::read(&dir.0).unwrap().unwrap();
    manifest.tokenizer_version = TERM_VERSION + 1;
    manifest.publish(&dir.0).unwrap();

    let mut writer = open_writer(&dir.0, &catalog.view()).unwrap();
    let view = writer.view();
    assert!(view.manifest().segments.is_empty());
    assert_eq!(view.manifest().tokenizer_version, TERM_VERSION);
    assert_eq!(view.uncovered_set(&catalog.live).len(), 49);
    assert_eq!(dir.files(), named(&view), "the old segments are removed");
    let asked = follow_all(&mut writer, &catalog, &corpus, &Budget::unbounded()).unwrap();
    assert_eq!(asked.len(), 49);
    assert_eq!(answers(&writer.view(), &catalog), catalog.truth(&corpus));
}

/// Index-first opens defer catalog bounds/identity until the later
/// catalog read, while rejecting incompatible term and trigram versions.
#[test]
fn an_unpaired_pin_requires_compatible_later_catalog_bounds_and_versions() {
    let dir = Dir::new("unpaired-catalog-fit");
    let corpus = Corpus::new(5, 10);
    let catalog = Catalog::new(10, &[]);
    let mut writer = open_writer(&dir.0, &catalog.view()).unwrap();
    follow_all(&mut writer, &catalog, &corpus, &Budget::unbounded()).unwrap();
    let view = View::open_unpaired(&dir.0, 1).unwrap().unwrap();
    assert!(view.fits_catalog(catalog.incarnation, 10));
    assert!(view.fits_catalog(catalog.incarnation, 11));
    assert!(!view.fits_catalog(catalog.incarnation, 9));
    assert!(!view.fits_catalog([1; 16], 10));
    let original = view.manifest().clone();
    for term in [false, true] {
        let mut manifest = original.clone();
        if term {
            manifest.tokenizer_version += 1;
        } else {
            manifest.trigram_version += 1;
        }
        manifest.publish(&dir.0).unwrap();
        assert!(View::open_unpaired(&dir.0, 1).unwrap().is_none());
        assert_eq!(raw(&view), catalog.truth(&corpus));
    }
}

#[test]
fn an_index_built_before_t1_is_rebuilt() {
    let dir = Dir::new("pre-t1");
    let corpus = Corpus::new(5, 20);
    let catalog = Catalog::new(20, &[]);
    let mut writer = open_writer(&dir.0, &catalog.view()).unwrap();
    follow_all(&mut writer, &catalog, &corpus, &budget(100)).unwrap();
    drop(writer);

    // A different term version forces the index to rebuild.
    let mut manifest = Manifest::read(&dir.0).unwrap().unwrap();
    assert_eq!(manifest.tokenizer_version, TERM_VERSION);
    assert_ne!(TERM_VERSION, ferret_text::TOKENIZER_VERSION);
    manifest.tokenizer_version = ferret_text::TOKENIZER_VERSION;
    manifest.publish(&dir.0).unwrap();

    let mut writer = open_writer(&dir.0, &catalog.view()).unwrap();
    assert!(writer.view().manifest().segments.is_empty());
    assert_eq!(writer.view().uncovered_set(&catalog.live).len(), 20);
    follow_all(&mut writer, &catalog, &corpus, &Budget::unbounded()).unwrap();
    assert_eq!(writer.view().manifest().tokenizer_version, TERM_VERSION);
    assert_eq!(answers(&writer.view(), &catalog), catalog.truth(&corpus));
}

#[test]
fn follow_leaves_blob_tokens_out_of_the_term_index() {
    let dir = Dir::new("t1-follow");
    let catalog = Catalog::new(1, &[]);
    let text = b"amber nkzzCi5csBBZh21Dh5Z7n8pP1UaPL+fox+KKcXB0xYeDUnGtBJe3j1LIyw== basalt";
    let mut writer = open_writer(&dir.0, &catalog.view()).unwrap();
    writer
        .follow(&catalog.view(), &Budget::unbounded(), &mut |_, bytes| {
            bytes.extend_from_slice(text);
            Ok(())
        })
        .unwrap();
    let view = writer.view();
    assert_eq!(view.lookup(b"amber").unwrap(), [0]);
    assert_eq!(view.lookup(b"basalt").unwrap(), [0]);
    assert!(view.lookup(b"fox").unwrap().is_empty(), "inside the blob");
    assert!(
        view.lookup(b"nkzzci5csbbzh21dh5z7n8pp1uapl")
            .unwrap()
            .is_empty()
    );
}

/// Four segments over 0..10, 10..20, 20..30 and 30..40, one pass each.
fn four_segments(dir: &Dir, corpus: &Corpus) -> IndexWriter {
    let mut writer = open_writer(&dir.0, &Catalog::new(10, &[]).view()).unwrap();
    for bound in [10, 20, 30, 40] {
        let catalog = Catalog::new(bound, &[]);
        follow_all(&mut writer, &catalog, corpus, &Budget::unbounded()).unwrap();
    }
    let ranges: Vec<_> = writer
        .view()
        .manifest()
        .segments
        .iter()
        .map(|s| (s.first, s.last, s.docs))
        .collect();
    assert_eq!(
        ranges,
        [(0, 9, 10), (10, 19, 10), (20, 29, 10), (30, 39, 10)]
    );
    writer
}

#[test]
fn a_merge_purges_the_dead_and_keeps_range_order() {
    let dir = Dir::new("purge");
    let corpus = Corpus::new(6, 40);
    let mut writer = four_segments(&dir, &corpus);
    // An entirely dead segment, a segment dead at both ends, and dead
    // first and last DocIds of the whole run.
    let mut dead: Vec<u32> = (10..20).collect();
    dead.extend([0, 20, 29, 39]);
    let catalog = Catalog::new(40, &dead);

    let merged = writer
        .merge_all(&catalog.view(), &Budget::unbounded())
        .unwrap()
        .unwrap();
    assert_eq!((merged.inputs, merged.purged), (4, 14));
    let entry = merged.segment.unwrap();
    assert_eq!((entry.first, entry.last, entry.docs), (0, 39, 26));
    let view = writer.view();
    assert_eq!(view.manifest().segments, [entry]);
    // Unfiltered: the segment itself holds exactly the live documents, in
    // order.
    assert_eq!(raw(&view), catalog.truth(&corpus));
    assert_eq!(raw(&view), rebuild("purge", &catalog, &corpus));
    assert_eq!(dir.files(), named(&view));
}

#[test]
fn the_dead_fraction_trigger_drops_a_dead_segment_and_rewrites_a_thinned_one() {
    let dir = Dir::new("dead-fraction");
    let corpus = Corpus::new(7, 40);
    let mut writer = four_segments(&dir, &corpus);

    // Segment 1 entirely dead, segment 3 three-tenths dead (past a
    // quarter), segment 0 one-tenth dead (not).
    let mut dead: Vec<u32> = (10..20).collect();
    dead.extend([5, 30, 35, 39]);
    let catalog = Catalog::new(40, &dead);
    let budget = Budget::unbounded();

    let first = writer
        .merge_if_needed(&catalog.view(), &budget)
        .unwrap()
        .unwrap();
    assert_eq!((first.inputs, first.purged, first.segment), (1, 10, None));
    let second = writer
        .merge_if_needed(&catalog.view(), &budget)
        .unwrap()
        .unwrap();
    let entry = second.segment.unwrap();
    assert_eq!((second.inputs, second.purged), (1, 3));
    assert_eq!((entry.first, entry.last, entry.docs), (30, 39, 7));
    assert!(
        writer
            .merge_if_needed(&catalog.view(), &budget)
            .unwrap()
            .is_none()
    );

    let view = writer.view();
    let ranges: Vec<_> = view
        .manifest()
        .segments
        .iter()
        .map(|s| (s.first, s.last))
        .collect();
    assert_eq!(ranges, [(0, 9), (20, 29), (30, 39)]);
    assert_eq!(answers(&view, &catalog), catalog.truth(&corpus));
    assert!(
        view.uncovered_set(&catalog.live).is_empty(),
        "the dropped range is not re-covered"
    );
    assert_eq!(dir.files(), named(&view));
}

#[test]
fn ten_small_segments_merge_into_one() {
    let dir = Dir::new("tiers");
    let corpus = Corpus::new(8, 100);
    let mut writer = open_writer(&dir.0, &Catalog::new(0, &[]).view()).unwrap();
    for bound in (10..=100).step_by(10) {
        let catalog = Catalog::new(bound, &[]);
        follow_all(&mut writer, &catalog, &corpus, &Budget::unbounded()).unwrap();
    }
    let catalog = Catalog::new(100, &[]);
    assert_eq!(writer.view().manifest().segments.len(), 10);
    let merged = writer
        .merge_if_needed(&catalog.view(), &Budget::unbounded())
        .unwrap()
        .unwrap();
    assert_eq!((merged.inputs, merged.purged), (10, 0));
    assert!(
        writer
            .merge_if_needed(&catalog.view(), &Budget::unbounded())
            .unwrap()
            .is_none()
    );
    assert_eq!(raw(&writer.view()), catalog.truth(&corpus));

    // A merge larger than the byte budget waits.
    drop(writer);
    let mut writer = open_writer(&dir.0, &catalog.view()).unwrap();
    let bigger = Catalog::new(100, &(0..50).collect::<Vec<_>>());
    assert!(
        writer
            .merge_if_needed(&bigger.view(), &budget(1))
            .unwrap()
            .is_none()
    );
}

#[test]
fn budgeted_follow_leaves_unreadables_for_full_pass_retry_and_prunes_dead_ones() {
    let dir = Dir::new("unreadable");
    let corpus = Corpus::new(9, 30);
    let mut first = Catalog::new(20, &[]);
    first.unreadable = BTreeSet::from([3, 12]);
    let mut writer = open_writer(&dir.0, &first.view()).unwrap();
    let asked = follow_all(&mut writer, &first, &corpus, &Budget::unbounded()).unwrap();
    assert_eq!(asked, (0..20).collect::<Vec<_>>());
    let view = writer.view();
    assert_eq!(view.manifest().unreadable, [3, 12]);
    let uncovered = view.uncovered_set(&first.live);
    assert_eq!(
        uncovered.range(0, uncovered.bound()).collect::<Vec<_>>(),
        [3, 12]
    );
    assert_eq!(answers(&view, &first), first.truth(&corpus));

    // A budgeted follow chunk must not spend the full-pass retry again.
    let second = Catalog::new(30, &[]);
    let asked = follow_all(&mut writer, &second, &corpus, &Budget::unbounded()).unwrap();
    assert_eq!(asked, (20..30).collect::<Vec<_>>());
    assert_eq!(writer.view().manifest().unreadable, [3, 12]);

    let third = Catalog::new(30, &[3]);
    let followed = writer
        .follow(&third.view(), &Budget::unbounded(), &mut |_, _| {
            panic!("nothing to read")
        })
        .unwrap();
    assert_eq!((followed.pruned, followed.docs), (1, 0));
    assert_eq!(writer.view().manifest().unreadable, [12]);
    // It survives a reopen too.
    let mut writer = open_writer(&dir.0, &third.view()).unwrap();
    assert_eq!(writer.view().manifest().unreadable, [12]);

    // A merge counts what it keeps without the unreadable document, which
    // sits in the range with no postings: 30 less dead 3 less unreadable
    // 12. Indexed were 18 + 10, and 3 never was, so nothing is purged.
    let merged = writer
        .merge_all(&third.view(), &Budget::unbounded())
        .unwrap()
        .unwrap();
    assert_eq!((merged.segment.unwrap().docs, merged.purged), (28, 0));
    assert_eq!(writer.view().manifest().unreadable, [12]);
    let mut third = third;
    third.unreadable = BTreeSet::from([12]);
    assert_eq!(raw(&writer.view()), third.truth(&corpus));
}

#[test]
fn an_index_past_the_catalogs_next_doc_is_discarded_on_open() {
    let dir = Dir::new("high-water");
    let corpus = Corpus::new(10, 50);
    let built = Catalog::new(50, &[]);
    let mut writer = open_writer(&dir.0, &built.view()).unwrap();
    follow_all(&mut writer, &built, &corpus, &Budget::unbounded()).unwrap();
    drop(writer);

    // The same incarnation at its own high water keeps the index...
    let writer = open_writer(&dir.0, &built.view()).unwrap();
    assert_eq!(writer.view().manifest().segments.len(), 1);
    drop(writer);

    // ...one whose next_doc is lower does not.
    let behind = Catalog::new(40, &[]);
    let mut writer = open_writer(&dir.0, &behind.view()).unwrap();
    let view = writer.view();
    assert!(view.manifest().segments.is_empty());
    assert_eq!(
        (view.manifest().frontier, view.manifest().high_water),
        (0, 0)
    );
    assert_eq!(dir.files(), named(&view));
    follow_all(&mut writer, &behind, &corpus, &Budget::unbounded()).unwrap();
    assert_eq!(raw(&writer.view()), behind.truth(&corpus));

    // So does another incarnation, mid-life.
    let mut other = Catalog::new(40, &[]);
    other.incarnation = [1; 16];
    let followed = writer
        .follow(&other.view(), &Budget::unbounded(), &mut |doc, bytes| {
            bytes.extend_from_slice(&corpus.text(doc));
            Ok(())
        })
        .unwrap();
    assert_eq!(followed.docs, 40);
    assert_eq!(writer.view().manifest().incarnation, [1; 16]);
}

#[test]
fn a_stop_request_publishes_what_the_pass_covered() {
    let dir = Dir::new("stop");
    let corpus = Corpus::new(11, 30);
    let catalog = Catalog::new(30, &[]);
    let mut writer = open_writer(&dir.0, &catalog.view()).unwrap();
    let followed = writer
        .follow(&catalog.view(), &Budget::unbounded(), &mut |doc, bytes| {
            if doc == 12 {
                return Err(Fault::Stop);
            }
            bytes.extend_from_slice(&corpus.text(doc));
            Ok(())
        })
        .unwrap();
    assert_eq!(
        (followed.stopped, followed.docs, followed.remaining),
        (Stopped::Asked, 12, 18)
    );
    assert_eq!(writer.view().manifest().frontier, 12);
    let asked = follow_all(&mut writer, &catalog, &corpus, &Budget::unbounded()).unwrap();
    assert_eq!(asked, (12..30).collect::<Vec<_>>());
    assert_eq!(raw(&writer.view()), catalog.truth(&corpus));
}

/// Many rounds of deaths, births, unreadable documents, small follow
/// passes and merges; after each round the answers equal the truth.
fn churn(rounds: u32, seed: u64) {
    let dir = Dir::new(&format!("churn-{seed}"));
    let corpus = Corpus::new(seed, (rounds * 40) as usize);
    let mut rng = Rng(seed ^ 0x9e37);
    let (mut dead, mut unreadable) = (Vec::new(), BTreeSet::new());
    let mut writer = open_writer(&dir.0, &Catalog::new(0, &[]).view()).unwrap();
    for round in 1..=rounds {
        let bound = round * 40;
        for _ in 0..rng.below(25) {
            dead.push(rng.below(bound as usize) as u32);
        }
        for _ in 0..rng.below(2) {
            unreadable.insert(bound - 40 + rng.below(40) as u32);
        }
        let mut catalog = Catalog::new(bound, &dead);
        catalog.unreadable = unreadable.clone();
        follow_all(
            &mut writer,
            &catalog,
            &corpus,
            &budget(200 + rng.below(800) as u64),
        )
        .unwrap();
        while writer
            .merge_if_needed(&catalog.view(), &Budget::unbounded())
            .unwrap()
            .is_some()
        {}
        let view = writer.view();
        assert_eq!(
            answers(&view, &catalog),
            catalog.truth(&corpus),
            "round {round}"
        );
        let ranges = &view.manifest().segments;
        assert!(ranges.windows(2).all(|p| p[0].last < p[1].first));
        assert!(
            ranges.len() < 3 * merge::MERGE_FACTOR,
            "{} segments",
            ranges.len()
        );
    }
}

#[test]
fn a_short_churn_stays_correct() {
    churn(12, 12);
}

#[test]
#[ignore = "extended gate; run in release"]
fn a_long_churn_stays_correct() {
    for seed in 100..104 {
        churn(150, seed);
    }
}

#[test]
fn a_cooperatively_cancelled_merge_can_retry_without_reopening() {
    let dir = Dir::new("cooperative-retry");
    let catalog = Catalog::new(20, &[]);
    let corpus = Corpus::new(42, 20);
    let mut writer = open_writer(&dir.0, &catalog.view()).unwrap();
    follow_all(&mut writer, &catalog, &corpus, &Budget::unbounded()).unwrap();
    let before = writer.view();
    let paused = AtomicBool::new(false);
    let pace = |_: usize| {
        paused.store(true, Ordering::Relaxed);
        Ok(())
    };
    let stopped = || paused.load(Ordering::Relaxed);
    let budget = Budget {
        pace: &pace,
        stopped: &stopped,
        ..Budget::unbounded()
    };
    assert!(matches!(
        writer.merge_all(&catalog.view(), &budget),
        Err(Error::Cancelled)
    ));
    assert!(Arc::ptr_eq(&writer.view(), &before));
    assert_eq!(dir.files(), named(&before));
    assert!(
        writer
            .merge_all(&catalog.view(), &Budget::unbounded())
            .unwrap()
            .is_some()
    );
    assert_eq!(
        answers(&writer.view(), &catalog),
        rebuild("cooperative-retry", &catalog, &corpus)
    );
}

#[test]
fn an_interrupted_io_error_is_not_a_cooperative_pause() {
    let dir = Dir::new("interrupted-io");
    let catalog = Catalog::new(20, &[]);
    let corpus = Corpus::new(42, 20);
    let mut writer = open_writer(&dir.0, &catalog.view()).unwrap();
    follow_all(&mut writer, &catalog, &corpus, &Budget::unbounded()).unwrap();
    let pace = |_: usize| {
        Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "real I/O failure",
        ))
    };
    let budget = Budget {
        pace: &pace,
        ..Budget::unbounded()
    };
    assert!(
        matches!(writer.merge_all(&catalog.view(), &budget), Err(Error::Segment(ReadError::Io(error))) if error.kind() == io::ErrorKind::Interrupted)
    );
    assert!(matches!(
        writer.merge_all(&catalog.view(), &Budget::unbounded()),
        Err(Error::Poisoned)
    ));
}

/// A follow can make a tiny newly appended segment 100% dead. That new policy
/// preference must not displace the inputs of a stopped large merge.
#[test]
fn cancelled_merge_selection_survives_unrelated_follow() {
    let dir = Dir::new("retry-selection");
    let corpus = Corpus::new(0x5eed, 1001);
    let mut catalog = Catalog::new(1000, &[]);
    let mut writer = open_writer(&dir.0, &catalog.view()).unwrap();
    follow_all(&mut writer, &catalog, &corpus, &Budget::unbounded()).unwrap();
    catalog.live = DocSet::new(1000, 0..500);
    let resources = writer.view().merge_resources(&catalog.live).unwrap();
    let stopped = Budget {
        stopped: &|| true,
        ..Budget::unbounded()
    };
    assert!(matches!(
        writer.merge_if_needed(&catalog.view(), &stopped),
        Err(Error::Cancelled)
    ));
    catalog.live = DocSet::new(1001, (0..500).chain([1000]));
    follow_all(&mut writer, &catalog, &corpus, &Budget::unbounded()).unwrap();
    catalog.live = DocSet::new(1001, 0..500);
    assert_eq!(
        writer.view().merge_resources(&catalog.live).unwrap(),
        resources
    );
    let merged = writer
        .merge_if_needed(&catalog.view(), &Budget::unbounded())
        .unwrap()
        .unwrap();
    assert_eq!(merged.purged, 500, "retry the large half-dead input first");
}

#[test]
fn pair_crashes_recover_the_previous_manifest_and_sweep_both_files() {
    for point in [Point::TermSynced, Point::TermRenamed, Point::PairRenamed] {
        let (before, after) = crash_while_following(&format!("pair-{point:?}"), point);
        assert_eq!(before, after);
    }
}

#[test]
fn cancellation_after_the_first_output_removes_outputs_and_can_retry() {
    let dir = Dir::new("pair-cancel");
    let catalog = Catalog::new(40, &[]);
    let corpus = Corpus::new(901, 40);
    let mut writer = four_segments(&dir, &corpus);
    let before = writer.view();
    CANCELLED.set(false);
    CANCEL_AT.set(Some(Point::TermSynced));
    let budget = Budget {
        stopped: &|| CANCELLED.get(),
        ..Budget::unbounded()
    };
    assert!(matches!(
        writer.merge_all(&catalog.view(), &budget),
        Err(Error::Cancelled)
    ));
    CANCELLED.set(false);
    assert!(Arc::ptr_eq(&before, &writer.view()));
    assert_eq!(dir.files(), named(&before));
    writer
        .merge_all(&catalog.view(), &Budget::unbounded())
        .unwrap();
    assert_eq!(raw(&writer.view()), catalog.truth(&corpus));
}

#[test]
fn publication_failure_keeps_outputs_and_reopen_selects_the_new_pair() {
    let dir = Dir::new("pair-publication");
    let catalog = Catalog::new(40, &[]);
    let corpus = Corpus::new(902, 40);
    let mut writer = four_segments(&dir, &corpus);
    let before = writer.view();
    stop_at(Point::ManifestRenamed);
    assert!(
        writer
            .merge_all(&catalog.view(), &Budget::unbounded())
            .is_err()
    );
    let published = Manifest::read(&dir.0).unwrap().unwrap();
    assert_eq!(published.segments.len(), 1);
    let output = published.segments[0];
    assert!(dir.0.join(output.file_name()).exists());
    assert!(dir.0.join(output.trigram_file_name()).exists());
    assert!(dir.files().is_superset(&named(&before)));
    drop(writer);
    let writer = open_writer(&dir.0, &catalog.view()).unwrap();
    assert_eq!(writer.view().manifest(), &published);
    assert_eq!(dir.files(), named(&writer.view()));
    assert_eq!(raw(&writer.view()), catalog.truth(&corpus));
    assert_trigrams(&writer.view(), &catalog, &corpus);
}

fn assert_trigrams(view: &View, catalog: &Catalog, corpus: &Corpus) {
    use std::collections::BTreeMap;
    let mut truth = BTreeMap::<Vec<u8>, Vec<u32>>::new();
    for doc in catalog.live.range(0, catalog.live.bound()) {
        if catalog.unreadable.contains(&doc) {
            continue;
        }
        let keys: BTreeSet<_> = corpus
            .text(doc)
            .windows(3)
            .map(|w| w.iter().map(u8::to_ascii_lowercase).collect::<Vec<_>>())
            .collect();
        for key in keys {
            truth.entry(key).or_default().push(doc);
        }
    }
    let mut actual = BTreeMap::<Vec<u8>, Vec<u32>>::new();
    for segment in view.trigrams() {
        let mut cursor = segment.terms();
        while let Some((key, entry)) = cursor.next_term().unwrap() {
            let docs = actual.entry(key.to_vec()).or_default();
            match segment.read(&entry).unwrap() {
                Hit::Single(doc) => docs.push(doc),
                Hit::Postings(list) => list.decode(docs),
            }
        }
    }
    assert_eq!(actual, truth);
}

#[test]
fn pair_merge_purges_both_files_and_old_pins_remain_readable() {
    let dir = Dir::new("pair-purge");
    let corpus = Corpus::new(903, 40);
    let mut writer = four_segments(&dir, &corpus);
    let old = writer.view();
    let catalog = Catalog::new(40, &[0, 7, 10, 19, 20, 29, 39]);
    writer
        .merge_all(&catalog.view(), &Budget::unbounded())
        .unwrap();
    assert_eq!(raw(&writer.view()), catalog.truth(&corpus));
    assert_trigrams(&writer.view(), &catalog, &corpus);
    assert_trigrams(&old, &Catalog::new(40, &[]), &corpus);
    assert_eq!(dir.files(), named(&writer.view()));
}

#[test]
fn legacy_manifests_and_changed_trigram_version_rebuild_all_structures() {
    for version in [2u32, 3, 4] {
        let dir = Dir::new(&format!("pair-version-{version}"));
        let corpus = Corpus::new(904, 40);
        let catalog = Catalog::new(40, &[]);
        let writer = four_segments(&dir, &corpus);
        let mut manifest = writer.view().manifest().clone();
        drop(writer);
        if version < 4 {
            // Genuine prior layouts: v2 has an 80-byte head and 64-byte
            // entries; v3 adds the extractor field and trigram facts.
            let (head, entry_bytes) = if version == 2 { (80, 64) } else { (88, 104) };
            let current = manifest.encode();
            let end = 88 + manifest.segments.len() * 128;
            let mut bytes = current[..head].to_vec();
            bytes[8..12].copy_from_slice(&version.to_le_bytes());
            for entry in current[88..end].chunks_exact(128) {
                bytes.extend_from_slice(&entry[..entry_bytes]);
            }
            bytes.extend_from_slice(&current[end..current.len() - 16]);
            let digest = blake3::hash(&bytes);
            bytes.extend_from_slice(&digest.as_bytes()[..16]);
            fs::write(dir.0.join(manifest::FILE), bytes).unwrap();
        } else {
            manifest.trigram_version = TRIGRAM_VERSION + 1;
            manifest.publish(&dir.0).unwrap();
        }
        assert!(View::open(&dir.0, &catalog.view()).unwrap().is_none());
        let mut writer = open_writer(&dir.0, &catalog.view()).unwrap();
        assert!(writer.view().segments().is_empty());
        assert!(writer.view().trigrams().is_empty());
        assert_eq!(writer.view().uncovered_set(&catalog.live).len(), 40);
        assert_eq!(dir.files(), named(&writer.view()));
        follow_all(&mut writer, &catalog, &corpus, &Budget::unbounded()).unwrap();
        assert_trigrams(&writer.view(), &catalog, &corpus);
    }
}

#[test]
fn every_head_fact_is_checked_for_each_file() {
    for tri in [false, true] {
        for field in 0..7 {
            let dir = Dir::new(&format!("pair-head-{tri}-{field}"));
            let corpus = Corpus::new(905, 40);
            let writer = four_segments(&dir, &corpus);
            let catalog = Catalog::new(40, &[]);
            let mut manifest = writer.view().manifest().clone();
            drop(writer);
            let entry = &mut manifest.segments[1];
            match field {
                2 if tri => entry.trigram_keys += 1,
                2 => entry.terms += 1,
                3 if tri => entry.trigram_pairs += 1,
                3 => entry.pairs += 1,
                4 if tri => entry.trigram_bytes += 1,
                4 => entry.bytes += 1,
                5 if tri => entry.trigram_digest[0] ^= 1,
                5 => entry.digest[0] ^= 1,
                0 | 1 | 6 => {
                    // Rewrite a valid head with the wrong extractor version,
                    // preserving its digest in the manifest to isolate version.
                    let name = if tri {
                        entry.trigram_file_name()
                    } else {
                        entry.file_name()
                    };
                    let version = if tri { TRIGRAM_VERSION } else { TERM_VERSION };
                    let mut out = File::create(dir.0.join(&name)).unwrap();
                    let first = entry.first + u32::from(field == 0);
                    let last = entry.last - u32::from(field == 1);
                    let sizes = Writer::keyed(first, last, version + u32::from(field == 6))
                        .unwrap()
                        .finish(&mut out)
                        .unwrap();
                    let segment = Segment::open(File::open(dir.0.join(name)).unwrap()).unwrap();
                    if tri {
                        entry.trigram_keys = 0;
                        entry.trigram_pairs = 0;
                        entry.trigram_bytes = sizes.total();
                        entry.trigram_digest = segment.digest();
                    } else {
                        entry.terms = 0;
                        entry.pairs = 0;
                        entry.bytes = sizes.total();
                        entry.digest = segment.digest();
                    }
                }
                _ => unreachable!(),
            }
            // Direct pair opening also isolates a bad version from fits().
            assert!(matches!(
                open_pairs(&dir.0, &manifest, 4),
                Err(Error::Segment(ReadError::Head))
            ));
            {
                manifest.publish(&dir.0).unwrap();
                assert!(matches!(
                    View::open(&dir.0, &catalog.view()),
                    Err(Error::Segment(ReadError::Head))
                ));
            }
        }
    }
}

#[test]
fn revision_five_charge_and_exact_admission_make_progress() {
    let mut terms = Inverter::new(BUFFER);
    let mut trigrams = TrigramInverter::with_capacity(PairBuffer::CAPACITY);
    assert!(!PairBuffer::full(&terms, &trigrams, 0, BUFFER));
    assert!(PairBuffer::fits(trigrams.len(), 1));
    terms.add(0, b"word").unwrap();
    trigrams.add(0, b"abcabc").unwrap();
    assert!(PairBuffer::full(
        &terms,
        &trigrams,
        0,
        terms.memory() + 16 * trigrams.len()
    ));
    assert!(!PairBuffer::full(
        &terms,
        &trigrams,
        0,
        terms.memory() + 16 * trigrams.len() + 1
    ));

    let dir = Dir::new("pair-progress");
    let catalog = Catalog::new(2, &[]);
    let mut writer = open_writer(&dir.0, &catalog.view()).unwrap();
    let bytes = vec![b'a'; PairBuffer::CAPACITY + 3];
    let budget = Budget {
        bytes: u64::MAX,
        ..Budget::unbounded()
    };
    let followed = writer
        .follow(&catalog.view(), &budget, &mut |doc, out| {
            out.extend_from_slice(if doc == 0 { &bytes[..] } else { b"abc" });
            Ok(())
        })
        .unwrap();
    assert_eq!((followed.docs, followed.remaining), (2, 0));
    assert_eq!(followed.segment.unwrap().docs, 2);
    assert_eq!(writer.trigrams.len(), 0);
    assert!(writer.trigrams.allocated_bytes() >= PairBuffer::CAPACITY * 8 + (2 << 20));

    let dir = Dir::new("pair-distinct-oversized");
    let catalog = Catalog::new(2, &[]);
    let mut writer = open_writer(&dir.0, &catalog.view()).unwrap();
    let mut seed = 0x4b17_9a2d_03e5_c681u64;
    let bytes: Vec<_> = (0..(4 << 20))
        .map(|_| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed >> 32) as u8
        })
        .collect();
    let distinct = writer.trigrams.distinct_count(&bytes);
    assert!(distinct > PairBuffer::CAPACITY, "distinct keys: {distinct}");
    let budget = Budget {
        buffer: 0,
        bytes: 0,
        ..Budget::unbounded()
    };
    let first = writer
        .follow(&catalog.view(), &budget, &mut |doc, out| {
            out.extend_from_slice(if doc == 0 { &bytes[..] } else { b"abc" });
            Ok(())
        })
        .unwrap();
    assert_eq!((first.docs, first.remaining), (1, 1));
    let next = writer
        .follow(&catalog.view(), &budget, &mut |_, out| {
            out.extend_from_slice(b"abc");
            Ok(())
        })
        .unwrap();
    assert_eq!(next.docs, 1);
    assert_eq!(next.remaining, 0);
}

/// A pass of many segments hands off when the next document's trigrams
/// overflow the buffer, as it does when the bound is reached, rather than
/// ending there: the overflow, not the bound, is what usually fills it.
#[test]
fn a_pass_of_many_segments_hands_off_a_trigram_overflow() {
    let dir = Dir::new("many-segments-overflow");
    let catalog = Catalog::new(3, &[]);
    let mut writer = open_writer(&dir.0, &catalog.view()).unwrap();
    let random = |mut seed: u64| -> Vec<u8> {
        (0..(2 << 20))
            .map(|_| {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                (seed >> 32) as u8
            })
            .collect()
    };
    let (first, second) = (random(0x4b17_9a2d_03e5_c681), random(0x9e37_79b9_7f4a_7c15));
    let (a, b) = (
        writer.trigrams.distinct_count(&first),
        writer.trigrams.distinct_count(&second),
    );
    assert!(
        PairBuffer::fits(0, a) && !PairBuffer::fits(a, b),
        "{a} + {b}"
    );
    let budget = Budget {
        segments: usize::MAX,
        ..Budget::unbounded()
    };
    let followed = writer
        .follow(&catalog.view(), &budget, &mut |doc, out| {
            out.extend_from_slice(match doc {
                0 => &first[..],
                1 => &second[..],
                _ => b"abc",
            });
            Ok(())
        })
        .unwrap();
    assert_eq!(
        (followed.stopped, followed.docs, followed.remaining),
        (Stopped::Covered, 3, 0)
    );
    let ranges: Vec<_> = writer
        .view()
        .manifest()
        .segments
        .iter()
        .map(|s| (s.first, s.last))
        .collect();
    assert_eq!(ranges, [(0, 0), (1, 2)]);

    // A pass of one segment stops at the overflow; asked to stop as well, it
    // says so, since its caller goes straight on after a full buffer.
    let dir = Dir::new("one-segment-overflow-asked");
    let mut writer = open_writer(&dir.0, &catalog.view()).unwrap();
    let budget = Budget {
        stopped: &|| true,
        ..Budget::unbounded()
    };
    let followed = writer
        .follow(&catalog.view(), &budget, &mut |doc, out| {
            out.extend_from_slice(if doc == 0 { &first[..] } else { &second[..] });
            Ok(())
        })
        .unwrap();
    assert_eq!((followed.stopped, followed.docs), (Stopped::Asked, 1));
}

#[test]
fn trigram_sources_estimate_read_and_share_coverage() {
    use crate::candidate::{Atom, Pinned, Source};
    let dir = Dir::new("pair-source");
    let corpus = Corpus::new(906, 40);
    let writer = four_segments(&dir, &corpus);
    let view = writer.view();
    let live = DocSet::new(42, 0..42);
    let pinned = Pinned::new(Some(&view), &live);
    assert_eq!(pinned.sources().count(), 3);
    assert_eq!(
        pinned.uncovered().range(0, 42).collect::<Vec<_>>(),
        [40, 41]
    );
    assert_eq!(Pinned::new(None, &live).sources().count(), 0);
    let source = Source::Trigrams(&view);
    assert!(
        source
            .read(&Atom::Term(b"amber"), &|| false)
            .unwrap()
            .is_none()
    );
    assert!(
        source
            .estimate(&Atom::Term(b"amber"), &|| false)
            .unwrap()
            .is_none()
    );
    for key in [*b"amb", *b"ber", [0xff; 3]] {
        let atom = Atom::Trigram(key);
        let expected: Vec<_> = (0..40)
            .filter(|&doc| corpus.text(doc).windows(3).any(|w| w == key))
            .collect();
        let estimate = source.estimate(&atom, &|| false).unwrap().unwrap();
        assert_eq!(estimate.docs, expected.len() as u64);
        let candidates = source.read(&atom, &|| false).unwrap().unwrap();
        assert_eq!(candidates.estimate().docs, estimate.docs);
        let mut cursor = candidates.cursor().unwrap();
        let mut actual = Vec::new();
        let mut target = 0;
        while let Some((doc, _)) = cursor.next_geq(target) {
            actual.push(doc);
            target = doc + 1;
        }
        assert_eq!(actual, expected);
        assert!(matches!(
            source.estimate(&atom, &|| true),
            Err(ReadError::Cancelled)
        ));
        assert!(matches!(
            source.read(&atom, &|| true),
            Err(ReadError::Cancelled)
        ));
    }
    // Call 0 is the outer check before the loop, call 1 precedes segment 0's
    // dictionary read, and call 2 precedes segment 1's; flipping at `seen >= 2`
    // cancels between dictionary reads.
    let calls = std::cell::Cell::new(0u32);
    let between = || {
        let seen = calls.replace(calls.get() + 1);
        seen >= 2
    };
    calls.set(0);
    assert!(matches!(
        Source::Postings(&view).estimate(&Atom::Term(b"amber"), &between),
        Err(ReadError::Cancelled)
    ));
    assert_eq!(calls.get(), 3);
    calls.set(0);
    assert!(matches!(
        source.estimate(&Atom::Trigram(*b"amb"), &between),
        Err(ReadError::Cancelled)
    ));
    assert_eq!(calls.get(), 3);
}

#[test]
fn publication_error_before_rename_keeps_outputs_until_recovery() {
    let dir = Dir::new("pair-publication-old");
    let corpus = Corpus::new(907, 40);
    let mut writer = four_segments(&dir, &corpus);
    let catalog = Catalog::new(40, &[]);
    let before = writer.view();
    stop_at(Point::ManifestSynced);
    assert!(
        writer
            .merge_all(&catalog.view(), &Budget::unbounded())
            .is_err()
    );
    assert_eq!(Manifest::read(&dir.0).unwrap().unwrap(), *before.manifest());
    assert_eq!(dir.files().len(), named(&before).len() + 4);
    drop(writer);
    let writer = open_writer(&dir.0, &catalog.view()).unwrap();
    assert_eq!(writer.view().manifest(), before.manifest());
    assert_eq!(dir.files(), named(&before));
    assert_trigrams(&writer.view(), &catalog, &corpus);
}

#[test]
fn follow_pause_commits_the_completed_pair() {
    let dir = Dir::new("pair-follow-pause");
    let live = DocSet::new(2, 0..2);
    let catalog = CatalogView {
        incarnation: [9; 16],
        live: &live,
    };
    let mut writer = open_writer(&dir.0, &catalog).unwrap();
    let paused = std::sync::atomic::AtomicBool::new(false);
    let budget = Budget {
        stopped: &|| paused.load(std::sync::atomic::Ordering::Relaxed),
        ..Budget::unbounded()
    };
    let followed = writer
        .follow(&catalog, &budget, &mut |_, bytes| {
            bytes.extend_from_slice(b"amber");
            paused.store(true, std::sync::atomic::Ordering::Relaxed);
            Ok(())
        })
        .unwrap();
    assert_eq!(
        (followed.docs, followed.remaining, followed.stopped),
        (1, 1, Stopped::Asked)
    );
    assert_eq!(writer.view().manifest().frontier, 1);
    assert_eq!(writer.view().segments().len(), 1);
    assert_eq!(writer.view().trigrams().len(), 1);
    assert_eq!(dir.files(), named(&writer.view()));
}

#[test]
fn error_after_successful_reconcile_cleans_unpublished_outputs() {
    let dir = Dir::new("pair-reconcile-error");
    let corpus = Corpus::new(908, 40);
    let mut writer = four_segments(&dir, &corpus);
    let mut catalog = Catalog::new(40, &[]);
    catalog.incarnation = [8; 16];
    let budget = Budget {
        pace: &|_| Err(io::Error::other("injected output failure")),
        ..Budget::unbounded()
    };
    assert!(
        writer
            .follow(&catalog.view(), &budget, &mut |doc, out| {
                out.extend_from_slice(&corpus.text(doc));
                Ok(())
            })
            .is_err()
    );
    assert!(writer.view().segments().is_empty());
    assert_eq!(dir.files(), named(&writer.view()));
}

/// A merge writes its term output here and its trigram output on a second
/// thread. A failure confined to either side's output, while the other side
/// is writing too, fails the merge, leaves the published view as it was and
/// removes every unpublished file.
#[test]
fn a_merge_failing_on_one_side_publishes_nothing() {
    for fail_trigrams in [false, true] {
        let dir = Dir::new(&format!("pair-merge-error-{fail_trigrams}"));
        let corpus = Corpus::new(1201, 40);
        let mut writer = four_segments(&dir, &corpus);
        let catalog = Catalog::new(40, &[]);
        let before = writer.view().manifest().clone();
        let caller = std::thread::current().id();
        let injected = AtomicBool::new(false);
        // Input charges come before the worker starts; only an output
        // transfer is failed.
        let pace = |_| {
            let trigram_side = std::thread::current().id() != caller;
            if trigram_side == fail_trigrams && !input_trace::charging() {
                injected.store(true, Ordering::Relaxed);
                Err(io::Error::other("injected one-sided failure"))
            } else {
                Ok(())
            }
        };
        let budget = Budget {
            pace: &pace,
            ..Budget::unbounded()
        };
        assert!(writer.merge_all(&catalog.view(), &budget).is_err());
        assert!(
            injected.load(Ordering::Relaxed),
            "no output transfer failed"
        );
        assert_eq!(writer.view().manifest().segments, before.segments);
        assert_eq!(dir.files(), named(&writer.view()));
    }
}

/// Review of T1 P1: the last chunk may be short, so the threads that
/// started can cover every segment before `started * chunk` does. With 3
/// segments on 2 threads the chunks are 2 + 1, and the rest begins at 3, not
/// 4; 5 on 4 is 2 + 2 + 1. Every segment count and thread count, with no
/// refusal and with one at each start, opens every pair in manifest order.
#[test]
fn segment_open_takes_a_short_last_chunk_at_every_refusal_point() {
    let dir = Dir::new("open-short-chunk");
    let corpus = Corpus::new(1051, 50);
    let mut writer = open_writer(&dir.0, &Catalog::new(10, &[]).view()).unwrap();
    for bound in [10, 20, 30, 40, 50] {
        follow_all(
            &mut writer,
            &Catalog::new(bound, &[]),
            &corpus,
            &Budget::unbounded(),
        )
        .unwrap();
    }
    let full = writer.view().manifest().clone();
    assert_eq!(full.segments.len(), 5);
    for count in 1..=5 {
        let mut manifest = full.clone();
        manifest.segments.truncate(count);
        let expected: Vec<_> = manifest
            .segments
            .iter()
            .map(|e| (e.digest, e.trigram_digest))
            .collect();
        for threads in 2..=count {
            let chunks = count.div_ceil(count.div_ceil(threads));
            for fail_at in (0..=chunks).map(Some).chain([None]) {
                let hooks = Arc::new(fail_at.map_or_else(ferret_threads::Hooks::default, |k| {
                    ferret_threads::Hooks::refusing("ferret-open", k)
                }));
                let _hooks = hooks.set();
                let (segments, trigrams, _, _) = open_pairs(&dir.0, &manifest, threads).unwrap();
                let opened: Vec<_> = segments
                    .iter()
                    .zip(&trigrams)
                    .map(|(s, t)| (s.digest(), t.digest()))
                    .collect();
                assert_eq!(
                    opened, expected,
                    "{count} segments, {threads} threads, refused at {fail_at:?}"
                );
            }
        }
    }
}

/// Review of P7: segments open on the host's thread count, capped by the
/// segment count, and a refused spawn opens the rest on the calling thread,
/// in manifest order and with the first error a serial open returns.
#[test]
fn segment_open_follows_the_thread_count_and_survives_a_refused_spawn() {
    let dir = Dir::new("open-threads");
    let corpus = Corpus::new(1049, 40);
    let writer = four_segments(&dir, &corpus);
    let catalog = Catalog::new(40, &[]);
    let manifest = writer.view().manifest().clone();
    let entries = &manifest.segments;
    let expected: Vec<_> = entries
        .iter()
        .map(|e| e.digest)
        .chain(entries.iter().map(|e| e.trigram_digest))
        .collect();
    let digests = |segments: &[Arc<Segment<File>>], trigrams: &[Arc<Segment<File>>]| {
        segments
            .iter()
            .chain(trigrams)
            .map(|s| s.digest())
            .collect::<Vec<_>>()
    };
    // Refusing the threads from `fail_at` on.
    let refusing = |fail_at: Option<usize>| {
        let hooks = fail_at.map_or_else(ferret_threads::Hooks::default, |k| {
            ferret_threads::Hooks::refusing("ferret-open", k)
        });
        Arc::new(hooks)
    };
    let started = |hooks: &ferret_threads::Hooks| hooks.asked();
    for (threads, spawned) in [(0, 0), (1, 0), (2, 2), (3, 2), (4, 4), (64, 4)] {
        let hooks = refusing(None);
        let _hooks = hooks.set();
        let view = View::open_with_threads(&dir.0, &catalog.view(), threads)
            .unwrap()
            .unwrap();
        let opened = digests(view.segments(), view.trigrams());
        assert_eq!((started(&hooks), opened), (spawned, expected.clone()));
    }
    for fail_at in [0, 1, 3] {
        let hooks = refusing(Some(fail_at));
        let _hooks = hooks.set();
        let (segments, trigrams, _, _) = open_pairs(&dir.0, &manifest, 4).unwrap();
        let opened = digests(&segments, &trigrams);
        // The refused start was asked for too.
        assert_eq!((started(&hooks), opened), (fail_at + 1, expected.clone()));
    }
    // A bad head in the last chunk is reported, whoever opens that chunk.
    let mut broken = manifest.clone();
    broken.segments[3].bytes += 1;
    let refusals = [None, Some(0), Some(1), Some(3)];
    for (threads, fail_at) in [2, 4].into_iter().flat_map(|t| refusals.map(|f| (t, f))) {
        let _hooks = refusing(fail_at).set();
        let error = open_pairs(&dir.0, &broken, threads).err();
        assert!(
            matches!(error, Some(Error::Segment(ReadError::Head))),
            "{threads} threads, refused at {fail_at:?}: {error:?}"
        );
    }
    // An earlier NotFound wins over that later head error, as serially: the
    // NotFound is what makes View::open retry from a newer manifest.
    fs::remove_file(dir.0.join(entries[1].file_name())).unwrap();
    for (threads, fail_at) in [2, 4].into_iter().flat_map(|t| refusals.map(|f| (t, f))) {
        let _hooks = refusing(fail_at).set();
        let error = open_pairs(&dir.0, &broken, threads).err();
        assert!(
            matches!(&error, Some(Error::Io(e)) if e.kind() == io::ErrorKind::NotFound),
            "{threads} threads, refused at {fail_at:?}: {error:?}"
        );
    }
}

/// A corpus of short postings lists: each document holds 25 words of 3,000,
/// so a typical list is a few documents and a page holds hundreds of them.
fn wide_text(doc: u32) -> Vec<u8> {
    let mut rng = Rng(u64::from(doc) + 1);
    let words: Vec<String> = (0..25).map(|_| format!("w{}", rng.below(3000))).collect();
    words.join(" ").into_bytes()
}

/// An index over [`wide_text`] in several segments of about `bytes` of
/// text each.
fn wide_index(dir: &Dir, catalog: &Catalog, bytes: u64) -> IndexWriter {
    let mut writer = open_writer(&dir.0, &catalog.view()).unwrap();
    loop {
        let followed = writer
            .follow(&catalog.view(), &budget(bytes), &mut |doc, text| {
                text.extend_from_slice(&wide_text(doc));
                Ok(())
            })
            .unwrap();
        if followed.stopped == Stopped::Covered {
            break;
        }
    }
    let segments = writer.view().manifest().segments.len();
    assert!(segments >= 4, "{segments} segments");
    writer
}

/// Bytes of the distinct file pages `reads` touch, counted from the spans
/// alone.
fn touched_bytes(reads: &[input_trace::Read]) -> u64 {
    let page = CHUNK as u64;
    let pages: BTreeSet<(usize, u64, u64)> = reads
        .iter()
        .flat_map(|r| {
            let end = r.offset + r.len as u64;
            (r.offset / page..end.div_ceil(page)).map(move |p| (r.file, r.size, p))
        })
        .collect();
    pages
        .iter()
        .map(|&(_, size, p)| size.min((p + 1) * page) - p * page)
        .sum()
}

#[test]
fn a_merge_charges_the_pacer_for_input_pages_it_reads() {
    let dir = Dir::new("charge-once");
    let catalog = Catalog::new(2400, &[]);
    let mut writer = wide_index(&dir, &catalog, 80_000);
    let (input, other) = (AtomicU64::new(0), AtomicU64::new(0));
    let pace = |bytes: usize| {
        let counter = if input_trace::charging() {
            &input
        } else {
            &other
        };
        counter.fetch_add(bytes as u64, Ordering::Relaxed);
        Ok(())
    };
    let budget = Budget {
        pace: &pace,
        ..Budget::unbounded()
    };
    let (merged, reads) = input_trace::during(|| writer.merge_all(&catalog.view(), &budget));
    let merged = merged.unwrap().unwrap();
    let page = CHUNK as u64;
    assert!(
        reads.iter().any(|r| r.offset % page != 0),
        "no unaligned read"
    );
    assert!(
        reads
            .iter()
            .any(|r| r.size % page != 0 && r.offset + r.len as u64 > r.size / page * page),
        "no read of a final partial page"
    );
    // Every page read is charged at least once. Repeat reads of the pages
    // nearby are not charged again, so the inputs, some larger than the
    // window, are charged within an eighth of their distinct pages (3% over
    // when written); charging every read was 240 times them.
    let touched = touched_bytes(&reads);
    let (input, other) = (input.into_inner(), other.into_inner());
    assert!(
        touched <= input && input <= touched + touched / 8,
        "input paced {input} for {touched} touched"
    );
    // The writer charges its output, and at most twice more for a postings
    // section spilled to scratch and copied back.
    assert!(
        other <= 3 * merged.written,
        "output paced {other} for {} written",
        merged.written
    );
}

#[test]
fn a_merge_input_charges_a_page_again_once_it_leaves_the_window() {
    let dir = Dir::new("charge-window");
    fs::create_dir_all(&dir.0).unwrap();
    let page = CHUNK as u64;
    let pages = RECENT_PAGES as u64 + 2;
    let size = pages * page + 100;
    let path = dir.0.join("input");
    fs::write(&path, vec![7; size as usize]).unwrap();
    let file = File::open(&path).unwrap();
    let paced = Mutex::new(Vec::new());
    let pace = |bytes: usize| {
        paced.lock().unwrap().push(bytes as u64);
        Ok(())
    };
    let input = PacedInput::new(&file, &pace).unwrap();
    let charge = |offset: u64, len: usize| {
        let mut buf = vec![0; len];
        input.read_exact_at(&mut buf, offset).unwrap();
        assert_eq!(buf, vec![7; len]);
        paced.lock().unwrap().drain(..).collect::<Vec<_>>()
    };
    // An unaligned span charges both whole pages it touches; a repeat is
    // free but still calls the pacer.
    assert_eq!(charge(100, CHUNK), [2 * page]);
    assert_eq!(charge(page - 1, 2), [0]);
    // The final partial page charges only the bytes the file has.
    assert_eq!(charge(size - 10, 10), [100]);
    assert_eq!(charge(pages * page, 1), [0]);
    // Touching a window's worth of other pages pushes pages 0 and 1 and the
    // final page out.
    for p in 2..pages {
        assert_eq!(charge(p * page, CHUNK), [page], "page {p}");
    }
    assert_eq!(charge(pages * page + 1, 1), [100]);
    assert_eq!(charge(0, 1), [page]);
    // The last page the loop read is still among the most recent.
    assert_eq!(charge((pages - 1) * page + 5, 5), [0]);
}

#[test]
fn a_merge_still_checks_each_input_chunk() {
    let dir = Dir::new("charge-once-corrupt");
    let catalog = Catalog::new(600, &[]);
    let mut writer = wide_index(&dir, &catalog, 20_000);
    let path = dir.0.join(writer.view().manifest().segments[1].file_name());
    let segment = Segment::open(File::open(&path).unwrap()).unwrap();
    let (blocks, postings) = (
        segment.section_bytes(Section::Blocks),
        segment.section_bytes(Section::Postings),
    );
    let sections: u64 = [
        Section::Blocks,
        Section::Postings,
        Section::Index,
        Section::Sums,
    ]
    .map(|s| segment.section_bytes(s))
    .iter()
    .sum();
    let head = fs::metadata(&path).unwrap().len() - sections;
    let at = head + blocks + postings / 2;
    let file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&path)
        .unwrap();
    let mut byte = [0];
    file.read_exact_at(&mut byte, at).unwrap();
    std::os::unix::fs::FileExt::write_all_at(&file, &[byte[0] ^ 0xff], at).unwrap();

    let error = writer
        .merge_all(&catalog.view(), &Budget::unbounded())
        .err();
    assert!(
        matches!(
            error,
            Some(Error::Segment(ReadError::Corrupt(Section::Postings)))
        ),
        "{error:?}"
    );
}

// ── special files at index names ──

/// Runs `body` in a child process, this test binary filtered to test
/// `store::tests::{name}` and killed after 20 s, so an open that blocks on a
/// FIFO fails the test instead of hanging the suite. In the child, runs it.
fn bounded(name: &str, body: impl FnOnce()) {
    const CHILD: &str = "FERRET_INDEX_SPECIAL_CHILD";
    if std::env::var_os(CHILD).is_some() {
        body();
        return;
    }
    let output = std::process::Command::new("timeout")
        .args(["--signal=KILL", "20"])
        .arg(std::env::current_exe().unwrap())
        .args([
            &format!("store::tests::{name}"),
            "--exact",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(CHILD, "1")
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{name}: {} (killed means an open blocked)\n{}\n{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

/// How a special file replaces a name.
#[derive(Clone, Copy, Debug)]
enum Special {
    Fifo,
    SymlinkToFifo,
}

const SPECIALS: [Special; 2] = [Special::Fifo, Special::SymlinkToFifo];

/// Puts `special` at `path`, removing what was there.
fn put_special(path: &Path, special: Special) {
    let _ = fs::remove_file(path);
    let fifo = match special {
        Special::Fifo => path.to_owned(),
        Special::SymlinkToFifo => path.with_extension("fifo-target"),
    };
    let _ = fs::remove_file(&fifo);
    let status = std::process::Command::new("mkfifo")
        .arg(&fifo)
        .status()
        .unwrap();
    assert!(status.success(), "mkfifo {}", fifo.display());
    if fifo != path {
        std::os::unix::fs::symlink(&fifo, path).unwrap();
    }
}

/// A built index of 80 documents in one segment pair.
fn built(name: &str) -> (Dir, Corpus, Catalog) {
    let dir = Dir::new(name);
    let corpus = Corpus::new(3, 80);
    let catalog = Catalog::new(80, &[]);
    let mut writer = open_writer(&dir.0, &catalog.view()).unwrap();
    follow_all(&mut writer, &catalog, &corpus, &Budget::unbounded()).unwrap();
    (dir, corpus, catalog)
}

/// A FIFO manifest is one that does not decode: readers see no index, and
/// a writer starts over and publishes over it.
#[test]
fn a_special_manifest_reads_as_none_and_is_rebuilt() {
    bounded("a_special_manifest_reads_as_none_and_is_rebuilt", || {
        for special in SPECIALS {
            let (dir, corpus, catalog) = built(&format!("special-manifest-{special:?}"));
            put_special(&dir.0.join(manifest::FILE), special);
            assert_eq!(Manifest::read(&dir.0).unwrap(), None, "{special:?}");
            assert!(View::open(&dir.0, &catalog.view()).unwrap().is_none());
            let mut writer = open_writer(&dir.0, &catalog.view()).unwrap();
            follow_all(&mut writer, &catalog, &corpus, &Budget::unbounded()).unwrap();
            assert_eq!(raw(&writer.view()), catalog.truth(&corpus), "{special:?}");
        }
    });
}

/// A FIFO under a segment's name is refused as a segment that is not one:
/// readers get the segment error, and a writer discards and rebuilds.
#[test]
fn a_special_segment_is_not_a_segment() {
    bounded("a_special_segment_is_not_a_segment", || {
        for special in SPECIALS {
            for tri in [false, true] {
                let (dir, corpus, catalog) = built(&format!("special-segment-{special:?}-{tri}"));
                let entry = Manifest::read(&dir.0).unwrap().unwrap().segments[0];
                let name = if tri {
                    entry.trigram_file_name()
                } else {
                    entry.file_name()
                };
                put_special(&dir.0.join(name), special);
                let opened = View::open(&dir.0, &catalog.view()).err();
                assert!(
                    matches!(opened, Some(Error::Segment(ReadError::NotASegment))),
                    "{special:?} {tri}: {opened:?}"
                );
                let mut writer = open_writer(&dir.0, &catalog.view()).unwrap();
                follow_all(&mut writer, &catalog, &corpus, &Budget::unbounded()).unwrap();
                assert_eq!(raw(&writer.view()), catalog.truth(&corpus));
            }
        }
    });
}

/// Temporary names taken by FIFOs after the writer opened (which clears
/// them) are replaced, so the next follow publishes instead of blocking.
#[test]
fn special_temporaries_after_open_are_replaced() {
    bounded("special_temporaries_after_open_are_replaced", || {
        for special in SPECIALS {
            let dir = Dir::new(&format!("special-temporaries-{special:?}"));
            let corpus = Corpus::new(4, 120);
            let first = Catalog::new(60, &[]);
            let mut writer = open_writer(&dir.0, &first.view()).unwrap();
            follow_all(&mut writer, &first, &corpus, &Budget::unbounded()).unwrap();
            let next = writer.view().manifest().next_number;
            for name in [
                "manifest.tmp".to_owned(),
                format!("tmp-{next}.seg"),
                format!("tmp-{next}.tri"),
            ] {
                put_special(&dir.0.join(name), special);
            }
            let all = Catalog::new(120, &[]);
            follow_all(&mut writer, &all, &corpus, &Budget::unbounded()).unwrap();
            assert_eq!(raw(&writer.view()), all.truth(&corpus), "{special:?}");
            let published = Manifest::read(&dir.0).unwrap().unwrap();
            assert_eq!(published.frontier, 120, "{special:?}");
        }
    });
}

/// The positive control: the manifest and segments reached through
/// symlinks to regular files open as before.
#[test]
fn symlinked_regular_index_files_still_open() {
    let (dir, corpus, catalog) = built("symlinked");
    let real = dir.0.join("real");
    fs::create_dir(&real).unwrap();
    let entry = Manifest::read(&dir.0).unwrap().unwrap().segments[0];
    for name in [
        manifest::FILE.to_owned(),
        entry.file_name(),
        entry.trigram_file_name(),
    ] {
        fs::rename(dir.0.join(&name), real.join(&name)).unwrap();
        std::os::unix::fs::symlink(real.join(&name), dir.0.join(&name)).unwrap();
    }
    let view = View::open(&dir.0, &catalog.view()).unwrap().unwrap();
    assert_eq!(raw(&view), catalog.truth(&corpus));
}

/// Each pass of a follow to coverage with `readers` readers, and the bytes
/// of every segment it leaves.
fn follow_with_readers(
    name: &str,
    readers: usize,
    catalog: &Catalog,
    corpus: &Corpus,
    budget: &Budget,
) -> (Vec<Followed>, Vec<Vec<u8>>) {
    let dir = Dir::new(name);
    let mut writer = open_writer(&dir.0, &catalog.view()).unwrap();
    let read = |doc: u32, bytes: &mut Vec<u8>| {
        if catalog.unreadable.contains(&doc) {
            return Err(Fault::Unreadable);
        }
        bytes.extend_from_slice(&corpus.text(doc));
        Ok(())
    };
    let mut reads: Vec<_> = (0..readers).map(|_| read).collect();
    let mut passes = Vec::new();
    loop {
        let mut readers: Vec<&mut Reader<'_>> =
            reads.iter_mut().map(|r| r as &mut Reader<'_>).collect();
        let followed = writer
            .follow_with(&catalog.view(), budget, &mut readers)
            .unwrap();
        passes.push(Followed {
            segment: None,
            ..followed
        });
        if followed.stopped == Stopped::Covered {
            break;
        }
    }
    let files = dir
        .files()
        .into_iter()
        .filter(|name| name != manifest::FILE)
        .map(|name| fs::read(dir.0.join(name)).unwrap())
        .collect();
    (passes, files)
}

#[test]
fn several_readers_follow_exactly_as_one_does() {
    let corpus = Corpus::new(17, 80);
    let mut catalog = Catalog::new(80, &[3, 40, 41, 79]);
    catalog.unreadable = [0, 7, 50].into();
    // The writer consults the pause between documents, on its own thread.
    let asked = AtomicU64::new(0);
    let pause = || (asked.fetch_add(1, Ordering::Relaxed) + 1).is_multiple_of(23);
    let budgets = [
        ("unbounded", Budget::unbounded()),
        ("bytes", budget(200)),
        (
            "buffer",
            Budget {
                buffer: 0,
                ..Budget::unbounded()
            },
        ),
        (
            "paused",
            Budget {
                stopped: &pause,
                ..Budget::unbounded()
            },
        ),
    ];
    for (name, budget) in &budgets {
        asked.store(0, Ordering::Relaxed);
        let one = follow_with_readers(&format!("readers-1-{name}"), 1, &catalog, &corpus, budget);
        asked.store(0, Ordering::Relaxed);
        let four = follow_with_readers(&format!("readers-4-{name}"), 4, &catalog, &corpus, budget);
        assert!(one.0.len() > 1 || *name == "unbounded", "{name}: one pass");
        assert_eq!(one, four, "{name}");
    }
}

/// A pass that may write many segments writes each full buffer's files on
/// a second thread while it reads on. It must write the files that one pass
/// per segment writes, on one reader or several.
#[test]
fn a_pass_of_many_segments_writes_what_a_pass_per_segment_does() {
    let corpus = Corpus::new(1231, 80);
    let mut catalog = Catalog::new(80, &[3, 40, 41, 79]);
    catalog.unreadable = [0, 7, 50].into();
    let one = Budget {
        buffer: 0,
        ..Budget::unbounded()
    };
    let many = Budget {
        segments: usize::MAX,
        ..one
    };
    for readers in [1, 4] {
        let name = |budget: &str| format!("many-segments-{budget}-{readers}");
        let (one_passes, one_files) =
            follow_with_readers(&name("one"), readers, &catalog, &corpus, &one);
        let (passes, files) = follow_with_readers(&name("many"), readers, &catalog, &corpus, &many);
        assert!(one_passes.len() > 10, "a segment per pass");
        assert_eq!(passes.len(), 1, "one pass");
        assert_eq!(files, one_files, "{readers} readers");
    }
}

/// A refused thread leaves a pass's readers, segment writes and drains to
/// the threads that started, or to the calling thread: the pass writes the
/// same files and notes one shortfall (D152).
#[test]
fn a_pass_with_refused_threads_writes_the_same_files() {
    let corpus = Corpus::new(1231, 80);
    let mut catalog = Catalog::new(80, &[3, 40, 41, 79]);
    catalog.unreadable = [0, 7, 50].into();
    let many = Budget {
        buffer: 0,
        segments: usize::MAX,
        ..Budget::unbounded()
    };
    let expected = follow_with_readers("refused-none", 4, &catalog, &corpus, &many);
    // (thread refused, starts of that name before it, the first shortfall)
    for (thread, refused, noted) in [
        ("ferret-extract", 0, (0, 4)),
        ("ferret-extract", 2, (2, 4)),
        ("ferret-index", 0, (0, 1)),
    ] {
        let hooks = ferret_threads::Hooks::refusing(thread, refused);
        let _hooks = Arc::new(hooks).set();
        let name = format!("refused-{thread}-{refused}");
        let (followed, shortfall) =
            ferret_threads::noting(|| follow_with_readers(&name, 4, &catalog, &corpus, &many));
        assert_eq!(followed, expected, "{name}");
        let shortfall = shortfall.expect("a refused thread is noted");
        assert_eq!((shortfall.started, shortfall.asked), noted, "{name}");
    }
}

/// A merge wave whose threads are refused runs each job on the calling
/// thread, with the answers and order of a wave that ran them in parallel.
#[test]
fn a_merge_wave_with_refused_threads_runs_on_the_caller() {
    let corpus = Corpus::new(137, 400);
    let catalog = Catalog::new(400, &[]);
    let mut merged = Vec::new();
    for refused in [false, true] {
        let hooks = if refused {
            ferret_threads::Hooks::refusing("ferret-index", 0)
        } else {
            ferret_threads::Hooks::default()
        };
        let hooks = Arc::new(hooks.with_cores(8));
        let _hooks = hooks.set();
        let dir = Dir::new(&format!("refused-wave-{refused}"));
        let mut writer = closing_segments(&dir, &corpus);
        let plans = writer
            .prepare_merges(&catalog.view(), &Budget::unbounded())
            .unwrap();
        assert_eq!(plans.len(), 4);
        let (result, shortfall) = ferret_threads::noting(|| {
            writer.merge_selected_batch(&catalog.view(), &Budget::unbounded(), plans)
        });
        assert_eq!(result.unwrap(), 4);
        assert_eq!(shortfall.is_some(), refused, "{refused}");
        assert_eq!(raw(&writer.view()), catalog.truth(&corpus));
        assert_eq!(dir.files(), named(&writer.view()));
        merged.push(writer.view().manifest().segments.clone());
    }
    assert_eq!(merged[0], merged[1]);
}

/// Each segment a many-segment pass completes is published as it lands, so
/// a pass that fails later keeps them, publishes no document past them, and
/// leaves no unnamed file.
#[test]
fn a_failed_pass_of_many_segments_keeps_what_it_published() {
    let dir = Dir::new("many-segments-failed");
    let corpus = Corpus::new(1237, 80);
    let mut catalog = Catalog::new(80, &[]);
    catalog.unreadable = (0..80).filter(|d| d % 9 == 4).collect();
    let mut writer = open_writer(&dir.0, &catalog.view()).unwrap();
    let transfers = AtomicU64::new(0);
    let pace = |_| {
        if transfers.fetch_add(1, Ordering::Relaxed) == 40 {
            Err(io::Error::other("injected late write failure"))
        } else {
            Ok(())
        }
    };
    let budget = Budget {
        buffer: 0,
        segments: usize::MAX,
        pace: &pace,
        ..Budget::unbounded()
    };
    let read = |doc: u32, bytes: &mut Vec<u8>| {
        if catalog.unreadable.contains(&doc) {
            return Err(Fault::Unreadable);
        }
        bytes.extend_from_slice(&corpus.text(doc));
        Ok(())
    };
    assert!(
        writer
            .follow(&catalog.view(), &budget, &mut { read })
            .is_err()
    );
    let view = writer.view();
    let frontier = view.manifest().frontier;
    assert!(
        view.manifest().segments.len() > 1 && frontier < 80,
        "published some segments, not all"
    );
    assert!(
        view.manifest().segments.iter().all(|s| s.last < frontier),
        "no segment past the frontier"
    );
    assert!(
        view.manifest().unreadable.iter().all(|&d| d < frontier),
        "no unreadable document past the frontier"
    );
    assert_eq!(dir.files(), named(&view));
    // A failed write poisons the writer; a reopened one resumes from the
    // published frontier.
    drop(writer);
    let mut writer = open_writer(&dir.0, &catalog.view()).unwrap();
    assert_eq!(writer.view().manifest().frontier, frontier);
    follow_all(&mut writer, &catalog, &corpus, &Budget::unbounded()).unwrap();
    assert_eq!(answers(&writer.view(), &catalog), catalog.truth(&corpus));
    let unreadable: Vec<u32> = catalog.unreadable.iter().copied().collect();
    assert_eq!(writer.view().manifest().unreadable, unreadable);
}

/// Review of p15: the first document after a handoff starts a new segment,
/// not a new pass, so the pause is still consulted before it.
#[test]
fn a_pass_of_many_segments_still_stops_when_asked() {
    let dir = Dir::new("many-segments-asked");
    let corpus = Corpus::new(1249, 40);
    let catalog = Catalog::new(40, &[]);
    let mut writer = open_writer(&dir.0, &catalog.view()).unwrap();
    let budget = Budget {
        buffer: 0,
        segments: usize::MAX,
        stopped: &|| true,
        ..Budget::unbounded()
    };
    let followed = writer
        .follow(&catalog.view(), &budget, &mut |doc, bytes| {
            bytes.extend_from_slice(&corpus.text(doc));
            Ok(())
        })
        .unwrap();
    assert_eq!(
        (
            followed.stopped,
            followed.docs,
            writer.view().manifest().frontier
        ),
        (Stopped::Asked, 1, 1)
    );
}

/// A crash after the writing thread renames a segment pair into place, but
/// before the pass publishes it, leaves files no manifest names; reopening
/// removes them and the index resumes.
#[test]
fn a_crash_on_the_writing_thread_leaves_a_resumable_index() {
    let dir = Dir::new("many-segments-crash");
    let corpus = Corpus::new(1259, 40);
    let catalog = Catalog::new(40, &[]);
    let mut writer = open_writer(&dir.0, &catalog.view()).unwrap();
    let budget = Budget {
        buffer: 0,
        segments: usize::MAX,
        ..Budget::unbounded()
    };
    // The first segment pair a pass of one-document segments writes is
    // written on the second thread, so the crash happens there.
    stop_at(Point::PairRenamed);
    let error = writer
        .follow(&catalog.view(), &budget, &mut |doc, bytes| {
            bytes.extend_from_slice(&corpus.text(doc));
            Ok(())
        })
        .unwrap_err();
    assert!(injected_crash(&error), "{error}");
    let orphans = dir.files().len() - named(&writer.view()).len();
    assert!(orphans >= 2, "the renamed pair is on disk, unnamed");
    drop(writer);
    let mut writer = open_writer(&dir.0, &catalog.view()).unwrap();
    assert_eq!(dir.files(), named(&writer.view()));
    follow_all(&mut writer, &catalog, &corpus, &budget).unwrap();
    assert_eq!(answers(&writer.view(), &catalog), catalog.truth(&corpus));
}

#[test]
fn a_pass_that_is_always_out_of_time_still_advances() {
    // The daemon's pause includes a deadline a slow document can outlast.
    let dir = Dir::new("always-paused");
    let catalog = Catalog::new(6, &[]);
    let corpus = Corpus::new(5, 6);
    let mut writer = open_writer(&dir.0, &catalog.view()).unwrap();
    let budget = Budget {
        stopped: &|| true,
        ..Budget::unbounded()
    };
    for remaining in (0..6).rev() {
        let followed = writer
            .follow(&catalog.view(), &budget, &mut |doc, bytes| {
                bytes.extend_from_slice(&corpus.text(doc));
                Ok(())
            })
            .unwrap();
        assert_eq!((followed.docs, followed.remaining), (1, remaining));
    }
    assert_eq!(answers(&writer.view(), &catalog), catalog.truth(&corpus));
}

#[test]
fn a_reader_panic_reaches_the_caller() {
    let dir = Dir::new("reader-panic");
    // More documents than two readers' claim window (128), so reader 1
    // blocks on claims after the panic unless the panic stops them.
    let catalog = Catalog::new(256, &[]);
    let mut writer = open_writer(&dir.0, &catalog.view()).unwrap();
    // Reader 0 panics on the first document it claims. Reader 1 holds its
    // first document until then, so it cannot drain the whole catalog
    // inside one claim window before reader 0 claims anything.
    let claimed = AtomicBool::new(false);
    let mut panics = |_, _: &mut Vec<u8>| -> Result<(), Fault> {
        claimed.store(true, Ordering::Release);
        panic!("reader")
    };
    let mut reads = |_, bytes: &mut Vec<u8>| {
        while !claimed.load(Ordering::Acquire) {
            std::thread::yield_now();
        }
        bytes.extend_from_slice(b"amber");
        Ok(())
    };
    let mut readers: [&mut Reader<'_>; 2] = [&mut panics, &mut reads];
    let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        writer.follow_with(&catalog.view(), &Budget::unbounded(), &mut readers)
    }));
    assert!(caught.is_err());
    assert_eq!(writer.view().manifest().frontier, 0);
}

#[test]
#[should_panic(expected = "a follow pass needs a reader")]
fn a_pass_without_readers_is_refused() {
    let dir = Dir::new("no-readers");
    let catalog = Catalog::new(4, &[]);
    let mut writer = open_writer(&dir.0, &catalog.view()).unwrap();
    let _ = writer.follow_with(&catalog.view(), &Budget::unbounded(), &mut []);
}

fn closing_segments(dir: &Dir, corpus: &Corpus) -> IndexWriter {
    let mut writer = open_writer(&dir.0, &Catalog::new(0, &[]).view()).unwrap();
    for bound in (10..=400).step_by(10) {
        follow_all(
            &mut writer,
            &Catalog::new(bound, &[]),
            corpus,
            &Budget::unbounded(),
        )
        .unwrap();
    }
    writer
}

/// All workers must join before cleanup, and a wave publishes only
/// complete pairs in plan order. Drive the actual streaming/crash seams.
#[test]
fn closing_wave_preserves_answers_order_and_cleans_failed_outputs() {
    for point in [
        None,
        Some(Point::MergeMidway),
        Some(Point::PairRenamed),
        Some(Point::ManifestRenamed),
    ] {
        let dir = Dir::new(&format!("closing-{point:?}"));
        let corpus = Corpus::new(137, 400);
        let mut writer = closing_segments(&dir, &corpus);
        let catalog = Catalog::new(400, &[]);
        let before = writer.view();
        let plans = writer
            .prepare_merges(&catalog.view(), &Budget::unbounded())
            .unwrap();
        let count = plans.len();
        assert_eq!(count, (ferret_threads::cores() / 2).clamp(1, 4));
        let firsts: Vec<_> = plans.iter().map(|p| p.entries()[0].first).collect();
        if let Some(point) = point {
            stop_at(point);
        }
        let result = writer.merge_selected_batch(&catalog.view(), &Budget::unbounded(), plans);
        if point.is_some() {
            assert!(result.is_err());
            drop(writer);
            writer = open_writer(&dir.0, &catalog.view()).unwrap();
        } else {
            assert_eq!(result.unwrap(), count);
            let merged: Vec<_> = writer
                .view()
                .manifest()
                .segments
                .iter()
                .filter(|s| s.number >= before.manifest().next_number)
                .map(|s| s.first)
                .collect();
            assert_eq!(merged, firsts);
        }
        assert_eq!(raw(&before), catalog.truth(&corpus));
        assert_eq!(raw(&writer.view()), catalog.truth(&corpus));
        assert_trigrams(&writer.view(), &catalog, &corpus);
        assert_eq!(dir.files(), named(&writer.view()));
        while !writer
            .prepare_merges(&catalog.view(), &Budget::unbounded())
            .unwrap()
            .is_empty()
        {
            let plans = writer
                .prepare_merges(&catalog.view(), &Budget::unbounded())
                .unwrap();
            writer
                .merge_selected_batch(&catalog.view(), &Budget::unbounded(), plans)
                .unwrap();
        }
        assert!(merge::choose(&writer.view().manifest().segments, &|s| s.docs).is_none());
        assert_eq!(raw(&writer.view()), catalog.truth(&corpus));
    }
}

/// Cancellation in an output transfer must leave the old wave selected, remove
/// every sibling's temporary, and permit retry without reopening the writer.
#[test]
fn closing_wave_cancellation_joins_and_cleans_every_worker() {
    let dir = Dir::new("closing-cancel");
    let corpus = Corpus::new(138, 400);
    let mut writer = closing_segments(&dir, &corpus);
    let catalog = Catalog::new(400, &[]);
    let before = writer.view();
    let paused = AtomicBool::new(false);
    let pace = |_| {
        if !input_trace::charging() {
            paused.store(true, Ordering::Release);
        }
        Ok(())
    };
    let stopped = || paused.load(Ordering::Acquire);
    let budget = Budget {
        pace: &pace,
        stopped: &stopped,
        ..Budget::unbounded()
    };
    let plans = writer.prepare_merges(&catalog.view(), &budget).unwrap();
    assert!(matches!(
        writer.merge_selected_batch(&catalog.view(), &budget, plans),
        Err(Error::Cancelled)
    ));
    assert!(Arc::ptr_eq(&before, &writer.view()));
    assert_eq!(dir.files(), named(&before));
    let plans = writer
        .prepare_merges(&catalog.view(), &Budget::unbounded())
        .unwrap();
    writer
        .merge_selected_batch(&catalog.view(), &Budget::unbounded(), plans)
        .unwrap();
    assert_eq!(raw(&writer.view()), catalog.truth(&corpus));
}

/// A serial implementation cannot reach every worker's first transfer before
/// release. No final output names may appear while the wave is still streaming.
#[test]
fn closing_wave_streams_disjoint_runs_at_the_same_time() {
    let dir = Dir::new("closing-overlap");
    let corpus = Corpus::new(139, 400);
    let mut writer = closing_segments(&dir, &corpus);
    let catalog = Catalog::new(400, &[]);
    let plans = writer
        .prepare_merges(&catalog.view(), &Budget::unbounded())
        .unwrap();
    let count = plans.len();
    let (send, receive) = std::sync::mpsc::channel();
    let waiting = Mutex::new(std::collections::HashSet::new());
    let release = (Mutex::new(false), std::sync::Condvar::new());
    let named_before = named(&writer.view());
    std::thread::scope(|scope| {
        let pace = |_| {
            let enrolled = {
                let mut threads = waiting.lock().unwrap();
                threads.len() < count && threads.insert(std::thread::current().id())
            };
            if enrolled {
                send.send(()).unwrap();
                let (released, _) = release
                    .1
                    .wait_timeout_while(
                        release.0.lock().unwrap(),
                        std::time::Duration::from_secs(10),
                        |released| !*released,
                    )
                    .unwrap();
                assert!(*released, "closing merges did not overlap");
            }
            Ok(())
        };
        let writer = &mut writer;
        let catalog = &catalog;
        let merge = scope.spawn(move || {
            writer.merge_selected_batch(
                &catalog.view(),
                &Budget {
                    pace: &pace,
                    ..Budget::unbounded()
                },
                plans,
            )
        });
        for _ in 0..count {
            receive
                .recv_timeout(std::time::Duration::from_secs(10))
                .unwrap();
        }
        assert!(
            dir.files()
                .iter()
                .all(|file| file.starts_with("tmp-") || named_before.contains(file))
        );
        *release.0.lock().unwrap() = true;
        release.1.notify_all();
        assert_eq!(merge.join().unwrap().unwrap(), count);
    });
    assert_eq!(raw(&writer.view()), catalog.truth(&corpus));
}

/// Empty outputs allocate no pair, and their removal must not misplace later
/// runs or let publication reuse one of the other workers' reserved numbers.
#[test]
fn closing_wave_can_drop_all_dead_runs_beside_live_outputs() {
    let dir = Dir::new("closing-all-dead");
    let corpus = Corpus::new(140, 400);
    let mut writer = closing_segments(&dir, &corpus);
    let catalog = Catalog::new(400, &(0..100).collect::<Vec<_>>());
    while !writer
        .prepare_merges(&catalog.view(), &Budget::unbounded())
        .unwrap()
        .is_empty()
    {
        let plans = writer
            .prepare_merges(&catalog.view(), &Budget::unbounded())
            .unwrap();
        writer
            .merge_selected_batch(&catalog.view(), &Budget::unbounded(), plans)
            .unwrap();
    }
    assert_eq!(raw(&writer.view()), catalog.truth(&corpus));
    assert_trigrams(&writer.view(), &catalog, &corpus);
    assert!(writer.view().uncovered_set(&catalog.live).is_empty());
    assert_eq!(dir.files(), named(&writer.view()));
}

/// A regular transfer failure in one worker must clean successful siblings too;
/// a cancellation after one publication keeps exactly the completed prefix.
#[test]
fn closing_wave_cleans_a_failed_worker_and_preserves_a_published_prefix() {
    for cancel_after_publish in [false, true] {
        let dir = Dir::new(&format!("closing-prefix-{cancel_after_publish}"));
        let corpus = Corpus::new(141, 400);
        let mut writer = closing_segments(&dir, &corpus);
        let catalog = Catalog::new(400, &[]);
        let before = writer.view();
        let failed = AtomicBool::new(false);
        let pace = |_| {
            if !cancel_after_publish
                && !input_trace::charging()
                && !failed.swap(true, Ordering::Relaxed)
            {
                return Err(io::Error::other("injected closing output failure"));
            }
            Ok(())
        };
        CANCELLED.set(false);
        if cancel_after_publish {
            CANCEL_AT.set(Some(Point::Retired));
        }
        let budget = Budget {
            pace: &pace,
            stopped: &|| CANCELLED.get(),
            ..Budget::unbounded()
        };
        let plans = writer.prepare_merges(&catalog.view(), &budget).unwrap();
        let count = plans.len();
        let result = writer.merge_selected_batch(&catalog.view(), &budget, plans);
        if cancel_after_publish {
            if count > 1 {
                assert!(matches!(result, Err(Error::Cancelled)));
            } else {
                assert_eq!(result.unwrap(), 1);
            }
            assert_eq!(
                writer.view().manifest().sequence,
                before.manifest().sequence + 1
            );
        } else {
            assert!(result.is_err());
            assert!(failed.load(Ordering::Relaxed));
            assert!(Arc::ptr_eq(&before, &writer.view()));
        }
        CANCELLED.set(false);
        assert_eq!(dir.files(), named(&writer.view()));
        drop(writer);
        let writer = open_writer(&dir.0, &catalog.view()).unwrap();
        assert_eq!(raw(&writer.view()), catalog.truth(&corpus));
        assert_trigrams(&writer.view(), &catalog, &corpus);
    }
}

// Unchanged content must recover from a transient read failure. The
// marker alone cannot prove recovery: assert real term and trigram postings,
// including a term shared with documents on either side of the hole.
#[test]
fn a_full_pass_retries_unreadables_and_restores_postings_without_rehashing() {
    let dir = Dir::new("retry-recovery");
    let catalog = Catalog::new(3, &[]);
    let mut writer = open_writer(&dir.0, &catalog.view()).unwrap();
    writer
        .follow(&catalog.view(), &Budget::unbounded(), &mut |doc, bytes| {
            if doc == 1 {
                return Err(Fault::Unreadable);
            }
            bytes.extend_from_slice(b"shared");
            Ok(())
        })
        .unwrap();
    let old = writer.view();
    assert_eq!(old.manifest().unreadable, [1]);
    let mut asked = Vec::new();
    assert_eq!(
        writer
            .retry_unreadable(&catalog.view(), &Budget::unbounded(), &mut |doc, bytes| {
                asked.push(doc);
                bytes.extend_from_slice(b"shared xylophone");
                Ok(())
            })
            .unwrap(),
        1
    );
    writer
        .follow(&catalog.view(), &Budget::unbounded(), &mut |_, _| {
            panic!("no new ids")
        })
        .unwrap();
    assert_eq!(asked, [1]);
    let view = writer.view();
    assert!(view.manifest().unreadable.is_empty());
    assert!(view.uncovered_set(&catalog.live).is_empty());
    assert_eq!(view.lookup(b"xylophone").unwrap(), [1]);
    assert_eq!(view.lookup(b"shared").unwrap(), [0, 1, 2]);
    assert_eq!(old.lookup(b"shared").unwrap(), [0, 2]);
    assert!(old.lookup(b"xylophone").unwrap().is_empty());
    assert!(view.trigrams()[0].lookup(b"xyl").unwrap().is_some());
    assert_eq!(Manifest::read(&dir.0).unwrap().unwrap(), *view.manifest());
    drop(writer);
    let reopened = open_writer(&dir.0, &catalog.view()).unwrap();
    assert_eq!(reopened.view().lookup(b"xylophone").unwrap(), [1]);
}

#[test]
fn retry_still_failing_and_empty_sets_leave_the_publication_untouched() {
    let dir = Dir::new("retry-noop");
    let catalog = Catalog::new(1, &[]);
    let mut writer = open_writer(&dir.0, &catalog.view()).unwrap();
    writer
        .follow(&catalog.view(), &Budget::unbounded(), &mut |_, _| {
            Err(Fault::Unreadable)
        })
        .unwrap();
    let old = writer.view();
    let files = fs::read_dir(&dir.0).unwrap().count();
    let mut attempts = 0;
    assert_eq!(
        writer
            .retry_unreadable(&catalog.view(), &Budget::unbounded(), &mut |_, _| {
                attempts += 1;
                Err(Fault::Unreadable)
            })
            .unwrap(),
        0
    );
    assert_eq!(attempts, 1);
    assert!(Arc::ptr_eq(&old, &writer.view()));
    assert_eq!(fs::read_dir(&dir.0).unwrap().count(), files);
    writer
        .retry_unreadable(&catalog.view(), &Budget::unbounded(), &mut |_, _| Ok(()))
        .unwrap();
    let covered = writer.view();
    assert_eq!(
        writer
            .retry_unreadable(&catalog.view(), &Budget::unbounded(), &mut |_, _| panic!(
                "empty set reads nothing"
            ))
            .unwrap(),
        0
    );
    assert!(Arc::ptr_eq(&covered, &writer.view()));
}

#[test]
fn retry_can_restore_a_range_that_a_merge_dropped_and_preserves_dead_postings() {
    let dir = Dir::new("retry-merged");
    let catalog = Catalog::new(2, &[]);
    let mut writer = open_writer(&dir.0, &catalog.view()).unwrap();
    writer
        .follow(&catalog.view(), &Budget::unbounded(), &mut |_, _| {
            Err(Fault::Unreadable)
        })
        .unwrap();
    writer
        .merge_all(&catalog.view(), &Budget::unbounded())
        .unwrap();
    assert!(writer.view().manifest().segments.is_empty());
    writer
        .retry_unreadable(&catalog.view(), &Budget::unbounded(), &mut |doc, bytes| {
            if doc == 1 {
                return Err(Fault::Unreadable);
            }
            bytes.extend_from_slice(b"retained");
            Ok(())
        })
        .unwrap();
    // Put the second unreadable inside the first segment's range again.
    writer
        .merge_all(&catalog.view(), &Budget::unbounded())
        .unwrap();
    let dead = Catalog::new(2, &[0]);
    writer
        .retry_unreadable(&dead.view(), &Budget::unbounded(), &mut |_, bytes| {
            bytes.extend_from_slice(b"recovered");
            Ok(())
        })
        .unwrap();
    assert_eq!(writer.view().lookup(b"retained").unwrap(), [0]);
    assert_eq!(writer.view().lookup(b"recovered").unwrap(), [1]);
}

#[test]
fn retry_does_not_purge_dead_postings_with_revocable_revival_permissions() {
    let dir = Dir::new("retry-preserve-dead");
    let catalog = Catalog::new(3, &[]);
    let mut writer = open_writer(&dir.0, &catalog.view()).unwrap();
    writer
        .follow(&catalog.view(), &Budget::unbounded(), &mut |doc, bytes| {
            if doc == 1 {
                return Err(Fault::Unreadable);
            }
            bytes.extend_from_slice(b"retained");
            Ok(())
        })
        .unwrap();
    let dead = Catalog::new(3, &[0]);
    writer
        .retry_unreadable(&dead.view(), &Budget::unbounded(), &mut |_, bytes| {
            bytes.extend_from_slice(b"retained recovered");
            Ok(())
        })
        .unwrap();
    // Recovery has no authority to sacrifice document 0's revival permission.
    assert_eq!(writer.view().lookup(b"retained").unwrap(), [0, 1, 2]);
    assert_eq!(writer.view().manifest().segments[0].docs, 3);
    assert_eq!(writer.view().lookup(b"recovered").unwrap(), [1]);
    assert!(writer.view().uncovered_set(&catalog.live).is_empty());
    writer
        .merge_all(&catalog.view(), &Budget::unbounded())
        .unwrap();
    assert_eq!(writer.view().lookup(b"retained").unwrap(), [0, 1, 2]);
}

#[test]
fn retry_publication_crashes_keep_either_the_marker_or_all_recovered_postings() {
    for point in [
        Point::PairRenamed,
        Point::ManifestSynced,
        Point::ManifestRenamed,
        Point::Retired,
    ] {
        let dir = Dir::new(&format!("retry-crash-{point:?}"));
        let catalog = Catalog::new(3, &[]);
        let mut writer = open_writer(&dir.0, &catalog.view()).unwrap();
        writer
            .follow(&catalog.view(), &Budget::unbounded(), &mut |doc, bytes| {
                if doc == 1 {
                    return Err(Fault::Unreadable);
                }
                bytes.extend_from_slice(b"shared");
                Ok(())
            })
            .unwrap();
        stop_at(point);
        assert!(
            writer
                .retry_unreadable(&catalog.view(), &Budget::unbounded(), &mut |_, bytes| {
                    bytes.extend_from_slice(b"shared recovered");
                    Ok(())
                })
                .is_err()
        );
        drop(writer);
        let mut writer = open_writer(&dir.0, &catalog.view()).unwrap();
        let view = writer.view();
        if matches!(point, Point::ManifestRenamed | Point::Retired) {
            assert!(view.manifest().unreadable.is_empty());
            assert_eq!(view.lookup(b"recovered").unwrap(), [1]);
            assert_eq!(view.lookup(b"shared").unwrap(), [0, 1, 2]);
        } else {
            assert_eq!(view.manifest().unreadable, [1]);
            assert!(view.lookup(b"recovered").unwrap().is_empty());
            assert_eq!(view.lookup(b"shared").unwrap(), [0, 2]);
        }
        writer
            .retry_unreadable(&catalog.view(), &Budget::unbounded(), &mut |_, bytes| {
                bytes.extend_from_slice(b"shared recovered");
                Ok(())
            })
            .unwrap();
        assert_eq!(writer.view().lookup(b"shared").unwrap(), [0, 1, 2]);
        assert!(dir.files().iter().all(|file| !file.starts_with("tmp-")));
    }
}

// With k recoveries, one owner must publish exactly one replacement,
// even when a tiny buffer spills each recovered document separately.
#[test]
fn retries_batch_each_owner_into_one_publication_with_bounded_buffers() {
    for buffer in [BUFFER, 1] {
        let dir = Dir::new(&format!("retry-batch-{buffer}"));
        let catalog = Catalog::new(6, &[]);
        let mut writer = open_writer(&dir.0, &catalog.view()).unwrap();
        writer
            .follow(&catalog.view(), &Budget::unbounded(), &mut |doc, bytes| {
                if (1..5).contains(&doc) {
                    return Err(Fault::Unreadable);
                }
                bytes.extend_from_slice(b"shared");
                Ok(())
            })
            .unwrap();
        let before = writer.view();
        let budget = Budget {
            buffer,
            ..Budget::unbounded()
        };
        let mut asked = Vec::new();
        assert_eq!(
            writer
                .retry_unreadable(&catalog.view(), &budget, &mut |doc, bytes| {
                    asked.push(doc);
                    bytes.extend_from_slice(format!("shared recovered{doc}").as_bytes());
                    Ok(())
                })
                .unwrap(),
            4
        );
        assert_eq!(asked, [1, 2, 3, 4]);
        let after = writer.view();
        assert_eq!(after.manifest().sequence, before.manifest().sequence + 1);
        assert_eq!(after.manifest().segments.len(), 1);
        let temporary_pairs = if buffer == 1 { 4 } else { 1 };
        assert_eq!(
            after.manifest().next_number,
            before.manifest().next_number + temporary_pairs + 1
        );
        assert_eq!(
            after.manifest().segments[0].number,
            before.manifest().next_number + temporary_pairs
        );
        assert_eq!(after.manifest().segments[0].docs, 6);
        assert!(after.manifest().unreadable.is_empty());
        assert_eq!(after.lookup(b"shared").unwrap(), [0, 1, 2, 3, 4, 5]);
        for doc in 1..5 {
            assert_eq!(
                after.lookup(format!("recovered{doc}").as_bytes()).unwrap(),
                [doc]
            );
        }
        assert_eq!(before.lookup(b"shared").unwrap(), [0, 5]);
        assert_eq!(
            dir.files().len(),
            4,
            "only the manifest and selected segment group survive"
        );
        let reopened = open_writer(&dir.0, &catalog.view()).unwrap();
        assert_eq!(
            reopened.view().lookup(b"shared").unwrap(),
            [0, 1, 2, 3, 4, 5]
        );
    }
}

#[test]
fn recovery_paces_owner_inputs_and_output_and_cleans_an_aborted_batch() {
    let dir = Dir::new("retry-paced");
    let catalog = Catalog::new(3, &[]);
    let mut writer = open_writer(&dir.0, &catalog.view()).unwrap();
    writer
        .follow(&catalog.view(), &Budget::unbounded(), &mut |doc, bytes| {
            if doc == 1 {
                return Err(Fault::Unreadable);
            }
            bytes.extend_from_slice(b"shared");
            Ok(())
        })
        .unwrap();
    let old = writer.view();
    let input = AtomicU64::new(0);
    let output = AtomicU64::new(0);
    let pace = |bytes: usize| {
        assert!(bytes <= 64 << 10);
        if input_trace::charging() {
            input.fetch_add(bytes as u64, Ordering::Relaxed);
        } else {
            output.fetch_add(bytes as u64, Ordering::Relaxed);
        }
        Ok(())
    };
    let (_, reads) = input_trace::during(|| {
        writer
            .retry_unreadable(
                &catalog.view(),
                &Budget {
                    pace: &pace,
                    ..Budget::unbounded()
                },
                &mut |_, bytes| {
                    bytes.extend_from_slice(b"shared recovered");
                    Ok(())
                },
            )
            .unwrap();
    });
    assert!(!reads.is_empty());
    assert!(
        reads
            .iter()
            .any(|read| read.file == std::ptr::from_ref(old.segments()[0].source()) as usize)
    );
    assert!(
        reads
            .iter()
            .any(|read| read.file == std::ptr::from_ref(old.trigrams()[0].source()) as usize)
    );
    assert!(input.load(Ordering::Relaxed) > 0);
    assert!(output.load(Ordering::Relaxed) > 0);

    // A failed pacer must retain markers and old postings, removing only
    // unpublished scratch. The real input read invokes this refusal.
    let other = Dir::new("retry-paced-failure");
    let mut writer = open_writer(&other.0, &catalog.view()).unwrap();
    writer
        .follow(&catalog.view(), &Budget::unbounded(), &mut |_, _| {
            Err(Fault::Unreadable)
        })
        .unwrap();
    let old = writer.view();
    let pace = |_| {
        if input_trace::charging() {
            Err(io::Error::other("pacer refused"))
        } else {
            Ok(())
        }
    };
    assert!(
        writer
            .retry_unreadable(
                &catalog.view(),
                &Budget {
                    pace: &pace,
                    ..Budget::unbounded()
                },
                &mut |_, bytes| {
                    bytes.extend_from_slice(b"recovered");
                    Ok(())
                }
            )
            .is_err()
    );
    assert!(Arc::ptr_eq(&old, &writer.view()));
    assert_eq!(other.files().len(), 4);
}

mod pairs;
