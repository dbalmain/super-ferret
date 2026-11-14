//! [`Writer`]: terms in order in, one segment's bytes out. By default
//! everything is buffered in memory and written once by [`Writer::finish`],
//! because the head's checksums cover every section. A merge's output can be
//! as large as the whole index, so [`Writer::spilling`] instead streams whole
//! chunks of the blocks section to their final place in the segment file and
//! of the postings section to a scratch file, taking each chunk's sum as it
//! goes; [`Writer::finish_spilled`] copies the postings after the blocks and
//! writes the small sections and the head last.

use std::fs::File;
use std::io::{self, Write};
use std::os::unix::fs::FileExt;

use intpack::pfor128skip;

use super::{
    ALL, BLOCK, CHUNK, DICTIONARY_CODEC, FIELDS, FORMAT_VERSION, MAGIC, POSTINGS_CODEC, Section,
    WriteError, checksum, chunk_sums, head_len, put,
};

/// What a finished segment holds, in bytes and counts, for measurement.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Sizes {
    pub head: u64,
    pub blocks: u64,
    pub postings: u64,
    pub index: u64,
    pub sums: u64,
    pub terms: u64,
    /// Dictionary document occurrences.
    pub pairs: u64,
    /// Terms pushed with document frequency 1.
    pub singletons: u64,
    /// Bytes the singletons' dictionary entries take in `blocks`.
    pub singleton_bytes: u64,
    /// Term bytes stored: suffixes in `blocks` plus first terms in `index`.
    /// The rest of the dictionary is lengths, frequencies and pointers.
    pub term_bytes: u64,
}

impl Sizes {
    /// The whole file.
    pub fn total(&self) -> u64 {
        self.head + self.blocks + self.postings + self.index + self.sums
    }

    /// The term dictionary: its blocks and its block index.
    pub fn dictionary(&self) -> u64 {
        self.blocks + self.index
    }

    /// Adds `other`'s bytes and counts to these.
    pub fn add(&mut self, other: &Sizes) {
        self.head += other.head;
        self.blocks += other.blocks;
        self.postings += other.postings;
        self.index += other.index;
        self.sums += other.sums;
        self.terms += other.terms;
        self.pairs += other.pairs;
        self.singletons += other.singletons;
        self.singleton_bytes += other.singleton_bytes;
        self.term_bytes += other.term_bytes;
    }
}

/// Buffered bytes past which [`Writer::spill`] writes whole chunks out.
pub(super) const SPILL: usize = 1 << 20;

/// Builds one segment over `[first, last]` from `(term, DocIds)` pushed in
/// strictly increasing term order.
#[derive(Debug)]
pub struct Writer {
    first: u32,
    last: u32,
    tokenizer: u32,
    /// Terms pushed, in the dictionary or not.
    pushed: u64,
    /// The unspilled tails of the two chunked sections.
    blocks: Vec<u8>,
    postings: Vec<u8>,
    index: Vec<u8>,
    previous: Vec<u8>,
    last_term: Vec<u8>,
    in_block: usize,
    /// Where the current block began in the blocks and postings sections.
    block_start: u64,
    postings_base: u64,
    relative: Vec<u32>,
    sizes: Sizes,
    spill: Option<Spill>,
}

/// A spilling writer's files and what has left memory so far.
#[derive(Debug)]
struct Spill {
    /// The segment file: blocks are written at their final offsets.
    out: File,
    /// Scratch for the postings section, copied into `out` at the end.
    postings: File,
    blocks_written: u64,
    postings_written: u64,
    /// Chunk sums of the spilled bytes of each section.
    blocks_sums: Vec<u8>,
    postings_sums: Vec<u8>,
}

impl Writer {
    /// A writer for documents `first..=last`, stamped with the current
    /// tokenizer version.
    pub fn new(first: u32, last: u32) -> Result<Self, WriteError> {
        Self::keyed(first, last, ferret_text::TERM_VERSION)
    }

    /// A writer for opaque byte keys, stamped with their extractor version.
    pub fn keyed(first: u32, last: u32, version: u32) -> Result<Self, WriteError> {
        Self::build(first, last, version)
    }

