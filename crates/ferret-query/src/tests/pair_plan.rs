//! M3 end to end: a phrase query planned against pair filters returns
//! exactly what the same query returns without them, through the real
//! planner and executor ([`Query::run_content`]) over a real index built by
//! follow. The reference is the same index directory with its pair files
//! removed, which the product reads as absent filters (Rule 3), so the
//! comparison needs no test seam in the plan. Both are also checked against
//! the verifier run over every live document.
//!
//! Each generated history has documents changed between follows (the old
//! DocId dead, the new one live), one deleted and re-added (a dormant
//! revival), one recovered by a D142 retry, a merge, and live documents past
//! the frontier. Variants of the final directory remove one segment's pair
//! file or replace one with garbage of the same length.

use std::fs;
use std::ops::ControlFlow;
use std::path::Path;

use ferret_catalog::{Catalog, Content, Transaction};
use ferret_index::{Budget, CatalogView, DocSet, Fault, IndexWriter, Pinned, Stopped, View};
use ferret_verify::{Text, TextMatcher};

use super::{Scratch, dir, file, now, reopen};
use crate::{Content as Plan, ContentReport, DocNames, NameIndex, Query, ReadRequest, ReadVersion};

const INCARNATION: [u8; 16] = [9; 16];

/// Two units over the 64-byte cap that share their capped bytes, so their
/// pair keys collide and only the verifier tells them apart.
const LONG_A: &str = "qqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqamber";
const LONG_B: &str = "qqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqbirch";

const WORDS: &[&str] = &[
    "alpha",
    "beta",
    "gamma",
    "delta",
    "http",
    "request",
    "handler",
    "serde",
    "Σίσυφος",
    "größe",
    LONG_A,
    LONG_B,
];

/// SplitMix64: a small deterministic generator, so a failing seed replays.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }

    fn word(&mut self) -> &'static str {
        WORDS[self.below(WORDS.len())]
    }
}

/// One generated document: its words, and the text they were joined into.
#[derive(Clone)]
struct Doc {
    words: Vec<String>,
    text: String,
}

/// Words joined by mixed separators, including runs that join two words
/// into one token (`alphabeta`) or one run with parts (`alphaBeta`,
/// `alpha_beta`), with an occasional capitalised word.
fn document(rng: &mut Rng) -> Doc {
    let n = 2 + rng.below(9);
    let words: Vec<String> = (0..n)
        .map(|_| {
            let word = rng.word();
            if rng.below(5) == 0 {
                capitalise(word)
            } else {
                word.to_string()
            }
        })
        .collect();
    let mut text = String::new();
    for (i, word) in words.iter().enumerate() {
        if i > 0 {
            text.push_str(match rng.below(8) {
                0 => "",
                1 => "_",
                2 => ".",
                3 => ", ",
                4 => "\n",
                _ => " ",
            });
        }
        text.push_str(word);
    }
    Doc { words, text }
}

fn capitalise(word: &str) -> String {
    let mut chars = word.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => String::new(),
    }
}

/// Whether the writer writes pair files over a history (D150 C): always,
/// never (the default), or not for the first follow and then, from a
/// reopened writer, for everything after.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Filters {
    On,
    Off,
    OffThenOn,
}

/// The documents' history, in DocIds: a catalog DocId's bytes never change,
/// so a changed file is a new DocId and its old one dies.
struct History {
    docs: Vec<Doc>,
    /// The live set after the last step; its bound is the catalog's.
    live: DocSet,
}

const TOTAL: u32 = 48;

