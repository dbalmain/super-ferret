//! [`Segment`]: opens one segment with checked reads, looks terms up and
//! iterates them in order. The head, block index and chunk sums are read
//! at open and stay resident; a dictionary block or a postings list is read
//! with one positional read per lookup into an owned buffer (D64 A), and its
//! chunks are verified before anything decodes them.

use std::fs::File;
use std::io;
use std::os::unix::fs::FileExt;

use intpack::Cursor as _;
use intpack::pfor128skip::{self, SortedCursor};

use super::fingerprint::{self, Index as FingerprintIndex};
use super::{
    ALL, BLOCK, CHUNK, DICTIONARY_CODEC, FIELDS, FORMAT_VERSION, HEAD, HEAD_MAX, MAGIC,
    POSTINGS_CODEC, ReadError, Section, TABLE_ENTRY, checksum, chunks, head_len, sections, u32_at,
    u64_at,
};

mod block_index;
mod streams;

use block_index::{Place, index_term, next_place, parse_index};
use streams::{Entries, Window};
pub use streams::{Records, Terms};

/// Bytes a [`Window`] reads ahead of the read that misses it.
const AHEAD: u64 = 16 * CHUNK as u64;

/// Positional reads from wherever a segment's bytes live. Implemented for
/// an open [`File`] and for bytes in memory; this crate never opens a path.
pub trait ReadAt {
    /// Total bytes.
    fn size(&self) -> io::Result<u64>;
    /// Fills `buf` from `offset`, or fails with `UnexpectedEof`.
    fn read_exact_at(&self, buf: &mut [u8], offset: u64) -> io::Result<()>;
}

impl ReadAt for File {
    fn size(&self) -> io::Result<u64> {
        Ok(self.metadata()?.len())
    }

    fn read_exact_at(&self, buf: &mut [u8], offset: u64) -> io::Result<()> {
        FileExt::read_exact_at(self, buf, offset)
    }
}

impl ReadAt for [u8] {
    fn size(&self) -> io::Result<u64> {
        Ok(self.len() as u64)
    }

    fn read_exact_at(&self, buf: &mut [u8], offset: u64) -> io::Result<()> {
        let start = usize::try_from(offset).unwrap_or(usize::MAX);
        let bytes = start
            .checked_add(buf.len())
            .and_then(|end| self.get(start..end))
            .ok_or(io::ErrorKind::UnexpectedEof)?;
        buf.copy_from_slice(bytes);
        Ok(())
    }
}

impl ReadAt for Vec<u8> {
    fn size(&self) -> io::Result<u64> {
        self.as_slice().size()
    }

    fn read_exact_at(&self, buf: &mut [u8], offset: u64) -> io::Result<()> {
        self.as_slice().read_exact_at(buf, offset)
    }
}

impl<T: ReadAt + ?Sized> ReadAt for &T {
    fn size(&self) -> io::Result<u64> {
        (**self).size()
    }

    fn read_exact_at(&self, buf: &mut [u8], offset: u64) -> io::Result<()> {
        (**self).read_exact_at(buf, offset)
    }
}

/// The head's fields.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Info {
    pub tokenizer_version: u32,
    pub first: u32,
    /// Inclusive.
    pub last: u32,
    /// Terms retained in the dictionary; fingerprint strings are not stored.
    pub terms: u64,
    /// Dictionary document occurrences plus unique fingerprint records.
    /// Codec 2 can collapse colliding terms in the same document, so this
    /// need not equal the original sum of term document frequencies.
    pub pairs: u64,
}

/// Blocks per resident sample of the block index: a lookup binary-searches
/// the samples, then decodes at most `SAMPLE - 1` index entries.
pub(super) const SAMPLE: usize = 16;

/// Where a term's documents are.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Location {
    /// Inlined in the dictionary: df = 1.
    Single(u32),
    /// A postings list at this offset and length in the postings section.
    List { offset: u64, len: u64 },
}

/// One dictionary entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TermEntry {
    /// Document frequency in this segment.
    pub df: u32,
    location: Location,
}

/// A term's documents in this segment.
#[derive(Debug)]
pub enum Hit {
    /// The term's only document, inlined in the dictionary.
    Single(u32),
    /// Two or more documents.
    Postings(Postings),
}

