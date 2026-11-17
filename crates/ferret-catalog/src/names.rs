//! The checkpoint's names (D149): every name row's bytes, front-coded in
//! name order, each row's key, and each distinct name's rows. One section of
//! the snapshot holds it all; both kinds of engine read it as it lies, so
//! nothing is built at open.
//!
//! ```text
//! image    header, then the parts below, each at the length the header gives
//! header   rows u32, distinct u32, blocks u32, zero u32, each part's length u64
//! records  blocks of records, each starting on a multiple of UNIT; PAD zeros
//! units    packed, blocks + 1: each block's first unit, then the blocks' end
//! starts   packed, blocks + 1: each block's first postings index, then rows
//! counts@  packed, blocks + 1: where each block's counts start in counts
//! counts   LEB128 rows per name of each block that has a name of several rows
//! keys     packed, one per row: the byte position of its name's record
//! offsets  packed, posting blocks + 1: each block's start in payload
//! payload  pfor128 blocks of VALUES: per name, in name order, its first row
//!          and then each next row less the previous less one; zero padded
//!
//! block    [head] [record]... [END unless full] [zeros to the next UNIT]
//! record   [shared u8] [len u8] [len u16 LE when len is 255] [suffix]
//! ```
//!
//! A record's name is the first `shared` bytes of its block's head (the
//! block's first record, whose `shared` is 0) and then its suffix. A head
//! longer than one unit takes whole units to itself. Because a row's key is
//! its record's position, the block starts at the key's unit, so a name is
//! one key read and then two independent reads, record and head (D149 round
//! C). A block whose names each have one row stores no counts; equal
//! neighbours in `counts@` say so.
//!
//! A distinct name's [`NameKey`] is its block and its slot in the block, so
//! keys sort as names do. Every packed array is intpack's bit layout, with 8
//! bytes of padding so a read is one in-bounds load.
//!
//! [`Names::open`] checks every structure a read indexes by, so a bad image
//! is a [`DecodeError`], never a panic: the parts' lengths, every record
//! inside its block, names strictly ascending and NUL-free, each key a record
//! start, the counts summing to the rows, and the posting blocks inside the
//! payload. Posting values are checked as they are decoded: a row past the
//! end is dropped. The section checksum guards the rest.

use std::ops::ControlFlow;

use intpack::{bits, pfor128};

use crate::NameId;
use crate::format::DecodeError;

mod build;
mod bytes;
mod check;
mod search;
#[cfg(test)]
mod tests;

pub(crate) use build::{RowNames, write};
pub use bytes::NameBytes;

/// log2 of [`UNIT`].
const UNIT_SHIFT: u32 = 9;
/// Blocks start on multiples of this many bytes: 512 measured smallest or
/// within 0.3% of smallest on five of six corpora, with the walk and a random
/// name within 10% of 256 and 1024 (D149 round C).
const UNIT: usize = 1 << UNIT_SHIFT;
/// Ends a block's records when the block is not full.
const END: u8 = 0xff;
/// The longest prefix a record shares with its head: below [`END`].
const MAX_SHARED: usize = 254;
/// Zero bytes after the records, so a copy of up to PAD bytes from any
/// record or head stays in bounds.
const PAD: usize = 32;
/// Values per postings block.
const VALUES: usize = 128;
/// Parts after the header.
const PARTS: usize = 8;
/// The header's bytes.
pub(crate) const HEADER: usize = 16 + 8 * PARTS;

fn corrupt() -> DecodeError {
    DecodeError::Corrupt("names")
}

/// A distinct checkpoint name: its block and its slot there. Keys sort as
/// their names do. Valid only for the checkpoint that gave it; another
/// checkpoint's key may name nothing, and its accessors then panic.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct NameKey(pub u32);

impl NameKey {
    fn new(block: usize, slot: usize) -> Self {
        Self(((block as u32) << 8) | slot as u32)
    }

    fn block(self) -> usize {
        (self.0 >> 8) as usize
    }