/// Followed in small segments: DocIds 0..24 with 3 unreadable; 4, 5 and 6
/// change into 24, 25 and 26 (one word edited) and 9 dies; 3 is recovered
/// by a retry; 9 is re-added; 10 and 11 die and every segment merges; 26..40
/// are followed; 40..44 stay past the frontier; 44..48 never live.
/// `fixed` replaces generated documents by DocId before anything is built.
fn build(rng: &mut Rng, dir: &Path, fixed: &[(usize, &str)], filters: Filters) -> History {
    let mut docs: Vec<Doc> = (0..TOTAL).map(|_| document(rng)).collect();
    for &(d, text) in fixed {
        docs[d] = Doc {
            words: text.split_whitespace().map(str::to_string).collect(),
            text: text.to_string(),
        };
    }
    for (old, new) in [(4, 24), (5, 25), (6, 26)] {
        let mut changed = docs[old].clone();
        let at = rng.below(changed.words.len());
        changed.words[at] = rng.word().to_string();
        changed.text = changed.words.join(" ");
        docs[new] = changed;
    }
    let set =
        |bound: u32, dead: &[u32]| DocSet::new(bound, (0..bound).filter(|d| !dead.contains(d)));
    let budget = Budget {
        bytes: 120,
        ..Budget::unbounded()
    };
    let first = set(24, &[]);
    let mut writer = IndexWriter::open(dir, &view(&first)).unwrap();
    writer.set_pair_filters(filters == Filters::On);
    follow(&mut writer, &first, &docs, &budget, &[3]);
    let changed = set(30, &[4, 5, 6, 9]);
    if filters == Filters::OffThenOn {
        // The setting is read when the writer opens, as after a restart.
        drop(writer);
        writer = IndexWriter::open(dir, &view(&changed)).unwrap();
        writer.set_pair_filters(true);
    }
    follow(&mut writer, &changed, &docs, &budget, &[]);
    if filters == Filters::OffThenOn {
        for entry in &writer.view().manifest().segments {
            assert_eq!(entry.has_pair_file(), entry.first >= 24, "{entry:?}");
            assert_eq!(dir.join(entry.pair_file_name()).exists(), entry.first >= 24);
        }
    }
    let recovered = writer
        .retry_unreadable(&view(&changed), &Budget::unbounded(), &mut read(&docs, &[]))
        .unwrap();
    assert_eq!(recovered, 1, "DocId 3 recovered");
    let revived = set(30, &[4, 5, 6]);
    follow(&mut writer, &revived, &docs, &budget, &[]);
    let merged = set(30, &[4, 5, 6, 10, 11]);
    let plan = writer
        .prepare_merge(&view(&merged), &Budget::unbounded(), true)
        .unwrap()
        .unwrap();
    writer
        .merge_selected(&view(&merged), &Budget::unbounded(), plan)
        .unwrap()
        .unwrap();
    let later = set(40, &[4, 5, 6, 10, 11]);
    follow(&mut writer, &later, &docs, &budget, &[]);
    assert!(writer.view().segments().len() > 2, "several segments");
    History {
        docs,
        live: DocSet::new(TOTAL, (0..44).filter(|d| ![4, 5, 6, 10, 11].contains(d))),
    }
}

fn view(live: &DocSet) -> CatalogView<'_> {
    CatalogView {
        incarnation: INCARNATION,
        live,
    }
}

fn read<'a>(
    docs: &'a [Doc],
    unreadable: &'a [u32],
) -> impl FnMut(u32, &mut Vec<u8>) -> Result<(), Fault> + Send + 'a {
    move |doc, out| {
        if unreadable.contains(&doc) {
            return Err(Fault::Unreadable);
        }
        out.extend_from_slice(docs[doc as usize].text.as_bytes());
        Ok(())
    }
}

fn follow(writer: &mut IndexWriter, live: &DocSet, docs: &[Doc], budget: &Budget, bad: &[u32]) {
    let mut read = read(docs, bad);
    while writer
        .follow(&view(live), budget, &mut read)
        .unwrap()
        .stopped
        != Stopped::Covered
    {}
}

/// A catalog naming DocId `d`'s file `d`, one file per DocId, every one
/// hashed; the catalog assigns DocIds in name order here, checked below.
fn catalog(scratch: &Scratch, docs: &[Doc]) -> Catalog {
    let mut txn = Transaction::begin(&scratch.0, 1).unwrap();
    let mut w = txn.batch();
    let r = w.root(b"/r", dir(1));
    for (i, doc) in docs.iter().enumerate() {
        let mut hash = [0; 16];
        hash[..8].copy_from_slice(&(i as u64 + 1).to_le_bytes());
        w.file(
            r,
            format!("{i:02}").as_bytes(),
            file(10 + i as u64, doc.text.len() as u64, 3600),
            Content::Hashed(hash),
        );
    }
    txn.add(w);
    txn.commit().unwrap();
    reopen(scratch)
}

