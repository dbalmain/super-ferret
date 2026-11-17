//! Running a query with content atoms and name and metadata predicates.
//!
//! ```text
//! refuse      uncovered > bound, unless the caller scans them
//! estimate    every content atom, from the dictionaries alone (no list)
//! refuse      M(root) > live / 4, unless the caller opts into scanning
//! drive       content: a top-level content-only conjunct false on rows
//!                      with no document, smallest estimate, when it is
//!                      below the name side's × 1.2 inodes per document;
//!                      its cursor tree, live-filtered, gives the documents,
//!                      and DocNames their names
//!             names:   the name plan gives the rows, and so the documents
//! read        every atom's lists; probe each atom per document, ascending
//! emit        name and metadata tests per name, then residual conjuncts in
//!             Kleene logic; a Maybe row reads its document once through its
//!             own name, checked against the catalog, and evaluates every
//!             content atom against current bytes. Content facts from the
//!             catalogued version may be reused, with a fresh stat per copy.
//! ```
//!
//! The host supplies the pinned index, the live set, the DocId → names
//! inverse ([`DocNames`], built once per catalog generation) and the
//! checked reader; this crate opens no file.

use std::ops::ControlFlow;
use std::time::Duration;

use ferret_catalog::{Catalog, NameId};
use ferret_index::{Advance, Certainty, Cursor, Pinned};
use ferret_verify::MatchStats;

use crate::content::ReadAtom;
use crate::expr::{Node, Test, Truth};
use crate::query::{Cmp, MetaTest, Query};
use crate::verify::{Probed, Readers};
use crate::{NameIndex, Row, RunError, RunOptions, Stats};

mod doc_names;
mod explain;

pub use doc_names::DocNames;
#[cfg(test)]
pub(crate) use doc_names::order;
pub use explain::{Bounds, ContentPlan, NodeReport};

/// The default bound on uncovered documents a query verifies rather than
/// refusing: a judgement, not a measurement.
pub const UNCOVERED_BOUND: u32 = 10_000;

/// Inodes per document in the 10M fixture (9.96M / 8.13M), which scales a
/// content estimate to rows for comparison with the name side's.
const INODES_PER_DOC: (u64, u64) = (6, 5);

/// Work the host performs through this path's checked directory walk.
pub enum ReadRequest<'a> {
    /// A cheap stat against the catalog key; never reads content bytes.
    Stat,
    /// A stable, bracketed read, replacing the output buffer. The read
    /// should stop between chunks, failing, once the predicate returns
    /// true: the query was cancelled, or verification no longer needs it.
    Bytes(&'a mut Vec<u8>, &'a dyn Fn() -> bool),
    /// The same read, handing the bytes to the consumer as a reader with the
    /// document's size, instead of collecting them: the consumer reads what
    /// it needs, and stops between reads, failing, once the predicate
    /// returns true.
    Stream(Consumer<'a>, &'a dyn Fn() -> bool),
}

/// The consumer of a [`ReadRequest::Stream`].
pub type Consumer<'a> = &'a mut dyn FnMut(&mut dyn std::io::Read, u64) -> std::io::Result<()>;

/// The version established by a successful stat or bracketed read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReadVersion {
    Catalogued,
    Current,
}

/// None means a path-specific read/stat failure, never a document fact.
/// Only bytes verified as Catalogued may be cached against the DocId.
pub type Reader<'a> = dyn FnMut(NameId, ReadRequest<'_>) -> Option<ReadVersion> + 'a;

/// What a content query needs from its host, besides the reader.
pub struct Content<'a> {
    /// The pinned index (or none) and the live set of the catalog view.
    pub pinned: &'a Pinned<'a>,
    /// The catalog view's DocId → names inverse.
    pub docs: &'a DocNames,
}

/// Which side gave a content query its candidates.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Side {
    Content,
    Names,
}

/// One content atom's estimate, for `explain` and the log.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AtomReport {
    /// Documents its cursor may yield, uncovered ones included.
    pub estimate: u64,
    /// Yes when the index answers it without verification.
    pub certainty: Certainty,
}

