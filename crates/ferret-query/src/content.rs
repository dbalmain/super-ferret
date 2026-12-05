//! Content atoms over the index's candidate seam: [`TextAtom`] compiles a
//! `text:ARG` into a cursor tree.
//!
//! The meaning is [`ferret_verify::Text`]'s, which also verifies; this
//! module only says which index answers can stand for it:
//!
//! ```text
//! one token, no parts     term(whole)                                    Yes
//! one run with parts      Or(term(whole) Yes, Maybe(And(term(part)…)))
//! several runs            Maybe(And(term(unit)…))
//! holds a base64-like run the trigram screen of its units                Maybe
//! ```
//!
//! Where the index has pair filters (`Source::Pairs`), the units arm is
//! probed against them, and only that arm (docs/PAIRFILTER.md):
//!
//! ```text
//! one run with parts      Or(term(whole), Filter(Maybe(And(parts…)), pairs))
//! several runs            Filter(Maybe(And(units…)), pairs)
//! ```
//!
//! A document holding the whole token need not hold its parts' pair, so
//! the whole-token arm stays outside; an absent filter keeps a candidate.
//!
//! The last row handles the token policy (D65): the term
//! index leaves out every token of a base64-like run, so an argument holding
//! one ([`answered_by_trigrams`], the indexer's own detector run on the
//! argument) is screened by trigrams instead, as a `grep:` literal is, and
//! verified by the same [`Text`] matcher. Without a trigram source every
//! live document is a candidate, as for `grep:`.
//!
//! A term is looked up capped (`ferret_text::cap`) and is Yes only when no
//! longer token could share its cap (`ferret_text::exact_under_cap`), and
//! never under `case:text:`, which postings cannot see. Every tree then
//! gains the uncovered documents as Maybe ([`Pinned::atom`]).
//!
//! Reading and building are two steps because cursors borrow what was read:
//! [`TextAtom::read`] does the I/O, [`TextAtom::cursor`] none.

use crate::grep::plan_trigrams;
use crate::{GrepAtom, GrepReport};
use ferret_index::pair::PairKeys;
use ferret_index::{Atom, Candidates, Certainty, Cursor, Pinned, Probe, ReadError};
use ferret_text::{cap, exact_under_cap, has_base64_run, phrase_keys};

use ferret_verify::{Grep, Text, TextMatcher, Trigrams};

/// Dictionary-only estimate for one content atom, carrying any trigram plan
/// already ranked so planning and reading do not rank a second time.
pub(crate) struct AtomEstimate {
    pub(crate) possible: u64,
    pub(crate) certainty: Certainty,
    pub(crate) maybe: u64,
    pub(crate) plan: Option<GrepReport>,
}

/// A `text:ARG` atom with every term it needs read from the index.
#[derive(Debug)]
pub(crate) struct TextAtom {
    text: Text,
    /// The whole token's answer, when the argument is one run. `None`
    /// inside: no source answers terms.
    whole: Option<Option<Candidates>>,
    /// The distinct units' answers, when there are several.
    units: Vec<Option<Candidates>>,
    /// The pair filters' answer for the units' adjacent pairs, probed
    /// against the units arm; `None` without the arm or a pair source.
    pairs: Option<Candidates>,
    /// The trigram screen, which replaces the terms when
    /// [`answered_by_trigrams`].
    screen: Option<GrepAtom>,
}

/// Whether the term index cannot answer `text`: its argument holds a
/// base64-like run, whose tokens the indexer leaves out
/// ([`ferret_text::tokenize_terms`]). The same detector decides both.
pub(crate) fn answered_by_trigrams(text: &Text) -> bool {
    has_base64_run(text.arg())
}

