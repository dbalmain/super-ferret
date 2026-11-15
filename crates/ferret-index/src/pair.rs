//! Bloom 8 over distinct adjacent-unit keys, with immutable storage beside
//! postings. Callers distinguish absent from empty; planner wiring is M3.

pub(crate) mod storage;
pub(crate) use storage::PairFile;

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
    /// the document has no filter and must remain a candidate.
    pub(crate) fn with_terms(
        bytes: &[u8],
        scratch: &mut ferret_text::Scratch,
        keys: &mut Vec<u64>,
        term: impl FnMut(ferret_text::Token<'_>),
    ) -> Option<Self> {
        keys.clear();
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
