//! Packed byte strings and counted packed lists: the codec of the query's
//! name term table, which catalog owns so that only it depends on intpack.

use intpack::column::Array;
use intpack::pfor128;

use crate::NameKey;

/// Sorted byte strings stored in one byte table with packed offsets.
/// Strings are byte values: empty and non-UTF-8 entries are valid.
pub struct PackedStrings {
    table: Vec<u8>,
    offsets: Array,
}

impl PackedStrings {
    /// Packs strings in the supplied order. The caller keeps them sorted when
    /// binary search is required.
    pub fn new(strings: impl IntoIterator<Item = impl AsRef<[u8]>>) -> Self {
        let strings: Vec<_> = strings.into_iter().collect();
        let mut table = Vec::new();
        let mut offsets = Vec::with_capacity(strings.len() + 1);
        for string in strings {
            offsets.push(table.len() as u64);
            table.extend_from_slice(string.as_ref());
        }
        offsets.push(table.len() as u64);
        Self {
            table,
            offsets: Array::new(offsets),
        }
    }

    pub fn len(&self) -> usize {
        self.offsets.len() - 1
    }
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
    pub fn get(&self, index: usize) -> &[u8] {
        &self.table[self.offsets.get(index) as usize..self.offsets.get(index + 1) as usize]
    }
    pub fn binary_search(&self, needle: &[u8]) -> Result<usize, usize> {
        let mut low = 0;
        let mut high = self.len();
        while low < high {
            let mid = low + (high - low) / 2;
            match self.get(mid).cmp(needle) {
                std::cmp::Ordering::Less => low = mid + 1,
                std::cmp::Ordering::Greater => high = mid,
                std::cmp::Ordering::Equal => return Ok(mid),
            }
        }
        Err(low)
    }
    pub fn bytes(&self) -> usize {
        self.table.capacity() + self.offsets.heap_bytes()
    }
}

/// Counted packed lists of name keys. Query's term dictionary keeps them
/// opaque; no codec bytes cross this API.
pub struct PackedNameLists {
    counts: Array,
    offsets: Array,
    bytes: Vec<u8>,
}
impl PackedNameLists {
    /// Packs `lists`, each ascending.
    pub fn new<'a>(lists: impl Iterator<Item = &'a [NameKey]>) -> Self {
        let (mut counts, mut offsets, mut bytes) = (Vec::new(), Vec::new(), Vec::new());
        let mut raw = Vec::new();
        for list in lists {
            raw.clear();
            raw.extend(list.iter().map(|key| key.0));
            assert!(raw.is_sorted_by(|a, b| a < b), "name postings must ascend");
            counts.push(raw.len() as u64);
            offsets.push(bytes.len() as u64);
            pfor128::encode_sorted(&raw, &mut bytes);
        }
        offsets.push(bytes.len() as u64);
        Self {
            counts: Array::new(counts),
            offsets: Array::new(offsets),
            bytes,
        }
    }

    pub fn count(&self, list: u32) -> u32 {
        self.counts.get(list as usize) as u32
    }

    pub fn get(&self, list: u32, out: &mut Vec<NameKey>) {
        let (start, end) = (
            self.offsets.get(list as usize) as usize,
            self.offsets.get(list as usize + 1) as usize,
        );
        let mut raw = Vec::new();
        pfor128::decode_sorted(self.count(list) as usize, &self.bytes[start..end], &mut raw);
        out.extend(raw.into_iter().map(NameKey));
    }

    pub fn bytes(&self) -> usize {
        self.counts.heap_bytes() + self.offsets.heap_bytes() + self.bytes.capacity()
    }
}

#[cfg(test)]
mod packed_strings_tests {
    use super::PackedStrings;

    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 >> 12;
            self.0 ^= self.0 << 25;
            self.0 ^= self.0 >> 27;
            self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
        }
    }

    #[test]
    fn packed_strings_round_trip_seeded_bytes() {
        let mut rng = Rng(0x51b0_5eed);
        let mut strings = vec![Vec::new(), vec![0xff, 0, 0x80], Vec::new()];
        for _ in 0..512 {
            let len = (rng.next() % 20) as usize;
            strings.push((0..len).map(|_| rng.next() as u8).collect());
        }
        strings.sort();
        strings.dedup();
        let packed = PackedStrings::new(strings.iter());
        assert_eq!(packed.len(), strings.len());
        for (i, expected) in strings.iter().enumerate() {
            assert_eq!(packed.get(i), expected);
            assert_eq!(packed.binary_search(expected), Ok(i));
        }
        assert_eq!(packed.get(0), b"");
        assert!(strings.iter().any(|string| !string.is_ascii()));
    }
}