impl TextAtom {
    /// Reads the atom's terms from the first of `pinned`'s sources that
    /// answers terms, reusing `selected` for a trigram-screened atom when
    /// already ranked. Checks cancellation at every term and segment.
    pub(crate) fn read(
        text: Text,
        pinned: &Pinned<'_>,
        stopped: &dyn Fn() -> bool,
        selected: Option<&Trigrams>,
    ) -> Result<Self, ReadError> {
        if stopped() {
            return Err(ReadError::Cancelled);
        }
        if answered_by_trigrams(&text) {
            let screen = match selected {
                Some(tree) => GrepAtom::read_selected(tree, pinned, stopped)?,
                None => {
                    let (_, report) = plan_trigrams(&text.trigrams(), pinned, stopped)?;
                    GrepAtom::read_selected(&report.selected, pinned, stopped)?
                }
            };
            return Ok(Self {
                text,
                whole: None,
                units: Vec::new(),
                pairs: None,
                screen: Some(screen),
            });
        }
        let lookup = |term: &[u8]| -> Result<Option<Candidates>, ReadError> {
            for source in pinned.sources() {
                if let Some(found) = source.read(&Atom::Term(cap(term)), stopped)? {
                    return Ok(Some(found));
                }
            }
            Ok(None)
        };
        let whole = text.whole().map(lookup).transpose()?;
        // One token with no parts: its only unit is the whole token.
        let term_only = text.units().len() == 1 && text.units().next() == text.whole();
        let mut distinct: Vec<&[u8]> = text.units().collect();
        distinct.sort_unstable();
        distinct.dedup();
        let units = if term_only {
            Vec::new()
        } else {
            distinct.into_iter().map(lookup).collect::<Result<_, _>>()?
        };
        let mut pairs = None;
        if !units.is_empty() {
            // The verifier's own lowercase units, keyed as the indexer keys
            // a document's: one shared cap, hash and pairing.
            let keys: Vec<u64> = phrase_keys(text.units()).collect();
            for source in pinned.sources() {
                if let Some(found) = source.read(&Atom::Pairs(&keys), stopped)? {
                    pairs = Some(found);
                    break;
                }
            }
        }
        Ok(Self {
            text,
            whole,
            units,
            pairs,
            screen: None,
        })
    }

    /// The documents [`TextAtom::cursor`] may yield, uncovered ones
    /// included, whether every one it yields from the index is Yes, and
    /// how many may need verification: read from the dictionaries alone,
    /// never a postings list, so that the planner can choose before it
    /// reads one. Dead documents count; it is an upper bound. Checks
    /// cancellation for every unit and segment.
    pub(crate) fn bounds(
        text: &Text,
        pinned: &Pinned<'_>,
        stopped: &dyn Fn() -> bool,
    ) -> Result<AtomEstimate, ReadError> {
        if stopped() {
            return Err(ReadError::Cancelled);
        }
        if answered_by_trigrams(text) {
            let (possible, report) = plan_trigrams(&text.trigrams(), pinned, stopped)?;
            return Ok(AtomEstimate {
                possible,
                certainty: Certainty::Maybe,
                maybe: possible,
                plan: Some(report),
            });
        }
        let mut sources_exact = true;
        let mut missing = 0;
        let mut df = |term: &[u8]| -> Result<u64, ReadError> {
            if stopped() {
                return Err(ReadError::Cancelled);
            }
            for source in pinned.sources() {
                if let Some(found) = source.estimate(&Atom::Term(cap(term)), stopped)? {
                    return Ok(found.docs);
                }
            }
            missing += u64::from(pinned.live().len());
            sources_exact = false;
            Ok(u64::from(pinned.live().len()))
        };
        let whole = text.whole().map(&mut df).transpose()?;
        let term_only = text.units().len() == 1 && text.units().next() == text.whole();
        let units = if term_only {
            None
        } else {
            let mut least = None;
            for unit in text.units() {
                let n = df(unit)?;
                least = Some(least.map_or(n, |m: u64| m.min(n)));
            }
            least
        };
        let docs = whole.unwrap_or(0) + units.unwrap_or(0);
        let exact = sources_exact
            && term_only
            && pinned.sources().next().is_some()
            && text
                .whole()
                .is_some_and(|w| !text.is_case_sensitive() && exact_under_cap(w));
        let certainty = if exact {
            Certainty::Yes
        } else {
            Certainty::Maybe
        };
        let possible = docs.saturating_add(u64::from(pinned.uncovered().len()));
        let maybe = if term_only
            && text
                .whole()
                .is_some_and(|w| !text.is_case_sensitive() && exact_under_cap(w))
        {
            missing + u64::from(pinned.uncovered().len())
        } else {
            possible
        };
        Ok(AtomEstimate {
            possible,
            certainty,
            maybe,
            plan: None,
        })
    }

