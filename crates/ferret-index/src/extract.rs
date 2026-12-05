//! A follow pass's per-document work, off the writer's thread: reading a
//! document and finding its distinct trigram keys and terms. The writer
//! then only appends each document's postings, in DocId order, so a pass
//! with several readers writes the same segment as a pass with one.

use std::collections::BTreeMap;
use std::sync::{Condvar, Mutex, PoisonError, mpsc};

use ferret_text::{Scratch, cap};
use ferret_threads::{lock, on_drop, wait};

use crate::pair::PairFilter;
use crate::segment::{KeySet, TermTable, term_hash};
use crate::store::{Fault, Reader};

/// Documents a reader thread may run ahead of the writer, per reader. The
/// window is shared, so one slow document holds back the rest: at four a
/// reader, the writer of a fresh 48k-file index waited on readers for 1.3 s
/// of its 3.5 s consuming; sixteen took the index from 6.9 s to 6.0 s, and
/// 64 bought nothing more (2026-10-31). Once the writer drained and wrote
/// while it read, 64 cut its waiting from 1.0 s to 0.4 s and the index from
/// 3.7 s to 3.2 s, for 25 MB more at peak.
const AHEAD: usize = 64;

/// Bytes of extractions ahead of the writer past which readers claim no
/// more documents, however few they are: a document's trigram keys alone
/// take up to four times its bytes, and the window is thousands of
/// documents. Extractions already claimed may still finish past it.
const HELD: usize = 64 << 20;

/// Distinct terms a reader remembers across documents before it forgets
/// them all. A short term's key costs no allocation to file again, so
/// remembering more buys nothing: 65,536 a reader took 60 MB more of a
/// fresh 48k-file index's peak, at the same speed (2026-10-31).
const REMEMBERED: usize = 1 << 13;

/// One document's postings: its length, distinct trigram keys and distinct
/// terms.
#[derive(Debug, Default)]
pub(crate) struct Extracted {
    pub len: u64,
    pub keys: Vec<u32>,
    pub pairs: Option<PairFilter>,
    pair_keys: Vec<u64>,
    text: Vec<u8>,
    ends: Vec<usize>,
    hashes: Vec<u64>,
}

impl Extracted {
    /// Bytes allocated for this extraction.
    fn bytes(&self) -> usize {
        self.pair_keys.capacity() * size_of::<u64>()
            + self.pairs.as_ref().map_or(0, PairFilter::len)
            + self.keys.capacity() * size_of::<u32>()
            + self.text.capacity()
            + self.ends.capacity() * size_of::<usize>()
            + self.hashes.capacity() * size_of::<u64>()
    }

    /// The document's distinct terms, capped as the term index stores them,
    /// each with its [`term_hash`].
    pub fn terms(&self) -> impl Iterator<Item = (u64, &[u8])> {
        let mut start = 0;
        self.ends
            .iter()
            .zip(&self.hashes)
            .map(move |(&end, &hash)| {
                let term = &self.text[start..end];
                start = end;
                (hash, term)
            })
    }
}

/// Byte charge for one document's pair-filter slot in a write buffer.
pub(crate) fn filter_bytes(filter: Option<&PairFilter>) -> usize {
    filter.map_or(0, PairFilter::len) + size_of::<(u32, Option<PairFilter>)>()
}

/// One reader's state, reused from document to document.
pub(crate) struct Extractor {
    /// Whether to build each document's pair filter.
    filters: bool,
    keys: KeySet,
    scratch: Scratch,
    bytes: Vec<u8>,
    /// The last document each remembered term was found in.
    last: TermTable<u32>,
}

impl Extractor {
    pub(crate) fn new(filters: bool) -> Self {
        Self {
            filters,
            keys: KeySet::new(),
            scratch: Scratch::default(),
            bytes: Vec::new(),
            last: TermTable::default(),
        }
    }

    /// Extracts one document's distinct trigram keys, capped distinct terms,
    /// and pair filter from `bytes` into `out`.
    pub(crate) fn extract_bytes(&mut self, doc: u32, bytes: &[u8], out: &mut Extracted) {
        out.len = bytes.len() as u64;
        self.keys.distinct(bytes, &mut out.keys);
        out.text.clear();
        out.ends.clear();
        out.hashes.clear();
        if self.last.len() > REMEMBERED {
            self.last.clear();
        }
        let last = &mut self.last;
        let (text, ends, hashes) = (&mut out.text, &mut out.ends, &mut out.hashes);
        // One tokenize pass serves the term index and the pair filter.
        out.pairs = PairFilter::with_terms(
            self.filters,
            bytes,
            &mut self.scratch,
            &mut out.pair_keys,
            |token| {
                let term = cap(token.bytes);
                let hash = term_hash(term);
                let fresh = match last.get_mut(hash, term) {
                    Some(seen) if *seen == doc => false,
                    Some(seen) => {
                        *seen = doc;
                        true
                    }
                    None => {
                        last.insert(hash, term, doc);
                        true
                    }
                };
                if fresh {
                    text.extend_from_slice(term);
                    ends.push(text.len());
                    hashes.push(hash);
                }
            },
        );
    }

