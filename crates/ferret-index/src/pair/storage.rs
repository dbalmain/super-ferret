//! Durable Bloom filters in dictionary codec 2 of the segment container.
//! Blocks holds Filters, Index holds Offsets (presence bitmap followed by
//! Elias-Fano starts plus a terminal offset), and Postings is empty. Chunk
//! sums and the head are identical to the postings container. Offsets add
//! their ordinal before encoding because intpack requires strict increase.

use std::fs::File;
use std::io;
use std::os::unix::fs::FileExt;
use std::sync::atomic::{AtomicBool, Ordering};

use intpack::elias_fano;

use super::{PairFilter, positions};
use crate::segment::read::{Head, read_whole};
use crate::segment::{CHUNK, HEAD, Info, ReadAt, ReadError, Section, Sizes, checksum};

pub(crate) const CODEC: u32 = 2;

/// Twice the M0 maximum (129,953), rounded up. Larger filters are absent.
pub(crate) const MAX_PAIRS: usize = 1 << 18;

/// A resident directory and checksums over immutable, positional filter reads.
#[derive(Debug)]
pub(crate) struct PairFile<R> {
    source: R,
    first: u32,
    last: u32,
    digest: [u8; 16],
    offsets: Vec<u8>,
    sums: Vec<u8>,
    filters: (u64, u64),
    universe: u32,
    /// Set once any read of this file failed its checks and became absent.
    degraded: AtomicBool,
}

impl<R: ReadAt> PairFile<R> {
    /// Checks the container and resident sections, including the offsets'
    /// encoded length, so later reads index only within them. A different
    /// key version is absent. Corruption is an error, never a negative probe.
    pub fn open(source: R) -> Result<Option<Self>, ReadError> {
        let head = Head::read(&source, source.size()?, CODEC)?;
        let table = head.table(source.size()?)?;
        if head.info.tokenizer_version != ferret_text::PAIR_VERSION {
            return Ok(None);
        }
        let offsets = read_whole(&source, &table, Section::Index)?;
        let sums = read_whole(&source, &table, Section::Sums)?;
        let n = u64::from(head.info.last) - u64::from(head.info.first) + 1;
        let universe = u32::try_from(table[0].1.checked_add(n + 1).ok_or(ReadError::Layout)?)
            .map_err(|_| ReadError::Layout)?;
        let presence = (n as usize).div_ceil(8);
        if table[1].1 != 0
            || offsets.len() <= presence
            || Some(offsets.len() - presence) != ef_len(universe, n as usize + 1, offsets[presence])
            || sums.len() as u64 != table[0].1.div_ceil(CHUNK as u64) * 16
        {
            return Err(ReadError::Layout);
        }
        Ok(Some(Self {
            first: head.info.first,
            last: head.info.last,
            digest: head.digest(),
            filters: (table[0].0, table[0].1),
            source,
            offsets,
            sums,
            universe,
            degraded: AtomicBool::new(false),
        }))
    }

    pub(crate) fn digest(&self) -> [u8; 16] {
        self.digest
    }

    pub(crate) fn range(&self) -> (u32, u32) {
        (self.first, self.last)
    }

    /// Resident compressed offsets, presence bits and chunk checksums.
    pub fn resident_bytes(&self) -> usize {
        self.offsets.capacity() + self.sums.capacity()
    }

    pub(crate) fn source(&self) -> &R {
        &self.source
    }

    /// Where the document's filter lies in Filters. Offsets that decode
    /// outside the payload or backwards are a layout error, never a panic.
    fn location(&self, doc: u32) -> Result<Option<(u64, usize)>, ReadError> {
        if !(self.first..=self.last).contains(&doc) {
            return Ok(None);
        }
        let i = (doc - self.first) as usize;
        if self.offsets[i / 8] & (1 << (i % 8)) == 0 {
            return Ok(None);
        }
        let n = (self.last - self.first) as usize + 1;
        let view = elias_fano::View::new(self.universe, n + 1, &self.offsets[n.div_ceil(8)..]);
        let unrank = |at: usize| {
            u32::try_from(at)
                .ok()
                .and_then(|rank| view.get(at).checked_sub(rank))
                .map(u64::from)
        };
        match (unrank(i), unrank(i + 1)) {
            (Some(start), Some(end)) if start <= end && end <= self.filters.1 => {
                Ok(Some((start, (end - start) as usize)))
            }
            _ => Err(ReadError::Layout),
        }
    }

