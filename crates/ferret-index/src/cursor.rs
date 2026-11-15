//! [`Cursor`] and [`Probe`]: ascending DocIds, each with a [`Certainty`],
//! and the AND / OR / NOT algebra over them.
//!
//! The composite arms combine certainties under Kleene's three-valued
//! logic, with `Maybe < Yes` and absence as No:
//!
//! ```text
//! And      every child yields d          min of the children's: Yes∧Maybe = Maybe
//! Or       some child yields d           max of those that do:  Yes∨Maybe = Yes
//! AndNot   a yields d, b is not Yes      a's when b says No; Maybe when b says Maybe
//!                                         (NOT Yes = No, NOT Maybe = Maybe)
//! Filter   a yields d, p is not No       as And
//! Maybe    the child yields d            Maybe
//! ```
//!
//! Every arm keeps intpack's `next_geq` contract (Lucene's `advance`): the
//! cursor stays on the document it returned, a target at or below it
//! returns it again, and targets never decrease.

use std::borrow::Cow;

use crate::live::DocSet;
use crate::pair::PairKeys;
use crate::postings;
use crate::segment::ReadError;

/// How sure a source is that a yielded document holds the atom. Absence
/// from a cursor is No. Ordered so that AND is `min` and OR is `max`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Certainty {
    /// It may; the verifier decides.
    Maybe,
    /// It certainly does.
    Yes,
}

/// An `Or` wider than this many children is materialised into bitmaps
/// to bound the cost of merging a wide disjunction. The width is a starting
/// point, not a measured threshold.
pub const OR_WIDTH: usize = 64;

/// An `Or` whose children's summed cost exceeds `bound / OR_DENSITY` is
/// materialised into bitmaps: past that, two bitmaps of `bound` bits are
/// cheaper than merging the children on every step.
pub const OR_DENSITY: u32 = 32;

/// Cancellation shared by every internal step of a cursor tree.
pub struct Advance<'a> {
    stopped: &'a dyn Fn() -> bool,
    remaining: u32,
    halted: bool,
}

impl<'a> Advance<'a> {
    pub fn new(stopped: &'a dyn Fn() -> bool) -> Self {
        Self {
            stopped,
            remaining: 0,
            halted: false,
        }
    }

    fn step(&mut self) -> bool {
        if self.halted {
            return true;
        }
        if self.remaining == 0 {
            self.halted = (self.stopped)();
            self.remaining = 1024;
        }
        self.remaining -= 1;
        self.halted
    }
}

