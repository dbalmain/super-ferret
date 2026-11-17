//! Writing the names image: sort and intern the rows' names on up to
//! [`BUILD_THREADS`] threads, then front-code them in order (D149). The sort
//! is the one every engine open used to run (D133); a checkpoint now runs it
//! once, at write.

use std::collections::HashMap;
use std::hash::{BuildHasherDefault, Hasher};

use intpack::pfor128;

use super::{END, HEADER, MAX_SHARED, PAD, Packed, UNIT, UNIT_SHIFT, VALUES, put_varint};
use crate::fan_out::fan_out;

/// Every row's name in one heap, in row order: what [`write`] sorts.
#[derive(Default)]
pub(crate) struct RowNames {
    bytes: Vec<u8>,
    /// Each row's start in `bytes`, then the end.
    starts: Vec<u32>,
}

impl RowNames {
    /// Room for `rows` names.
    pub(crate) fn with_rows(rows: usize) -> Self {
        let mut starts = Vec::with_capacity(rows + 1);
        starts.push(0);
        Self {
            bytes: Vec::new(),
            starts,
        }
    }

    /// Adds the next row's name; `false`, adding nothing, when the name
    /// passes 64 KiB or the heap 4 GiB.
    pub(crate) fn push(&mut self, name: super::NameBytes<'_>) -> bool {
        let end = u32::try_from(self.bytes.len() + name.len());
        let (Ok(end), true) = (end, name.len() <= usize::from(u16::MAX)) else {
            return false;
        };
        name.push_to(&mut self.bytes);
        if self.starts.is_empty() {
            self.starts.push(0);
        }
        self.starts.push(end);
        true
    }

    pub(crate) fn rows(&self) -> usize {
        self.starts.len().saturating_sub(1)
    }

    fn get(&self, row: u32) -> &[u8] {
        let row = row as usize;
        &self.bytes[self.starts[row] as usize..self.starts[row + 1] as usize]
    }
}

/// Below this many rows [`write`] stays on the calling thread: starting
/// threads would cost more than the work.
const PARALLEL_ROWS: usize = 16_384;
/// The most threads a write uses.
const BUILD_THREADS: usize = 8;

/// The names image of `names`, or `None` when its records would pass the
/// 4 GiB a row key addresses.
pub(crate) fn write(names: &RowNames) -> Option<Vec<u8>> {
    let threads = match names.rows() < PARALLEL_ROWS {
        true => 1,
        false => crate::fan_out::cores().min(BUILD_THREADS),
    };
    encode(&sort(names, threads))
}

/// The rows' names sorted and interned: each distinct name in order with
/// its rows, and each row's distinct name.
struct Sorted<'n> {
    distinct: Vec<&'n [u8]>,
    counts: Vec<u32>,
    /// Each distinct name's rows, ascending, one name after another.
    posts: Vec<u32>,
    /// Each row's index in `distinct`.
    ids: Vec<u32>,
}

/// `name`'s first eight bytes as a big-endian number, zero-padded: the
/// sort's first key and the split's.
fn prefix(name: &[u8]) -> u64 {
    let mut bytes = [0; 8];
    let n = name.len().min(8);
    bytes[..n].copy_from_slice(&name[..n]);
    u64::from_be_bytes(bytes)
}

/// `parts - 1` ascending [`prefix`] values cutting a sample of the names
/// into `parts` ranges of about equal size. Equal prefixes always fall in
/// one part, so every name of a part sorts before every name of the next.
fn splitters(names: &RowNames, parts: usize) -> Vec<u64> {
    let rows = names.rows();
    if parts == 1 || rows == 0 {
        return Vec::new();
    }
    let samples = rows.min(256 * parts);
    let mut sample: Vec<u64> = (0..samples)
        .map(|i| prefix(names.get((i * rows / samples) as u32)))
        .collect();
    sample.sort_unstable();
    (1..parts).map(|p| sample[p * samples / parts]).collect()
}

/// The intern table's hasher: the rustc mixing step, eight bytes at a time,
/// as `ferret-policy`'s matcher maps use, which this crate may not depend on.
/// Names come from the indexed tree, so SipHash's collision resistance buys
/// nothing a colliding name could take beyond extra comparisons, and it was
/// a tenth of a one-shot `ferret search`.
#[derive(Default)]
struct NameHasher(u64);

impl NameHasher {
    fn add(&mut self, word: u64) {
        self.0 = (self.0.rotate_left(5) ^ word).wrapping_mul(0x51_7c_c1_b7_27_22_0a_95);
    }
}