    fn slot(self) -> usize {
        (self.0 & 0xff) as usize
    }
}

/// A name pattern [`Names::matching`] answers without decoding every name.
#[derive(Clone, Copy, Debug)]
pub enum Match<'p> {
    /// Exactly these bytes.
    Literal(&'p [u8]),
    /// These bytes, ASCII letters in either case.
    FoldedLiteral(&'p [u8]),
    /// Names starting with these bytes.
    Prefix(&'p [u8]),
    /// Names ending with these bytes.
    Suffix(&'p [u8]),
}

/// An intpack array: `u64` width, `u64` length, the values, 8 zero bytes.
#[derive(Clone, Copy)]
struct Packed<'a> {
    width: u32,
    len: usize,
    data: &'a [u8],
}

impl<'a> Packed<'a> {
    fn write(values: impl ExactSizeIterator<Item = u64> + Clone, out: &mut Vec<u8>) {
        let width = u64::BITS - values.clone().max().unwrap_or(0).leading_zeros();
        out.extend_from_slice(&u64::from(width).to_le_bytes());
        out.extend_from_slice(&(values.len() as u64).to_le_bytes());
        let mut writer = bits::Writer::new(out);
        for value in values {
            writer.put(value, width);
        }
        out.extend_from_slice(&[0; 8]);
    }

    fn open(bytes: &'a [u8]) -> Result<Self, DecodeError> {
        let word = |at: usize| {
            bytes
                .get(at..at + 8)
                .map(|w| u64::from_le_bytes(w.try_into().expect("8 bytes")))
        };
        let (Some(width), Some(len)) = (word(0), word(8)) else {
            return Err(corrupt());
        };
        let fits = width <= 57
            && len <= u64::from(u32::MAX)
            && Some(bytes.len() as u64) == (len * width).div_ceil(8).checked_add(24);
        if !fits {
            return Err(corrupt());
        }
        Ok(Self {
            width: width as u32,
            len: len as usize,
            data: &bytes[16..],
        })
    }

    #[inline]
    fn get(&self, i: usize) -> u64 {
        debug_assert!(i < self.len);
        bits::Reader::new(self.data).get(i * self.width as usize, self.width)
    }
}

/// One record: `shared` head bytes, then the suffix at `suffix..end`.
#[derive(Clone, Copy)]
struct Record {
    shared: usize,
    suffix: usize,
    end: usize,
}

/// A view of a checked names image ([`Names::open`]).
#[derive(Clone, Copy)]
pub struct Names<'a> {
    rows: u32,
    distinct: u32,
    records: &'a [u8],
    units: Packed<'a>,
    starts: Packed<'a>,
    counts_at: Packed<'a>,
    counts: &'a [u8],
    keys: Packed<'a>,
    offsets: Packed<'a>,
    payload: &'a [u8],
    size: usize,
}

impl<'a> Names<'a> {
    /// Checks `image` as the names of `rows` rows and views it. See the
    /// module doc for what is checked.
    pub(crate) fn open(image: &'a [u8], rows: u32) -> Result<Self, DecodeError> {
        let names = Self::parse(image)?;
        if names.rows != rows {
            return Err(corrupt());
        }
        names.check()?;
        Ok(names)
    }

    /// Views an image [`Names::open`] has checked.
    pub(crate) fn view(image: &'a [u8]) -> Self {
        Self::parse(image).unwrap_or_else(|_| unreachable!("names checked at load"))
    }

    /// Splits the image into its parts and checks their framing.
    fn parse(image: &'a [u8]) -> Result<Self, DecodeError> {
        if image.len() < HEADER {
            return Err(corrupt());
        }
        let word = |at: usize| u32::from_le_bytes(image[at..at + 4].try_into().expect("4 bytes"));
        let (rows, distinct, blocks) = (word(0), word(4), word(8));
        let mut at = HEADER;
        let mut parts = [&image[..0]; PARTS];
        for (i, part) in parts.iter_mut().enumerate() {
            let len = u64::from_le_bytes(image[16 + 8 * i..24 + 8 * i].try_into().expect("8"));
            let end = usize::try_from(len)
                .ok()
                .and_then(|len| at.checked_add(len))
                .filter(|&end| end <= image.len())
                .ok_or_else(corrupt)?;
            *part = &image[at..end];
            at = end;
        }
        let [records, units, starts, counts_at, counts, keys, offsets, payload] = parts;
        let names = Self {
            rows,
            distinct,
            records,
            units: Packed::open(units)?,
            starts: Packed::open(starts)?,
            counts_at: Packed::open(counts_at)?,
            counts,
            keys: Packed::open(keys)?,
            offsets: Packed::open(offsets)?,
            payload,
            size: image.len(),
        };
        let framed = at == image.len()
            && word(12) == 0
            && records.len() >= PAD
            && (records.len() - PAD).is_multiple_of(UNIT)
            && records.len() - PAD < 1 << 32
            && [names.units, names.starts, names.counts_at]
                .iter()
                .all(|p| p.len == blocks as usize + 1)
            && names.keys.len == rows as usize
            && names.offsets.len == (rows as usize).div_ceil(VALUES) + 1
            && (distinct == 0) == (rows == 0)
            && distinct <= rows;
        if !framed {
            return Err(corrupt());
        }
        Ok(names)
    }

    /// Name rows.
    pub fn rows(&self) -> u32 {
        self.rows
    }

    /// Distinct names.
    pub fn distinct(&self) -> u32 {
        self.distinct
    }

    /// The image's bytes.
    pub fn bytes(&self) -> usize {
        self.size
    }

    fn blocks(&self) -> usize {
        self.units.len - 1
    }

    /// Where block `block` starts and ends in the records.
    fn span(&self, block: usize) -> (usize, usize) {
        (
            (self.units.get(block) as usize) << UNIT_SHIFT,
            (self.units.get(block + 1) as usize) << UNIT_SHIFT,
        )
    }

    /// The record at `p`, which must be a record's start.
    #[inline]
    fn record(&self, p: usize) -> Record {
        let r = self.records;
        let shared = usize::from(r[p]);
        let len = usize::from(r[p + 1]);
        if len < 255 {
            Record {
                shared,
                suffix: p + 2,
                end: p + 2 + len,
            }
        } else {
            let len = usize::from(u16::from_le_bytes([r[p + 2], r[p + 3]]));
            Record {
                shared,
                suffix: p + 4,
                end: p + 4 + len,
            }
        }
    }

    /// The name of the record at `p` in the block starting at `at`.
    #[inline]
    fn name_at(&self, at: usize, p: usize) -> NameBytes<'a> {
        let record = self.record(p);
        let head = if self.records[at + 1] < 255 {
            at + 2
        } else {
            at + 4
        };
        NameBytes::new(
            &self.records[head..head + record.shared],
            &self.records[record.suffix..record.end],
        )
    }

    /// Row `row`'s name. Panics past the last row.
    #[inline]
    pub fn name(&self, row: NameId) -> NameBytes<'a> {
        assert!(row.0 < self.rows, "name row {} out of range", row.0);
        let p = self.keys.get(row.0 as usize) as usize;
        self.name_at(p >> UNIT_SHIFT << UNIT_SHIFT, p)
    }

    /// Where row `row`'s name sorts among the names: names order as their
    /// orders do, equal names alike. Cheaper than [`Names::key`].
    pub(crate) fn order(&self, row: NameId) -> u64 {
        self.keys.get(row.0 as usize)
    }

    /// Row `row`'s distinct name.
    pub fn key(&self, row: NameId) -> NameKey {
        assert!(row.0 < self.rows, "name row {} out of range", row.0);
        let p = self.keys.get(row.0 as usize) as usize;
        let unit = (p >> UNIT_SHIFT) as u64;
        let block = partition_point(self.blocks(), |b| self.units.get(b) <= unit) - 1;
        let mut found = 0;
        self.records(block, |slot, at, _| {
            found = slot;
            if at == p {
                ControlFlow::Break(())
            } else {
                ControlFlow::Continue(())
            }
        });
        NameKey::new(block, found)
    }

    /// The bytes of `key`.
    pub fn get(&self, key: NameKey) -> NameBytes<'a> {
        let at = self.span(key.block()).0;
        let mut found = None;
        self.records(key.block(), |slot, p, _| {
            if slot == key.slot() {
                found = Some(p);
                ControlFlow::Break(())
            } else {
                ControlFlow::Continue(())
            }
        });
        let p = found.unwrap_or_else(|| panic!("no name {key:?}"));
        self.name_at(at, p)
    }

    /// Calls `f(slot, position, record)` for each record of `block`, in
    /// order, until it breaks.
    #[inline]
    fn records(&self, block: usize, mut f: impl FnMut(usize, usize, Record) -> ControlFlow<()>) {
        let (at, end) = self.span(block);
        let (mut p, mut slot) = (at, 0);
        while p < end && self.records[p] != END {
            let record = self.record(p);
            if f(slot, p, record).is_break() {
                return;
            }
            p = record.end;
            slot += 1;
        }
    }

    /// The rows of each name in `block`, from its counts.
    fn block_counts(&self, block: usize, out: &mut Vec<u32>) {
        out.clear();
        let (mut at, end) = (
            self.counts_at.get(block) as usize,
            self.counts_at.get(block + 1) as usize,
        );
        if at == end {
            self.records(block, |_, _, _| {
                out.push(1);
                ControlFlow::Continue(())
            });
            return;
        }
        while at < end {
            out.push(take_varint(self.counts, &mut at).unwrap_or(0) as u32);
        }
    }

    /// The rows named `key`.
    pub fn count(&self, key: NameKey) -> u32 {
        let (at, end) = (
            self.counts_at.get(key.block()) as usize,
            self.counts_at.get(key.block() + 1) as usize,
        );
        if at == end {
            return 1;
        }
        let mut at = at;
        let mut count = 0;
        for _ in 0..=key.slot() {
            count = take_varint(self.counts, &mut at).unwrap_or(0);
        }
        count as u32
    }

    /// Calls `f(key, name, rows)` for every distinct name in order until it
    /// breaks. `name` is rebuilt in a buffer, valid only for the call.
    pub fn scan(&self, mut f: impl FnMut(NameKey, &[u8], u32) -> ControlFlow<()>) {
        let (mut buf, mut counts) = (Vec::with_capacity(256), Vec::new());
        for block in 0..self.blocks() {
            self.block_counts(block, &mut counts);
            let at = self.span(block).0;
            let mut stop = false;
            self.records(block, |slot, p, _| {
                buf.clear();
                self.name_at(at, p).push_to(&mut buf);
                let rows = counts.get(slot).copied().unwrap_or(0);
                let flow = f(NameKey::new(block, slot), &buf, rows);
                stop = flow.is_break();
                flow
            });
            if stop {
                return;
            }
        }
    }

    /// Calls `f(key, name, rows)` for each of `keys`, which must ascend, as
    /// [`Names::scan`] does for all of them: each block is read once.
    pub fn each_of(&self, keys: &[NameKey], mut f: impl FnMut(NameKey, &[u8], u32)) {
        debug_assert!(keys.is_sorted());
        let (mut buf, mut counts) = (Vec::with_capacity(256), Vec::new());
        let mut rest = keys;
        while let Some(&first) = rest.first() {
            let block = first.block();
            let here = rest.partition_point(|key| key.block() == block);
            let (mine, after) = rest.split_at(here);
            rest = after;
            self.block_counts(block, &mut counts);
            let at = self.span(block).0;
            let mut want = mine.iter().peekable();
            self.records(block, |slot, p, _| {
                let Some(&&key) = want.peek() else {
                    return ControlFlow::Break(());
                };
                if key.slot() == slot {
                    want.next();
                    buf.clear();
                    self.name_at(at, p).push_to(&mut buf);
                    f(key, &buf, counts.get(slot).copied().unwrap_or(0));
                }
                ControlFlow::Continue(())
            });
            assert!(want.peek().is_none(), "no name {:?}", want.peek());
        }
    }

    /// Appends, ascending, the rows of each of `keys`, which must ascend.
    /// Rows within one key ascend; across keys they do not.
    pub fn rows_of(&self, keys: &[NameKey], out: &mut Vec<u32>) {
        debug_assert!(keys.is_sorted());
        let mut postings = Postings::new(self);
        let (mut block, mut starts) = (usize::MAX, Vec::new());
        for &key in keys {
            if key.block() != block {
                block = key.block();
                let first = self.starts.get(block);
                self.block_counts(block, &mut starts);
                let mut at = first;
                for count in &mut starts {
                    let rows = *count;
                    *count = at as u32;
                    at += u64::from(rows);
                }
                starts.push(at as u32);
            }
            let (from, to) = (starts[key.slot()], starts[key.slot() + 1]);
            postings.rows(from as usize, to as usize, out);
        }
    }

    /// Appends to `out` the keys of the names `pattern` matches, ascending.
    pub fn matching(&self, pattern: Match<'_>, out: &mut Vec<NameKey>) {
        let first = out.len();
        match pattern {
            Match::Literal(name) => out.extend(self.find(name)),
            Match::FoldedLiteral(name) => self.folded(name, out),
            Match::Prefix(prefix) => self.prefixed(prefix, |_| true, out),
            Match::Suffix(suffix) => self.suffixed(suffix, out),
        }
        out[first..].sort_unstable();
    }
}