    fn extract(
        &mut self,
        read: &mut Reader<'_>,
        doc: u32,
        out: &mut Extracted,
    ) -> Result<(), Fault> {
        let mut bytes = std::mem::take(&mut self.bytes);
        bytes.clear();
        let result = read(doc, &mut bytes);
        if result.is_ok() {
            self.extract_bytes(doc, &bytes, out);
        }
        self.bytes = bytes;
        result
    }
}

/// Calls `consume` with each of `docs` and its extraction, in order, until
/// it returns false. One reader works on this thread; more each get a
/// thread of their own, running at most [`AHEAD`] documents each, and
/// [`HELD`] bytes in all, ahead of `consume`, whose reads are wasted if it
/// stops early. With `filters`, each extraction holds its pair filter.
pub(crate) fn in_order<'a, E>(
    docs: impl Iterator<Item = u32> + Send,
    filters: bool,
    readers: &mut [&mut Reader<'a>],
    consume: impl FnMut(u32, Result<&Extracted, Fault>) -> Result<bool, E>,
) -> Result<(), E> {
    holding(docs, filters, readers, HELD, consume)
}

/// [`in_order`], with readers holding at most `bound` bytes of extractions
/// ahead of `consume`.
fn holding<'a, E>(
    docs: impl Iterator<Item = u32> + Send,
    filters: bool,
    readers: &mut [&mut Reader<'a>],
    bound: usize,
    mut consume: impl FnMut(u32, Result<&Extracted, Fault>) -> Result<bool, E>,
) -> Result<(), E> {
    if let [read] = readers {
        return one_reader(docs, filters, read, consume);
    }
    let claims = Mutex::new(Claims {
        docs,
        window: AHEAD * readers.len(),
        bound,
        next: 0,
        consumed: 0,
        held: 0,
        stop: false,
    });
    let moved = Condvar::new();
    let (sender, receiver) = mpsc::channel();
    let consumed = std::thread::scope(|scope| {
        // Releases waiting readers however the writer leaves, a panic
        // included, so the scope can join them.
        let _stop = stop_on_drop(&claims, &moved);
        let workers = readers.iter_mut().map(|read| {
            let sender = sender.clone();
            let (claims, moved) = (&claims, &moved);
            move || read_claims(read, filters, claims, moved, &sender)
        });
        let started = ferret_threads::spawn_up_to(scope, "ferret-extract", workers);
        drop(sender);
        // With no reader thread, nothing was claimed: this thread reads.
        (!started.is_empty()).then(|| consume_in_order(&receiver, &claims, &moved, &mut consume))
    });
    match consumed {
        Some(consumed) => consumed,
        None => {
            let docs = claims
                .into_inner()
                .unwrap_or_else(PoisonError::into_inner)
                .docs;
            one_reader(docs, filters, readers[0], consume)
        }
    }
}

/// [`holding`] with one reader, on this thread.
fn one_reader<E>(
    docs: impl Iterator<Item = u32>,
    filters: bool,
    read: &mut Reader<'_>,
    mut consume: impl FnMut(u32, Result<&Extracted, Fault>) -> Result<bool, E>,
) -> Result<(), E> {
    let mut extractor = Extractor::new(filters);
    let mut extracted = Extracted::default();
    for doc in docs {
        let result = extractor.extract(read, doc, &mut extracted);
        if !consume(doc, result.map(|()| &extracted))? {
            break;
        }
    }
    Ok(())
}

/// One extraction, sent with its claim's sequence number.
type Sent = (usize, u32, Result<Extracted, Fault>);

/// A reader thread: extracts each document it claims and sends it on.
fn read_claims<I: Iterator<Item = u32>>(
    read: &mut Reader<'_>,
    filters: bool,
    claims: &Mutex<Claims<I>>,
    moved: &Condvar,
    sender: &mpsc::Sender<Sent>,
) {
    // Ends every claim when this reader finishes, or unwinds: the writer
    // then sees the channel close, and the scope re-raises a panic.
    let _stop = stop_on_drop(claims, moved);
    let mut extractor = Extractor::new(filters);
    while let Some((seq, doc)) = Claims::claim(claims, moved) {
        let mut extracted = Extracted::default();
        let result = extractor
            .extract(read, doc, &mut extracted)
            .map(|()| extracted);
        // A reader that asks to stop reads no further; the writer stops
        // when it reaches this document.
        let stop = matches!(result, Err(Fault::Stop));
        if let Ok(extracted) = &result {
            lock(claims).held += extracted.bytes();
        }
        if sender.send((seq, doc, result)).is_err() || stop {
            break;
        }
    }
}

