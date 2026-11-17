//! Writing the names image: sort the rows' names on up to
//! [`BUILD_THREADS`] threads, then front-code them in order (D149). Every
//! engine open used to sort them (D133); a checkpoint now does it once, at
//! write. The sort moves row numbers, never names: the names stay where
//! [`RowNames`] put them.

use intpack::pfor128;

use super::{END, HEADER, MAX_SHARED, PAD, Packed, UNIT, UNIT_SHIFT, VALUES, put_varint};
use crate::fan_out::fan_out;

/// Every row's name, back to back in row order: what [`write()`] sorts.
#[derive(Default)]
pub(crate) struct RowNames {
    bytes: Vec<u8>,
    /// Each row's start in `bytes`, then the end.
    starts: Vec<u32>,
}

impl RowNames {
    /// Adds the next row's name; `false`, adding nothing, when the name
    /// passes 64 KiB or all of them 4 GiB.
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

    /// The row's name's eight bytes from `depth`: see [`prefix`].
    fn digit(&self, row: u32, depth: usize) -> u64 {
        prefix(self.get(row).get(depth..).unwrap_or_default())
    }
}

/// Below this many rows [`write()`] stays on the calling thread: starting
/// threads would cost more than the work.
const PARALLEL_ROWS: usize = 16_384;
/// The most threads a write uses.
const BUILD_THREADS: usize = 8;

/// The names image of `names`, or `None` when its records would pass the
/// 4 GiB a row key addresses.
pub(crate) fn write(names: RowNames) -> Option<Vec<u8>> {
    let threads = match names.rows() < PARALLEL_ROWS {
        true => 1,
        false => crate::fan_out::cores().min(BUILD_THREADS),
    };
    let sorted = sort(&names, threads);
    encode(names, sorted, threads)
}