/// The first `i` in `0..n` where `below(i)` is false, `below` being true
/// then false.
fn partition_point(n: usize, below: impl Fn(usize) -> bool) -> usize {
    let (mut lo, mut hi) = (0, n);
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        if below(mid) {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    lo
}

/// Decodes the postings stream a block of [`VALUES`] at a time, keeping the
/// last block.
struct Postings<'n, 'a> {
    names: &'n Names<'a>,
    block: usize,
    values: Vec<u32>,
}

impl<'n, 'a> Postings<'n, 'a> {
    fn new(names: &'n Names<'a>) -> Self {
        Self {
            names,
            block: usize::MAX,
            values: Vec::with_capacity(VALUES),
        }
    }

    fn load(&mut self, block: usize) {
        if self.block == block {
            return;
        }
        let names = self.names;
        let (from, to) = (
            names.offsets.get(block) as usize,
            names.offsets.get(block + 1) as usize,
        );
        self.values.clear();
        pfor128::decode(VALUES, &names.payload[from..to], &mut self.values);
        self.block = block;
    }

    /// Appends the rows at stream indexes `from..to`, one name's: its first
    /// row, then gaps. A row past the last is dropped, never returned.
    fn rows(&mut self, from: usize, to: usize, out: &mut Vec<u32>) {
        let rows = self.names.rows;
        let mut row = 0u32;
        for i in from..to {
            self.load(i / VALUES);
            let value = self.values[i % VALUES];
            row = if i == from {
                value
            } else {
                row.saturating_add(value).saturating_add(1)
            };
            if row < rows {
                out.push(row);
            }
        }
    }
}

/// Appends `value` as LEB128.
fn put_varint(out: &mut Vec<u8>, mut value: u64) {
    loop {
        let byte = (value & 0x7f) as u8;
        value >>= 7;
        if value == 0 {
            out.push(byte);
            return;
        }
        out.push(byte | 0x80);
    }
}

/// Reads a LEB128 value at `*at`, advancing it; `None` if it runs off the
/// end or past 64 bits.
fn take_varint(bytes: &[u8], at: &mut usize) -> Option<u64> {
    let mut value = 0u64;
    for shift in (0..64).step_by(7) {
        let byte = *bytes.get(*at)?;
        *at += 1;
        value |= u64::from(byte & 0x7f) << shift;
        if byte & 0x80 == 0 {
            return Some(value);
        }
    }
    None
}