/// One postings list, read and verified, owned.
#[derive(Debug)]
pub struct Postings {
    first: u32,
    df: u32,
    /// The verified chunks; the list is `bytes[start..]`.
    bytes: Vec<u8>,
    start: usize,
}

impl Postings {
    /// Documents in the list.
    pub fn len(&self) -> u32 {
        self.df
    }

    /// Never true: a list holds at least two documents.
    pub fn is_empty(&self) -> bool {
        self.df == 0
    }

    /// Bytes read for the list: its verified chunks, whole.
    pub fn bytes(&self) -> u64 {
        self.bytes.len() as u64
    }

    /// A cursor before the first document.
    pub fn cursor(&self) -> PostingCursor<'_> {
        PostingCursor {
            inner: SortedCursor::new(self.df as usize, &self.bytes[self.start..]),
            first: self.first,
        }
    }

    /// Every document, appended to `out`.
    pub fn decode(&self, out: &mut Vec<u32>) {
        let from = out.len();
        pfor128skip::decode_sorted(self.df as usize, &self.bytes[self.start..], out);
        for doc in &mut out[from..] {
            *doc = doc.wrapping_add(self.first);
        }
    }
}

/// Ascending DocIds of one list, with intpack's `next_geq` semantics: the
/// cursor stays on the returned document, and targets never decrease.
pub struct PostingCursor<'a> {
    inner: SortedCursor<'a>,
    first: u32,
}

impl PostingCursor<'_> {
    /// The smallest document `>= target` at or after the current one.
    pub fn next_geq(&mut self, target: u32) -> Option<u32> {
        let relative = target.saturating_sub(self.first);
        // The writer stores `doc - first` for docs in `[first, last]`, and
        // the bytes are checksummed, so the add cannot wrap.
        self.inner
            .next_geq(relative)
            .map(|doc| doc.wrapping_add(self.first))
    }

    /// The document after the current one.
    #[allow(clippy::should_implement_trait)] // intpack's `Cursor` names it so
    pub fn next(&mut self) -> Option<u32> {
        self.inner.next().map(|doc| doc.wrapping_add(self.first))
    }
}

/// One open segment.
pub struct Segment<R> {
    source: R,
    info: Info,
    /// The head's own BLAKE3-128, which the index manifest records.
    digest: [u8; 16],
    /// `(offset, length)` of the blocks and postings sections in the file.
    blocks_at: (u64, u64),
    postings_at: (u64, u64),
    /// Each section's length, in [`Section`] order.
    lengths: [u64; ALL],
    codec: u32,
    fingerprints_at: (u64, u64),
    fingerprints: FingerprintIndex,
    /// Chunk sums: the blocks section's, then the postings section's.
    sums: Vec<u8>,
    /// The Index section, verified and parsed at open; blocks' places are
    /// decoded from it on demand.
    index_bytes: Vec<u8>,
    /// The place of every [`SAMPLE`]th block, from block 0.
    samples: Vec<Place>,
    /// Dictionary blocks.
    blocks: usize,
}

/// Each section's `(offset, length, checksum)`, in [`Section`] order.
type Table = [(u64, u64, [u8; 16]); ALL];

/// A segment head whose fields and digest have been checked.
struct Head {
    /// The head's bytes, ending in its digest.
    bytes: Vec<u8>,
    dictionary: u32,
    sections: &'static [Section],
    info: Info,
}