/// The rows' names sorted and interned: each distinct name in order with
/// its rows, and each row's distinct name.
struct Sorted {
    /// Each distinct name's first row, which holds its bytes.
    distinct: Vec<u32>,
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

/// A row's place in its part's sort: eight bytes of its name, as
/// [`RowNames::digit`] gives them, then its index in the part's rows.
#[derive(Clone, Copy)]
struct Entry {
    key: u64,
    at: u32,
}

/// One name range's share of the sort: its distinct names in order, each
/// as its first row, and their row counts.
struct Part {
    firsts: Vec<u32>,
    counts: Vec<u32>,
}

impl Part {
    /// Sorts the names of `rows` (ascending), fills `posts` with the same
    /// rows grouped by name in name order, and leaves each row's local key
    /// in its place in `rows`.
    ///
    /// The sort is by eight name bytes at a time, as 16-byte entries: a run
    /// of equal keys whose names go on past those bytes is keyed again from
    /// the next eight and sorted again. A run whose names all end within
    /// them is one name, its rows ascending since `at` breaks ties. Names
    /// hold no NUL, so a key's zero padding is the name's end; a NUL would
    /// only make names that differ in length look alike, which the length
    /// split below settles.
    fn build(names: &RowNames, rows: &mut [u32], posts: &mut [u32]) -> Self {
        let mut entries: Vec<Entry> = rows
            .iter()
            .enumerate()
            .map(|(at, &row)| Entry {
                key: names.digit(row, 0),
                at: at as u32,
            })
            .collect();
        // The first entry of each distinct name, as a bit per entry.
        let mut firsts_at = vec![0u64; entries.len().div_ceil(64)];
        let mut mark = |i: usize| firsts_at[i / 64] |= 1 << (i % 64);
        let mut runs = vec![(0, entries.len(), 0)];
        while let Some((from, to, depth)) = runs.pop() {
            let run = &mut entries[from..to];
            if depth > 0 {
                for entry in run.iter_mut() {
                    entry.key = names.digit(rows[entry.at as usize], depth);
                }
            }
            run.sort_unstable_by_key(|entry| (entry.key, entry.at));
            let mut i = 0;
            while i < run.len() {
                let key = run[i].key;
                let j = i + run[i..].partition_point(|entry| entry.key == key);
                let len = |entry: &Entry| names.get(rows[entry.at as usize]).len();
                if run[i..j].iter().any(|entry| len(entry) > depth + 8) {
                    runs.push((from + i, from + j, depth + 8));
                } else if run[i..j].iter().all(|entry| len(entry) == len(&run[i])) {
                    mark(from + i);
                } else {
                    run[i..j].sort_unstable_by_key(|entry| (len(entry), entry.at));
                    for k in i..j {
                        if k == i || len(&run[k]) != len(&run[k - 1]) {
                            mark(from + k);
                        }
                    }
                }
                i = j;
            }
        }
        let (mut firsts, mut counts) = (Vec::new(), Vec::<u32>::new());
        for (i, entry) in entries.iter().enumerate() {
            let row = rows[entry.at as usize];
            if firsts_at[i / 64] >> (i % 64) & 1 == 1 {
                firsts.push(row);
                counts.push(0);
            }
            posts[i] = row;
            *counts
                .last_mut()
                .unwrap_or_else(|| unreachable!("entry 0 is a first")) += 1;
        }
        let mut key = 0u32;
        for (i, entry) in entries.iter().enumerate() {
            if i > 0 && firsts_at[i / 64] >> (i % 64) & 1 == 1 {
                key += 1;
            }
            rows[entry.at as usize] = key;
        }
        Self { firsts, counts }
    }
}

/// Sorts on `threads` threads, the calling thread among them
/// ([`fan_out`]); the result is the same at every count, and with one
/// nothing is spawned.
///
/// Rows are split by name range, not by row: names are cut at sampled
/// [`prefix`] splitters, so every part's distinct names sort after the
/// previous part's and the parts' sorted tables concatenate into the whole
/// one. Each part sorts and posts its own names; no merge is needed. A part
/// sorts 16 bytes per row; the split adds a byte per row.
fn sort(names: &RowNames, threads: usize) -> Sorted {
    // Four parts a thread, so that the parts being sorted at once hold a
    // quarter of the rows' sort entries.
    let parts = (4 * threads).clamp(1, u8::MAX as usize);
    let rows = names.rows();
    let splitters = splitters(names, parts);
    // Each row's part, by row chunk.
    let chunk = rows.div_ceil(threads * 16).max(1);
    let mut part = vec![0u8; rows];
    fan_out(
        part.chunks_mut(chunk).enumerate().collect(),
        threads,
        |(c, out)| {
            for (i, slot) in out.iter_mut().enumerate() {
                let key = prefix(names.get((c * chunk + i) as u32));
                *slot = splitters.partition_point(|&s| s <= key) as u8;
            }
        },
    );
    // By part: its rows, ascending, sorted and posted, in its span of one
    // array for each; its rows' places then hold their local keys.
    let mut sizes = vec![0; parts];
    for &p in &part {
        sizes[usize::from(p)] += 1;
    }
    let (mut by_part, mut posts) = (vec![0u32; rows], vec![0u32; rows]);
    let spans = (0..parts as u8)
        .zip(spans(&mut by_part, &sizes))
        .zip(spans(&mut posts, &sizes));
    let built = fan_out(spans.collect(), threads, |((p, rows), posts)| {
        let mine = (0..part.len() as u32).filter(|&row| part[row as usize] == p);
        for (slot, row) in rows.iter_mut().zip(mine) {
            *slot = row;
        }
        Part::build(names, rows, posts)
    });
    // Each row's distinct name, read back in row order: its part's first
    // name, then its local key.
    let (mut next, mut firsts) = (Vec::with_capacity(parts), Vec::with_capacity(parts));
    let (mut at, mut distinct_count) = (0, 0);
    for (part, size) in built.iter().zip(&sizes) {
        next.push(at);
        firsts.push(distinct_count as u32);
        at += size;
        distinct_count += part.firsts.len();
    }
    let ids = part
        .iter()
        .map(|&p| {
            let p = usize::from(p);
            next[p] += 1;
            firsts[p] + by_part[next[p] - 1]
        })
        .collect();
    drop((part, by_part));
    let (mut distinct, mut counts) = (
        Vec::with_capacity(distinct_count),
        Vec::with_capacity(distinct_count),
    );
    for part in built {
        distinct.extend(part.firsts);
        counts.extend(part.counts);
    }
    Sorted {
        distinct,
        counts,
        posts,
        ids,
    }
}

/// `all` cut into consecutive spans of `sizes`.
fn spans<'a>(mut all: &'a mut [u32], sizes: &[usize]) -> Vec<&'a mut [u32]> {
    let mut spans = Vec::with_capacity(sizes.len());
    for &size in sizes {
        let (span, rest) = std::mem::take(&mut all).split_at_mut(size);
        spans.push(span);
        all = rest;
    }
    spans
}

/// Writes a record at the start of `out`, which holds it.
fn put_record(out: &mut [u8], shared: usize, suffix: &[u8]) {
    out[0] = shared as u8;
    let at = match u8::try_from(suffix.len()) {
        Ok(len) if len < 255 => {
            out[1] = len;
            2
        }
        _ => {
            out[1] = 255;
            // A name is under 64 KiB, checked as it was added.
            out[2..4].copy_from_slice(&(suffix.len() as u16).to_le_bytes());
            4
        }
    };
    out[at..at + suffix.len()].copy_from_slice(suffix);
}

