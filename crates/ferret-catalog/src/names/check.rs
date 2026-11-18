//! The names checks: [`Names::check_frame`], what every open pays for, a
//! pass over the blocks; and [`Names::verify`], every record and posting:
//! that names strictly ascend, that each key is a record start, so a key's
//! order is its name's, and that each row is posted once, under its key's
//! name.

use std::ops::{ControlFlow, Range};

use ferret_threads::cores;
use intpack::pfor128;

use super::{Names, PAD, Postings, Record, UNIT_SHIFT, VALUES, corrupt};
use crate::fan_out;
use crate::format::DecodeError;

/// Images with fewer rows than this are checked on the calling thread.
const PARALLEL_ROWS: u32 = 1 << 15;
/// The most threads one image is checked on, as the name rows were before
/// D149.
const THREADS: usize = 4;
/// Bits of the record-start set per unit: one per byte.
const UNIT_WORDS: usize = (1 << UNIT_SHIFT) / 64;

fn ok(cond: bool) -> Result<(), DecodeError> {
    if cond { Ok(()) } else { Err(corrupt()) }
}

impl Names<'_> {
    /// The per-block arrays and the posting offsets ascend from zero to
    /// their parts' ends, and the padding is zeros: O(blocks + rows / 128).
    pub(super) fn check_frame(&self) -> Result<(), DecodeError> {
        let blocks = self.blocks();
        let records = self.records.len() - PAD;
        ok(self.units.get(0) == 0 && self.units.get(blocks) as usize == records >> UNIT_SHIFT)?;
        ok(self.starts.get(0) == 0 && self.starts.get(blocks) == u64::from(self.rows))?;
        ok(self.counts_at.get(0) == 0 && self.counts_at.get(blocks) as usize == self.counts.len())?;
        ok(self.records[records..].iter().all(|&b| b == 0))?;
        for block in 0..blocks {
            ok(self.units.get(block) < self.units.get(block + 1)
                && self.starts.get(block) <= self.starts.get(block + 1)
                && self.counts_at.get(block) <= self.counts_at.get(block + 1))?;
        }
        let mut last = 0;
        for block in 0..self.offsets.len {
            let offset = self.offsets.get(block);
            ok(offset >= last)?;
            last = offset;
        }
        ok(last as usize == self.payload.len())
    }

    /// Everything the open's frame check leaves: each record inside its
    /// block, names strictly ascending, NUL-free and non-empty, the counts
    /// summing to the rows, each key a record start, and each row posted
    /// once, under the name its key points at. Reads all of the records, on
    /// up to `THREADS` threads, then all of the postings. A posting block
    /// that passes the frame check but is malformed may panic in intpack's
    /// decoder (module doc).
    pub fn verify(&self) -> Result<(), DecodeError> {
        self.check_frame()?;
        let blocks = self.blocks();
        let records = self.records.len() - PAD;
        let threads = match self.rows < PARALLEL_ROWS {
            true => 1,
            false => cores().min(THREADS),
        };
        // Each thread takes a range of blocks and the record-start bits of
        // their units, which no other range touches.
        let mut starts = vec![0u64; (records >> UNIT_SHIFT) * UNIT_WORDS];
        let per = blocks.div_ceil(threads).max(1);
        let mut work = Vec::new();
        let mut rest = &mut starts[..];
        let mut word = 0;
        for first in (0..blocks).step_by(per) {
            let end = (first + per).min(blocks);
            let to = self.units.get(end) as usize * UNIT_WORDS;
            let (bits, tail) = std::mem::take(&mut rest).split_at_mut(to - word);
            rest = tail;
            work.push((first..end, bits));
            word = to;
        }
        let distinct = fan_out(work, threads, |(range, bits)| {
            self.check_blocks(range, bits)
        })
        .into_iter()
        .sum::<Result<u64, _>>()?;
        ok(distinct == u64::from(self.distinct))?;

        // Each row's key is a record's start.
        let rows = self.rows as usize;
        let per = rows.div_ceil(threads).max(1);
        let ranges = (0..rows).step_by(per).map(|r| r..(r + per).min(rows));
        let keyed = fan_out(ranges.collect(), threads, |range: Range<usize>| {
            range.into_iter().all(|row| {
                let key = self.keys.get(row) as usize;
                key < records && starts[key / 64] >> (key % 64) & 1 == 1
            })
        });
        ok(keyed.into_iter().all(|k| k))?;
        self.check_postings()
    }

    /// Walks the postings once, name by name: each name's rows ascend, lie
    /// below the row count, appear under no other name, and have that
    /// name's record as their key. With the counts summing to the rows,
    /// every row is then posted exactly once.
    fn check_postings(&self) -> Result<(), DecodeError> {
        // intpack's own check first, so the walk below never reaches a
        // block its decoder would panic on or wrap.
        for block in 0..self.offsets.len - 1 {
            let span = self.offsets.get(block) as usize..self.offsets.get(block + 1) as usize;
            ok(self
                .payload
                .get(span)
                .is_some_and(|payload| pfor128::check(VALUES, payload)))?;
        }
        let rows = self.rows as usize;
        let mut seen = vec![0u64; rows.div_ceil(64)];
        let mut postings = Postings::new(self);
        let (mut counts, mut posted) = (Vec::new(), Vec::new());
        let mut at = 0;
        for block in 0..self.blocks() {
            let _ = self.block_counts(block, &mut counts);
            let mut result = Ok(());
            self.records(block, |slot, p, _| {
                let count = counts.get(slot).copied().unwrap_or(0) as usize;
                posted.clear();
                postings.rows(at, at + count, &mut posted);
                at += count;
                result = ok(posted.len() == count
                    && posted.is_sorted_by(|a, b| a < b)
                    && posted.iter().all(|&row| {
                        let (word, bit) = (row as usize / 64, row % 64);
                        let fresh = seen[word] >> bit & 1 == 0;
                        seen[word] |= 1 << bit;
                        fresh && self.keys.get(row as usize) as usize == p
                    }));
                match result {
                    Ok(()) => ControlFlow::Continue(()),
                    Err(_) => ControlFlow::Break(()),
                }
            });
            result?;
        }
        ok(at == rows)
    }

    /// Checks the blocks of `range`, whose records' start bits are `bits`,
    /// and returns their names. Names ascend from the last name of the
    /// block before. Records are read as every reader reads them, then
    /// checked to lie inside their block: the head shares nothing, every
    /// other record at most the head, and each has a suffix of a byte or
    /// more.
    fn check_blocks(&self, range: Range<usize>, bits: &mut [u64]) -> Result<u64, DecodeError> {
        let base = self.span(range.start).0;
        let mut previous = Vec::new();
        if let Some(before) = range.start.checked_sub(1) {
            // The block before is another range's to check.
            let at = self.span(before).0;
            let mut last = at;
            self.records(before, |_, p, _| {
                last = p;
                ControlFlow::Continue(())
            });
            self.name_at(at, last).push_to(&mut previous);
        }
        let (mut distinct, mut name, mut counts) = (0, Vec::new(), Vec::new());
        for block in range {
            let (at, end) = self.span(block);
            let head = self.record(at);
            let (mut slots, mut last) = (0, at);
            let mut check = |slot: usize, p: usize, record: Record| {
                let shares = match slot {
                    0 => record.shared == 0,
                    _ => record.shared <= head.end - head.suffix,
                };
                ok(shares && record.suffix < record.end && record.end <= end)?;
                name.clear();
                self.name_at(at, p).push_to(&mut name);
                ok(!name.contains(&0) && name > previous)?;
                std::mem::swap(&mut name, &mut previous);
                let bit = p - base;
                bits[bit / 64] |= 1 << (bit % 64);
                (slots, last) = (slot + 1, p);
                Ok(())
            };
            let mut result = Ok(());
            self.records(block, |slot, p, record| match check(slot, p, record) {
                Ok(()) => ControlFlow::Continue(()),
                Err(error) => {
                    result = Err(error);
                    ControlFlow::Break(())
                }
            });
            result?;
            // A unit holds fewer records than a key's 256 slots, and a head
            // longer than a unit fills its block alone, so every record
            // starts in its block's first unit.
            ok(slots > 0 && (end - at == 1 << UNIT_SHIFT || last == at))?;
            let whole = self.block_counts(block, &mut counts);
            let valid = |&count: &u32| count >= 1 && count <= self.rows;
            ok(whole && counts.len() == slots && counts.iter().all(valid))?;
            let rows: u64 = counts.iter().map(|&count| u64::from(count)).sum();
            ok(self.starts.get(block) + rows == self.starts.get(block + 1))?;
            distinct += slots as u64;
        }
        Ok(distinct)
    }
}
