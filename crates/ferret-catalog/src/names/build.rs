//! Writing the names image: sort the rows' names on up to
//! [`BUILD_THREADS`] threads, then front-code them in order (D149). Every
//! engine open used to sort them (D133); a checkpoint now does it once, at
//! write. The sort moves row numbers, never names: the names stay where
//! [`RowNames`] put them.
//!
//! The shape after the sort exists to lower the writer's peak (D154 A: -116
//! MiB at 10.166M distinct names): no per-name key array lives through the
//! records pass, so the layout marks heads with [`HEAD`], [`place`] finds
//! each record's position again, and the keys are read back from the
//! records. The simpler alternative, D154 B′, keeps the per-name key array
//! and drops all three, 58 lines fewer, for +38 MiB of peak (1,713 against
//! 1,675 MiB) at about the same commit time. Revisit it if this code proves
//! costly to maintain.

use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, Ordering};

use ferret_threads::lock;

use intpack::pfor128;

use super::{END, HEADER, MAX_SHARED, PAD, Packed, UNIT, UNIT_SHIFT, VALUES, put_varint};
use crate::fan_out;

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
        false => ferret_threads::cores().min(BUILD_THREADS),
    };
    write_with(names, threads)
}

/// The rows' names sorted and interned: each distinct name in order with
/// its row count, and each row's distinct name.
struct Sorted {
    /// Each distinct name's first row, which holds its bytes.
    distinct: Vec<u32>,
    counts: Vec<u32>,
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
/// [`RowNames::digit`] gives them, then the row.
#[derive(Clone, Copy, Default)]
struct Entry {
    key: u64,
    row: u32,
}

/// Sorts the names of `rows` (ascending), the rows of one name range, in
/// `entries`, which holds them: writes each distinct name's first row to
/// `firsts` and its row count to `counts`, in name order, and each row's local
/// key (its name's index in `firsts`) to `ids`. Returns how many distinct names
/// it found.
///
/// The sort is by eight name bytes at a time, as 16-byte entries: a run of
/// equal keys whose names go on past those bytes is keyed again from the
/// next eight and sorted again. A run whose names all end within them is
/// one name, its rows ascending since `row` breaks ties. Names hold no NUL,
/// so a key's zero padding is the name's end; a NUL would only make names
/// that differ in length look alike, which the length split below settles.
fn sort_part(
    names: &RowNames,
    rows: impl Iterator<Item = u32>,
    entries: &mut [Entry],
    firsts: &mut [u32],
    counts: &mut [u32],
    ids: &[AtomicU32],
) -> usize {
    let mut n = 0;
    for (entry, row) in entries.iter_mut().zip(rows) {
        *entry = Entry {
            key: names.digit(row, 0),
            row,
        };
        n += 1;
    }
    let entries = &mut entries[..n];
    // The first entry of each distinct name, as a bit per entry.
    let mut firsts_at = vec![0u64; entries.len().div_ceil(64)];
    let mut mark = |i: usize| firsts_at[i / 64] |= 1 << (i % 64);
    let len = |entry: &Entry| names.get(entry.row).len();
    let mut runs = vec![(0, entries.len(), 0)];
    while let Some((from, to, depth)) = runs.pop() {
        let run = &mut entries[from..to];
        if depth > 0 {
            for entry in run.iter_mut() {
                entry.key = names.digit(entry.row, depth);
            }
        }
        run.sort_unstable_by_key(|entry| (entry.key, entry.row));
        let mut i = 0;
        while i < run.len() {
            let key = run[i].key;
            let j = i + run[i..].partition_point(|entry| entry.key == key);
            if run[i..j].iter().any(|entry| len(entry) > depth + 8) {
                runs.push((from + i, from + j, depth + 8));
            } else if run[i..j].iter().all(|entry| len(entry) == len(&run[i])) {
                mark(from + i);
            } else {
                run[i..j].sort_unstable_by_key(|entry| (len(entry), entry.row));
                for k in i..j {
                    if k == i || len(&run[k]) != len(&run[k - 1]) {
                        mark(from + k);
                    }
                }
            }
            i = j;
        }
    }
    let mut found = 0;
    for (i, entry) in entries.iter().enumerate() {
        if firsts_at[i / 64] >> (i % 64) & 1 == 1 {
            firsts[found] = entry.row;
            found += 1;
        }
        // Entry 0 is a first.
        counts[found - 1] += 1;
        ids[entry.row as usize].store(found as u32 - 1, Ordering::Relaxed);
    }
    found
}

/// Sorts on `threads` threads, the calling thread among them
/// ([`fan_out`]); the result is the same at every count, and with one
/// nothing is spawned.
///
/// Rows are split by name range, not by row: names are cut at sampled
/// [`prefix`] splitters, so every part's distinct names sort after the
/// previous part's and the parts' sorted tables concatenate into the whole
/// one. Each part sorts its own names; no merge is needed. Beyond the
/// output, a part sorts 16 bytes per row and the split adds a byte per row.
fn sort(names: &RowNames, threads: usize) -> Sorted {
    // Eight parts a thread, so that when the names spread evenly the parts
    // being sorted at once hold an eighth of the rows' sort entries. Equal
    // prefixes fall in one part, so a part can hold up to every row.
    let parts = (8 * threads).clamp(1, u8::MAX as usize);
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
    // Each part's size and the range of rows it falls in, which is all a
    // sorting thread scans for them: when one part holds nearly every row,
    // one thread sorts every part, and the empty parts cost it nothing.
    let (mut sizes, mut within) = (vec![0; parts], vec![(rows, 0); parts]);
    for (row, &p) in part.iter().enumerate() {
        sizes[usize::from(p)] += 1;
        let (first, end) = &mut within[usize::from(p)];
        *first = (*first).min(row);
        *end = row + 1;
    }
    // A part has at most as many distinct names as rows, so each sorts
    // into its rows' span of `distinct` and `counts`; the spans are then
    // closed up. A span's unused tail is never touched.
    let (mut distinct, mut counts) = (vec![0u32; rows], vec![0u32; rows]);
    let ids: Vec<AtomicU32> = (0..rows).map(|_| AtomicU32::new(0)).collect();
    let spans = (0..parts as u8)
        .zip(&within)
        .zip(spans(&mut distinct, &sizes))
        .zip(spans(&mut counts, &sizes));
    // The entries of the parts being sorted, one buffer a sorting thread,
    // allocated here as one: buffers a worker allocated and freed would stay
    // in its allocator's arena (about 60 MiB at 10M rows) through the
    // encode. A buffer holds the largest part, so fewer threads sort when
    // the parts are uneven: the buffers never hold more entries than rows.
    let most = sizes.iter().copied().max().unwrap_or(0).max(1);
    let sorters = threads.min(rows / most).max(1);
    let mut buffers = vec![Entry::default(); sorters * most];
    let buffers = Mutex::new(buffers.chunks_mut(most).collect::<Vec<_>>());
    let found = fan_out(
        spans.collect(),
        sorters,
        |(((p, within), firsts), counts)| {
            let mine = (within.0..within.1.max(within.0))
                .filter(|&row| part[row] == p)
                .map(|row| row as u32);
            let entries = lock(&buffers)
                .pop()
                .unwrap_or_else(|| unreachable!("a buffer a thread"));
            let found = sort_part(names, mine, entries, firsts, counts, &ids);
            lock(&buffers).push(entries);
            found
        },
    );
    // Each part's first distinct name, as the parts' tables close up.
    let (mut firsts, mut at, mut from) = (Vec::with_capacity(parts), 0, 0);
    for (&found, &size) in found.iter().zip(&sizes) {
        firsts.push(at as u32);
        distinct.copy_within(from..from + found, at);
        counts.copy_within(from..from + found, at);
        at += found;
        from += size;
    }
    for all in [&mut distinct, &mut counts] {
        all.truncate(at);
        all.shrink_to_fit();
    }
    // Each row's distinct name: its part's first name, then its local key.
    let mut ids: Vec<u32> = ids.into_iter().map(AtomicU32::into_inner).collect();
    fan_out(
        ids.chunks_mut(chunk).zip(part.chunks(chunk)).collect(),
        threads,
        |(ids, part)| {
            for (id, &p) in ids.iter_mut().zip(part) {
                *id += firsts[usize::from(p)];
            }
        },
    );
    Sorted {
        distinct,
        counts,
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

/// The length of the record at the start of `record`, read back.
fn read_len(record: &[u8]) -> usize {
    match record[1] {
        255 => record_len(u16::from_le_bytes([record[2], record[3]]).into()),
        len => record_len(len.into()),
    }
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

/// In a name's place in `shared`, marks it as its block's head, which
/// shares nothing: above [`MAX_SHARED`].
const HEAD: u8 = u8::MAX;

/// Where a record goes, `next` being where the one before it ended: a
/// block's head starts the next unit, as [`Blocks`] laid it out, since
/// every block starts on one.
fn place(next: usize, head: bool) -> usize {
    match head {
        true => next.next_multiple_of(UNIT),
        false => next,
    }
}

/// Each name's rows, from each row's name `ids`, as postings: per name,
/// its first row and then gaps, in pfor128 blocks of VALUES. Returns the
/// blocks and each block's end.
fn postings(ids: &[u32], distinct: usize) -> (Vec<u8>, Vec<u64>) {
    // Each name's row count, then its first place in `posts`, then its end.
    let mut next = vec![0u32; distinct];
    for &id in ids {
        next[id as usize] += 1;
    }
    let mut at = 0;
    for slot in &mut next {
        (*slot, at) = (at, at + *slot);
    }
    let mut posts = vec![0u32; ids.len()];
    for (row, &id) in ids.iter().enumerate() {
        posts[next[id as usize] as usize] = row as u32;
        next[id as usize] += 1;
    }
    let (mut payload, mut offsets) = (Vec::new(), vec![0u64]);
    let (mut block, mut n) = ([0u32; VALUES], 0);
    let mut flush = |block: &[u32; VALUES], payload: &mut Vec<u8>| {
        pfor128::encode(block, payload);
        offsets.push(payload.len() as u64);
    };
    let mut start = 0;
    for end in next {
        let mut previous = None;
        for &row in &posts[start as usize..end as usize] {
            block[n] = previous.map_or(row, |p: u32| row - p - 1);
            previous = Some(row);
            n += 1;
            if n == VALUES {
                flush(&block, &mut payload);
                n = 0;
            }
        }
        start = end;
    }
    if n > 0 {
        block[n..].fill(0);
        flush(&block, &mut payload);
    }
    (payload, offsets)
}

/// Front-codes `sorted`, whose names are `names`', into an image (module
/// doc), in the one buffer. Each input is dropped once read: the records
/// are the last to need the names; the postings are then read back from
/// the rows' names, while the rows' names still are ids, before those
/// become keys.
fn encode(names: RowNames, sorted: Sorted, threads: usize) -> Option<Vec<u8>> {
    let Sorted {
        distinct,
        counts,
        mut ids,
    } = sorted;
    let rows = ids.len();
    let distinct_count = distinct.len();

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
    // `shared` becomes what each record shares, or HEAD. Every `chunk`
    // names or so, a block's head starts the next records chunk.
    let mut blocks = Blocks::default();
    let mut start = 0u64;
    // The open block: where it starts, its first name, and what the names
    // so far share with its head.
    let mut open: Option<(usize, usize, u8)> = None;
    // Each records chunk's first name and its position.
    let mut chunk_starts = Vec::new();
    for id in 0..distinct_count {
        let len = usize::from(name_lens[id]);
        if let Some((at, first, with_head)) = open {
            let with_head = with_head.min(shared[id]);
            open = Some((at, first, with_head));
            if blocks.len - at + record_len(len - usize::from(with_head)) > UNIT {
                blocks.close(at, &counts[first..id]);
                open = None;
            }
        }
        if open.is_none() && id >= chunk_starts.len() * chunk {
            chunk_starts.push((id, blocks.len));
        }
        let (at, first, with_head) = *open.get_or_insert_with(|| (blocks.open(start), id, u8::MAX));
        let record = if id == first { 0 } else { with_head };
        shared[id] = if id == first { HEAD } else { with_head };
        blocks.len += record_len(len - usize::from(record));
        start += u64::from(counts[id]);
        // A head longer than a unit takes whole units to itself.
        if blocks.len - at > UNIT {
            blocks.close(at, &counts[id..id + 1]);
            open = None;
        }
    }
    if let Some((at, first, _)) = open {
        blocks.close(at, &counts[first..]);
    }
    drop((name_lens, counts));
    let block_count = blocks.units.len();
    blocks.open(start);
    if blocks.len >= 1 << 32 {
        return None;
    }

    // Third, by chunk again: the records, placed from each chunk's first
    // head.
    let records = blocks.len;
    let mut image = vec![0u8; HEADER + records + PAD];
    for &end in &blocks.ends {
        image[HEADER + end] = END;
    }
    // Each chunk's names, and its records' start and end.
    let pieces: Vec<_> = (0..chunk_starts.len())
        .map(|c| {
            let (from, base) = chunk_starts[c];
            let (to, end) = chunk_starts
                .get(c + 1)
                .copied()
                .unwrap_or((distinct_count, records));
            (from..to, base, end)
        })
        .collect();
    let mut spans = Vec::with_capacity(pieces.len());
    let mut rest = &mut image[HEADER..HEADER + records];
    for (ids, base, end) in &pieces {
        let (span, tail) = std::mem::take(&mut rest).split_at_mut(end - base);
        spans.push((span, *base, ids.clone()));
        rest = tail;
    }
    fan_out(spans, threads, |(span, base, ids)| {
        let mut next = base;
        for id in ids {
            let name = names.get(distinct[id]);
            let (head, shared) = match shared[id] {
                HEAD => (true, 0),
                shared => (false, usize::from(shared)),
            };
            let at = place(next, head);
            put_record(&mut span[at - base..], shared, &name[shared..]);
            next = at + record_len(name.len() - shared);
        }
    });
    drop((names, distinct));
    let (payload, offsets) = postings(&ids, distinct_count);

    // Each name's key, read back from the records, by chunk again.
    let mut key = vec![0u32; distinct_count];
    let mut spans = Vec::with_capacity(pieces.len());
    let mut rest = &mut key[..];
    for (ids, base, _) in pieces {
        let (span, tail) = std::mem::take(&mut rest).split_at_mut(ids.len());
        spans.push((span, base, ids));
        rest = tail;
    }
    fan_out(spans, threads, |(keys, base, ids)| {
        let mut next = base;
        for (key, id) in keys.iter_mut().zip(ids) {
            let at = place(next, shared[id] == HEAD);
            next = at + read_len(&image[HEADER + at..]);
            *key = at as u32;
        }
    });
    drop(shared);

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
    // Each part's end in the image, the records' first.
    let mut ends = vec![image.len()];
    Packed::write(units.into_iter(), &mut image);
    ends.push(image.len());
    Packed::write(starts.into_iter(), &mut image);
    ends.push(image.len());
    Packed::write(counts_at.into_iter(), &mut image);
    ends.push(image.len());
    image.extend_from_slice(&counts_part);
    ends.push(image.len());
    Packed::write(key_of.iter().map(|&key| u64::from(key)), &mut image);
    ends.push(image.len());
    drop(key_of);
    Packed::write(offsets.into_iter(), &mut image);
    ends.push(image.len());
    image.extend_from_slice(&payload);
    ends.push(image.len());
    drop(payload);

    for (i, word) in [rows as u32, distinct_count as u32, block_count as u32, 0]
        .into_iter()
        .enumerate()
    {
        image[4 * i..4 * i + 4].copy_from_slice(&word.to_le_bytes());
    }
    for (i, end) in ends.iter().enumerate() {
        let len = (end - i.checked_sub(1).map_or(HEADER, |before| ends[before])) as u64;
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

/// [`write()`] on `threads` threads; the bytes are the same at any count.
pub(super) fn write_with(names: RowNames, threads: usize) -> Option<Vec<u8>> {
    let sorted = sort(&names, threads);
    encode(names, sorted, threads)
}
