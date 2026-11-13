//! Full-pass retries, separate from budgeted append-only following. Recovery
//! replaces only the owning pair, keeping disjoint ranges and manifest v3.

use super::files::retire;
use super::follow::{drain_buffers, write_drained};
use super::*;
use crate::regular;

impl IndexWriter {
    /// Reads each live unreadable document once. Successful reads restore both
    /// term and trigram postings; failures keep their marker. Empty sets do
    /// no work. The host calls this once per full pass, before following new
    /// documents, never once per budgeted follow chunk.
    ///
    /// Recovery rewrites the owning segment without purging dead postings,
    /// preserving dormant revival permissions and existing reader pins.
    pub fn retry_unreadable(
        &mut self,
        catalog: &CatalogView,
        read: &mut Reader<'_>,
    ) -> Result<u64, Error> {
        if self.poisoned {
            return Err(Error::Poisoned);
        }
        if self.current.manifest.unreadable.is_empty() {
            return Ok(0);
        }
        self.guard(|writer| {
            writer.reconcile(catalog)?;
            let docs = writer.current.manifest.unreadable.clone();
            let mut bytes = Vec::new();
            let mut recovered = 0;
            for doc in docs {
                if !catalog.live.contains(doc) {
                    continue;
                }
                bytes.clear();
                match read(doc, &mut bytes) {
                    Ok(()) => writer.restore_document(doc, &bytes)?,
                    Err(Fault::Unreadable) => continue,
                    Err(Fault::Stop) => return Err(Error::Cancelled),
                }
                recovered += 1;
            }
            Ok(recovered)
        })
    }

    fn restore_document(&mut self, doc: u32, bytes: &[u8]) -> Result<(), Error> {
        let mut terms = Inverter::new(BUFFER);
        let mut error = None;
        ferret_text::tokenize_terms(bytes, &mut ferret_text::Scratch::default(), |token| {
            if let Err(fault) = terms.add(doc, ferret_text::cap(token.bytes)) {
                error = Some(fault);
            }
        });
        if let Some(error) = error {
            return Err(error.into());
        }
        self.trigrams.add(doc, bytes)?;
        let (terms, trigrams) = drain_buffers((doc, doc), self.codec, terms, &mut self.trigrams)?;
        let mut manifest = self.current.manifest.clone();
        let number = manifest.next_number;
        manifest.next_number += 1;
        let recovered = write_drained(
            &self.dir,
            number,
            1,
            (doc, doc),
            &|_| Ok(()),
            terms,
            trigrams,
        )?;
        let at = manifest.segments.partition_point(|entry| entry.last < doc);
        let owner = manifest
            .segments
            .get(at)
            .copied()
            .filter(|s| s.first <= doc);
        let (range, output) = if let Some(owner) = owner {
            let output = self.restore_pair(owner, at, &recovered, manifest.next_number)?;
            manifest.next_number += 1;
            (at..at + 1, output)
        } else {
            // A merge may already have dropped an entirely unreadable range.
            (at..at, recovered.clone())
        };
        manifest.unreadable.retain(|&id| id != doc);
        manifest.last_follow = Some(timestamp());
        self.replace_run(manifest, range, Some(output))?;
        if owner.is_some() {
            retire(&self.dir, &[recovered.0]);
        }
        Ok(())
    }

    fn restore_pair(
        &self,
        owner: SegmentEntry,
        at: usize,
        recovered: &WrittenPair,
        number: u64,
    ) -> Result<WrittenPair, Error> {
        let fill = |file: &File, tri: bool| {
            let (old, new) = if tri {
                (&self.current.trigrams[at], &recovered.2)
            } else {
                (&self.current.segments[at], &recovered.1)
            };
            let inputs = [
                Segment::open(old.source().try_clone()?)?,
                Segment::open(new.source().try_clone()?)?,
            ];
            let scratch = self.dir.join(format!("tmp-{number}.retry-{tri}"));
            let postings = regular::replace(&scratch)?;
            let writer = if tri {
                Writer::keyed_spilling(
                    owner.first,
                    owner.last,
                    TRIGRAM_VERSION,
                    file.try_clone()?,
                    postings,
                )?
            } else {
                Writer::spilling_with_codec(
                    owner.first,
                    owner.last,
                    self.codec,
                    file.try_clone()?,
                    postings,
                )?
            };
            let result = merge::restore(&inputs, writer, &|_| Ok(()));
            let _ = fs::remove_file(scratch);
            result
        };
        Self::write_pair(
            &self.dir,
            number,
            owner.docs + 1,
            owner.first,
            owner.last,
            &|| false,
            (|file| fill(file, false), |file| fill(file, true)),
        )
    }
}