    fn chunk(&self, at: u64) -> Result<Vec<u8>, ReadError> {
        let at = at / CHUNK as u64 * CHUNK as u64;
        let mut bytes = vec![0; (self.filters.1 - at).min(CHUNK as u64) as usize];
        self.source.read_exact_at(&mut bytes, self.filters.0 + at)?;
        let sum = at as usize / CHUNK * 16;
        if checksum(&bytes) != self.sums[sum..sum + 16] {
            return Err(ReadError::Corrupt(Section::Blocks));
        }
        Ok(bytes)
    }

    /// Checks every Filters chunk against its checksum, for `healthcheck
    /// --full`, returning the bytes read and the chunks that failed. Damage
    /// is counted, not marked: a damaged chunk degrades itself when read.
    pub fn verify(&self) -> Result<(u64, u64), ReadError> {
        let mut bad = 0;
        for at in (0..self.filters.1).step_by(CHUNK) {
            match self.chunk(at) {
                Ok(_) => {}
                Err(ReadError::Corrupt(_)) => bad += 1,
                Err(error) => return Err(error),
            }
        }
        Ok((self.filters.1, bad))
    }

    /// The document's filter, for merge/retry; absent differs from empty.
    /// A corrupt chunk or offset makes it absent (see [`failed_check`]).
    pub fn filter(&self, doc: u32) -> Result<Option<PairFilter>, ReadError> {
        self.degrade(self.checked_filter(doc))
    }

    /// [`Self::filter`], with corruption as an error.
    pub(crate) fn checked_filter(&self, doc: u32) -> Result<Option<PairFilter>, ReadError> {
        let Some((start, len)) = self.location(doc)? else {
            return Ok(None);
        };
        Ok(Some(PairFilter {
            bytes: self.span(start, len)?,
        }))
    }

    /// `len` filter bytes from `start`, each chunk they touch verified.
    fn span(&self, start: u64, len: usize) -> Result<Vec<u8>, ReadError> {
        let mut bytes = Vec::with_capacity(len);
        let mut at = start;
        while bytes.len() < len {
            let chunk = self.chunk(at)?;
            let from = at as usize % CHUNK;
            let count = (len - bytes.len()).min(chunk.len() - from);
            bytes.extend_from_slice(&chunk[from..from + count]);
            at += count as u64;
        }
        Ok(bytes)
    }

    /// Whether the filter at `start` of `len` bytes holds every key. One
    /// within a chunk is read once; a larger one reads and verifies each
    /// probe chunk once, however many keys land in it, stopping at the
    /// first missing bit. An empty filter holds no key.
    fn holds(&self, start: u64, len: usize, keys: &[u64]) -> Result<bool, ReadError> {
        if len <= CHUNK {
            let filter = PairFilter {
                bytes: self.span(start, len)?,
            };
            return Ok(keys.iter().all(|&key| filter.contains(key)));
        }
        let mut chunks: Vec<(u64, Vec<u8>)> = Vec::new();
        for &key in keys {
            for bit in positions(key, len) {
                let at = start + (bit / 8) as u64;
                let page = at / CHUNK as u64;
                let i = match chunks.iter().position(|&(p, _)| p == page) {
                    Some(i) => i,
                    None => {
                        chunks.push((page, self.chunk(at)?));
                        chunks.len() - 1
                    }
                };
                if chunks[i].1[at as usize % CHUNK] & (1 << (bit % 8)) == 0 {
                    return Ok(false);
                }
            }
        }
        Ok(true)
    }

    /// `None` means absent (Maybe); present empty rejects every pair.
    /// Probe chunks are checked before their bits are consulted, and a
    /// corrupt one makes the document absent (see [`failed_check`]).
    pub fn contains(&self, doc: u32, key: u64) -> Result<Option<bool>, ReadError> {
        self.degrade(self.checked_contains(doc, key))
    }

    /// Whether the document's filter holds every key: `None` when absent
    /// (Maybe, Rule 3), `Some(false)` to drop the candidate. A filter within
    /// one chunk is read once; a larger one reads only its probe chunks.
    pub fn admits(&self, doc: u32, keys: &[u64]) -> Result<Option<bool>, ReadError> {
        self.degrade(self.checked_admits(doc, keys))
    }

    fn checked_admits(&self, doc: u32, keys: &[u64]) -> Result<Option<bool>, ReadError> {
        match self.location(doc)? {
            Some((start, len)) => self.holds(start, len, keys).map(Some),
            None => Ok(None),
        }
    }

    /// Whether a read of this file has failed its checks.
    pub(crate) fn degraded(&self) -> bool {
        self.degraded.load(Ordering::Relaxed)
    }

