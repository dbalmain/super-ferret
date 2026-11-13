//! Full-pass retries, separate from budgeted append-only following. Recovery
//! replaces each owning pair at most once, keeping disjoint ranges and v3.

use super::files::retire;
use super::follow::{drain_buffers, write_drained};
use super::paced::PacedInput;
use super::*;
use crate::regular;

impl IndexWriter {
    /// Reads each live unreadable document once. Successful reads restore both
    /// term and trigram postings; failures keep their marker. Empty sets do
    /// no work. The host calls this once per full pass, before following new
    /// documents, never once per budgeted follow chunk.
    ///
    /// Each owning segment is rewritten once without purging dead postings,
    /// preserving dormant revival permissions and existing reader pins. Buffer,
    /// pacing and cancellation come from `budget`; its byte/segment limits do
    /// not restrict a full-pass retry. Temporary pairs bound recovery buffers.
    pub fn retry_unreadable(
        &mut self,
        catalog: &CatalogView,
        budget: &Budget,
        read: &mut Reader<'_>,
    ) -> Result<u64, Error> {
        if self.poisoned {
            return Err(Error::Poisoned);
        }
        if self.current.manifest.unreadable.is_empty() {
            return Ok(0);
        }
        let pace = |bytes| {
            if (budget.cancelled)() {
                return Err(io::Error::new(io::ErrorKind::Interrupted, Error::Cancelled));
            }
            (budget.pace)(bytes)
        };
        let budget = Budget {
            pace: &pace,
            ..*budget
        };
        self.guard(|writer| writer.retry_inner(catalog, &budget, read))
    }

    fn retry_inner(
        &mut self,
        catalog: &CatalogView,
        budget: &Budget,
        read: &mut Reader<'_>,
    ) -> Result<u64, Error> {
        self.reconcile(catalog)?;
        let docs = self.current.manifest.unreadable.clone();
        let mut docs = docs.into_iter().peekable();
        let mut bytes = Vec::new();
        let mut recovered = 0;
        while let Some(&first) = docs.peek() {
            let manifest = &self.current.manifest;
            let at = manifest
                .segments
                .partition_point(|entry| entry.last < first);
            let next = manifest.segments.get(at).copied();
            let owner = next.filter(|entry| entry.first <= first);
            // Group by the original owner, or the gap before the next range.
            // Publication may insert into a gap, so locate the next group anew.
            let end = owner.map_or_else(|| next.map_or(u32::MAX, |s| s.first - 1), |s| s.last);
            let mut recovery = Recovery::new(manifest.next_number, budget.buffer);
            while docs.peek().is_some_and(|&doc| doc <= end) {
                let Some(doc) = docs.next() else { break };
                if !catalog.live.contains(doc) {
                    continue;
                }
                if (budget.cancelled)() {
                    return Err(Error::Cancelled);
                }
                bytes.clear();
                match read(doc, &mut bytes) {
                    Ok(()) => recovery.add(self, doc, &bytes, budget)?,
                    Err(Fault::Unreadable) => continue,
                    Err(Fault::Stop) => return Err(Error::Cancelled),
                }
            }
            if recovery.docs.is_empty() {
                continue;
            }
            recovery.flush(self, budget)?;
            recovered += recovery.docs.len() as u64;
            self.publish_recovery(at, owner, recovery, budget)?;
        }
        Ok(recovered)
    }

    fn publish_recovery(
        &mut self,
        at: usize,
        owner: Option<SegmentEntry>,
        recovery: Recovery,
        budget: &Budget,
    ) -> Result<(), Error> {
        let mut manifest = self.current.manifest.clone();
        manifest.next_number = recovery.next_number;
        let output = if owner.is_none() && recovery.pairs.len() == 1 {
            recovery.pairs[0].clone()
        } else {
            let output = self.restore_pair(at, owner, &recovery, budget)?;
            manifest.next_number += 1;
            output
        };
        let selected = output.0.number;
        manifest
            .unreadable
            .retain(|doc| recovery.docs.binary_search(doc).is_err());
        manifest.last_follow = Some(timestamp());
        self.replace_run(
            manifest,
            at..at + usize::from(owner.is_some()),
            Some(output),
        )?;
        let temporary: Vec<_> = recovery
            .pairs
            .iter()
            .map(|pair| pair.0)
            .filter(|entry| entry.number != selected)
            .collect();
        retire(&self.dir, &temporary);
        Ok(())
    }