fn record_len(suffix: usize) -> usize {
    2 + suffix + if suffix < 255 { 0 } else { 2 }
}

/// The blocks being laid out: the records' length so far, where each
/// unfilled block's END goes, and each block's packed fields. Positions
/// are in the records.
#[derive(Default)]
struct Blocks {
    len: usize,
    ends: Vec<usize>,
    units: Vec<u64>,
    starts: Vec<u64>,
    counts_at: Vec<u64>,
    counts: Vec<u8>,
}

impl Blocks {
    /// Opens a block at the end of the records, its first name's postings
    /// starting at `start`.
    fn open(&mut self, start: u64) -> usize {
        let at = self.len;
        self.units.push((at >> UNIT_SHIFT) as u64);
        self.starts.push(start);
        self.counts_at.push(self.counts.len() as u64);
        at
    }

    /// Ends the block at `at`, whose names have `counts` rows: marks its
    /// end unless it is full, pads it to the next unit, and stores its
    /// counts unless all are 1.
    fn close(&mut self, at: usize, counts: &[u32]) {
        let cap = (self.len - at).max(1).next_multiple_of(UNIT);
        if self.len - at < cap {
            self.ends.push(self.len);
        }
        self.len = at + cap;
        if counts.iter().any(|&c| c != 1) {
            for &c in counts {
                put_varint(&mut self.counts, c.into());
            }
        }
    }
}