/// Ascending DocIds, each with a certainty.
pub enum Cursor<'a> {
    /// One term's postings, concatenated across segments: always Yes.
    /// Boxed because intpack's cursor carries a decoded 128-id block.
    Postings(Box<postings::Cursor<'a>>),
    /// A bitmap: liveness, uncovered documents, a materialised union.
    Bits(Bits<'a>),
    /// Leapfrog over the children, cheapest first; it drives.
    And(Box<[Cursor<'a>]>),
    Or(Or<'a>),
    AndNot(Box<(Cursor<'a>, Probe<'a>)>),
    Filter(Box<(Cursor<'a>, Probe<'a>)>),
    /// The child's documents, each downgraded to Maybe: a phrase's terms,
    /// which hold without the phrase necessarily holding.
    Maybe(Box<Cursor<'a>>),
    Empty,
}

impl<'a> Cursor<'a> {
    /// The members of `docs`, each with `certainty`.
    pub fn bits(docs: &'a DocSet, certainty: Certainty) -> Self {
        Self::Bits(Bits {
            docs: Cow::Borrowed(docs),
            certainty,
            floor: 0,
        })
    }

    /// Documents every child yields. An empty child makes the whole empty;
    /// so does an empty list, which has no driver: a caller that means
    /// "every document" passes the live bitmap.
    pub fn and(children: Vec<Cursor<'a>>) -> Self {
        let mut children = children;
        if children.is_empty() || children.iter().any(|c| matches!(c, Self::Empty)) {
            return Self::Empty;
        }
        if children.len() == 1 {
            return children.swap_remove(0);
        }
        children.sort_by_key(Cursor::cost);
        Self::And(children.into_boxed_slice())
    }

    /// Documents some child yields. `bound` is the view's `next_doc`, which
    /// sizes a materialised union; a document at or past it is dropped
    /// there, as it cannot be live.
    /// Checks cancellation while materialising a wide/dense union.
    pub fn or(
        children: Vec<Cursor<'a>>,
        bound: u32,
        stopped: &dyn Fn() -> bool,
    ) -> Result<Self, ReadError> {
        if stopped() {
            return Err(ReadError::Cancelled);
        }
        let mut children: Vec<_> = children
            .into_iter()
            .filter(|c| !matches!(c, Self::Empty))
            .collect();
        match children.len() {
            0 => return Ok(Self::Empty),
            1 => return Ok(children.swap_remove(0)),
            _ => {}
        }
        let cost = children
            .iter()
            .map(Cursor::cost)
            .fold(0u64, u64::saturating_add);
        if children.len() > OR_WIDTH || cost > u64::from(bound / OR_DENSITY) {
            return materialise(children, bound, stopped);
        }
        Ok(Self::Or(Or::new(children)))
    }

    /// Documents `positive` yields whose `negated` is not Yes.
    pub fn and_not(positive: Cursor<'a>, negated: Cursor<'a>) -> Self {
        match (positive, negated) {
            (Self::Empty, _) => Self::Empty,
            (positive, Self::Empty) => positive,
            (positive, negated) => Self::AndNot(Box::new((positive, Probe::Cursor(negated)))),
        }
    }

    /// Documents `driver` yields that `probe` does not rule out.
    pub fn filter(driver: Cursor<'a>, probe: Probe<'a>) -> Self {
        match driver {
            Self::Empty => Self::Empty,
            driver => Self::Filter(Box::new((driver, probe))),
        }
    }

    /// The child's documents, each as Maybe.
    pub fn maybe(child: Cursor<'a>) -> Self {
        match child {
            Self::Empty => Self::Empty,
            Self::Maybe(_) => child,
            child => Self::Maybe(Box::new(child)),
        }
    }

    /// The smallest document `>= target` at or after the current one, and
    /// its certainty.
    pub fn next_geq(&mut self, target: u32) -> Option<(u32, Certainty)> {
        self.advance(target, &mut || false)
    }

    /// Advances with cancellation every 1024 internal steps, including loops
    /// yielding no result. Reuse `advance` across candidate boundaries.
    pub fn next_geq_until(
        &mut self,
        target: u32,
        advance: &mut Advance<'_>,
    ) -> Result<Option<(u32, Certainty)>, ReadError> {
        let found = self.advance(target, &mut || advance.step());
        if advance.halted {
            Err(ReadError::Cancelled)
        } else {
            Ok(found)
        }
    }

    // The unchecked caller specialises the no-op checkpoint away; checked
    // recursion shares one budget across every child and loop iteration.
    fn advance(
        &mut self,
        target: u32,
        checkpoint: &mut impl FnMut() -> bool,
    ) -> Option<(u32, Certainty)> {
        if checkpoint() {
            return None;
        }
        match self {
            Self::Postings(cursor) => cursor.next_geq_certainty_with(target, checkpoint),
            Self::Bits(bits) => bits.next_geq(target, checkpoint),
            Self::And(children) => leapfrog(children, target, checkpoint),
            Self::Or(or) => or.next_geq(target, checkpoint),
            Self::AndNot(pair) => {
                let (positive, negated) = &mut **pair;
                let mut target = target;
                loop {
                    if checkpoint() {
                        return None;
                    }
                    let (doc, certainty) = positive.advance(target, checkpoint)?;
                    match negated.test_with(doc, checkpoint) {
                        None => return Some((doc, certainty)),
                        Some(Certainty::Maybe) => return Some((doc, Certainty::Maybe)),
                        Some(Certainty::Yes) => target = doc.checked_add(1)?,
                    }
                }
            }
            Self::Filter(pair) => {
                let (driver, probe) = &mut **pair;
                let mut target = target;
                loop {
                    if checkpoint() {
                        return None;
                    }
                    let (doc, certainty) = driver.advance(target, checkpoint)?;
                    match probe.test_with(doc, checkpoint) {
                        Some(other) => return Some((doc, certainty.min(other))),
                        None => target = doc.checked_add(1)?,
                    }
                }
            }
            Self::Maybe(child) => child
                .advance(target, checkpoint)
                .map(|(doc, _)| (doc, Certainty::Maybe)),
            Self::Empty => None,
        }
    }

    /// An upper bound on the documents the cursor yields (Lucene's
    /// `cost()`), for ordering an And's children and sizing an Or.
    pub fn cost(&self) -> u64 {
        match self {
            Self::Postings(cursor) => cursor.cost(),
            Self::Bits(bits) => u64::from(bits.docs.len()),
            Self::And(children) => children.iter().map(Cursor::cost).min().unwrap_or(0),
            Self::Or(or) => or
                .children
                .iter()
                .map(Cursor::cost)
                .fold(0, u64::saturating_add),
            Self::AndNot(pair) | Self::Filter(pair) => pair.0.cost(),
            Self::Maybe(child) => child.cost(),
            Self::Empty => 0,
        }
    }

    /// The first read error a probe in the tree held back, taken. A pair
    /// probe whose read fails admits its candidate rather than ending the
    /// walk, so a caller that never asks loses precision, never results;
    /// one that asks when its walk ends fails the query instead.
    ///
    /// Every walk of a tree that may hold a pair probe (any tree built from
    /// a `text:` atom) must take the error when it ends: today
    /// `ferret-query`'s `content_candidates` and `probe`, and
    /// `materialise` per child. Walks that take none hold no pair probe:
    /// `line_grep::candidates` and `candidates_among` (grep atoms compile
    /// trigram trees only) and `ferret-bench`'s `workload::drain` (postings).
    pub fn take_error(&mut self) -> Option<ReadError> {
        match self {
            Self::And(children) => children.iter_mut().find_map(Cursor::take_error),
            Self::Or(or) => or.children.iter_mut().find_map(Cursor::take_error),
            Self::AndNot(pair) | Self::Filter(pair) => {
                let (cursor, probe) = &mut **pair;
                cursor.take_error().or_else(|| probe.take_error())
            }
            Self::Maybe(child) => child.take_error(),
            Self::Postings(_) | Self::Bits(_) | Self::Empty => None,
        }
    }
}

/// Leapfrog: the first child drives, every other must land on its
/// document, and any that overshoots becomes the new target.
fn leapfrog(
    children: &mut [Cursor<'_>],
    target: u32,
    checkpoint: &mut impl FnMut() -> bool,
) -> Option<(u32, Certainty)> {
    let (driver, rest) = children.split_first_mut()?;
    let mut target = target;
    'driver: loop {
        if checkpoint() {
            return None;
        }
        let (doc, mut certainty) = driver.advance(target, checkpoint)?;
        for child in rest.iter_mut() {
            let (other, other_certainty) = child.advance(doc, checkpoint)?;
            if other > doc {
                target = other;
                continue 'driver;
            }
            certainty = certainty.min(other_certainty);
        }
        return Some((doc, certainty));
    }
}

/// Drains `children` into two bitmaps, Yes and Maybe, under one `Or`.
fn materialise<'a>(
    children: Vec<Cursor<'a>>,
    bound: u32,
    stopped: &dyn Fn() -> bool,
) -> Result<Cursor<'a>, ReadError> {
    let (mut yes, mut maybe) = (Vec::new(), Vec::new());
    let mut advance = Advance::new(stopped);
    for mut child in children {
        let mut target = 0;
        loop {
            if stopped() {
                return Err(ReadError::Cancelled);
            }
            let Some((doc, certainty)) = child.next_geq_until(target, &mut advance)? else {
                break;
            };
            match certainty {
                Certainty::Yes => yes.push(doc),
                Certainty::Maybe => maybe.push(doc),
            }
            let Some(next) = doc.checked_add(1) else {
                break;
            };
            target = next;
        }
        if let Some(error) = child.take_error() {
            return Err(error);
        }
    }
    let owned = |docs: Vec<u32>, certainty| {
        if stopped() {
            return Err(ReadError::Cancelled);
        }
        let docs = DocSet::new(bound, docs.into_iter().take_while(|_| !stopped()));
        if stopped() {
            return Err(ReadError::Cancelled);
        }
        Ok(Cursor::Bits(Bits {
            docs: Cow::Owned(docs),
            certainty,
            floor: 0,
        }))
    };
    Ok(Cursor::Or(Or::new(vec![
        owned(yes, Certainty::Yes)?,
        owned(maybe, Certainty::Maybe)?,
    ])))
}

/// A bitmap's members, all with one certainty.
pub struct Bits<'a> {
    docs: Cow<'a, DocSet>,
    certainty: Certainty,
    /// The document last returned: a lower target returns it again.
    floor: u32,
}

impl Bits<'_> {
    fn next_geq(
        &mut self,
        target: u32,
        checkpoint: &mut impl FnMut() -> bool,
    ) -> Option<(u32, Certainty)> {
        let doc = self
            .docs
            .next_geq_with(target.max(self.floor), checkpoint)?;
        self.floor = doc;
        Some((doc, self.certainty))
    }
}

/// A union, merged by scanning each child's current document. Wider unions
/// are materialised (see [`Cursor::or`]), so the scan is over at most
/// [`OR_WIDTH`] children.
pub struct Or<'a> {
    children: Box<[Cursor<'a>]>,
    heads: Box<[Head]>,
}

/// Where one child of an `Or` stands.
#[derive(Clone, Copy)]
enum Head {
    /// Not yet asked.
    Fresh,
    At(u32, Certainty),
    Exhausted,
}

impl<'a> Or<'a> {
    pub(crate) fn new(children: Vec<Cursor<'a>>) -> Self {
        let heads = vec![Head::Fresh; children.len()].into_boxed_slice();
        Self {
            children: children.into_boxed_slice(),
            heads,
        }
    }

    fn next_geq(
        &mut self,
        target: u32,
        checkpoint: &mut impl FnMut() -> bool,
    ) -> Option<(u32, Certainty)> {
        let mut best: Option<(u32, Certainty)> = None;
        for (child, head) in self.children.iter_mut().zip(self.heads.iter_mut()) {
            if checkpoint() {
                return None;
            }
            let behind = match *head {
                Head::Fresh => true,
                Head::At(doc, _) => doc < target,
                Head::Exhausted => false,
            };
            if behind {
                *head = child
                    .advance(target, checkpoint)
                    .map_or(Head::Exhausted, |(doc, certainty)| Head::At(doc, certainty));
            }
            if let Head::At(doc, certainty) = *head {
                best = match best {
                    Some((low, _)) if doc > low => best,
                    Some((low, other)) if doc == low => Some((low, other.max(certainty))),
                    _ => Some((doc, certainty)),
                };
            }
        }
        best
    }
}

/// Answers "is `doc` in this atom?" with No (`None`), Maybe or Yes, for
/// non-decreasing `doc`.
pub enum Probe<'a> {
    /// A cursor, probed by `next_geq`.
    Cursor(Cursor<'a>),
    /// A phrase's pair filters: No where a document's filter lacks one of
    /// the phrase's pairs, Maybe otherwise, an absent filter included
    /// (PAIRFILTER.md Rule 3). It never says Yes: only the verifier can.
    Pairs(PairProbe<'a>),
}

/// [`Probe::Pairs`]'s state: the keys, and the first read error, after
/// which every candidate is admitted unread until it is taken.
pub struct PairProbe<'a> {
    keys: &'a PairKeys,
    failed: Option<ReadError>,
}

impl<'a> PairProbe<'a> {
    pub fn new(keys: &'a PairKeys) -> Self {
        Self { keys, failed: None }
    }

    fn test(&mut self, doc: u32) -> Option<Certainty> {
        if self.failed.is_none() {
            match self.keys.admits(doc) {
                Ok(Some(false)) => return None,
                Ok(_) => {}
                Err(error) => self.failed = Some(error),
            }
        }
        Some(Certainty::Maybe)
    }
}

impl Probe<'_> {
    pub fn test(&mut self, doc: u32) -> Option<Certainty> {
        self.test_with(doc, &mut || false)
    }

    fn test_with(&mut self, doc: u32, checkpoint: &mut impl FnMut() -> bool) -> Option<Certainty> {
        match self {
            Self::Cursor(cursor) => match cursor.advance(doc, checkpoint)? {
                (found, certainty) if found == doc => Some(certainty),
                _ => None,
            },
            Self::Pairs(pairs) => pairs.test(doc),
        }
    }

    fn take_error(&mut self) -> Option<ReadError> {
        match self {
            Self::Cursor(cursor) => cursor.take_error(),
            Self::Pairs(pairs) => pairs.failed.take(),
        }
    }
}

#[cfg(test)]
mod tests;
