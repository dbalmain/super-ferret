//! The candidate seam (D6): how a query
//! asks the index for documents without seeing any structure's format.
//!
//! An [`Atom`] is a byte string at the index level. A [`Source`] is one
//! structure of a pinned view; [`Source::read`] answers an atom with
//! [`Candidates`], read and owned, whose [`Estimate`] the planner orders by
//! and whose [`Cursor`]s and [`Probe`]s borrow them. [`Pinned`] adds the two
//! bitmaps every query needs, live and uncovered, and the arms that apply
//! them.
//!
//! A new structure is a `Source` variant, a `Candidates` variant and their
//! arms; the planner does not change.

use crate::cursor::{Certainty, Cursor, Or, PairProbe, Probe};
use crate::live::DocSet;
use crate::pair::PairKeys;
use crate::postings;
use crate::segment::ReadError;
use crate::store::View;

/// One content atom at the index level: byte strings, never paths.
/// Query-level atoms (a phrase, a regex) compile into trees of these.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Atom<'q> {
    /// One ferret-text token, normalised and capped (`ferret_text::cap`).
    Term(&'q [u8]),
    /// Three raw bytes, answered by trigram postings.
    Trigram([u8; 3]),
    /// A phrase's adjacent-unit pair keys (`ferret_text::phrase_keys`),
    /// answered by per-document pair filters, which can only rule out.
    Pairs(&'q [u64]),
}

/// What a source's answer for an atom costs, for ordering.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Estimate {
    /// Upper bound on documents the cursor yields (Lucene's `cost()`).
    pub docs: u64,
    /// Whether the answer can enumerate its documents. A per-document
    /// filter cannot; it can only be probed.
    pub enumerable: bool,
    /// Bytes read to answer it.
    pub bytes: u64,
}

/// One structure of a pinned index view.
#[derive(Clone, Copy, Debug)]
pub enum Source<'v> {
    /// Term postings over one manifest's segments.
    Postings(&'v View),
    /// ASCII-folded raw-byte trigram postings over the paired files.
    Trigrams(&'v View),
    /// Per-document pair filters over the same segments: probed, never
    /// enumerated.
    Pairs(&'v View),
}

impl Source<'_> {
    /// What reading `atom` would yield, from the dictionaries alone: one
    /// block per segment, and never a postings list, so a planner can
    /// order atoms and choose its driver before it reads any list. `None`
    /// when this source does not answer atoms of that kind.
    /// Checks cancellation between dictionary reads.
    pub fn estimate(
        &self,
        atom: &Atom,
        stopped: &dyn Fn() -> bool,
    ) -> Result<Option<Estimate>, ReadError> {
        if stopped() {
            return Err(ReadError::Cancelled);
        }
        match (self, atom) {
            (Self::Postings(view), Atom::Term(term)) => {
                let mut docs = 0;
                for segment in view.segments() {
                    if stopped() {
                        return Err(ReadError::Cancelled);
                    }
                    if let Some(entry) = segment.entry(term)? {
                        docs += u64::from(entry.df);
                    }
                }
                Ok(Some(Estimate {
                    docs,
                    enumerable: true,
                    bytes: 0,
                }))
            }
            (Self::Trigrams(view), Atom::Trigram(key)) => {
                let mut docs = 0;
                for segment in view.trigrams() {
                    if stopped() {
                        return Err(ReadError::Cancelled);
                    }
                    if let Some(entry) = segment.entry(key)? {
                        docs += u64::from(entry.df);
                    }
                }
                Ok(Some(Estimate {
                    docs,
                    enumerable: true,
                    bytes: 0,
                }))
            }
            (Self::Pairs(view), Atom::Pairs(_)) => Ok(Some(Estimate {
                docs: view
                    .manifest()
                    .segments
                    .iter()
                    .map(|s| u64::from(s.docs))
                    .sum(),
                enumerable: false,
                bytes: 0,
            })),
            _ => Ok(None),
        }
    }

    /// The source's answer for `atom`, read now; `None` when this source
    /// does not answer atoms of that kind.
    /// Checks cancellation between segment reads.
    pub fn read(
        &self,
        atom: &Atom,
        stopped: &dyn Fn() -> bool,
    ) -> Result<Option<Candidates>, ReadError> {
        if stopped() {
            return Err(ReadError::Cancelled);
        }
        match (self, atom) {
            (Self::Postings(view), Atom::Term(term)) => {
                let segments = view.segments().iter().map(|s| &**s);
                Ok(Some(Candidates::Postings(postings::Term::read(
                    segments, term, stopped,
                )?)))
            }
            (Self::Trigrams(view), Atom::Trigram(key)) => Ok(Some(Candidates::Postings(
                postings::Term::read(view.trigrams().iter().map(|s| &**s), key, stopped)?,
            ))),
            (Self::Pairs(view), Atom::Pairs(keys)) => {
                Ok(Some(Candidates::Pairs(PairKeys::new(view, keys))))
            }
            _ => Ok(None),
        }
    }
}

/// A source's answer for one atom, owned by the query; cursors borrow it.
#[derive(Debug)]
pub enum Candidates {
    Postings(postings::Term),
    Pairs(PairKeys),
}

impl Candidates {
    pub fn estimate(&self) -> Estimate {
        match self {
            Self::Postings(term) => Estimate {
                docs: term.docs(),
                enumerable: true,
                bytes: term.bytes(),
            },
            // It enumerates nothing; it is only probed.
            Self::Pairs(_) => Estimate {
                docs: 0,
                enumerable: false,
                bytes: 0,
            },
        }
    }

    /// Ascending DocIds; `None` for an answer that is not enumerable.
    pub fn cursor(&self) -> Option<Cursor<'_>> {
        match self {
            Self::Postings(term) => Some(Cursor::Postings(Box::new(term.cursor()))),
            Self::Pairs(_) => None,
        }
    }

    /// Membership by id, for an answer that is not the driver.
    pub fn probe(&self) -> Probe<'_> {
        match self {
            Self::Postings(term) => Probe::Cursor(Cursor::Postings(Box::new(term.cursor()))),
            Self::Pairs(keys) => Probe::Pairs(PairProbe::new(keys)),
        }
    }
}

