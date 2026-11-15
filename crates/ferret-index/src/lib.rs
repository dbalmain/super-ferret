//! Index structures over document ids: postings, filters, trigram
//! structures — each a source of *candidate* documents for a query atom,
//! with an exactness flag and a cost estimate (DECISIONS.md D6).
//!
//! Knows doc ids and byte strings, never documents' files, paths or inodes,
//! so it stays reusable outside desktop search. The only files it opens are
//! its own: segments and the manifest, in a directory the host names. The
//! planner sees these structures only through the candidate-source interface,
//! never their formats.
//!
//! An immutable [`segment`] holds term postings over a contiguous DocId range.
//! A DocId here is a plain `u32`, the catalog's `DocId.0`.

//!
//! Segments form an index that follows the catalog: [`store`]'s
//! [`IndexWriter`] appends segments by DocId range under a [`manifest`],
//! with liveness supplied by the host as a [`live::DocSet`], and merges
//! adjacent segments by size level.
//!
//! The read side comprises [`candidate`]'s seam ([`Atom`], [`Source`],
//! [`Candidates`], [`Pinned`]), [`postings`]' term cursor across segments,
//! and [`cursor`]'s certainty algebra.

pub mod candidate;
pub mod cursor;
mod extract;
pub mod live;
pub mod manifest;
pub mod merge;
pub mod pair;
pub mod postings;
mod regular;
pub mod segment;
pub mod store;

pub use candidate::{Atom, Candidates, Estimate, Pinned, Source};
pub use cursor::{Advance, Certainty, Cursor, Probe};
pub use live::DocSet;
pub use manifest::{Manifest, SegmentEntry};
pub use segment::ReadError;
pub use store::{
    BUFFER, Budget, CatalogView, Error, Fault, Followed, IndexWriter, MergePlan, Merged, Reader,
    Stopped, View,
};