/// What the content side of a run did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ContentReport {
    pub driver: Side,
    pub bounds: Bounds,
    pub plan: ContentPlan,
    /// Documents left Maybe by the snapshot before verification.
    pub snapshot_maybe: u64,
    pub snapshot_possible: u64,
    /// Reader plus engine time for bracketed Maybe verification, summed
    /// over the reads on every thread: work done, not wall time.
    pub verification_time: Duration,
    /// Time in regex engines, excluding reading and text matching, summed
    /// the same way.
    pub regex_time: Duration,
    /// In the order the atoms appear in the query.
    pub atoms: Vec<AtomReport>,
    pub uncovered: u32,
    pub live: u32,
    /// Documents whose atoms were probed: the content driver's, or those of
    /// the rows the name side gave.
    pub documents: u64,
    /// Bracketed byte reads attempted to settle Maybe rows.
    pub verified: u64,
    /// Paths whose current version differs from the catalog, or whose
    /// read/stat failed (including size/allocation refusal). Stable changed
    /// bytes are evaluated for this path alone; vanished or unreadable
    /// paths are dropped. A content read that failed or was abandoned once
    /// the run was stopped is not counted: it shows the stop, not a change.
    /// The stat that checks a second name of an already-read document
    /// against its cached answers is counted whenever it fails, stop or
    /// not.
    pub changed: u64,
    /// The matcher's work over the documents read: atoms checked, rejected
    /// by byte search alone, tokenized whole, bytes tokenized.
    pub matching: MatchStats,
    /// Threads that read and matched Maybe documents.
    pub threads: usize,
    /// What the phrase pair files did (D150).
    pub pairs: PairReport,
}

/// The phrase pair filter's part in a content run, which the query log
/// records so that its use can be counted (D150).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PairReport {
    /// Text atoms with several units, which probe the pair files.
    pub phrases: u32,
    /// The view's segments with a pair file; zero without a phrase.
    pub files: u32,
    /// The view's segments; zero without a phrase.
    pub segments: u32,
    /// Documents a pair file answered for, and those it ruled out; each
    /// is counted once, though the driver and the probe table both ask.
    pub probed: u64,
    pub ruled_out: u64,
}

impl PairReport {
    /// Counts the pair probes of `atoms`, read once verification is done.
    fn of(atoms: &[ReadAtom]) -> Self {
        let mut report = Self::default();
        for keys in atoms.iter().filter_map(ReadAtom::pair_keys) {
            let (files, segments) = keys.files();
            let (probed, ruled_out) = keys.probes();
            report.phrases += 1;
            report.files = files as u32;
            report.segments = segments as u32;
            report.probed += probed;
            report.ruled_out += ruled_out;
        }
        report
    }
}

impl ContentReport {
    /// Takes in what verification counted.
    fn count(&mut self, tally: crate::verify::Tally) {
        self.verified = tally.verified;
        self.changed = tally.changed;
        self.verification_time = tally.time;
        self.regex_time = tally.regex;
        self.matching = tally.matching;
        self.snapshot_maybe = tally.maybe_docs;
        self.snapshot_possible = tally.possible_docs;
        self.threads = tally.threads;
    }
}

impl ContentReport {
    /// One line for the query log's plan.
    pub fn describe(&self) -> String {
        let atoms: Vec<String> = self
            .atoms
            .iter()
            .map(|a| format!("{} {:?}", a.estimate, a.certainty))
            .collect();
        format!(
            "{:?} drives; atoms [{}]; uncovered {} of {}; documents {}; verified {} ({} changed); {}",
            self.driver,
            atoms.join(", "),
            self.uncovered,
            self.live,
            self.documents,
            self.verified,
            self.changed,
            self.plan.describe()
        )
    }
}