/// The writer: passes extractions to `consume` in claim order, releasing
/// each one's bytes and window slot as it goes.
fn consume_in_order<I, E>(
    receiver: &mpsc::Receiver<Sent>,
    claims: &Mutex<Claims<I>>,
    moved: &Condvar,
    mut consume: impl FnMut(u32, Result<&Extracted, Fault>) -> Result<bool, E>,
) -> Result<(), E> {
    let mut ready = BTreeMap::new();
    let mut next = 0;
    loop {
        let Some((doc, result)) = ready.remove(&next) else {
            match receiver.recv() {
                Ok((seq, doc, result)) => {
                    ready.insert(seq, (doc, result));
                    continue;
                }
                // Every reader has stopped: the documents ran out.
                Err(_) => return Ok(()),
            }
        };
        next += 1;
        {
            let mut claims = lock(claims);
            claims.consumed = next;
            claims.held -= result.as_ref().map_or(0, Extracted::bytes);
            moved.notify_all();
        }
        if !consume(doc, result.as_ref().map_err(|&fault| fault))? {
            return Ok(());
        }
    }
}

/// Stops all claims when dropped.
fn stop_on_drop<I>(claims: &Mutex<Claims<I>>, moved: &Condvar) -> impl Drop {
    on_drop(move || {
        lock(claims).stop = true;
        moved.notify_all();
    })
}

/// The documents readers have yet to claim, how far the writer has consumed
/// their results, and the bytes of results it has yet to consume.
struct Claims<I> {
    docs: I,
    /// How many documents past the writer's a reader may claim.
    window: usize,
    /// How many bytes of results a reader may hold ahead of the writer
    /// before it claims another.
    bound: usize,
    next: usize,
    consumed: usize,
    held: usize,
    stop: bool,
}

impl<I: Iterator<Item = u32>> Claims<I> {
    /// The next document and its sequence number, once it is within the
    /// window and the results ahead of the writer hold less than the bound;
    /// `None` when there are no more or the writer stopped. Every claimed
    /// document is delivered, so the writer never waits on one this refuses.
    fn claim(claims: &Mutex<Self>, moved: &Condvar) -> Option<(usize, u32)> {
        let mut claims = lock(claims);
        while !claims.stop
            && (claims.next >= claims.consumed + claims.window || claims.held >= claims.bound)
        {
            claims = wait(moved, claims);
        }
        if claims.stop {
            return None;
        }
        let doc = claims.docs.next()?;
        let seq = claims.next;
        claims.next += 1;
        Some((seq, doc))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use super::*;

    /// Readers given a slow writer run ahead to the byte bound, not the
    /// document window: with every extraction over the bound, each reader
    /// holds at most the one it claimed before the bound filled.
    #[test]
    fn readers_stop_at_the_byte_bound_before_the_window() {
        const READERS: usize = 2;
        const DOCS: u32 = 200;
        let started = AtomicUsize::new(0);
        let read = |_doc: u32, bytes: &mut Vec<u8>| {
            started.fetch_add(1, Ordering::SeqCst);
            bytes.extend_from_slice(b"the quick brown fox");
            Ok(())
        };
        let (mut first, mut second) = (read, read);
        let mut readers: [&mut Reader<'_>; READERS] = [&mut first, &mut second];
        let mut consumed = 0;
        let mut furthest = 0;
        holding(0..DOCS, true, &mut readers, 1, |doc, extracted| {
            assert_eq!(doc, consumed);
            assert!(extracted.is_ok_and(|e| e.bytes() > 1));
            std::thread::sleep(Duration::from_micros(200));
            consumed += 1;
            furthest = furthest.max(started.load(Ordering::SeqCst) - consumed as usize);
            Ok::<_, ()>(true)
        })
        .unwrap();
        assert_eq!(consumed, DOCS);
        assert!(
            furthest <= READERS,
            "readers ran {furthest} documents ahead"
        );
    }

    /// Readers that finish out of claim order, one document failing, still
    /// reach `consume` in order with the fault at its own document.
    #[test]
    fn extractions_finishing_out_of_order_are_consumed_in_order() {
        const DOCS: u32 = 40;
        const FAILS: u32 = 7;
        let finished = Mutex::new(Vec::new());
        let read = |doc: u32, bytes: &mut Vec<u8>| {
            // The first document finishes after the second, which the other
            // reader claims meanwhile.
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            while doc == 0
                && !finished.lock().unwrap().contains(&1)
                && std::time::Instant::now() < deadline
            {
                std::thread::sleep(Duration::from_millis(1));
            }
            finished.lock().unwrap().push(doc);
            if doc == FAILS {
                return Err(Fault::Unreadable);
            }
            bytes.extend_from_slice(b"the quick brown fox");
            Ok(())
        };
        let (mut first, mut second) = (read, read);
        let mut readers: [&mut Reader<'_>; 2] = [&mut first, &mut second];
        let mut consumed = Vec::new();
        holding(0..DOCS, true, &mut readers, HELD, |doc, extracted| {
            assert_eq!(extracted.is_err(), doc == FAILS, "document {doc}");
            consumed.push(doc);
            Ok::<_, ()>(true)
        })
        .unwrap();
        assert_eq!(consumed, (0..DOCS).collect::<Vec<_>>());
        let finished = finished.into_inner().unwrap();
        let at = |doc| finished.iter().position(|&d| d == doc);
        assert!(
            at(1) < at(0),
            "the second document must finish first for the order to be restored"
        );
    }
}