    /// A read that failed its checks is absent, and marks this file.
    fn degrade<T>(&self, read: Result<Option<T>, ReadError>) -> Result<Option<T>, ReadError> {
        match read {
            Err(error) if failed_check(&error) => {
                self.degraded.store(true, Ordering::Relaxed);
                Ok(None)
            }
            read => read,
        }
    }

    /// [`Self::contains`], with corruption as an error.
    pub(crate) fn checked_contains(&self, doc: u32, key: u64) -> Result<Option<bool>, ReadError> {
        self.checked_admits(doc, &[key])
    }
}

/// Whether `error` is a failed check, which makes a filter or file absent:
/// an absent filter only admits a candidate (Rule 3), while refusing it
/// would block merge and retry of its run on every attempt. I/O and
/// cancellation are not checks and still fail the caller. Hosts see the
/// count through [`crate::View::degraded_pairs`].
pub(crate) fn failed_check(error: &ReadError) -> bool {
    !matches!(error, ReadError::Io(_) | ReadError::Cancelled)
}

/// Bytes intpack's Elias-Fano `encode` writes for `n` values below
/// `universe` with low width `l`: the width byte, lows, highs, then the
/// select samples. `None` for a width other than the encoder's own.
fn ef_len(universe: u32, n: usize, l: u8) -> Option<usize> {
    let quotient = u64::from(universe) / n as u64;
    if u32::from(l) != (u64::BITS - quotient.leading_zeros()).saturating_sub(1) {
        return None;
    }
    let highs = n + (u64::from(universe) >> l) as usize;
    Some(
        1 + (n * usize::from(l)).div_ceil(8) + highs.div_ceil(8) + elias_fano::aux_len(universe, n),
    )
}

/// Streams filters in DocId order; only offsets, checksums and one document
/// stay in memory. The u32 Elias-Fano universe bounds a segment's total pair
/// payload: beyond it subsequent filters become absent, preserving soundness.
pub(crate) fn write(
    file: &File,
    (first, last): (u32, u32),
    mut filter: impl FnMut(u32) -> Result<Option<PairFilter>, ReadError>,
    pace: &dyn Fn(usize) -> io::Result<()>,
) -> Result<Sizes, ReadError> {
    let n = (last - first) as usize + 1;
    u32::try_from(n + 1).map_err(|_| ReadError::Layout)?;
    let mut offsets = Vec::with_capacity(n + 1);
    let mut present = vec![0u8; n.div_ceil(8)];
    let mut sums = Vec::new();
    let mut tail = Vec::with_capacity(CHUNK);
    let mut len = 0u64;
    let mut count = 0;
    for (i, doc) in (first..=last).enumerate() {
        offsets.push((len + i as u64) as u32);
        pace(0)?;
        if let Some(filter) = filter(doc)?
            && len + filter.len() as u64 + n as u64 + 1 < u64::from(u32::MAX)
        {
            present[i / 8] |= 1 << (i % 8);
            count += 1;
            for piece in filter.bytes.chunks(CHUNK) {
                pace(piece.len())?;
                file.write_all_at(piece, HEAD as u64 + len)?;
                len += piece.len() as u64;
                let mut piece = piece;
                while !piece.is_empty() {
                    let take = piece.len().min(CHUNK - tail.len());
                    tail.extend_from_slice(&piece[..take]);
                    piece = &piece[take..];
                    if tail.len() == CHUNK {
                        sums.extend_from_slice(&checksum(&tail));
                        tail.clear();
                    }
                }
            }
        }
    }
    if !tail.is_empty() {
        sums.extend_from_slice(&checksum(&tail));
    }
    offsets.push((len + n as u64) as u32);
    let universe = (len + n as u64 + 1) as u32;
    elias_fano::encode(universe, &offsets, &mut present);
    let lengths = [len, 0, present.len() as u64, sums.len() as u64];
    let digests = [
        checksum(&sums),
        checksum(&[]),
        checksum(&present),
        checksum(&sums),
    ];
    let info = Info {
        first,
        last,
        tokenizer_version: ferret_text::PAIR_VERSION,
        terms: 0,
        pairs: count,
    };
    let head = crate::segment::head(info, CODEC, lengths, digests);
    let mut at = HEAD as u64 + len;
    for bytes in [&present, &sums] {
        for piece in bytes.chunks(64 << 10) {
            pace(piece.len())?;
            file.write_all_at(piece, at)?;
            at += piece.len() as u64;
        }
    }
    pace(head.len())?;
    file.write_all_at(&head, 0)?;
    Ok(Sizes {
        head: HEAD as u64,
        blocks: len,
        index: lengths[2],
        sums: lengths[3],
        pairs: count,
        ..Sizes::default()
    })
}

#[cfg(test)]
mod tests;