impl Hasher for NameHasher {
    fn write(&mut self, bytes: &[u8]) {
        let mut chunks = bytes.chunks_exact(8);
        for chunk in &mut chunks {
            let mut word = [0; 8];
            word.copy_from_slice(chunk);
            self.add(u64::from_le_bytes(word));
        }
        let rest = chunks.remainder();
        if !rest.is_empty() {
            let mut word = [0; 8];
            word[..rest.len()].copy_from_slice(rest);
            self.add(u64::from_le_bytes(word));
        }
    }

    fn write_usize(&mut self, value: usize) {
        self.add(value as u64);
    }

    fn finish(&self) -> u64 {
        self.0
    }
}

/// The most a part's intern table reserves before it sees its names.
const RESERVE: usize = 1 << 16;

/// One name range's share of the sort: its distinct names in order and
/// their row counts.
struct Part<'n> {
    names: Vec<&'n [u8]>,
    counts: Vec<u32>,
}

impl<'n> Part<'n> {
    /// Interns the names of `rows` (ascending), fills `posts` with the same
    /// rows grouped by name in name order, and leaves each row's local key
    /// in its place in `rows`.
    fn build(names: &'n RowNames, rows: &mut [u32], posts: &mut [u32]) -> Self {
        // Half the rows, as a first guess at the distinct names, up to
        // RESERVE: names repeat. On a 10M-row catalog with 133k distinct
        // names, reserving half of every part's rows cost 55 MB of peak RSS
        // and 25 ms.
        let mut lookup: HashMap<_, _, BuildHasherDefault<NameHasher>> =
            HashMap::with_capacity_and_hasher((rows.len() / 2).min(RESERVE), Default::default());
        let mut keys = Vec::with_capacity(rows.len());
        for &row in rows.iter() {
            let next = lookup.len() as u32;
            keys.push(*lookup.entry(names.get(row)).or_insert(next));
        }
        // A name's first eight bytes, big-endian and zero-padded, order as
        // the name does wherever they differ; comparing them first keeps
        // most comparisons out of `memcmp` and off the heap.
        let mut distinct: Vec<_> = lookup
            .into_iter()
            .map(|(name, old)| (prefix(name), name, old))
            .collect();
        distinct.sort_unstable_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(b.1)));
        let mut remap = vec![0u32; distinct.len()];
        for (key, &(_, _, old)) in distinct.iter().enumerate() {
            remap[old as usize] = key as u32;
        }
        for key in &mut keys {
            *key = remap[*key as usize];
        }
        // One row array and a prefix sum, rather than one allocation per name.
        let mut counts = vec![0u32; distinct.len()];
        for &key in &keys {
            counts[key as usize] += 1;
        }
        let mut next = Vec::with_capacity(counts.len());
        let mut at = 0;
        for &count in &counts {
            next.push(at);
            at += count as usize;
        }
        for (&row, &key) in rows.iter().zip(&keys) {
            posts[next[key as usize]] = row;
            next[key as usize] += 1;
        }
        rows.copy_from_slice(&keys);
        Self {
            names: distinct.into_iter().map(|(_, name, _)| name).collect(),
            counts,
        }
    }
}

/// How [`sort`] divides its rows: into `parts` name ranges, and into row
/// chunks of `chunk` for the passes that go by row, on up to `threads`
/// threads.
struct Split {
    parts: usize,
    chunk: usize,
    threads: usize,
}

impl Split {
    /// Pass 1, by row chunk: each row's part, and each chunk's count per part.
    fn assign(&self, names: &RowNames, splitters: &[u64]) -> (Vec<u8>, Vec<Vec<usize>>) {
        let (parts, chunk) = (self.parts, self.chunk);
        let mut part = vec![0u8; names.rows()];
        let counts = fan_out(
            part.chunks_mut(chunk).enumerate().collect(),
            self.threads,
            |(c, out)| {
                let mut counts = vec![0; parts];
                for (i, slot) in out.iter_mut().enumerate() {
                    let key = prefix(names.get((c * chunk + i) as u32));
                    let p = splitters.partition_point(|&s| s <= key);
                    *slot = p as u8;
                    counts[p] += 1;
                }
                counts
            },
        );
        (part, counts)
    }

    /// Pass 2, by row chunk: rows grouped by part, ascending within each.
    /// Chunk c's rows of part p go after earlier chunks' rows of part p.
    fn group(&self, part: &[u8], counts: &[Vec<usize>]) -> Vec<u32> {
        let (parts, chunk) = (self.parts, self.chunk);
        let mut by_part = vec![0u32; part.len()];
        let mut slots: Vec<Vec<&mut [u32]>> = (0..counts.len()).map(|_| Vec::new()).collect();
        let mut rest = &mut by_part[..];
        for p in 0..parts {
            for (c, counts) in counts.iter().enumerate() {
                let (here, tail) = rest.split_at_mut(counts[p]);
                slots[c].push(here);
                rest = tail;
            }
        }
        let work = slots.into_iter().enumerate().zip(part.chunks(chunk));
        fan_out(work.collect(), self.threads, |((c, mut slots), part)| {
            let mut next = vec![0; parts];
            for (i, &p) in part.iter().enumerate() {
                let p = p as usize;
                slots[p][next[p]] = (c * chunk + i) as u32;
                next[p] += 1;
            }
        });
        by_part
    }

