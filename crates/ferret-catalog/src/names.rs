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
//! [`Names::open`] checks only what costs no more than a pass over the
//! blocks: the header, each part's length, and that the per-block arrays and
//! posting offsets ascend inside their parts. It does not visit records, so a
//! one-shot open of ten million names does not pay for reading them all.
//! Every read is bounds-checked instead: a malformed table gives wrong
//! names or rows, never a panic or an endless loop. The checkpoint is
//! checksummed, and a forged file that passes the checksums is not a threat
//! this local index defends against; in particular, a posting stream that
//! passes the open's framing is decoded by intpack, which may panic on a
//! malformed block. [`Names::verify`] reads every record and posting: that
//! names strictly ascend and hold no NUL, that each key is a record start,
//! and that each row is posted once, under its key's name. The writer runs
//! it on what it wrote in debug builds, and `ferret healthcheck --full` on
//! the catalog.

use std::ops::ControlFlow;

use intpack::{bits, pfor128};

use crate::NameId;
use crate::format::{DecodeError, u32_at, u64_at};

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
/// checkpoint's key names something else or nothing.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct NameKey(pub(crate) u32);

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
        let word = |at: usize| (at + 8 <= bytes.len()).then(|| u64_at(bytes, at));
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

/// Where a checked image's parts end, and each packed part's width and
/// length: what a view needs, worked out once per catalog, so that reading
/// a name does not split the image again.
#[derive(Clone, Copy)]
pub(crate) struct Frame {
    ends: [usize; PARTS],
    shapes: [(u32, usize); PARTS],
}