impl Query {
    /// Runs with a pinned content view and checked readers. Rows arrive in
    /// name order, as with `run`. A single reader verifies on the caller;
    /// a factory supplies an explicit worker count. For unchanged inputs and
    /// without cancellation, either gives the same rows, order, break point
    /// and counts, apart from times and thread count. Workers may read ahead
    /// of callbacks; callbacks that affect later reads need one thread.
    pub fn run_content(
        &self,
        catalog: &Catalog,
        index: &NameIndex,
        content: &Content<'_>,
        readers: Readers<'_, '_>,
        options: &RunOptions<'_>,
        emit: impl FnMut(&Row<'_>) -> ControlFlow<()>,
    ) -> Result<Stats, RunError> {
        match self.content(catalog, index, content, readers, options, emit) {
            Err(RunError::Index(ferret_index::ReadError::Cancelled)) => Ok(Stats::default()),
            result => result,
        }
    }

    fn content(
        &self,
        catalog: &Catalog,
        index: &NameIndex,
        content: &Content<'_>,
        readers: Readers<'_, '_>,
        options: &RunOptions<'_>,
        emit: impl FnMut(&Row<'_>) -> ControlFlow<()>,
    ) -> Result<Stats, RunError> {
        let checked_cursors = options.stopped.is_some();
        let stopped = options.stopped();
        let mut advance = Advance::new(&stopped);
        checked(&stopped)?;
        if !self.has_content() {
            return self.run(catalog, Some(index), options, emit);
        }
        options.reject_name_options()?;
        let pinned = content.pinned;
        let live = pinned.live().len();
        let uncovered = pinned.uncovered().len();
        if options
            .uncovered_limit
            .is_some_and(|bound| uncovered > bound)
        {
            return Err(RunError::IndexIncomplete { uncovered, live });
        }
        let atoms = self.estimate_atoms(pinned, &stopped)?;

        let plan = self.plan_from_estimates(catalog, index, pinned, &atoms, &stopped)?;
        let bounds = plan.root;
        if options.uncovered_limit.is_some() && bounds.maybe > u64::from(live) / 4 {
            return Err(RunError::ScanRequired {
                maybe: bounds.maybe,
                live,
            });
        }

        let driver = self.content_driver(catalog, index, &atoms, live)?;
        let side = if driver.is_some() {
            Side::Content
        } else {
            Side::Names
        };

        let read_atoms = self.read_atoms(pinned, &stopped, &plan.greps)?;
        let (ids, docs) = match driver {
            Some(tree) => {
                let top = pinned
                    .top(compile(tree, &read_atoms, pinned, &stopped).map_err(RunError::Index)?);
                content_candidates(top, content.docs, checked_cursors, &mut advance, &stopped)?
            }
            None => self.name_candidates(catalog, index, &stopped)?,
        };
        let width = read_atoms.len();
        let table = probe(
            &read_atoms,
            &docs,
            pinned,
            checked_cursors,
            &mut advance,
            &stopped,
        )?;

        let mut report = ContentReport {
            driver: side,
            bounds,
            plan,
            snapshot_maybe: 0,
            snapshot_possible: 0,
            verification_time: Duration::ZERO,
            regex_time: Duration::ZERO,
            atoms: atoms
                .iter()
                .map(|&(estimate, certainty, _)| AtomReport {
                    estimate,
                    certainty,
                })
                .collect(),
            uncovered,
            live,
            documents: docs.len() as u64,
            verified: 0,
            changed: 0,
            matching: MatchStats::default(),
            threads: 1,
            pairs: PairReport::default(),
        };
        let probed = Probed {
            ids: &ids,
            names: content.docs,
            docs: &docs,
            table: &table,
            width,
        };
        let (mut stats, tally) = self.verify_rows(catalog, &probed, readers, options, emit)?;
        report.count(tally);
        report.pairs = PairReport::of(&read_atoms);
        stats.content = Some(report);
        Ok(stats)
    }

    /// Each content atom's estimate: documents, certainty and the cost of
    /// reading its postings.
    fn estimate_atoms(
        &self,
        pinned: &Pinned<'_>,
        stopped: &dyn Fn() -> bool,
    ) -> Result<Vec<(u64, Certainty, u64)>, RunError> {
        self.atoms
            .iter()
            .map(|text| {
                if stopped() {
                    return Err(ferret_index::ReadError::Cancelled);
                }
                text.estimate(pinned, stopped)
            })
            .collect::<Result<Vec<_>, _>>()
            .map_err(RunError::Index)
    }

    /// Reads each content atom's postings, each grep atom as `greps` planned
    /// it.
    fn read_atoms(
        &self,
        pinned: &Pinned<'_>,
        stopped: &dyn Fn() -> bool,
        greps: &[crate::GrepReport],
    ) -> Result<Vec<ReadAtom>, RunError> {
        let mut grep_plans = greps.iter();
        self.atoms
            .iter()
            .map(|atom| {
                let grep_plan = if matches!(atom, crate::ContentAtom::Grep(_)) {
                    grep_plans.next()
                } else {
                    None
                };
                atom.read(pinned, stopped, grep_plan)
            })
            .collect::<Result<Vec<_>, _>>()
            .map_err(RunError::Index)
    }

    /// The content side's driving tree: the cheapest content conjunct that
    /// no document-less row holds, when its rows undercut the name side's.
    fn content_driver(
        &self,
        catalog: &Catalog,
        index: &NameIndex,
        atoms: &[(u64, Certainty, u64)],
        live: u32,
    ) -> Result<Option<&Node<Test>>, RunError> {
        let driver = self
            .residual
            .iter()
            .filter(|tree| tree.is_content() && !tree.holds_without_document())
            .map(|tree| (tree, estimate(tree, atoms, u64::from(live))))
            .min_by_key(|&(_, estimate)| estimate);
        let Some((tree, estimate)) = driver else {
            return Ok(None);
        };
        let rows = estimate.saturating_mul(INODES_PER_DOC.0) / INODES_PER_DOC.1;
        Ok((rows <= self.name_estimate(catalog, index)?).then_some(tree))
    }

    /// The name side's candidates: rows and their documents, sorted
    /// and deduplicated.
    fn name_candidates(
        &self,
        catalog: &Catalog,
        index: &NameIndex,
        stopped: &dyn Fn() -> bool,
    ) -> Result<(Vec<NameId>, Vec<u32>), RunError> {
        let (mut ids, mut docs) = (Vec::new(), Vec::new());
        self.s1_indexed(catalog, index, None, None, stopped, |row| {
            ids.push(row.name);
            if let Some(doc) = catalog.doc(row.inode) {
                docs.push(doc.0);
            }
            ControlFlow::Continue(())
        })?;
        checked(stopped)?;
        docs.sort_unstable();
        checked(stopped)?;
        docs.dedup();
        checked(stopped)?;
        Ok((ids, docs))
    }

    /// The name side's row estimate: the name index's count for a name test,
    /// else every name.
    fn name_estimate(&self, catalog: &Catalog, index: &NameIndex) -> Result<u64, RunError> {
        if self.names.is_empty() && self.driver.is_none() {
            return Ok(u64::from(catalog.name_count()));
        }
        let selection = self
            .name_selection(catalog, index, None)
            .map_err(RunError::Stale)?;
        Ok(selection.estimate.hits)
    }

    /// Every residual conjunct, ANDed.
    pub(crate) fn eval_residual(&self, leaf: &mut impl FnMut(&Test) -> Truth) -> Truth {
        let mut result = Truth::Yes;
        for tree in &self.residual {
            match tree.eval(leaf) {
                Truth::No => return Truth::No,
                Truth::Maybe => result = Truth::Maybe,
                Truth::Yes => {}
            }
        }
        result
    }

    /// A name or metadata test on one row. A content atom is the caller's.
    pub(crate) fn test_row(&self, catalog: &Catalog, row: &Row<'_>, test: &Test) -> Truth {
        match test {
            Test::Name(t) => catalog.name(row.name).bytes.with(|b| t.matches(b)).into(),
            Test::Path(t) => t.matches(row.path).into(),
            Test::Meta(t) => self.meta_holds(catalog, row.inode, t).into(),
            Test::Content(_) => Truth::Maybe,
        }
    }

    /// Whether inode `id` passes one metadata test; its sections must be
    /// loaded.
    pub(crate) fn meta_holds(
        &self,
        catalog: &Catalog,
        id: ferret_catalog::InoId,
        test: &MetaTest,
    ) -> bool {
        match *test {
            MetaTest::Size(cmp, n) => cmp.holds(catalog.size(id), n),
            MetaTest::Age(cmp, secs) => self.age_holds(cmp, secs, catalog.mtime(id)),
            MetaTest::Type(kind) => catalog.kind(id) == kind,
        }
    }

    /// Whether a file modified at `mtime` is `cmp` `secs` old. Widened: mtime
    /// is whatever the file holds, and a corrupt or far-future value must not
    /// overflow.
    pub(crate) fn age_holds(&self, cmp: Cmp, secs: i64, mtime: i64) -> bool {
        cmp.holds(i128::from(self.now) - i128::from(mtime), i128::from(secs))
    }
}

/// The content side's candidates: the driving cursor's documents, and their
/// names sorted.
fn content_candidates(
    mut top: Cursor<'_>,
    names: &DocNames,
    cancellable: bool,
    advance: &mut Advance<'_>,
    stopped: &dyn Fn() -> bool,
) -> Result<(Vec<NameId>, Vec<u32>), RunError> {
    let (mut ids, mut docs) = (Vec::new(), Vec::new());
    let mut target = 0;
    loop {
        checked(stopped)?;
        let next = if cancellable {
            top.next_geq_until(target, advance)
                .map_err(RunError::Index)?
        } else {
            top.next_geq(target)
        };
        let Some((doc, _)) = next else {
            break;
        };
        docs.push(doc);
        for chunk in names.names(doc).chunks(1024) {
            checked(stopped)?;
            ids.extend_from_slice(chunk);
        }
        let Some(next) = doc.checked_add(1) else {
            break;
        };
        target = next;
    }
    // A probe that failed admitted its candidates; the query still fails.
    if let Some(error) = top.take_error() {
        return Err(RunError::Index(error));
    }
    checked(stopped)?;
    ids.sort_unstable();
    checked(stopped)?;
    Ok((ids, docs))
}

/// Each atom's certainty on each document, probed in DocId order:
/// `table[j * width + i]` is atom `i` on `docs[j]`.
fn probe(
    atoms: &[ReadAtom],
    docs: &[u32],
    pinned: &Pinned<'_>,
    cancellable: bool,
    advance: &mut Advance<'_>,
    stopped: &dyn Fn() -> bool,
) -> Result<Vec<Option<Certainty>>, RunError> {
    let width = atoms.len();
    checked(stopped)?;
    let cells = docs.len() * width;
    let mut table = Vec::new();
    while table.len() < cells {
        checked(stopped)?;
        table.resize((table.len() + 4096).min(cells), None);
    }
    for (i, atom) in atoms.iter().enumerate() {
        checked(stopped)?;
        let mut cursor = atom.cursor(pinned, stopped).map_err(RunError::Index)?;
        for (j, &doc) in docs.iter().enumerate() {
            checked(stopped)?;
            let next = if cancellable {
                cursor
                    .next_geq_until(doc, advance)
                    .map_err(RunError::Index)?
            } else {
                cursor.next_geq(doc)
            };
            table[j * width + i] = match next {
                Some((found, certainty)) if found == doc => Some(certainty),
                _ => None,
            };
        }
        if let Some(error) = cursor.take_error() {
            return Err(RunError::Index(error));
        }
    }
    Ok(table)
}

/// `Cancelled` once `stopped` holds.
fn checked(stopped: &dyn Fn() -> bool) -> Result<(), RunError> {
    if stopped() {
        Err(RunError::Index(ferret_index::ReadError::Cancelled))
    } else {
        Ok(())
    }
}

/// An upper bound on the documents a content-only tree can yield, from the
/// atoms' estimates: an AND by its smallest positive child, an OR by its
/// sum, a NOT by every live document.
fn estimate(tree: &Node<Test>, atoms: &[(u64, Certainty, u64)], live: u64) -> u64 {
    match tree {
        Node::Leaf(Test::Content(i)) => atoms[*i].0,
        Node::Leaf(_) | Node::Not(_) => live,
        Node::And(all) => all
            .iter()
            .filter(|n| !matches!(n, Node::Not(_)))
            .map(|n| estimate(n, atoms, live))
            .min()
            .unwrap_or(live),
        Node::Or(any) => any
            .iter()
            .map(|n| estimate(n, atoms, live))
            .fold(0, u64::saturating_add),
    }
}

/// A content-only tree's cursor: AND's positive children leapfrog, its
/// negated ones subtract (`AndNot`), and a NOT with nothing positive beside
/// it subtracts from the live set.
fn compile<'a>(
    tree: &Node<Test>,
    atoms: &'a [ReadAtom],
    pinned: &'a Pinned<'_>,
    stopped: &dyn Fn() -> bool,
) -> Result<Cursor<'a>, ferret_index::ReadError> {
    if stopped() {
        return Err(ferret_index::ReadError::Cancelled);
    }
    Ok(match tree {
        Node::Leaf(Test::Content(i)) => atoms[*i].cursor(pinned, stopped)?,
        // A driving tree is content-only; a name test never gets here.
        Node::Leaf(_) => Cursor::bits(pinned.live(), Certainty::Maybe),
        Node::And(all) => {
            let (negated, positive): (Vec<_>, Vec<_>) =
                all.iter().partition(|n| matches!(n, Node::Not(_)));
            let cursor = if positive.is_empty() {
                Cursor::bits(pinned.live(), Certainty::Yes)
            } else {
                Cursor::and(
                    positive
                        .iter()
                        .map(|n| compile(n, atoms, pinned, stopped))
                        .collect::<Result<_, _>>()?,
                )
            };
            // Sibling exclusions add two layers (union and subtraction),
            // irrespective of width. Traversal, cost and Drop therefore stay
            // bounded by the parser's AST depth, not its number of siblings.
            let exclusions = negated
                .into_iter()
                .filter_map(|node| match node {
                    Node::Not(inner) => Some(compile(inner, atoms, pinned, stopped)),
                    _ => None,
                })
                .collect::<Result<Vec<_>, _>>()?;
            Cursor::and_not(
                cursor,
                Cursor::or(exclusions, pinned.live().bound(), stopped)?,
            )
        }
        Node::Or(any) => Cursor::or(
            any.iter()
                .map(|n| compile(n, atoms, pinned, stopped))
                .collect::<Result<_, _>>()?,
            pinned.live().bound(),
            stopped,
        )?,
        Node::Not(inner) => pinned.not(compile(inner, atoms, pinned, stopped)?),
    })
}