    /// Pass 4, by row chunk: each row's global id, read back in row order
    /// from its part's local keys (now in `by_part`).
    fn ids(
        &self,
        part: &[u8],
        counts: &[Vec<usize>],
        sizes: &[usize],
        by_part: &[u32],
        firsts: &[u32],
    ) -> Vec<u32> {
        let (parts, chunk) = (self.parts, self.chunk);
        let mut ids = vec![0u32; part.len()];
        let mut starts = vec![0usize; parts];
        for p in 1..parts {
            starts[p] = starts[p - 1] + sizes[p - 1];
        }
        let mut work = Vec::new();
        for ((ids, part), counts) in ids.chunks_mut(chunk).zip(part.chunks(chunk)).zip(counts) {
            work.push((ids, part, starts.clone()));
            for p in 0..parts {
                starts[p] += counts[p];
            }
        }
        fan_out(work, self.threads, |(ids, part, mut next)| {
            for (id, &p) in ids.iter_mut().zip(part) {
                let p = p as usize;
                *id = firsts[p] + by_part[next[p]];
                next[p] += 1;
            }
        });
        ids
    }
}

/// Sorts on `threads` threads, the calling thread among them
/// ([`fan_out`]); the result is the same at every count, and with one
/// nothing is spawned.
///
/// Rows are split by name range, not by row: names are cut at sampled
/// [`prefix`] splitters, so every part's distinct names sort after the
/// previous part's and the parts' sorted tables concatenate into the whole
/// one. Each part interns, sorts and posts its own names; no merge is
/// needed. Interning streams rows and sorts only distinct names, never one
/// borrowed slice per row; the split adds a byte and a row number per row.
fn sort(names: &RowNames, threads: usize) -> Sorted<'_> {
    let parts = threads.clamp(1, u8::MAX as usize);
    let total = names.rows();
    let splitters = splitters(names, parts);
    let split = Split {
        parts,
        chunk: total.div_ceil(parts).max(1),
        threads,
    };
    let (part, counts) = split.assign(names, &splitters);
    let sizes: Vec<usize> = (0..parts)
        .map(|p| counts.iter().map(|c| c[p]).sum())
        .collect();
    let mut by_part = split.group(&part, &counts);
    // Pass 3, by part: intern, sort and post. A part's postings take the
    // same span of the row array as its rows, since its keys are
    // contiguous; its local keys then overwrite its rows.
    let mut posts = vec![0u32; total];
    let built = {
        let (mut rows_rest, mut posts_rest) = (&mut by_part[..], &mut posts[..]);
        let spans = sizes
            .iter()
            .map(|&size| {
                let (rows, tail) = std::mem::take(&mut rows_rest).split_at_mut(size);
                rows_rest = tail;
                let (posts, tail) = std::mem::take(&mut posts_rest).split_at_mut(size);
                posts_rest = tail;
                (rows, posts)
            })
            .collect();
        fan_out(spans, threads, |(rows, posts)| {
            Part::build(names, rows, posts)
        })
    };
    let firsts: Vec<u32> = built
        .iter()
        .scan(0u32, |next, part| {
            let first = *next;
            *next += part.names.len() as u32;
            Some(first)
        })
        .collect();
    let ids = split.ids(&part, &counts, &sizes, &by_part, &firsts);
    let (mut distinct, mut all_counts) = (Vec::new(), Vec::new());
    for part in built {
        distinct.extend(part.names);
        all_counts.extend(part.counts);
    }
    Sorted {
        distinct,
        counts: all_counts,
        posts,
        ids,
    }
}

fn put_record(out: &mut Vec<u8>, shared: usize, suffix: &[u8]) {
    out.push(shared as u8);
    match u8::try_from(suffix.len()) {
        Ok(len) if len < 255 => out.push(len),
        _ => {
            out.push(255);
            let len = u16::try_from(suffix.len()).expect("a name is under 64 KiB, checked at add");
            out.extend_from_slice(&len.to_le_bytes());
        }
    }
    out.extend_from_slice(suffix);
}

fn record_len(suffix: usize) -> usize {
    2 + suffix + if suffix < 255 { 0 } else { 2 }
}

/// The blocks being written: the records and each block's packed fields.
#[derive(Default)]
struct Blocks {
    records: Vec<u8>,
    units: Vec<u64>,
    starts: Vec<u64>,
    counts_at: Vec<u64>,
    counts: Vec<u8>,
}

