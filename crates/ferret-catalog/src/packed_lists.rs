//! Packed byte strings and counted packed lists: the codec of the query's
//! name term table, which catalog owns so that only it depends on intpack.

use intpack::{bits, pfor128};

use crate::NameKey;

/// An owned fixed-width array; its codec is intpack, not a second decoder.
pub(crate) struct Keys {
    width: u32,
    len: usize,
    bytes: Vec<u8>,
}

impl Keys {
    pub(crate) fn new(values: &[u32]) -> Self {
        Self::from_values(values.iter().copied().map(u64::from))
    }
    fn from_values(values: impl ExactSizeIterator<Item = u64> + Clone) -> Self {
        let len = values.len();
        let width = u64::BITS - values.clone().max().unwrap_or(0).leading_zeros();
        assert!(width <= 57, "packed offset exceeds addressable codec width");
        let mut bytes = Vec::with_capacity((values.len() * width as usize).div_ceil(8) + 8);
        let mut writer = bits::Writer::new(&mut bytes);
        for value in values {
            writer.put(value, width);
        }
        bytes.extend_from_slice(&[0; 8]);
        Self { width, len, bytes }
    }
    fn get_offset(&self, index: usize) -> usize {
        assert!(index < self.len, "resident packed key out of range");
        bits::Reader::new(&self.bytes).get(index * self.width as usize, self.width) as usize
    }
    pub(crate) fn get(&self, index: usize) -> u32 {
        self.get_offset(index) as u32
    }
    pub(crate) fn bytes(&self) -> usize {
        self.bytes.capacity()
    }
}

/// Sorted byte strings stored in one byte table with packed offsets.
/// Strings are byte values: empty and non-UTF-8 entries are valid.
pub struct PackedStrings {
    table: Vec<u8>,
    offsets: Keys,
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
            offsets: Keys::from_values(offsets.into_iter()),
        }
    }

    pub fn len(&self) -> usize {
        self.offsets.len - 1
    }
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
    pub fn get(&self, index: usize) -> &[u8] {
        let start = self.offsets.get_offset(index);
        let end = self.offsets.get_offset(index + 1);
        &self.table[start..end]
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
        self.table.capacity() + self.offsets.bytes()
    }
}

/// Counted packed lists of name keys. Query's term dictionary keeps them
/// opaque; no codec bytes cross this API.
pub struct PackedNameLists {
    counts: Keys,
    offsets: Keys,
    bytes: Vec<u8>,
}
impl PackedNameLists {
    pub fn new<'a>(lists: impl Iterator<Item = &'a [NameKey]>) -> Self {
        let (mut builder, mut raw) = (ListsBuilder::default(), Vec::new());
        for list in lists {
            raw.clear();
            raw.extend(list.iter().map(|key| key.0));
            builder.push(&raw);
        }
        Self::concat([builder])
    }
    /// The lists of each builder in turn, as one.
    fn concat(builders: impl IntoIterator<Item = ListsBuilder>) -> Self {
        let (mut counts, mut offsets, mut bytes) = (Vec::new(), Vec::new(), Vec::new());
        for builder in builders {
            let base = bytes.len() as u64;
            counts.extend_from_slice(&builder.counts);
            offsets.extend(builder.offsets.iter().map(|&offset| base + offset));
            bytes.extend_from_slice(&builder.bytes);
        }
        offsets.push(bytes.len() as u64);
        Self {
            counts: Keys::new(&counts),
            offsets: Keys::from_values(offsets.iter().copied()),
            bytes,
        }
    }
    pub fn count(&self, list: u32) -> u32 {
        self.counts.get(list as usize)
    }
    pub fn get(&self, list: u32, out: &mut Vec<NameKey>) {
        let start = self.offsets.get_offset(list as usize);
        let end = self.offsets.get_offset(list as usize + 1);
        let mut raw = Vec::new();
        pfor128::decode_sorted(self.count(list) as usize, &self.bytes[start..end], &mut raw);
        out.extend(raw.into_iter().map(NameKey));
    }
    pub fn bytes(&self) -> usize {
        self.counts.bytes() + self.offsets.bytes() + self.bytes.capacity()
    }
}

/// [`PackedNameLists`] being encoded: counts, start offsets and bytes.
#[derive(Default)]
struct ListsBuilder {
    counts: Vec<u32>,
    offsets: Vec<u64>,
    bytes: Vec<u8>,
}

impl ListsBuilder {
    fn push(&mut self, list: &[u32]) {
        assert!(
            list.windows(2).all(|pair| pair[0] < pair[1]),
            "name postings must ascend"
        );
        self.counts
            .push(u32::try_from(list.len()).unwrap_or_else(|_| panic!("name postings exceed u32")));
        self.offsets.push(self.bytes.len() as u64);
        pfor128::encode_sorted(list, &mut self.bytes);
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