/// A view of a checked names image: the checkpoint's name table.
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
    /// Checks `image`'s framing as the names of `rows` rows and views it.
    /// See the module doc for what is checked, and what is not.
    pub(crate) fn open(image: &'a [u8], rows: u32) -> Result<Self, DecodeError> {
        let names = Self::parse(image)?;
        if names.rows != rows {
            return Err(corrupt());
        }
        names.check_frame()?;
        Ok(names)
    }

    /// Views an image [`Names::open`] has checked. Every name read and
    /// name search starts here, so it splits the image without checking it
    /// again.
    pub(crate) fn view(image: &'a [u8]) -> Self {
        Self::framed(image, &Self::frame(image))
    }

    /// The frame of an image [`Names::open`] has checked.
    pub(crate) fn frame(image: &[u8]) -> Frame {
        let (parts, _) =
            Names::split(image).unwrap_or_else(|| unreachable!("names checked at load"));
        let mut frame = Frame {
            ends: [0; PARTS],
            shapes: [(0, 0); PARTS],
        };
        let mut at = HEADER;
        for (i, part) in parts.iter().enumerate() {
            at += part.len();
            frame.ends[i] = at;
            if part.len() >= 16 {
                frame.shapes[i] = (u64_at(part, 0) as u32, u64_at(part, 8) as usize);
            }
        }
        frame
    }

    /// Views `image`, whose frame is `frame`, with no checks.
    pub(crate) fn framed(image: &'a [u8], frame: &Frame) -> Self {
        let mut parts = [&image[..0]; PARTS];
        let mut at = HEADER;
        for (part, &end) in parts.iter_mut().zip(&frame.ends) {
            *part = &image[at..end];
            at = end;
        }
        let packed = |i: usize, bytes: &'a [u8]| {
            let (width, len) = frame.shapes[i];
            Ok(Packed {
                width,
                len,
                data: &bytes[16..],
            })
        };
        Self::from_parts(image, parts, packed)
            .unwrap_or_else(|_: DecodeError| unreachable!("names checked at load"))
    }

    /// The image's parts, if they fit in it, and where the last ends.
    fn split(image: &'a [u8]) -> Option<([&'a [u8]; PARTS], usize)> {
        let mut at = HEADER;
        let mut parts = [&image[..0]; PARTS];
        for (i, part) in parts.iter_mut().enumerate() {
            let end = usize::try_from(u64_at(image, 16 + 8 * i))
                .ok()
                .and_then(|len| at.checked_add(len))
                .filter(|&end| end <= image.len())?;
            *part = &image[at..end];
            at = end;
        }
        Some((parts, at))
    }

    /// The view of `image`, split into `parts`, each packed array read by
    /// `packed`.
    fn from_parts(
        image: &'a [u8],
        parts: [&'a [u8]; PARTS],
        packed: impl Fn(usize, &'a [u8]) -> Result<Packed<'a>, DecodeError>,
    ) -> Result<Self, DecodeError> {
        let word = |at: usize| u32_at(image, at);
        let [
            records,
            units,
            starts,
            counts_at,
            counts,
            keys,
            offsets,
            payload,
        ] = parts;
        Ok(Self {
            rows: word(0),
            distinct: word(4),
            records,
            units: packed(1, units)?,
            starts: packed(2, starts)?,
            counts_at: packed(3, counts_at)?,
            counts,
            keys: packed(5, keys)?,
            offsets: packed(6, offsets)?,
            payload,
            size: image.len(),
        })
    }

    /// Splits the image into its parts and checks their framing.
    fn parse(image: &'a [u8]) -> Result<Self, DecodeError> {
        if image.len() < HEADER {
            return Err(corrupt());
        }
        let (parts, at) = Self::split(image).ok_or_else(corrupt)?;
        let names = Self::from_parts(image, parts, |_, bytes| Packed::open(bytes))?;
        let (records, blocks) = (names.records, u32_at(image, 8));
        let (rows, distinct) = (names.rows, names.distinct);
        let word = |at: usize| u32_at(image, at);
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

    /// The records' byte at `at`; zero past the end, so a malformed table
    /// reads wrong bytes rather than panicking.
    #[inline]
    fn byte(&self, at: usize) -> u8 {
        self.records.get(at).copied().unwrap_or(0)
    }

    /// `records[from..to]`, cut to the records.
    #[inline]
    fn slice(&self, from: usize, to: usize) -> &'a [u8] {
        let to = to.min(self.records.len());
        &self.records[from.min(to)..to]
    }

    /// The record at `p`, which should be a record's start.
    #[inline]
    fn record(&self, p: usize) -> Record {
        let shared = usize::from(self.byte(p));
        let len = self.byte(p + 1);
        if len < 255 {
            Record {
                shared,
                suffix: p + 2,
                end: p + 2 + usize::from(len),
            }
        } else {
            let len = u16::from_le_bytes([self.byte(p + 2), self.byte(p + 3)]);
            Record {
                shared,
                suffix: p + 4,
                end: p + 4 + usize::from(len),
            }
        }
    }

    /// The name of the record at `p` in the block starting at `at`.
    #[inline]
    fn name_at(&self, at: usize, p: usize) -> NameBytes<'a> {
        let record = self.record(p);
        let head = if self.byte(at + 1) < 255 {
            at + 2
        } else {
            at + 4
        };
        NameBytes::new(
            self.slice(head, head + record.shared),
            self.slice(record.suffix, record.end),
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
        let block = partition_point(self.blocks(), |b| self.units.get(b) <= unit).saturating_sub(1);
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

    /// Calls `f(slot, position, record)` for each record of `block`, in
    /// order, until it breaks. Stops at 256 records, the most a key's slot
    /// holds, and at the records' end.
    #[inline]
    fn records(&self, block: usize, mut f: impl FnMut(usize, usize, Record) -> ControlFlow<()>) {
        let (at, end) = self.span(block);
        let end = end.min(self.records.len());
        let (mut p, mut slot) = (at, 0);
        while p < end && slot < 256 && self.records[p] != END {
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
            let Some(count) = take_varint(self.counts, &mut at) else {
                return;
            };
            out.push(count as u32);
        }
    }

    /// Calls `f(key, name, rows)` for each distinct name in order until it
    /// breaks: every name, or with `only` (ascending) just those, reading
    /// each of their blocks once. `name` is rebuilt in a buffer, valid only
    /// for the call.
    pub fn scan(
        &self,
        only: Option<&[NameKey]>,
        mut f: impl FnMut(NameKey, &[u8], u32) -> ControlFlow<()>,
    ) {
        let (mut buf, mut counts) = (Vec::with_capacity(256), Vec::new());
        let mut visit = |block: usize, keys: Option<&[NameKey]>| {
            self.block_counts(block, &mut counts);
            let at = self.span(block).0;
            let mut want = keys.map(|keys| keys.iter().map(|key| key.slot()).peekable());
            let mut stop = false;
            self.records(block, |slot, p, _| {
                if let Some(want) = &mut want {
                    match want.peek() {
                        None => return ControlFlow::Break(()),
                        Some(&next) if next != slot => return ControlFlow::Continue(()),
                        Some(_) => {
                            want.next();
                        }
                    }
                }
                buf.clear();
                self.name_at(at, p).push_to(&mut buf);
                let rows = counts.get(slot).copied().unwrap_or(0);
                let flow = f(NameKey::new(block, slot), &buf, rows);
                stop = flow.is_break();
                flow
            });
            stop
        };
        match only {
            None => {
                for block in 0..self.blocks() {
                    if visit(block, None) {
                        return;
                    }
                }
            }
            Some(keys) => {
                debug_assert!(keys.is_sorted());
                let mut rest = keys;
                while let Some(first) = rest.first() {
                    let block = first.block();
                    let (mine, after) = rest.split_at(rest.partition_point(|k| k.block() == block));
                    rest = after;
                    if block < self.blocks() && visit(block, Some(mine)) {
                        return;
                    }
                }
            }
        }
    }

    /// Appends, ascending, the rows of each of `keys`, which must ascend.
    /// Rows within one key ascend; across keys they do not.
    pub fn rows_of(&self, keys: &[NameKey], out: &mut Vec<u32>) {
        debug_assert!(keys.is_sorted());
        let mut postings = Postings::new(self);
        let (mut block, mut starts) = (usize::MAX, Vec::new());
        for &key in keys {
            if key.block() >= self.blocks() {
                break;
            }
            if key.block() != block {
                block = key.block();
                // Each name's first posting, then the block's end. A
                // malformed count is cut to the block's own postings.
                let (first, last) = (self.starts.get(block), self.starts.get(block + 1));
                self.block_counts(block, &mut starts);
                let mut at = first;
                for count in &mut starts {
                    let rows = *count;
                    *count = at.min(last) as u32;
                    at += u64::from(rows);
                }
                starts.push(at.min(last) as u32);
            }
            if let (Some(&from), Some(&to)) = (starts.get(key.slot()), starts.get(key.slot() + 1)) {
                postings.rows(from as usize, to as usize, out);
            }
        }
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
        self.values.clear();
        self.block = block;
        if block + 1 >= names.offsets.len {
            return;
        }
        let (from, to) = (
            names.offsets.get(block) as usize,
            names.offsets.get(block + 1) as usize,
        );
        if let Some(payload) = names.payload.get(from..to) {
            pfor128::decode(VALUES, payload, &mut self.values);
        }
    }

    /// Appends the rows at stream indexes `from..to`, one name's: its first
    /// row, then gaps. A row past the last is dropped, never returned.
    fn rows(&mut self, from: usize, to: usize, out: &mut Vec<u32>) {
        let rows = self.names.rows;
        let to = to.min((self.names.offsets.len - 1) * VALUES);
        let mut row = 0u32;
        for i in from..to {
            self.load(i / VALUES);
            let value = self.values.get(i % VALUES).copied().unwrap_or(u32::MAX);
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