impl Blocks {
    /// Opens a block at the end of the records, its first name's postings
    /// starting at `start`.
    fn open(&mut self, start: u64) -> usize {
        let at = self.records.len();
        self.units.push((at >> UNIT_SHIFT) as u64);
        self.starts.push(start);
        self.counts_at.push(self.counts.len() as u64);
        at
    }

    /// Ends the block at `at`, whose names have `counts` rows: marks its
    /// end unless it is full, pads it to the next unit, and stores its
    /// counts unless all are 1.
    fn close(&mut self, at: usize, counts: &[u32]) {
        let cap = (self.records.len() - at).max(1).next_multiple_of(UNIT);
        if self.records.len() - at < cap {
            self.records.push(END);
        }
        self.records.resize(at + cap, 0);
        if counts.iter().any(|&c| c != 1) {
            for &c in counts {
                put_varint(&mut self.counts, c.into());
            }
        }
    }
}

/// Front-codes `sorted` into an image (module doc).
fn encode(sorted: &Sorted<'_>) -> Option<Vec<u8>> {
    let Sorted {
        distinct,
        counts,
        posts,
        ids,
    } = sorted;
    let mut blocks = Blocks::default();
    let mut key_of = vec![0u32; distinct.len()];
    let mut start = 0u64;
    // The open block: where it starts, its head, and its first name.
    let mut open: Option<(usize, &[u8], usize)> = None;
    for (id, &name) in distinct.iter().enumerate() {
        if let Some((at, head, first)) = open {
            let shared = head
                .iter()
                .zip(name)
                .take_while(|(x, y)| x == y)
                .count()
                .min(MAX_SHARED);
            let pos = blocks.records.len() - at;
            if pos + record_len(name.len() - shared) <= UNIT {
                key_of[id] = u32::try_from(blocks.records.len()).ok()?;
                put_record(&mut blocks.records, shared, &name[shared..]);
                start += u64::from(counts[id]);
                continue;
            }
            blocks.close(at, &counts[first..id]);
        }
        let at = blocks.open(start);
        key_of[id] = u32::try_from(at).ok()?;
        put_record(&mut blocks.records, 0, name);
        start += u64::from(counts[id]);
        open = Some((at, name, id));
        // A head longer than a unit takes whole units to itself.
        if blocks.records.len() - at > UNIT {
            blocks.close(at, &counts[id..id + 1]);
            open = None;
        }
    }
    if let Some((at, _, first)) = open {
        blocks.close(at, &counts[first..]);
    }
    let block_count = blocks.units.len();
    blocks.open(start);
    if blocks.records.len() >= 1 << 32 {
        return None;
    }
    blocks.records.extend_from_slice(&[0; PAD]);

    // Postings: per name, its first row and then gaps, in blocks of VALUES.
    let mut stream = Vec::with_capacity(posts.len().next_multiple_of(VALUES));
    let mut at = 0;
    for &count in counts {
        let rows = &posts[at..at + count as usize];
        stream.push(rows[0]);
        stream.extend(rows.windows(2).map(|pair| pair[1] - pair[0] - 1));
        at += count as usize;
    }
    stream.resize(stream.len().next_multiple_of(VALUES), 0);
    let (mut payload, mut offsets) = (Vec::new(), vec![0u64]);
    for block in stream.chunks_exact(VALUES) {
        pfor128::encode(block, &mut payload);
        offsets.push(payload.len() as u64);
    }

    let mut parts: [Vec<u8>; super::PARTS] = Default::default();
    let [records, units, starts, counts_at, counts_part, keys, offsets_part, payload_part] =
        &mut parts;
    *records = blocks.records;
    Packed::write(blocks.units.into_iter(), units);
    Packed::write(blocks.starts.into_iter(), starts);
    Packed::write(blocks.counts_at.into_iter(), counts_at);
    *counts_part = blocks.counts;
    Packed::write(ids.iter().map(|&id| u64::from(key_of[id as usize])), keys);
    Packed::write(offsets.into_iter(), offsets_part);
    *payload_part = payload;

    let mut image = Vec::with_capacity(HEADER + parts.iter().map(Vec::len).sum::<usize>());
    for word in [
        ids.len() as u32,
        distinct.len() as u32,
        block_count as u32,
        0,
    ] {
        image.extend_from_slice(&word.to_le_bytes());
    }
    for part in &parts {
        image.extend_from_slice(&(part.len() as u64).to_le_bytes());
    }
    for part in &parts {
        image.extend_from_slice(part);
    }
    Some(image)
}

#[cfg(test)]
pub(super) fn write_with(names: &RowNames, threads: usize) -> Option<Vec<u8>> {
    encode(&sort(names, threads))
}