/// Copies an index directory, then lets `change` damage the copy.
fn variant(from: &Path, to: &Path, change: impl FnOnce(&Path, &[ferret_index::SegmentEntry])) {
    fs::create_dir_all(to).unwrap();
    for entry in fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        if entry.file_type().unwrap().is_file() {
            fs::copy(entry.path(), to.join(entry.file_name())).unwrap();
        }
    }
    let live = DocSet::new(TOTAL, 0..TOTAL);
    let segments = View::open(to, &view(&live))
        .unwrap()
        .unwrap()
        .manifest()
        .segments
        .clone();
    change(to, &segments);
}

/// One run's emitted rows (basename and offset) and content report.
struct Ran {
    rows: Vec<(String, Option<usize>)>,
    report: ContentReport,
}

struct Fixture {
    seed: u64,
    fixed: Vec<(usize, String)>,
    scratch: Scratch,
    catalog: Catalog,
    names: NameIndex,
    docs: DocNames,
    history: History,
}

impl Fixture {
    /// The history of `seed` with `fixed` documents, its index `index`
    /// built with pair files on.
    fn new(name: &str, seed: u64, fixed: &[(usize, &str)]) -> Self {
        let scratch = Scratch::new(&format!("pair-plan-{name}"));
        let history = build(&mut Rng(seed), &scratch.0.join("index"), fixed, Filters::On);
        let catalog = catalog(&scratch, &history.docs);
        let docs = DocNames::new(&catalog).unwrap();
        for doc in 0..TOTAL {
            let [id] = docs.names(doc) else {
                panic!("DocId {doc} has one name");
            };
            assert_eq!(catalog.name(*id).bytes, format!("{doc:02}").as_bytes());
        }
        Self {
            seed,
            fixed: fixed.iter().map(|&(d, t)| (d, t.to_string())).collect(),
            names: NameIndex::new(&catalog),
            catalog,
            docs,
            history,
            scratch,
        }
    }

    /// The same history built again into index `name` under `filters`.
    fn build(&self, name: &str, filters: Filters) -> View {
        let fixed: Vec<(usize, &str)> = self.fixed.iter().map(|(d, t)| (*d, t.as_str())).collect();
        let again = build(&mut Rng(self.seed), &self.index(name), &fixed, filters);
        let texts = |h: &History| h.docs.iter().map(|d| d.text.clone()).collect::<Vec<_>>();
        assert_eq!(texts(&again), texts(&self.history), "the same history");
        self.open(name)
    }

    fn index(&self, name: &str) -> std::path::PathBuf {
        self.scratch.0.join(name)
    }

    /// The index with every pair file removed: the unfiltered plan.
    fn unfiltered(&self) -> View {
        variant(
            &self.index("index"),
            &self.index("unfiltered"),
            |dir, segments| {
                for s in segments {
                    fs::remove_file(dir.join(s.pair_file_name())).unwrap();
                }
            },
        );
        self.open("unfiltered")
    }

    fn names(ran: &Ran) -> Vec<String> {
        ran.rows.iter().map(|(name, _)| name.clone()).collect()
    }

    fn open(&self, name: &str) -> View {
        let live = DocSet::new(TOTAL, 0..TOTAL);
        View::open(&self.index(name), &view(&live))
            .unwrap()
            .unwrap()
    }

    fn run(&self, view: &View, arg: &str) -> Ran {
        self.try_run(view, &[arg]).unwrap()
    }