/// Front-codes `sorted`, whose names are `names`', into an image (module
/// doc), in the one buffer. Each input is dropped once read: postings
/// first, then the records, which are the last to need the names, then the
/// keys.
fn encode(names: RowNames, sorted: Sorted, threads: usize) -> Option<Vec<u8>> {
    let Sorted {
        distinct,
        mut counts,
        posts,
        mut ids,
    } = sorted;
    let rows = ids.len();
    let distinct_count = distinct.len();

    // Postings: per name, its first row and then gaps, in blocks of VALUES.
    let (mut payload, mut offsets) = (Vec::new(), vec![0u64]);
    let (mut block, mut n) = ([0u32; VALUES], 0);
    let mut flush = |block: &[u32; VALUES], payload: &mut Vec<u8>| {
        pfor128::encode(block, payload);
        offsets.push(payload.len() as u64);
    };
    let mut posts = posts.iter().copied();
    for &count in &counts {
        let mut previous = None;
        for row in posts.by_ref().take(count as usize) {
            block[n] = previous.map_or(row, |p: u32| row - p - 1);
            previous = Some(row);
            n += 1;
            if n == VALUES {
                flush(&block, &mut payload);
                n = 0;
            }
        }
    }
    if n > 0 {
        block[n..].fill(0);
        flush(&block, &mut payload);
    }
    drop(posts);

    // Records, in three passes. First, by name chunk: each name's length,
    // and how many bytes it shares with the name before it, up to
    // MAX_SHARED. Reading the names in sorted order is a random read of
    // the rows, which is why it is shared out.
    let chunks = |n: usize| n.div_ceil(threads * 16).max(1);
    let chunk = chunks(distinct_count);
    let mut shared = vec![0u8; distinct_count];
    let mut name_lens = vec![0u16; distinct_count];
    let work = shared.chunks_mut(chunk).zip(name_lens.chunks_mut(chunk));
    fan_out(
        work.enumerate().collect(),
        threads,
        |(c, (shared, name_lens))| {
            let mut before = (c > 0).then(|| names.get(distinct[c * chunk - 1]));
            for (i, (shared, len)) in shared.iter_mut().zip(name_lens).enumerate() {
                let name = names.get(distinct[c * chunk + i]);
                // A name is under 64 KiB, checked as it was added.
                *len = name.len() as u16;
                if let Some(before) = before {
                    let common = before.iter().zip(name).take_while(|(x, y)| x == y).count();
                    *shared = common.min(MAX_SHARED) as u8;
                }
                before = Some(name);
            }
        },
    );

    // Second, in order: the blocks. A name shares with its block's head
    // the least any name since the head shares with the one before it.
    // `shared` becomes what each record shares, and `counts`, once its
    // block has closed, each name's key.
    let mut blocks = Blocks::default();
    let mut start = 0u64;
    // The open block: where it starts, its first name, and what the names
    // so far share with its head.
    let mut open: Option<(usize, usize, u8)> = None;
    let mut keys = Vec::new();
    let close = |blocks: &mut Blocks, at, first, to, keys: &mut Vec<u32>, counts: &mut [u32]| {
        blocks.close(at, &counts[first..to]);
        counts[first..to].copy_from_slice(keys);
        keys.clear();
    };
    for id in 0..distinct_count {
        let len = usize::from(name_lens[id]);
        if let Some((at, first, with_head)) = open {
            let with_head = with_head.min(shared[id]);
            let record = record_len(len - usize::from(with_head));
            if blocks.len - at + record <= UNIT {
                keys.push(u32::try_from(blocks.len).ok()?);
                shared[id] = with_head;
                blocks.len += record;
                start += u64::from(counts[id]);
                open = Some((at, first, with_head));
                continue;
            }
            close(&mut blocks, at, first, id, &mut keys, &mut counts);
        }
        let at = blocks.open(start);
        keys.push(u32::try_from(at).ok()?);
        shared[id] = 0;
        blocks.len += record_len(len);
        start += u64::from(counts[id]);
        open = Some((at, id, u8::MAX));
        // A head longer than a unit takes whole units to itself.
        if blocks.len - at > UNIT {
            close(&mut blocks, at, id, id + 1, &mut keys, &mut counts);
            open = None;
        }
    }
    if let Some((at, first, _)) = open {
        close(
            &mut blocks,
            at,
            first,
            distinct_count,
            &mut keys,
            &mut counts,
        );
    }
    drop(name_lens);
    let key = counts;
    let block_count = blocks.units.len();
    blocks.open(start);
    if blocks.len >= 1 << 32 {
        return None;
    }

    // Third, by name chunk again: the records, each at its key.
    let records = blocks.len;
    let mut image = vec![0u8; HEADER + records + PAD];
    for &end in &blocks.ends {
        image[HEADER + end] = END;
    }
    let mut spans = Vec::new();
    let mut rest = &mut image[HEADER..HEADER + records];
    let mut base = 0;
    for from in (0..distinct_count).step_by(chunk) {
        let to = (from + chunk).min(distinct_count);
        let end = key.get(to).map_or(records, |&key| key as usize);
        let (span, tail) = std::mem::take(&mut rest).split_at_mut(end - base);
        spans.push((span, base, from..to));
        (rest, base) = (tail, end);
    }
    fan_out(spans, threads, |(span, base, ids)| {
        for id in ids {
            let name = names.get(distinct[id]);
            let shared = usize::from(shared[id]);
            put_record(
                &mut span[key[id] as usize - base..],
                shared,
                &name[shared..],
            );
        }
    });
    drop((names, distinct, shared));

    // Each row's key, by row chunk.
    let chunk = chunks(rows);
    fan_out(ids.chunks_mut(chunk).collect(), threads, |ids| {
        for id in ids {
            *id = key[*id as usize];
        }
    });
    drop(key);
    let key_of = ids;

    let Blocks {
        units,
        starts,
        counts_at,
        counts: counts_part,
        ..
    } = blocks;
    let mut lens = [0u64; super::PARTS];
    lens[0] = (records + PAD) as u64;
    let mut part = |i: usize, image: &mut Vec<u8>, write: &mut dyn FnMut(&mut Vec<u8>)| {
        let before = image.len();
        write(image);
        lens[i] = (image.len() - before) as u64;
    };
    part(1, &mut image, &mut |out| {
        Packed::write(units.iter().copied(), out)
    });
    part(2, &mut image, &mut |out| {
        Packed::write(starts.iter().copied(), out)
    });
    part(3, &mut image, &mut |out| {
        Packed::write(counts_at.iter().copied(), out)
    });
    part(4, &mut image, &mut |out| {
        out.extend_from_slice(&counts_part)
    });
    part(5, &mut image, &mut |out| {
        Packed::write(key_of.iter().map(|&key| u64::from(key)), out)
    });
    drop(key_of);
    part(6, &mut image, &mut |out| {
        Packed::write(offsets.iter().copied(), out)
    });
    part(7, &mut image, &mut |out| out.extend_from_slice(&payload));
    drop(payload);

    for (i, word) in [rows as u32, distinct_count as u32, block_count as u32, 0]
        .into_iter()
        .enumerate()
    {
        image[4 * i..4 * i + 4].copy_from_slice(&word.to_le_bytes());
    }
    for (i, len) in lens.iter().enumerate() {
        image[16 + 8 * i..24 + 8 * i].copy_from_slice(&len.to_le_bytes());
    }
    image.shrink_to_fit();
    debug_assert!(
        super::Names::open(&image, rows as u32)
            .and_then(|names| names.verify())
            .is_ok(),
        "the names image written fails its own check"
    );
    Some(image)
}

#[cfg(test)]
pub(super) fn write_with(names: RowNames, threads: usize) -> Option<Vec<u8>> {
    let sorted = sort(&names, threads);
    encode(names, sorted, threads)
}