    /// The atom's cursor tree over `pinned`, uncovered documents included
    /// as Maybe. Liveness is not applied: the planner filters the whole
    /// content tree once ([`Pinned::top`]).
    /// Checks cancellation during union materialisation.
    pub fn cursor<'a>(
        &'a self,
        pinned: &'a Pinned<'_>,
        stopped: &dyn Fn() -> bool,
    ) -> Result<Cursor<'a>, ReadError> {
        if stopped() {
            return Err(ReadError::Cancelled);
        }
        if let Some(screen) = &self.screen {
            return screen.cursor(pinned, stopped);
        }
        // A term no source answers could hold anywhere.
        let term = |found: &'a Option<Candidates>| match found.as_ref().and_then(Candidates::cursor)
        {
            Some(cursor) => cursor,
            None => Cursor::bits(pinned.live(), Certainty::Maybe),
        };
        let exact = |whole: &[u8]| !self.text.is_case_sensitive() && exact_under_cap(whole);
        let whole = match (&self.whole, self.text.whole()) {
            (Some(found), Some(token)) => Some(if exact(token) {
                term(found)
            } else {
                Cursor::maybe(term(found))
            }),
            _ => None,
        };
        let units = (!self.units.is_empty())
            .then(|| Cursor::maybe(Cursor::and(self.units.iter().map(term).collect())));
        let pairs = self.pairs.as_ref().map(Candidates::probe);
        let tree = phrase_cursor(whole, units, pairs, pinned.live().bound(), stopped)?;
        Ok(pinned.atom(tree))
    }
}

/// The phrase planner's whole-token alternative stays outside its pair probe,
/// which filters only the units arm. Uncovered candidates join through
/// `Pinned::atom` after this composition, so they cannot be rejected by it.
pub(crate) fn phrase_cursor<'a>(
    whole: Option<Cursor<'a>>,
    units: Option<Cursor<'a>>,
    pairs: Option<Probe<'a>>,
    bound: u32,
    stopped: &dyn Fn() -> bool,
) -> Result<Cursor<'a>, ReadError> {
    let Some(units) = units else {
        return Ok(whole.unwrap_or(Cursor::Empty));
    };
    let units = match pairs {
        Some(probe) => Cursor::filter(units, probe),
        None => units,
    };
    match whole {
        Some(whole) => Cursor::or(vec![whole, units], bound, stopped),
        None => Ok(units),
    }
}

/// A compiled content predicate. The verifier owns each predicate's meaning.
#[derive(Clone, Debug)]
pub(crate) enum ContentAtom {
    Text(Text),
    Grep(Grep),
}

impl ContentAtom {
    pub(crate) fn estimate(
        &self,
        pinned: &Pinned<'_>,
        stopped: &dyn Fn() -> bool,
    ) -> Result<AtomEstimate, ReadError> {
        match self {
            Self::Text(text) => TextAtom::bounds(text, pinned, stopped),
            Self::Grep(grep) => {
                let (possible, report) = plan_trigrams(grep.planning_trigrams(), pinned, stopped)?;
                Ok(AtomEstimate {
                    possible,
                    certainty: Certainty::Maybe,
                    maybe: possible,
                    plan: Some(report),
                })
            }
        }
    }

    pub(crate) fn read(
        &self,
        pinned: &Pinned<'_>,
        stopped: &dyn Fn() -> bool,
        selected: Option<&Trigrams>,
    ) -> Result<ReadAtom, ReadError> {
        match self {
            Self::Text(text) => TextAtom::read(text.clone(), pinned, stopped, selected)
                .map(|atom| ReadAtom::Text(Box::new(atom))),
            Self::Grep(grep) => match selected {
                Some(tree) => GrepAtom::read_selected(tree, pinned, stopped).map(ReadAtom::Grep),
                None => GrepAtom::read(grep.clone(), pinned, stopped).map(ReadAtom::Grep),
            },
        }
    }

    pub(crate) fn find(&self, matcher: &mut TextMatcher, bytes: &[u8]) -> Option<usize> {
        match self {
            Self::Text(text) => matcher.find(text, bytes).map(|span| span.start),
            Self::Grep(grep) => grep.find(bytes).map(|span| span.start),
        }
    }
}

pub(crate) enum ReadAtom {
    Text(Box<TextAtom>),
    Grep(GrepAtom),
}

impl ReadAtom {
    pub(crate) fn cursor<'a>(
        &'a self,
        pinned: &'a Pinned<'_>,
        stopped: &dyn Fn() -> bool,
    ) -> Result<Cursor<'a>, ReadError> {
        match self {
            Self::Text(atom) => atom.cursor(pinned, stopped),
            Self::Grep(atom) => atom.cursor(pinned, stopped),
        }
    }

    /// The phrase's pair probe, for a text atom with several units over a
    /// view with pair files' source.
    pub(crate) fn pair_keys(&self) -> Option<&PairKeys> {
        match self {
            Self::Text(atom) => match &atom.pairs {
                Some(Candidates::Pairs(keys)) => Some(keys),
                _ => None,
            },
            Self::Grep(_) => None,
        }
    }
}