    /// `args` are the query's argv, so `OR` and `NOT` compose atoms.
    fn try_run(&self, view: &View, args: &[&str]) -> Result<Ran, crate::RunError> {
        let query = Query::from_args(args, now()).unwrap();
        let pinned = Pinned::new(Some(view), &self.history.live);
        let plan = Plan {
            pinned: &pinned,
            docs: &self.docs,
        };
        let texts = &self.history.docs;
        let catalog = &self.catalog;
        let mut reader = |name, request: ReadRequest<'_>| {
            let name = catalog.name(name).bytes.to_vec();
            let name = std::str::from_utf8(&name).unwrap();
            let bytes = texts[name.parse::<usize>().unwrap()].text.as_bytes();
            match request {
                ReadRequest::Bytes(out, _) => {
                    out.clear();
                    out.extend_from_slice(bytes);
                }
                ReadRequest::Stream(each, _) => each(&mut &bytes[..], bytes.len() as u64).ok()?,
                ReadRequest::Stat => {}
            }
            Some(ReadVersion::Catalogued)
        };
        let mut rows = Vec::new();
        let stats = query.run_content(
            catalog,
            &self.names,
            &plan,
            crate::Readers::One(&mut reader),
            &crate::RunOptions {
                uncovered_limit: None,
                ..Default::default()
            },
            |row| {
                let path = String::from_utf8(row.path.to_vec()).unwrap();
                rows.push((path.rsplit('/').next().unwrap().to_string(), row.offset));
                ControlFlow::Continue(())
            },
        )?;
        Ok(Ran {
            rows,
            report: stats.content.unwrap(),
        })
    }

    /// The live documents the verifier accepts, by basename.
    fn truth(&self, arg: &str) -> Vec<String> {
        let (case, text) = match arg.strip_prefix("case:text:") {
            Some(text) => (true, text),
            None => (false, arg.strip_prefix("text:").unwrap()),
        };
        let text = Text::new(text.as_bytes(), case).unwrap();
        let mut matcher = TextMatcher::new();
        let live = &self.history.live;
        live.range(0, live.bound())
            .filter(|&d| matcher.is_match(&text, self.history.docs[d as usize].text.as_bytes()))
            .map(|d| format!("{d:02}"))
            .collect()
    }
}

/// Phrases over the history's documents: adjacent words of a document as
/// written, joined with a space or into one camel-cased run; two words of
/// one document that are not adjacent; random pairs; and, for each,
/// sometimes capitalised or under `case:`.
fn phrases(rng: &mut Rng, docs: &[Doc]) -> Vec<String> {
    let mut out = Vec::new();
    for _ in 0..40 {
        let doc = &docs[rng.below(docs.len())];
        let words = &doc.words;
        let pick = rng.below(words.len().saturating_sub(1).max(1));
        let a = words[pick].as_str();
        let b = words.get(pick + 1).map_or(a, String::as_str);
        let far = words.get(pick + 2).map_or(b, String::as_str);
        let shape = rng.below(6);
        let phrase = match shape {
            0 => format!("{a} {b}"),
            1 => format!("{}{}", a.to_lowercase(), capitalise(&b.to_lowercase())),
            2 => format!("{a} {far}"),
            3 => format!("{} {}", rng.word(), rng.word()),
            4 => match words.get(pick + 2) {
                Some(c) => format!("{a} {b} {c}"),
                None => format!("{a} {b}"),
            },
            _ => format!("{a}_{b}"),
        };
        out.push(match rng.below(4) {
            0 => format!("case:text:{phrase}"),
            1 => format!("text:{}", phrase.to_uppercase()),
            _ => format!("text:{phrase}"),
        });
    }
    out
}