impl Head {
    /// Reads the head of a segment of `size` bytes and checks its magic,
    /// version, codecs, digest and fixed fields.
    fn read(source: &impl ReadAt, size: u64) -> Result<Self, ReadError> {
        let mut head = vec![0; size.min(HEAD_MAX as u64) as usize];
        source.read_exact_at(&mut head, 0)?;
        if head.len() < 12 || head[..8] != MAGIC {
            return Err(ReadError::NotASegment);
        }
        let version = u32_at(&head, 8);
        if version != FORMAT_VERSION {
            return Err(ReadError::Version(version));
        }
        if head.len() < HEAD {
            return Err(ReadError::Layout);
        }
        let (dictionary, postings) = (u32_at(&head, 16), u32_at(&head, 20));
        let Some(sections) = sections(dictionary).filter(|_| postings == POSTINGS_CODEC) else {
            return Err(ReadError::Codec {
                dictionary,
                postings,
            });
        };
        let head_len = head_len(sections.len());
        if head.len() < head_len {
            return Err(ReadError::Layout);
        }
        head.truncate(head_len);
        if checksum(&head[..head_len - 16]) != head[head_len - 16..] {
            return Err(ReadError::Head);
        }
        let info = Info {
            tokenizer_version: u32_at(&head, 12),
            first: u32_at(&head, 24),
            last: u32_at(&head, 28),
            terms: u64_at(&head, 32),
            pairs: u64_at(&head, 40),
        };
        if info.first > info.last
            || u32_at(&head, 48) as usize != CHUNK
            || u32_at(&head, 52) as usize != sections.len()
            || head[56..FIELDS] != [0; 8]
        {
            return Err(ReadError::Head);
        }
        Ok(Self {
            bytes: head,
            dictionary,
            sections,
            info,
        })
    }

    /// The section table, checked to tile the `size`-byte file after the
    /// head.
    fn table(&self, size: u64) -> Result<Table, ReadError> {
        let head = &self.bytes;
        let mut table = [(0u64, 0u64, [0u8; 16]); ALL];
        let mut expect = head.len() as u64;
        for (i, &section) in self.sections.iter().enumerate() {
            let slot = &mut table[section as usize];
            let at = FIELDS + i * TABLE_ENTRY;
            let (offset, len) = (u64_at(head, at), u64_at(head, at + 8));
            let end = offset.checked_add(len).ok_or(ReadError::Layout)?;
            if offset != expect || end > size {
                return Err(ReadError::Layout);
            }
            slot.0 = offset;
            slot.1 = len;
            slot.2.copy_from_slice(&head[at + 16..at + 32]);
            expect = end;
        }
        if expect != size {
            return Err(ReadError::Layout);
        }
        Ok(table)
    }

    /// The head's own BLAKE3-128.
    fn digest(&self) -> [u8; 16] {
        let mut digest = [0; 16];
        digest.copy_from_slice(&self.bytes[self.bytes.len() - 16..]);
        digest
    }
}

/// `section` read whole and checked against its sum in `table`.
fn read_whole(source: &impl ReadAt, table: &Table, section: Section) -> Result<Vec<u8>, ReadError> {
    let (offset, len, sum) = table[section as usize];
    let mut bytes = vec![0; usize::try_from(len).map_err(|_| ReadError::Layout)?];
    source.read_exact_at(&mut bytes, offset)?;
    if checksum(&bytes) != sum {
        return Err(ReadError::Corrupt(section));
    }
    Ok(bytes)
}

impl<R: ReadAt> Segment<R> {
    /// Reads and checks the head, the block index and the chunk sums.
    pub fn open(source: R) -> Result<Self, ReadError> {
        let size = source.size()?;
        let head = Head::read(&source, size)?;
        let table = head.table(size)?;
        let index = read_whole(&source, &table, Section::Index)?;
        let sums = read_whole(&source, &table, Section::Sums)?;
        let (blocks_len, postings_len) = (table[0].1, table[1].1);
        let fingerprint_len = table[Section::Fingerprints as usize].1;
        // The table checksums of blocks, postings and fingerprints are each
        // the BLAKE3-128 of that section's run of chunk sums. They are not
        // re-hashed here: the head digest has just verified the table, and
        // `read_whole` the Sums section whole, so a re-hash could only catch
        // a writer that stored values inconsistent with its own sums, never
        // a damaged byte. The chunks themselves are verified when read.
        if sums.len() as u64
            != (chunks(blocks_len) + chunks(postings_len) + chunks(fingerprint_len)) * 16
        {
            return Err(ReadError::Corrupt(Section::Sums));
        }
        let fingerprints = if head.dictionary == DICTIONARY_CODEC {
            FingerprintIndex::default()
        } else {
            FingerprintIndex::parse(
                &read_whole(&source, &table, Section::FingerprintIndex)?,
                fingerprint_len,
            )
            .ok_or(ReadError::Corrupt(Section::FingerprintIndex))?
        };

        let info = head.info;
        let samples = parse_index(&index, info.terms, blocks_len, postings_len)
            .ok_or(ReadError::Corrupt(Section::Index))?;
        Ok(Self {
            source,
            info,
            codec: head.dictionary,
            fingerprints_at: (table[4].0, fingerprint_len),
            fingerprints,
            digest: head.digest(),
            blocks_at: (table[0].0, blocks_len),
            postings_at: (table[1].0, postings_len),
            lengths: table.map(|(_, len, _)| len),
            sums,
            index_bytes: index,
            samples,
            blocks: info.terms.div_ceil(BLOCK as u64) as usize,
        })
    }