/// One query's view of the index: a pinned [`View`], if there is one, and
/// the live set of the catalog view pinned with it. With no view every live
/// document is uncovered, so a query without an index is the same query
/// with nothing covered.
pub struct Pinned<'a> {
    view: Option<&'a View>,
    live: &'a DocSet,
    uncovered: DocSet,
}

impl<'a> Pinned<'a> {
    /// `live` is the catalog view's live documents; its bound is the view's
    /// `next_doc`.
    pub fn new(view: Option<&'a View>, live: &'a DocSet) -> Self {
        match Self::new_until(view, live, &|| false) {
            Some(pinned) => pinned,
            None => unreachable!("a build that is never cancelled completes"),
        }
    }

    /// As [`Pinned::new`], `None` once `stopped` answers true while the
    /// uncovered set is built (asked as [`DocSet::tail`] asks it).
    pub fn new_until(
        view: Option<&'a View>,
        live: &'a DocSet,
        stopped: &dyn Fn() -> bool,
    ) -> Option<Self> {
        let uncovered = match view {
            Some(view) => view.uncovered_set_until(live, stopped)?,
            None => live.clone(),
        };
        Some(Self {
            view,
            live,
            uncovered,
        })
    }

    /// Every structure the view holds; without a view there are no sources.
    pub fn sources(&self) -> impl Iterator<Item = Source<'a>> + use<'a> {
        self.view.into_iter().flat_map(|view| {
            [
                Source::Postings(view),
                Source::Trigrams(view),
                Source::Pairs(view),
            ]
        })
    }

    pub fn live(&self) -> &'a DocSet {
        self.live
    }

    /// Live documents the index has not tokenized: Maybe for every atom.
    pub fn uncovered(&self) -> &DocSet {
        &self.uncovered
    }

    /// One content atom's tree, with the uncovered documents added as
    /// Maybe. With full coverage the tree is returned as it is.
    pub fn atom<'c>(&'c self, tree: Cursor<'c>) -> Cursor<'c>
    where
        'a: 'c,
    {
        if self.uncovered.is_empty() {
            return tree;
        }
        let uncovered = Cursor::bits(&self.uncovered, Certainty::Maybe);
        match tree {
            Cursor::Empty => uncovered,
            // Not `Cursor::or`: the uncovered set is already a bitmap, and a
            // first build's would otherwise materialise every atom.
            tree => Cursor::Or(Or::new(vec![tree, uncovered])),
        }
    }

    /// Live documents for which `negated` is not Yes: a NOT with nothing
    /// enumerable beside it.
    pub fn not<'c>(&'c self, negated: Cursor<'c>) -> Cursor<'c>
    where
        'a: 'c,
    {
        Cursor::and_not(Cursor::bits(self.live, Certainty::Yes), negated)
    }

    /// The query's whole content tree, restricted to live documents. Applied
    /// once, at the top, rather than per atom.
    pub fn top<'c>(&'c self, tree: Cursor<'c>) -> Cursor<'c>
    where
        'a: 'c,
    {
        Cursor::filter(tree, Probe::Cursor(Cursor::bits(self.live, Certainty::Yes)))
    }
}