/// The differential, over a few seeds and the four directory variants:
/// rows and offsets equal the unfiltered plan's and the verifier's, the
/// filtered plan never has more candidates, and some phrase has fewer.
#[test]
fn phrase_rows_with_pair_filters_equal_the_unfiltered_plan_over_histories() {
    for seed in 0..4 {
        let fixture = Fixture::new(&format!("seed{seed}"), seed, &[]);
        let index = fixture.index("index");
        let unfiltered = fixture.unfiltered();
        variant(&index, &fixture.index("missing"), |dir, segments| {
            fs::remove_file(dir.join(segments[0].pair_file_name())).unwrap();
        });
        variant(&index, &fixture.index("garbage"), |dir, segments| {
            let path = dir.join(segments[segments.len() - 1].pair_file_name());
            let len = fs::metadata(&path).unwrap().len() as usize;
            fs::write(&path, vec![0x5a; len]).unwrap();
        });
        assert_eq!(unfiltered.degraded_pairs(), 0, "removed files are absent");
        let filtered = ["index", "missing", "garbage"].map(|name| fixture.open(name));
        assert_eq!(filtered[2].degraded_pairs(), 1, "the garbage file");
        let mut dropped = 0;
        for arg in phrases(&mut Rng(seed ^ 0xabcd), &fixture.history.docs) {
            let reference = fixture.run(&unfiltered, &arg);
            let names = Fixture::names(&reference);
            assert_eq!(names, fixture.truth(&arg), "seed {seed} {arg}: unfiltered");
            for (variant, view) in ["index", "missing", "garbage"].iter().zip(&filtered) {
                let ran = fixture.run(view, &arg);
                assert_eq!(ran.rows, reference.rows, "seed {seed} {arg}: {variant}");
                assert!(
                    ran.report.documents <= reference.report.documents,
                    "seed {seed} {arg}: {variant} has more candidates"
                );
                dropped += reference.report.documents - ran.report.documents;
            }
        }
        assert!(
            dropped > 0,
            "seed {seed}: the pair probe never dropped a candidate"
        );
    }
}

/// DocId 1 holds both words of `alpha beta` apart; DocId 2 holds the
/// phrase. Both are term candidates, so the unfiltered plan reads both; the
/// filter drops DocId 1 before it is read. A wiring that never consults the
/// pair probe fails here.
#[test]
fn a_phrase_whose_words_are_never_adjacent_is_dropped_before_verification() {
    let fixed = [(1, "alpha gamma beta"), (2, "the alpha beta end")];
    let fixture = Fixture::new("dropped", 99, &fixed);
    let (filtered, unfiltered) = (fixture.open("index"), fixture.unfiltered());
    let pairs = [("alpha", "beta"), ("gamma", "alpha")];
    for (a, b) in pairs {
        let arg = format!("text:{a} {b}");
        let with = fixture.run(&filtered, &arg);
        let without = fixture.run(&unfiltered, &arg);
        assert_eq!(with.rows, without.rows, "{arg}");
        assert_eq!(Fixture::names(&with), fixture.truth(&arg), "{arg}");
        assert!(
            with.report.documents < without.report.documents,
            "{arg}: DocId 1 or 2 holds the words apart and must be dropped \
             ({} candidates with filters, {} without)",
            with.report.documents,
            without.report.documents
        );
    }
}

/// `alphaBeta` is one run with parts. DocId 1 holds only the whole token
/// `alphabeta`, which has no `(alpha, beta)` pair (its filter is empty),
/// yet holds the phrase: the whole-token arm must stay outside the probe.
#[test]
fn a_whole_token_hit_survives_a_pair_filter_without_its_parts_pair() {
    let fixture = Fixture::new("whole", 7, &[(1, "alphabeta")]);
    for arg in ["text:alphaBeta", "text:AlphaBeta"] {
        let ran = fixture.run(&fixture.open("index"), arg);
        assert_eq!(Fixture::names(&ran), fixture.truth(arg), "{arg}");
        assert!(Fixture::names(&ran).contains(&"01".to_string()), "{arg}");
    }
}