    /// Bytes validated at open, excluding unread payload chunks.
    pub fn metadata_bytes(&self) -> u64 {
        let section_count = sections(self.codec).map_or(0, <[Section]>::len);
        head_len(section_count) as u64
            + self.lengths[Section::Index as usize]
            + self.lengths[Section::Sums as usize]
            + self.lengths[Section::FingerprintIndex as usize]
    }

    /// Bytes of `section`.
    pub fn section_bytes(&self, section: Section) -> u64 {
        self.lengths[section as usize]
    }

    pub fn info(&self) -> Info {
        self.info
    }

    /// The head digest: names this exact segment.
    pub fn digest(&self) -> [u8; 16] {
        self.digest
    }

    /// Where the bytes come from.
    pub fn source(&self) -> &R {
        &self.source
    }

    /// Allocated bytes resident for this segment: block index and chunk sums,
    /// including unused buffer capacity but excluding allocator overhead.
    pub fn resident_bytes(&self) -> usize {
        self.index_bytes.capacity()
            + self.samples.capacity() * size_of::<Place>()
            + self.sums.capacity()
            + self.fingerprints.allocated_bytes()
    }

    /// The dictionary codec stored in this segment.
    pub fn codec(&self) -> u32 {
        self.codec
    }

    /// Number of fingerprint records, including dead documents until purge.
    pub fn fingerprint_records(&self) -> u64 {
        self.fingerprints.records
    }

    /// Conservative record-count bound from the resident restart index.
    /// Includes the predecessor block and every block starting with this
    /// fingerprint: either boundary can contain unrelated records.
    pub fn fingerprint_bound(&self, term: &[u8]) -> u64 {
        if self.fingerprints.records == 0 {
            return 0;
        }
        let range = self.fingerprint_blocks(fingerprint::fingerprint(term));
        let before = range.start as u64 * fingerprint::RECORD_BLOCK as u64;
        let after =
            (range.end as u64 * fingerprint::RECORD_BLOCK as u64).min(self.fingerprints.records);
        after.saturating_sub(before)
    }

    fn fingerprint_blocks(&self, fp: u32) -> std::ops::Range<usize> {
        let firsts = &self.fingerprints.firsts;
        if firsts.first().is_none_or(|&first| fp < first) {
            return 0..0;
        }
        let lower = firsts.partition_point(|&first| first < fp);
        let upper = firsts.partition_point(|&first| first <= fp);
        lower.saturating_sub(1)..upper
    }

    /// All documents with the fingerprint of `term`. Every hit is Maybe.
    pub fn fingerprint_docs(&self, term: &[u8]) -> Result<Vec<u32>, ReadError> {
        self.fingerprint_docs_until(term, &|| false)
    }

    /// As `fingerprint_docs`, checking cancellation before each restart
    /// block, including within a run spanning many blocks.
    pub fn fingerprint_docs_until(
        &self,
        term: &[u8],
        cancelled: &dyn Fn() -> bool,
    ) -> Result<Vec<u32>, ReadError> {
        if cancelled() {
            return Err(ReadError::Cancelled);
        }
        if self.fingerprints.records == 0 {
            return Ok(Vec::new());
        }
        let fp = fingerprint::fingerprint(term);
        let mut docs = Vec::new();
        for b in self.fingerprint_blocks(fp) {
            if cancelled() {
                return Err(ReadError::Cancelled);
            }
            let mut done = false;
            self.record_block(b, None, |key, doc| {
                if key == fp {
                    docs.push(doc);
                }
                done = key > fp;
                !done
            })?;
            if done {
                break;
            }
        }
        Ok(docs)
    }

