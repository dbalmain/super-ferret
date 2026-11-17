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

/// The names image of `names`, laid out to be written, or `None` when its
/// records would pass the 4 GiB a row key addresses.
pub(crate) fn table(names: RowNames) -> Option<Table> {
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
/// one. Each part sorts and posts its own names; no merge is needed. A part
/// sorts 16 bytes per row; the split adds a byte and a row number per row.
fn sort(names: &RowNames, threads: usize) -> Sorted {
    // Four parts a thread, so that the parts being sorted at once hold a
    // quarter of the rows' sort entries.
    let parts = (4 * threads).clamp(1, u8::MAX as usize);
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
            *next += part.firsts.len() as u32;
            Some(first)
        })
        .collect();
    let ids = split.ids(&part, &counts, &sizes, &by_part, &firsts);
    drop((part, by_part));
    let distinct_count = built.iter().map(|part| part.firsts.len()).sum();
    let (mut distinct, mut all_counts) = (
        Vec::with_capacity(distinct_count),
        Vec::with_capacity(distinct_count),
    );
    for part in built {
        distinct.extend(part.firsts);
        all_counts.extend(part.counts);
    }
    Sorted {
        distinct,
        counts: all_counts,
        posts,
        ids,
    }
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
fn encode(names: RowNames, sorted: Sorted, threads: usize) -> Option<Table> {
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
    let mut at = 0;
    for &count in &counts {
        let mut previous = None;
        for &row in &posts[at..at + count as usize] {
            block[n] = previous.map_or(row, |p: u32| row - p - 1);
            previous = Some(row);
            n += 1;
            if n == VALUES {
                flush(&block, &mut payload);
                n = 0;
            }
        }
        at += count as usize;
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

    // Each row's key, by row chunk.
    fan_out(ids.chunks_mut(chunks(rows)).collect(), threads, |ids| {
        for id in ids {
            *id = key[*id as usize];
        }
    });
    let key_of = ids;

    // The parts after the records, whole: they are small beside the names.
    let records = blocks.len;
    let mut tail = vec![0; PAD];
    let mut lens = [0u64; super::PARTS];
    lens[0] = (records + PAD) as u64;
    let mut part = |i: usize, tail: &mut Vec<u8>, write: &mut dyn FnMut(&mut Vec<u8>)| {
        let before = tail.len();
        write(tail);
        lens[i] = (tail.len() - before) as u64;
    };
    part(1, &mut tail, &mut |out| {
        Packed::write(blocks.units.iter().copied(), out)
    });
    part(2, &mut tail, &mut |out| {
        Packed::write(blocks.starts.iter().copied(), out)
    });
    part(3, &mut tail, &mut |out| {
        Packed::write(blocks.counts_at.iter().copied(), out)
    });
    part(4, &mut tail, &mut |out| {
        out.extend_from_slice(&blocks.counts)
    });
    part(5, &mut tail, &mut |out| {
        Packed::write(key_of.iter().map(|&key| u64::from(key)), out)
    });
    drop(key_of);
    part(6, &mut tail, &mut |out| {
        Packed::write(offsets.iter().copied(), out)
    });
    part(7, &mut tail, &mut |out| out.extend_from_slice(&payload));
    drop(payload);

    let mut head = [0; HEADER];
    for (i, word) in [rows as u32, distinct_count as u32, block_count as u32, 0]
        .into_iter()
        .enumerate()
    {
        head[4 * i..4 * i + 4].copy_from_slice(&word.to_le_bytes());
    }
    for (i, len) in lens.iter().enumerate() {
        head[16 + 8 * i..24 + 8 * i].copy_from_slice(&len.to_le_bytes());
    }
    let table = Table {
        names,
        distinct,
        shared,
        key,
        ends: blocks.ends,
        records,
        head,
        tail,
        chunk,
        threads,
    };
    if cfg!(debug_assertions) {
        let image = table.image();
        assert_eq!(
            image.len(),
            table.len(),
            "the table's length is its image's"
        );
        assert_eq!(
            super::Names::open(&image, rows as u32).and_then(|names| names.verify()),
            Ok(()),
            "the names image written fails its own check"
        );
    }
    Some(table)
}

/// A names image laid out but not yet written: the records are written
/// from the names as the image goes out, so it is never held whole.
pub(crate) struct Table {
    names: RowNames,
    /// Each distinct name's first row, its record's shared bytes and its
    /// key, which is where the record starts.
    distinct: Vec<u32>,
    shared: Vec<u8>,
    key: Vec<u32>,
    /// Where each unfilled block's END goes.
    ends: Vec<usize>,
    /// The records' length.
    records: usize,
    head: [u8; HEADER],
    /// The padding and every part after the records.
    tail: Vec<u8>,
    /// Names written by one thread at a time, and the threads.
    chunk: usize,
    threads: usize,
}

impl Table {
    /// The image's length.
    pub(crate) fn len(&self) -> usize {
        HEADER + self.records + self.tail.len()
    }

    /// Writes the image to `out`, the records a round of name chunks at a
    /// time, each chunk built on its own thread.
    pub(crate) fn write_to(&self, out: &mut impl std::io::Write) -> std::io::Result<()> {
        out.write_all(&self.head)?;
        let count = self.distinct.len();
        let chunks: Vec<_> = (0..count)
            .step_by(self.chunk)
            .map(|from| from..(from + self.chunk).min(count))
            .collect();
        for round in chunks.chunks(self.threads) {
            for span in fan_out(round.to_vec(), self.threads, |ids| self.span(ids)) {
                out.write_all(&span)?;
            }
        }
        out.write_all(&self.tail)
    }

    /// The whole image, in memory.
    fn image(&self) -> Vec<u8> {
        let mut image = Vec::with_capacity(self.len());
        self.write_to(&mut image)
            .unwrap_or_else(|_| unreachable!("a vec takes any write"));
        image
    }

    /// The records of names `ids`, from the first's key to the next name's,
    /// with the block ends and padding between.
    fn span(&self, ids: std::ops::Range<usize>) -> Vec<u8> {
        let base = self.key[ids.start] as usize;
        let end = self
            .key
            .get(ids.end)
            .map_or(self.records, |&key| key as usize);
        let mut span = vec![0; end - base];
        let first = self.ends.partition_point(|&at| at < base);
        for &at in self.ends[first..].iter().take_while(|&&at| at < end) {
            span[at - base] = END;
        }
        for id in ids {
            let name = self.names.get(self.distinct[id]);
            let shared = usize::from(self.shared[id]);
            put_record(
                &mut span[self.key[id] as usize - base..],
                shared,
                &name[shared..],
            );
        }
        span
    }
}

#[cfg(test)]
pub(super) fn write_with(names: RowNames, threads: usize) -> Option<Vec<u8>> {
    let sorted = sort(&names, threads);
    Some(encode(names, sorted, threads)?.image())
}