/// A pair file truncated under an open view fails its reads with I/O, not a
/// check: the probe admits its candidates but the query must fail rather
/// than answer as though the filter had been read. Each shape surfaces the
/// error from a different walk: several runs from the driving walk, a
/// one-run phrase from the union its two arms materialise into, and OR and
/// NOT from the atom's tree beside or under another.
#[test]
fn a_pair_read_error_fails_the_query() {
    let fixed = [
        (1, "alpha beta"),
        (2, "alpha gamma beta"),
        (3, "alphaBeta zeta"),
    ];
    let fixture = Fixture::new("io", 3, &fixed);
    let view = fixture.open("index");
    let queries: [&[&str]; 4] = [
        &["text:alpha beta"],
        &["text:alphaBeta"],
        &["text:alpha beta", "OR", "text:zeta"],
        &["NOT", "text:alpha beta"],
    ];
    for args in queries {
        assert!(fixture.try_run(&view, args).is_ok(), "{args:?}");
    }
    for entry in &view.manifest().segments {
        let path = fixture.index("index").join(entry.pair_file_name());
        fs::OpenOptions::new()
            .write(true)
            .open(path)
            .unwrap()
            .set_len(0)
            .unwrap();
    }
    for args in queries {
        match fixture.try_run(&view, args) {
            Err(crate::RunError::Index(ferret_index::ReadError::Io(_))) => {}
            Err(error) => panic!("{args:?}: {error}"),
            Ok(ran) => panic!("{args:?} answered without its filters: {:?}", ran.rows),
        }
    }
}

/// The `.pair` files in index `name`.
fn pair_files(fixture: &Fixture, name: &str) -> usize {
    fs::read_dir(fixture.index(name))
        .unwrap()
        .filter(|e| {
            e.as_ref()
                .unwrap()
                .path()
                .extension()
                .is_some_and(|x| x == "pair")
        })
        .count()
}

/// D150 C: the same history built without the setting writes no pair file,
/// and every generated phrase returns the rows the filtered index returns,
/// which are the verifier's. The filtered index consults its files: it
/// never reads more candidates, and over the phrases it reads fewer.
#[test]
fn without_the_setting_no_pair_file_is_written_and_phrase_rows_are_unchanged() {
    for seed in 0..4 {
        let fixture = Fixture::new(&format!("off{seed}"), seed, &[]);
        let on = fixture.open("index");
        let off = fixture.build("off", Filters::Off);
        assert!(pair_files(&fixture, "index") > 0);
        assert_eq!(pair_files(&fixture, "off"), 0);
        assert!(off.manifest().segments.iter().all(|s| !s.has_pair_file()));
        assert_eq!(off.degraded_pairs(), 0);
        let mut dropped = 0;
        for arg in phrases(&mut Rng(seed ^ 0x150), &fixture.history.docs) {
            let (with, without) = (fixture.run(&on, &arg), fixture.run(&off, &arg));
            assert_eq!(without.rows, with.rows, "seed {seed} {arg}");
            assert_eq!(
                Fixture::names(&without),
                fixture.truth(&arg),
                "seed {seed} {arg}"
            );
            assert!(
                with.report.documents <= without.report.documents,
                "seed {seed} {arg}"
            );
            dropped += without.report.documents - with.report.documents;
        }
        assert!(
            dropped > 0,
            "seed {seed}: the pair files were never consulted"
        );
    }
}

/// D150 C: a history whose first follow ran without the setting and the
/// rest with it (`build` checks that only the later segments got files).
/// Documents indexed while it was off stay without a filter, even through
/// the merge; DocId 3's retry and every later follow have one. Rows equal
/// the verifier's and the always-on index's.
#[test]
fn a_store_switched_on_filters_new_segments_and_keeps_its_rows() {
    for seed in 0..4 {
        let fixture = Fixture::new(&format!("switch{seed}"), seed, &[]);
        let on = fixture.open("index");
        let switched = fixture.build("switched", Filters::OffThenOn);
        let live = &fixture.history.live;
        for doc in live.range(0, live.bound()).filter(|&d| d < 40) {
            let has = switched.pair_filter(doc).unwrap().is_some();
            let indexed_on = doc >= 24 || doc == 3;
            // A document over the distinct-pair bound has none either way.
            assert_eq!(
                has,
                indexed_on && on.pair_filter(doc).unwrap().is_some(),
                "DocId {doc}"
            );
        }
        for arg in phrases(&mut Rng(seed ^ 0x151), &fixture.history.docs) {
            let (with, switched) = (fixture.run(&on, &arg), fixture.run(&switched, &arg));
            assert_eq!(switched.rows, with.rows, "seed {seed} {arg}");
            assert_eq!(
                Fixture::names(&switched),
                fixture.truth(&arg),
                "seed {seed} {arg}"
            );
        }
    }
}