    fn restore_pair(
        &self,
        at: usize,
        owner: Option<SegmentEntry>,
        recovery: &Recovery,
        budget: &Budget,
    ) -> Result<WrittenPair, Error> {
        let number = recovery.next_number;
        let first = owner.map_or(recovery.docs[0], |s| s.first);
        let last = owner.map_or(recovery.docs[recovery.docs.len() - 1], |s| s.last);
        let fill = |file: &File, tri: bool| {
            let old = owner.map(|_| {
                if tri {
                    &self.current.trigrams[at]
                } else {
                    &self.current.segments[at]
                }
            });
            let inputs = old
                .into_iter()
                .chain(
                    recovery
                        .pairs
                        .iter()
                        .map(|pair| if tri { &pair.2 } else { &pair.1 }),
                )
                .map(|segment| PacedInput::open(segment.source(), budget.pace))
                .collect::<Result<Vec<_>, _>>()?;
            let scratch = self.dir.join(format!("tmp-{number}.retry-{tri}"));
            let postings = regular::replace(&scratch)?;
            let writer = if tri {
                Writer::keyed_spilling(first, last, TRIGRAM_VERSION, file.try_clone()?, postings)?
            } else {
                Writer::spilling_with_codec(first, last, self.codec, file.try_clone()?, postings)?
            };
            let result = merge::restore(&inputs, writer, budget.pace);
            let _ = fs::remove_file(scratch);
            result
        };
        Self::write_pair(
            &self.dir,
            number,
            owner.map_or(0, |s| s.docs) + recovery.docs.len() as u32,
            first,
            last,
            budget.cancelled,
            (|file| fill(file, false), |file| fill(file, true)),
        )
    }
}

/// One owner's recovered documents, spilled in bounded batches before a single
/// replacement is published. Failed reads never enter these buffers.
struct Recovery {
    docs: Vec<u32>,
    terms: Inverter,
    pairs: Vec<WrittenPair>,
    start: usize,
    next_number: u64,
}

impl Recovery {
    fn new(next_number: u64, buffer: usize) -> Self {
        Self {
            docs: Vec::new(),
            terms: Inverter::new(buffer),
            pairs: Vec::new(),
            start: 0,
            next_number,
        }
    }

    fn add(
        &mut self,
        writer: &mut IndexWriter,
        doc: u32,
        bytes: &[u8],
        budget: &Budget,
    ) -> Result<(), Error> {
        let distinct = writer.trigrams.distinct_count(bytes);
        if self.start < self.docs.len()
            && (PairBuffer::full(&self.terms, &writer.trigrams, budget.buffer)
                || !PairBuffer::fits(writer.trigrams.len(), distinct))
        {
            self.flush(writer, budget)?;
        }
        let mut error = None;
        ferret_text::tokenize_terms(bytes, &mut ferret_text::Scratch::default(), |token| {
            if let Err(fault) = self.terms.add(doc, ferret_text::cap(token.bytes)) {
                error = Some(fault);
            }
        });
        if let Some(error) = error {
            return Err(error.into());
        }
        writer.trigrams.add(doc, bytes)?;
        self.docs.push(doc);
        Ok(())
    }

    fn flush(&mut self, writer: &mut IndexWriter, budget: &Budget) -> Result<(), Error> {
        if self.start == self.docs.len() {
            return Ok(());
        }
        let range = (self.docs[self.start], self.docs[self.docs.len() - 1]);
        let terms = std::mem::replace(&mut self.terms, Inverter::new(budget.buffer));
        let (terms, trigrams) = drain_buffers(range, writer.codec, terms, &mut writer.trigrams)?;
        self.pairs.push(write_drained(
            &writer.dir,
            self.next_number,
            (self.docs.len() - self.start) as u32,
            range,
            budget.pace,
            terms,
            trigrams,
        )?);
        self.next_number += 1;
        self.start = self.docs.len();
        Ok(())
    }
}