    /// Decodes restart block `b`, read through `window` when a stream
    /// holds one.
    fn record_block(
        &self,
        b: usize,
        window: Option<&mut Window>,
        mut each: impl FnMut(u32, u32) -> bool,
    ) -> Result<(), ReadError> {
        let start = u64::from(self.fingerprints.starts[b]);
        let end = self
            .fingerprints
            .starts
            .get(b + 1)
            .copied()
            .map(u64::from)
            .unwrap_or(self.fingerprints_at.1);
        #[cfg(test)]
        fingerprint::BLOCK_READS.with(|reads| reads.set(reads.get() + 1));
        let checked;
        let bytes = match window {
            Some(window) => self.read_through(Section::Fingerprints, start, end, window)?,
            None => {
                checked = self.read_checked(Section::Fingerprints, start, end)?;
                &checked.0[checked.1..checked.1 + (end - start) as usize]
            }
        };
        fingerprint::decode_block(
            bytes,
            self.fingerprints.firsts[b],
            self.fingerprints.count(b),
            self.info.last - self.info.first,
            |fp, doc| each(fp, self.info.first + doc),
        )
        .ok_or(ReadError::Corrupt(Section::Fingerprints))
    }

    /// Ordered fingerprint records for a streaming merge.
    pub fn records(&self) -> Records<'_, R> {
        Records {
            segment: self,
            window: Window::default(),
            block: 0,
            records: Vec::new(),
            at: 0,
        }
    }

    /// `term`'s dictionary documents, or `None` on a dictionary miss.
    /// Codec 2 callers must also consult `fingerprint_docs`; the query
    /// candidate path and `View::lookup` union both representations.
    pub fn lookup(&self, term: &[u8]) -> Result<Option<Hit>, ReadError> {
        self.entry(term)?.map(|entry| self.read(&entry)).transpose()
    }

    /// `term`'s dictionary entry, whose `df` is its document count here,
    /// or `None` when the segment does not hold it. Reads one dictionary
    /// block and never the postings: what a planner estimates from before
    /// it decides which lists to read.
    pub fn entry(&self, term: &[u8]) -> Result<Option<TermEntry>, ReadError> {
        let Some((block, place)) = self.locate(term) else {
            return Ok(None);
        };
        let (mut entries, _) = self.block(block, place, None)?;
        while let Some((candidate, entry)) = entries.next_entry()? {
            match candidate.cmp(term) {
                std::cmp::Ordering::Less => {}
                std::cmp::Ordering::Equal => return Ok(Some(entry)),
                std::cmp::Ordering::Greater => break,
            }
        }
        Ok(None)
    }

    /// Every term in order, with its entry.
    pub fn terms(&self) -> Terms<'_, R> {
        Terms {
            segment: self,
            window: Window::default(),
            blocks: Window::default(),
            next: self.samples.first().map(|&place| (0, place)),
            entries: None,
        }
    }

    /// The terms in order from the block that could hold `start`: every
    /// term at or after `start`, preceded by at most one block's smaller
    /// terms, which the caller skips. A prefix scan's seek: it reads no
    /// block before that one.
    pub fn terms_from(&self, start: &[u8]) -> Terms<'_, R> {
        let next = self
            .locate(start)
            .or_else(|| self.samples.first().map(|&place| (0, place)));
        Terms {
            segment: self,
            window: Window::default(),
            blocks: Window::default(),
            next,
            entries: None,
        }
    }

    /// The documents an entry from [`Segment::terms`] points at.
    pub fn read(&self, entry: &TermEntry) -> Result<Hit, ReadError> {
        match entry.location {
            Location::Single(doc) => Ok(Hit::Single(doc)),
            Location::List { offset, len } => {
                let (bytes, start) = self.read_checked(Section::Postings, offset, offset + len)?;
                Ok(Hit::Postings(Postings {
                    first: self.info.first,
                    df: entry.df,
                    bytes,
                    start,
                }))
            }
        }
    }

    /// Checks every stored byte, for diagnostics (D141 full tier): each chunk
    /// of the blocks, postings and fingerprint sections against its sum, then
    /// every term, list and fingerprint record through the query decoders.
    /// Queries verify only the chunks they touch. Returns the bytes swept.
    pub fn verify(&self) -> Result<u64, ReadError> {
        const RUN: usize = 64 * CHUNK;
        let mut swept = 0;
        let mut buffer = vec![0; RUN];
        for section in [Section::Blocks, Section::Postings, Section::Fingerprints] {
            let ((offset, len), sums) = self.extent(section)?;
            let mut from = 0;
            while from < len {
                let piece = &mut buffer[..(len - from).min(RUN as u64) as usize];
                self.source.read_exact_at(piece, offset + from)?;
                let first = (from / CHUNK as u64) as usize;
                for (i, chunk) in piece.chunks(CHUNK).enumerate() {
                    let at = (first + i) * 16;
                    if sums.get(at..at + 16) != Some(&checksum(chunk)[..]) {
                        return Err(ReadError::Corrupt(section));
                    }
                }
                from += piece.len() as u64;
            }
            swept += len;
        }
        // Relative ids are checked before any rebase: a wrapping add would
        // fold an out-of-range id back into `[first, last]`.
        let span = self.info.last - self.info.first;
        let corrupt = || ReadError::Corrupt(Section::Postings);
        let mut terms = self.terms();
        let mut relative = Vec::new();
        while let Some((_, entry)) = terms.next_term()? {
            let Location::List { offset, len } = entry.location else {
                continue;
            };
            let end = offset.checked_add(len).ok_or_else(corrupt)?;
            if entry.df < 2 || u64::from(entry.df) > u64::from(span) + 1 {
                return Err(corrupt());
            }
            let (bytes, start) = self.read_checked(Section::Postings, offset, end)?;
            let list = bytes.get(start..start + len as usize).ok_or_else(corrupt)?;
            relative.clear();
            // intpack's decoder trusts its count and panics past the bytes
            // it is given; a checksummed list the dictionary miscounts is
            // exactly what this sweep exists to report.
            let df = entry.df as usize;
            let decoded = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                pfor128skip::decode_sorted(df, list, &mut relative);
            }));
            let ordered = relative.windows(2).all(|pair| pair[0] < pair[1]);
            if decoded.is_err()
                || relative.len() != df
                || !ordered
                || relative.last().is_some_and(|&doc| doc > span)
            {
                return Err(corrupt());
            }
            // The sequential decode skips the skip table that query cursors
            // read: drive a cursor through the list, then seek a fresh one
            // to each block's first id, its last id and one past it, which
            // must give the next id or none. A wrong offset lands elsewhere
            // or panics; a last value too low skips its block, one too high
            // claims a target the block lacks, and either shifts the next
            // block's delta base.
            let agrees = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let mut cursor = SortedCursor::new(df, list);
                let seek = |target: u32| SortedCursor::new(df, list).next_geq(target);
                relative.iter().all(|&doc| cursor.next() == Some(doc))
                    && cursor.next().is_none()
                    && (0..df).step_by(intpack::bitpack::BLOCK).all(|from| {
                        let to = (from + intpack::bitpack::BLOCK).min(df) - 1;
                        let (first, last) = (relative[from], relative[to]);
                        seek(first) == Some(first)
                            && seek(last) == Some(last)
                            && last
                                .checked_add(1)
                                .is_none_or(|past| seek(past) == relative.get(to + 1).copied())
                    })
            }));
            if !matches!(agrees, Ok(true)) {
                return Err(corrupt());
            }
        }
        let mut records = self.records();
        while records.next_record()?.is_some() {}
        Ok(swept)
    }

    /// A block's first term, in the resident index bytes.
    fn first_term(&self, place: &Place) -> &[u8] {
        // `parse_index` decoded this entry at open, so it cannot fail.
        index_term(&self.index_bytes, &mut { place.at }).unwrap_or_default()
    }

    /// The last block whose first term is `<= term`, with its place, or
    /// `None` when `term` sorts before every block.
    fn locate(&self, term: &[u8]) -> Option<(usize, Place)> {
        let found = self.samples.partition_point(|p| self.first_term(p) <= term);
        let sample = found.checked_sub(1)?;
        let (mut block, mut place) = (sample * SAMPLE, self.samples[sample]);
        // The next sample's first term is already known to be greater.
        let end = (block + SAMPLE).min(self.blocks);
        while block + 1 < end {
            // `parse_index` decoded every entry at open; a failure here is
            // unreachable, and stopping leaves a block `block` can read.
            let Some(next) = next_place(&self.index_bytes, place) else {
                break;
            };
            if self.first_term(&next) > term {
                break;
            }
            (block, place) = (block + 1, next);
        }
        Some((block, place))
    }

    /// Decodes block `b`, at `here`, lazily; also returns the next block's
    /// place, `None` after the last. A stream reads it through `window`,
    /// which checks each chunk once rather than once for each block in it.
    fn block(
        &self,
        b: usize,
        here: Place,
        window: Option<&mut Window>,
    ) -> Result<(Entries, Option<Place>), ReadError> {
        let next = if b + 1 < self.blocks {
            Some(next_place(&self.index_bytes, here).ok_or(ReadError::Corrupt(Section::Index))?)
        } else {
            None
        };
        let end = next.map_or(self.blocks_at.1, |n| n.start);
        let postings_end = next.map_or(self.postings_at.1, |n| n.postings);
        let (bytes, at) = match window {
            Some(window) => (
                self.read_through(Section::Blocks, here.start, end, window)?
                    .to_vec(),
                0,
            ),
            None => {
                let (mut bytes, at) = self.read_checked(Section::Blocks, here.start, end)?;
                bytes.truncate(at + (end - here.start) as usize);
                (bytes, at)
            }
        };
        let count = if next.is_some() {
            BLOCK
        } else {
            (self.info.terms - (b * BLOCK) as u64) as usize
        };
        let entries = Entries {
            bytes,
            at,
            term: self.first_term(&here).to_vec(),
            remaining: count,
            seen: 0,
            postings: here.postings,
            postings_end,
            first: self.info.first,
            span: u64::from(self.info.last - self.info.first),
        };
        Ok((entries, next))
    }

    /// `[start, end)` of a chunked section, from `window` when it holds
    /// them, else checked into it with up to [`AHEAD`] bytes more.
    fn read_through<'w>(
        &self,
        section: Section,
        start: u64,
        end: u64,
        window: &'w mut Window,
    ) -> Result<&'w [u8], ReadError> {
        if start > end {
            return Err(ReadError::Corrupt(section));
        }
        let held = window.from..window.from + window.bytes.len() as u64;
        if start < held.start || end > held.end {
            let len = self.extent(section)?.0.1;
            let ahead = end.max(start.saturating_add(AHEAD).min(len));
            let (bytes, at) = self.read_checked(section, start, ahead)?;
            window.from = start - at as u64;
            window.bytes = bytes;
        }
        let at = (start - window.from) as usize;
        Ok(&window.bytes[at..at + (end - start) as usize])
    }

    /// A chunked section's offset and length in the file, and its sums.
    fn extent(&self, section: Section) -> Result<((u64, u64), &[u8]), ReadError> {
        let blocks_sums = chunks(self.blocks_at.1) as usize * 16;
        let postings_sums = chunks(self.postings_at.1) as usize * 16;
        Ok(match section {
            Section::Blocks => (self.blocks_at, &self.sums[..blocks_sums]),
            Section::Postings => (
                self.postings_at,
                &self.sums[blocks_sums..blocks_sums + postings_sums],
            ),
            Section::Fingerprints => (
                self.fingerprints_at,
                &self.sums[blocks_sums + postings_sums..],
            ),
            _ => return Err(ReadError::Corrupt(section)),
        })
    }

    /// Reads `[start, end)` of a chunked section, verifying every chunk it
    /// touches. Returns the chunks and where `start` is in them.
    fn read_checked(
        &self,
        section: Section,
        start: u64,
        end: u64,
    ) -> Result<(Vec<u8>, usize), ReadError> {
        let ((offset, len), sums) = self.extent(section)?;
        if start > end || end > len {
            return Err(ReadError::Corrupt(section));
        }
        let chunk = CHUNK as u64;
        let (low, high) = (start / chunk, end.div_ceil(chunk));
        let from = low * chunk;
        let to = (high * chunk).min(len);
        let mut bytes = vec![0; (to.max(from) - from) as usize];
        self.source.read_exact_at(&mut bytes, offset + from)?;
        for (i, piece) in bytes.chunks(CHUNK).enumerate() {
            let at = (low as usize + i) * 16;
            if checksum(piece) != sums[at..at + 16] {
                return Err(ReadError::Corrupt(section));
            }
        }
        Ok((bytes, (start - from) as usize))
    }
}
