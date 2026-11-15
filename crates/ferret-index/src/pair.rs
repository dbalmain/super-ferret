//! In-memory Bloom 8 over distinct adjacent-unit keys. No persistence or
//! candidate-plan integration yet; callers distinguish absent from empty.

/// Six probes and exactly one byte per distinct pair key (D66).
#[derive(Debug)]
pub struct PairFilter {
    bytes: Vec<u8>,
}

impl PairFilter {
    /// Sorts and deduplicates `keys` in place, then builds the filter.
    pub fn new(keys: &mut Vec<u64>) -> Self {
        keys.sort_unstable();
        keys.dedup();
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