    fn build(first: u32, last: u32, version: u32) -> Result<Self, WriteError> {
        if first > last {
            return Err(WriteError::Range { first, last });
        }
        Ok(Self {
            first,
            last,
            tokenizer: version,
            pushed: 0,
            blocks: Vec::new(),
            postings: Vec::new(),
            index: Vec::new(),
            previous: Vec::new(),
            last_term: Vec::new(),
            in_block: 0,
            block_start: 0,
            postings_base: 0,
            relative: Vec::new(),
            sizes: Sizes::default(),
            spill: None,
        })
    }

    /// Bytes of this writer's head.
    fn head_len(&self) -> u64 {
        head_len(self.sections().len()) as u64
    }

    fn sections(&self) -> &'static [Section] {
        &super::SECTIONS
    }

    /// A writer whose sections leave memory through [`Writer::spill`]:
    /// blocks into `out` at their final offsets, postings into the scratch
    /// file `postings`. Both must be empty, writable files.
    /// [`Writer::finish_spilled`] completes `out`.
    pub fn spilling(first: u32, last: u32, out: File, postings: File) -> Result<Self, WriteError> {
        Self::keyed_spilling(first, last, ferret_text::TERM_VERSION, out, postings)
    }

    /// [`Writer::spilling`] with an explicit key extractor version.
    pub fn keyed_spilling(
        first: u32,
        last: u32,
        version: u32,
        out: File,
        postings: File,
    ) -> Result<Self, WriteError> {
        Self::spilling_from(Self::keyed(first, last, version)?, out, postings)
    }

    fn spilling_from(mut writer: Self, out: File, postings: File) -> Result<Self, WriteError> {
        writer.spill = Some(Spill {
            out,
            postings,
            blocks_written: 0,
            postings_written: 0,
            blocks_sums: Vec::new(),
            postings_sums: Vec::new(),
        });
        Ok(writer)
    }

    /// Allocated buffer capacities, including encoding scratch and spilled
    /// checksums. Excludes file handles and allocator metadata.
    pub fn allocated_bytes(&self) -> usize {
        self.blocks.capacity()
            + self.postings.capacity()
            + self.index.capacity()
            + self.previous.capacity()
            + self.last_term.capacity()
            + self.relative.capacity() * size_of::<u32>()
            + self.spill.as_ref().map_or(0, |spill| {
                spill.blocks_sums.capacity() + spill.postings_sums.capacity()
            })
    }

    /// Capacity needed while finishing an in-memory writer, including the
    /// exactly reserved chunk checksums and the head buffer.
    pub fn finishing_bytes(&self) -> usize {
        self.allocated_bytes()
            + self.head_len() as usize
            + (self.blocks.len().div_ceil(CHUNK) + self.postings.len().div_ceil(CHUNK)) * 16
    }

    /// Bytes of the blocks and postings sections so far, spilled or not.
    fn lengths(&self) -> (u64, u64) {
        let (blocks, postings) = self
            .spill
            .as_ref()
            .map_or((0, 0), |s| (s.blocks_written, s.postings_written));
        (
            blocks + self.blocks.len() as u64,
            postings + self.postings.len() as u64,
        )
    }

    /// Writes whole chunks out of a spilling writer once its buffers pass
    /// a threshold, calling `pace` with each write's size first. Does
    /// nothing for an in-memory writer. Call it between pushes.
    pub fn spill(&mut self, pace: &dyn Fn(usize) -> io::Result<()>) -> io::Result<()> {
        let head = self.head_len();
        let Some(spill) = self.spill.as_mut() else {
            return Ok(());
        };
        if self.blocks.len() >= SPILL {
            let whole = self.blocks.len() / CHUNK * CHUNK;
            chunk_sums(&self.blocks[..whole], &mut spill.blocks_sums);
            write_paced(
                &spill.out,
                &self.blocks[..whole],
                head + spill.blocks_written,
                pace,
            )?;
            spill.blocks_written += whole as u64;
            self.blocks.drain(..whole);
        }
        if self.postings.len() >= SPILL {
            let whole = self.postings.len() / CHUNK * CHUNK;
            chunk_sums(&self.postings[..whole], &mut spill.postings_sums);
            write_paced(
                &spill.postings,
                &self.postings[..whole],
                spill.postings_written,
                pace,
            )?;
            spill.postings_written += whole as u64;
            self.postings.drain(..whole);
        }
        Ok(())
    }

    /// Adds `term`, which must sort strictly after the previous term, with
    /// its documents, strictly increasing and inside `[first, last]`. On an
    /// error nothing is added. Returns the entry's real encoded size: the
    /// bytes this term's entry added to the blocks section (shared/suffix,
    /// document frequency, and either the inlined doc or the list length).
    pub fn push(&mut self, term: &[u8], docs: &[u32]) -> Result<u64, WriteError> {
        self.check_term(term, docs)?;
        if self.sizes.terms == 0 || self.in_block == BLOCK {
            self.open_block(term);
        }

        let entry = self.blocks.len();
        if self.in_block > 0 {
            let shared = term
                .iter()
                .zip(&self.previous)
                .take_while(|(a, b)| a == b)
                .count();
            put(shared as u64, &mut self.blocks);
            put((term.len() - shared) as u64, &mut self.blocks);
            self.blocks.extend_from_slice(&term[shared..]);
            self.sizes.term_bytes += (term.len() - shared) as u64;
        }
        put(docs.len() as u64, &mut self.blocks);
        if let [doc] = docs {
            put(u64::from(doc - self.first), &mut self.blocks);
            self.sizes.singletons += 1;
            self.sizes.singleton_bytes += (self.blocks.len() - entry) as u64;
        } else {
            self.relative.clear();
            self.relative
                .extend(docs.iter().map(|&doc| doc - self.first));
            let start = self.postings.len();
            pfor128skip::encode_sorted(&self.relative, &mut self.postings);
            put((self.postings.len() - start) as u64, &mut self.blocks);
        }

        self.previous.clear();
        self.previous.extend_from_slice(term);
        self.remember(term);
        self.in_block += 1;
        self.sizes.terms += 1;
        self.sizes.pairs += docs.len() as u64;
        Ok((self.blocks.len() - entry) as u64)
    }

    /// `term` sorts after the previous term, and `docs` are strictly
    /// increasing, not empty, and inside `[first, last]`.
    fn check_term(&self, term: &[u8], docs: &[u32]) -> Result<(), WriteError> {
        if self.pushed > 0 && term <= self.last_term.as_slice() {
            return Err(WriteError::TermOrder);
        }
        let (Some(&low), Some(&high)) = (docs.first(), docs.last()) else {
            return Err(WriteError::NoDocuments);
        };
        if docs.windows(2).any(|pair| pair[0] >= pair[1]) {
            return Err(WriteError::DocOrder);
        }
        for doc in [low, high] {
            if !(self.first..=self.last).contains(&doc) {
                return Err(WriteError::DocRange(doc));
            }
        }
        Ok(())
    }

    /// Starts a block at `term`: its index entry holds the term in full and
    /// where the block's entries and postings start.
    fn open_block(&mut self, term: &[u8]) {
        let (blocks, postings) = self.lengths();
        put(term.len() as u64, &mut self.index);
        self.index.extend_from_slice(term);
        put(blocks - self.block_start, &mut self.index);
        put(postings - self.postings_base, &mut self.index);
        self.block_start = blocks;
        self.postings_base = postings;
        self.in_block = 0;
        self.sizes.term_bytes += term.len() as u64;
    }

    /// `term` was pushed: the next must sort after it.
    fn remember(&mut self, term: &[u8]) {
        self.last_term.clear();
        self.last_term.extend_from_slice(term);
        self.pushed += 1;
    }

    /// Writes an in-memory writer's segment to `out` and returns its sizes.
    /// A spilling writer is refused: use [`Writer::finish_spilled`].
    pub fn finish(self, out: &mut impl Write) -> io::Result<Sizes> {
        if self.spill.is_some() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "use finish_spilled",
            ));
        }
        let mut sums = Vec::new();
        chunk_sums(&self.blocks, &mut sums);
        chunk_sums(&self.postings, &mut sums);
        let bytes: [&[u8]; ALL] = [&self.blocks, &self.postings, &self.index, &sums];
        let lengths = bytes.map(|b| b.len() as u64);
        let mut digests = bytes.map(checksum);
        self.chunk_digests(lengths, &sums, &mut digests);
        out.write_all(&self.head(lengths, digests))?;
        for &section in self.sections() {
            out.write_all(bytes[section as usize])?;
        }
        Ok(self.sizes_of(lengths))
    }

    /// Completes a spilling writer.
    pub fn finish_spilled(mut self, pace: &dyn Fn(usize) -> io::Result<()>) -> io::Result<Sizes> {
        self.spill(pace)?;
        let Some(mut spill) = self.spill.take() else {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "use finish"));
        };
        chunk_sums(&self.blocks, &mut spill.blocks_sums);
        chunk_sums(&self.postings, &mut spill.postings_sums);
        let blocks_len = spill.blocks_written + self.blocks.len() as u64;
        let postings_len = spill.postings_written + self.postings.len() as u64;
        write_paced(
            &spill.out,
            &self.blocks,
            self.head_len() + spill.blocks_written,
            pace,
        )?;
        let mut at = self.head_len() + blocks_len;
        let mut copy = vec![0; SPILL];
        let mut from = 0;
        while from < spill.postings_written {
            let n = (spill.postings_written - from).min(SPILL as u64) as usize;
            pace(n)?;
            spill.postings.read_exact_at(&mut copy[..n], from)?;
            write_paced(&spill.out, &copy[..n], at, pace)?;
            from += n as u64;
            at += n as u64;
        }
        write_paced(&spill.out, &self.postings, at, pace)?;
        at += self.postings.len() as u64;
        let mut sums = spill.blocks_sums;
        sums.extend_from_slice(&spill.postings_sums);
        let mut lengths = [0; ALL];
        lengths[0] = blocks_len;
        lengths[1] = postings_len;
        for (section, bytes) in [(Section::Index, &self.index), (Section::Sums, &sums)] {
            write_paced(&spill.out, bytes, at, pace)?;
            lengths[section as usize] = bytes.len() as u64;
            at += bytes.len() as u64;
        }
        let mut digests = [[0; 16]; ALL];
        digests[Section::Index as usize] = checksum(&self.index);
        digests[Section::Sums as usize] = checksum(&sums);
        self.chunk_digests(lengths, &sums, &mut digests);
        spill.out.write_all_at(&self.head(lengths, digests), 0)?;
        Ok(self.sizes_of(lengths))
    }

    fn chunk_digests(&self, lengths: [u64; ALL], sums: &[u8], digests: &mut [[u8; 16]; ALL]) {
        let mut at = 0;
        for section in [Section::Blocks, Section::Postings] {
            let end = at + lengths[section as usize].div_ceil(CHUNK as u64) as usize * 16;
            digests[section as usize] = checksum(&sums[at..end]);
            at = end;
        }
    }

    fn head(&self, lengths: [u64; ALL], digests: [[u8; 16]; ALL]) -> Vec<u8> {
        let mut head = Vec::with_capacity(self.head_len() as usize);
        head.extend_from_slice(&MAGIC);
        for word in [
            FORMAT_VERSION,
            self.tokenizer,
            DICTIONARY_CODEC,
            POSTINGS_CODEC,
            self.first,
            self.last,
        ] {
            head.extend_from_slice(&word.to_le_bytes());
        }
        head.extend_from_slice(&self.sizes.terms.to_le_bytes());
        head.extend_from_slice(&self.sizes.pairs.to_le_bytes());
        head.extend_from_slice(&(CHUNK as u32).to_le_bytes());
        head.extend_from_slice(&(self.sections().len() as u32).to_le_bytes());
        head.resize(FIELDS, 0);
        let mut offset = self.head_len();
        for &section in self.sections() {
            let i = section as usize;
            head.extend_from_slice(&offset.to_le_bytes());
            head.extend_from_slice(&lengths[i].to_le_bytes());
            head.extend_from_slice(&digests[i]);
            offset += lengths[i];
        }
        head.extend_from_slice(&checksum(&head));
        head
    }

    fn sizes_of(&self, lengths: [u64; ALL]) -> Sizes {
        Sizes {
            head: self.head_len(),
            blocks: lengths[0],
            postings: lengths[1],
            index: lengths[2],
            sums: lengths[3],
            ..self.sizes
        }
    }
}

// Bound each paced transfer, including a large singleton term or tail section.
fn write_paced(
    file: &std::fs::File,
    bytes: &[u8],
    offset: u64,
    pace: &dyn Fn(usize) -> io::Result<()>,
) -> io::Result<()> {
    for (i, chunk) in bytes.chunks(64 << 10).enumerate() {
        pace(chunk.len())?;
        file.write_all_at(chunk, offset + (i * (64 << 10)) as u64)?;
    }
    Ok(())
}
