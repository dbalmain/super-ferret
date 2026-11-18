//! Bloom 8 over distinct adjacent-unit keys, with immutable storage beside
//! postings. Callers distinguish absent from empty; a query reaches them
//! through [`crate::Source::Pairs`] as a [`PairKeys`] probe.

pub(crate) mod storage;
use std::collections::BTreeSet;
use std::fs::File;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

pub(crate) use storage::PairFile;

use crate::segment::ReadError;
use crate::store::View;

/// A phrase's pair keys over one view's pair files: answers whether a
/// document's filter rules the phrase out. Never enumerable. It counts the
/// documents its filters answered for, which the query log records to
/// measure the filter's use (D150).
#[derive(Debug)]
pub struct PairKeys {
    /// Each segment's last DocId and its pair file, `None` when absent.
    files: Vec<(u32, Option<Arc<PairFile<File>>>)>,
    keys: Vec<u64>,
    /// Documents a filter answered for, and those it ruled out.
    probed: AtomicU64,
    ruled_out: AtomicU64,
    /// The documents counted. A query asks in ascending DocId order within
    /// a pass, but the probe table's pass can ask about a document below
    /// one the driver's pass asked about, for the first time (an OR of a
    /// conjunction the phrase is in), so only a document already here is a
    /// repeat. It holds a few bytes per document a filter answered for,
    /// beside the filter read each of those answers cost.
    counted: Mutex<BTreeSet<u32>>,
}

impl PairKeys {
    pub(crate) fn new(view: &View, keys: &[u64]) -> Self {
        let lasts = view.manifest().segments.iter().map(|s| s.last);
        Self {
            files: lasts.zip(view.pairs.iter().cloned()).collect(),
            keys: keys.to_vec(),
            probed: AtomicU64::new(0),
            ruled_out: AtomicU64::new(0),
            counted: Mutex::new(BTreeSet::new()),
        }
    }

    /// `Some(false)` when the document's filter lacks a key; `None` when it
    /// has no filter (outside every segment, or absent: Rule 3).
    pub fn admits(&self, doc: u32) -> Result<Option<bool>, ReadError> {
        let at = self.files.partition_point(|&(last, _)| last < doc);
        let admits = match self.files.get(at).and_then(|(_, file)| file.as_ref()) {
            Some(file) => file.admits(doc, &self.keys)?,
            None => None,
        };
        let first = || {
            self.counted
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(doc)
        };
        if let Some(admits) = admits
            && first()
        {
            self.probed.fetch_add(1, Ordering::Relaxed);
            self.ruled_out
                .fetch_add(u64::from(!admits), Ordering::Relaxed);
        }
        Ok(admits)
    }

    /// The view's segments with a usable pair file, and all its segments.
    pub fn files(&self) -> (usize, usize) {
        let present = self.files.iter().filter(|(_, f)| f.is_some()).count();
        (present, self.files.len())
    }

    /// Documents a filter has answered for so far, each counted once, and
    /// how many it ruled out.
    pub fn probes(&self) -> (u64, u64) {
        (
            self.probed.load(Ordering::Relaxed),
            self.ruled_out.load(Ordering::Relaxed),
        )
    }
}

/// Six probes and exactly one byte per distinct pair key (D66).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PairFilter {
    bytes: Vec<u8>,
}

impl PairFilter {
    /// Sorts and deduplicates `keys` in place, then builds the filter.
    pub fn new(keys: &mut Vec<u64>) -> Self {
        keys.sort_unstable();
        keys.dedup();
        Self::distinct(keys)
    }

    fn distinct(keys: &[u64]) -> Self {
        let mut filter = Self {
            bytes: vec![0; keys.len()],
        };
        for &key in keys.iter() {
            for bit in positions(key, filter.bytes.len()) {
                filter.bytes[bit / 8] |= 1 << (bit % 8);
            }
        }
        filter
    }

    /// Builds from indexed bytes in the same tokenize pass that gives `term`
    /// the term index's tokens. Above the M0-derived distinct-pair bound,
    /// the document has no filter and must remain a candidate. Without
    /// `filters` (the writer's pair-filter setting, D150) only the terms are
    /// found, by the same term stream, and there is no filter.
    pub(crate) fn with_terms(
        filters: bool,
        bytes: &[u8],
        scratch: &mut ferret_text::Scratch,
        keys: &mut Vec<u64>,
        term: impl FnMut(ferret_text::Token<'_>),
    ) -> Option<Self> {
        keys.clear();
        if !filters {
            ferret_text::tokenize_terms(bytes, scratch, term);
            return None;
        }
        ferret_text::terms_and_pair_keys(bytes, scratch, term, |key| keys.push(key));
        Self::bounded(keys)
    }

    /// [`Self::with_terms`] through [`ferret_text::pair_keys`] alone: the
    /// reference the stored filters are compared against.
    #[cfg(test)]
    pub(crate) fn extract(
        bytes: &[u8],
        scratch: &mut ferret_text::Scratch,
        keys: &mut Vec<u64>,
    ) -> Option<Self> {
        keys.clear();
        ferret_text::pair_keys(bytes, scratch, |key| keys.push(key));
        Self::bounded(keys)
    }

    fn bounded(keys: &mut Vec<u64>) -> Option<Self> {
        keys.sort_unstable();
        keys.dedup();
        (keys.len() <= storage::MAX_PAIRS).then(|| Self::distinct(keys))
    }

    /// Bytes at eight bits per distinct key, excluding any storage overhead.
    pub fn len(&self) -> usize {
        self.bytes.len()
    }

    /// An empty filter belongs to a document with fewer than two units.
    pub fn is_empty(&self) -> bool {
        self.bytes.is_empty()
    }

    /// Necessary, never sufficient. Empty filters reject every pair.
    pub fn contains(&self, key: u64) -> bool {
        !self.is_empty()
            && positions(key, self.bytes.len())
                .all(|bit| self.bytes[bit / 8] & (1 << (bit % 8)) != 0)
    }

    /// Absent filters keep candidates, including uncovered documents and
    /// filters discarded for a version mismatch. Zero query pairs also pass.
    pub fn allows(filter: Option<&Self>, keys: impl IntoIterator<Item = u64>) -> bool {
        filter.is_none_or(|filter| keys.into_iter().all(|key| filter.contains(key)))
    }
}

fn positions(key: u64, bytes: usize) -> impl Iterator<Item = usize> {
    let h1 = u64::from(key as u32);
    let h2 = (key >> 32) | 1;
    (0..6).map(move |i| ((h1 + i * h2) % (bytes as u64 * 8)) as usize)
}

#[cfg(test)]
mod tests {
    use super::PairFilter;

    #[test]
    fn bloom_eight_deduplicates_and_sets_six_double_hash_probes() {
        // At 16 bits, key 0 visits 0..5, and MAX visits 15 down to 10.
        let mut keys = vec![u64::MAX, 0, u64::MAX];
        let filter = PairFilter::new(&mut keys);
        assert_eq!(keys, [0, u64::MAX]);
        assert_eq!(filter.bytes, [0x3f, 0xfc]);
        assert!(filter.contains(0));
        assert!(filter.contains(u64::MAX));
        assert!(!filter.contains(1));
    }
}
