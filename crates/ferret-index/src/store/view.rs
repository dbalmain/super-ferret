//! [`View`]: one published manifest with its segments open, the
//! read side a query pins beside a catalog view. The writer builds and
//! replaces views, so their fields are visible to the rest of `store`.

use super::*;
use crate::segment::Hit;

/// One published manifest with every segment it names open.
pub struct View {
    pub(super) manifest: Manifest,
    pub(super) segments: Vec<Arc<Segment<File>>>,
    pub(super) trigrams: Vec<Arc<Segment<File>>>,
    pub(crate) pairs: Vec<Option<Arc<PairFile<File>>>>,
    /// Segments whose pair file failed its checks at open, so is absent.
    pub(super) bad_pairs: Vec<u64>,
    /// Transient retry selection; no partial output is retained. Append-only
    /// follow work must not let another policy choice reset a large retry.
    pub(super) pending_merge: OnceLock<Vec<u64>>,
}

impl std::fmt::Debug for View {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("View")
            .field("manifest", &self.manifest)
            .finish_non_exhaustive()
    }
}

impl View {
    /// Resident manifest and segment metadata; postings remain on disk.
    /// Shared segments are counted once in this view, also shared by older
    /// pins.
    pub fn resident_bytes(&self) -> usize {
        std::mem::size_of::<Self>()
            + self.pending_merge.get().map_or(0, |selection| {
                selection.capacity() * std::mem::size_of::<u64>()
            })
            + self.pairs.capacity() * size_of::<Option<Arc<PairFile<File>>>>()
            + self.bad_pairs.capacity() * size_of::<u64>()
            + self
                .pairs
                .iter()
                .flatten()
                .map(|p| p.resident_bytes() + size_of::<PairFile<File>>())
                .sum::<usize>()
            + self.manifest.segments.capacity() * std::mem::size_of::<SegmentEntry>()
            + self.manifest.unreadable.capacity() * std::mem::size_of::<u32>()
            + self.trigrams.capacity() * std::mem::size_of::<Arc<Segment<File>>>()
            + self.segments.capacity() * std::mem::size_of::<Arc<Segment<File>>>()
            + self
                .segments
                .iter()
                .chain(&self.trigrams)
                .map(|s| s.resident_bytes() + std::mem::size_of::<Segment<File>>())
                .sum::<usize>()
    }

    /// Pair files treated as absent because they failed a check: at open, or
    /// on a later read. Their candidates are kept, never dropped; a merge
    /// that retires the segment clears it.
    pub fn degraded_pairs(&self) -> usize {
        self.bad_pairs.len() + self.pairs.iter().flatten().filter(|p| p.degraded()).count()
    }

    /// Checks every chunk of every open pair file: the bytes read and
    /// the chunks that failed their checksums.
    pub fn verify_pairs(&self) -> Result<(u64, u64), ReadError> {
        self.pairs
            .iter()
            .flatten()
            .try_fold((0, 0), |(bytes, bad), pair| {
                let (b, n) = pair.verify()?;
                Ok((bytes + b, bad + n))
            })
    }

    /// Immutable input identities for the next policy-selected merge. The
    /// host can retain these across stopped attempts even as unrelated
    /// follow publications append segments to the manifest.
    pub fn merge_selection(&self, live: &DocSet) -> Option<&[SegmentEntry]> {
        Some(&self.manifest.segments[self.merge_run(live)?])
    }

    /// Headroom for the next policy-selected merge, absent when no merge is
    /// due. Memory includes growable decoded lists and spilling scratch.
    /// The term and trigram outputs merge at once, and each stream holds
    /// three document lists (decoded, live, and the writer's relative ids)
    /// whose capacity can reach 8 bytes a document. Disk includes output
    /// plus postings scratch while the committed inputs still exist.
    pub fn merge_resources(&self, live: &DocSet) -> Option<(u64, u64)> {
        let entries = self.merge_selection(live)?;
        let bytes = entries.iter().map(SegmentEntry::total_bytes).sum::<u64>();
        let docs = entries.iter().map(|s| u64::from(s.docs)).sum::<u64>();
        // Dense offsets include absent entries in the output range. Sparse
        // liveness must not hide their temporary and resident metadata cost.
        let range = u64::from(entries.last()?.last) - u64::from(entries.first()?.first) + 1;
        Some((
            docs.saturating_mul(2 * 3 * 8)
                .saturating_add(range.saturating_mul(16))
                .saturating_add(64 << 20)
                .saturating_add(bytes / 8),
            bytes.saturating_mul(3).saturating_add(16 << 20),
        ))
    }

    pub(super) fn merge_run(&self, live: &DocSet) -> Option<std::ops::Range<usize>> {
        if let Some(selection) = self.pending_merge.get()
            && let Some(&first) = selection.first()
            && let Some(start) = self
                .manifest
                .segments
                .iter()
                .position(|s| s.number == first)
            && let Some(entries) = self.manifest.segments.get(start..start + selection.len())
            && entries
                .iter()
                .map(|s| s.number)
                .eq(selection.iter().copied())
            && (entries.len() > 1
                || merge::choose(entries, &|s| alive(s, live, &self.manifest.unreadable)).is_some())
        {
            return Some(start..start + selection.len());
        }
        merge::choose(&self.manifest.segments, &|s| {
            alive(s, live, &self.manifest.unreadable)
        })
    }

    pub fn manifest(&self) -> &Manifest {
        &self.manifest
    }

    /// In DocId order, matching `manifest().segments`.
    pub fn segments(&self) -> &[Arc<Segment<File>>] {
        &self.segments
    }

    /// Trigram segments in the same order and ranges as `segments()`.
    pub fn trigrams(&self) -> &[Arc<Segment<File>>] {
        &self.trigrams
    }

    /// Stored pair filter for this exact DocId, absent outside coverage or
    /// when the file, version or entry is missing. Present empty is distinct.
    pub fn pair_filter(&self, doc: u32) -> Result<Option<PairFilter>, ReadError> {
        let at = self.manifest.segments.partition_point(|s| s.last < doc);
        match self.pairs.get(at).and_then(Option::as_ref) {
            Some(pair) => pair.filter(doc),
            None => Ok(None),
        }
    }

    /// Tri-state pair probe. Absence must admit a candidate (Rule 3).
    pub fn pair_contains(&self, doc: u32, key: u64) -> Result<Option<bool>, ReadError> {
        let at = self.manifest.segments.partition_point(|s| s.last < doc);
        match self.pairs.get(at).and_then(Option::as_ref) {
            Some(pair) => pair.contains(doc, key),
            None => Ok(None),
        }
    }

    /// Every document whose postings hold `term`, ascending, across the
    /// segments. Dead documents are included: the caller filters by its
    /// view's liveness.
    pub fn lookup(&self, term: &[u8]) -> Result<Vec<u32>, ReadError> {
        let mut docs = Vec::new();
        for segment in &self.segments {
            let mut part = Vec::new();
            match segment.lookup(term)? {
                None => {}
                Some(Hit::Single(doc)) => part.push(doc),
                Some(Hit::Postings(list)) => list.decode(&mut part),
            }
            docs.extend(part);
        }
        Ok(docs)
    }

    /// Opens `dir`'s published index for reading only, without the writer
    /// lock: a query host that does not own the writer. `None` when there
    /// is no index, or it does not fit `catalog` (another incarnation or
    /// tokenizer, or a high water past its `next_doc`), which a query
    /// treats as nothing covered. Segments are immutable and a merge
    /// unlinks a retired one only after publishing the manifest that drops
    /// it, so a segment missing here means a newer manifest exists: the
    /// open is retried, a few times, from the manifest.
    ///
    /// The supplied catalog must not predate a merge that purged its live
    /// ids. Concurrent query hosts should use [`Self::open_unpaired`] before
    /// reading their catalog, then check [`Self::fits_catalog`]; this open
    /// cannot establish read ordering for an already loaded catalog.
    ///
    /// Segments open on up to one thread per available core; a host with a
    /// configured thread count uses [`View::open_with_threads`].
    pub fn open(dir: &Path, catalog: &CatalogView) -> Result<Option<Self>, Error> {
        Self::open_with_threads(dir, catalog, ferret_threads::cores())
    }

    /// [`View::open`] with segments opened on at most `threads` threads,
    /// capped by the segment count; one opens them on the calling thread.
    pub fn open_with_threads(
        dir: &Path,
        catalog: &CatalogView,
        threads: usize,
    ) -> Result<Option<Self>, Error> {
        Self::open_matching(dir, Some(catalog), threads, false)
    }

    /// Pins immutable index descriptors before the host opens its catalog.
    /// Checks tokenizer versions and segment metadata, but not catalog
    /// identity or bounds. The host must call [`Self::fits_catalog`] against
    /// a catalog read after this returns before using coverage or postings.
    /// Missing retired segments retry at most three manifest opens.
    pub fn open_unpaired(dir: &Path, threads: usize) -> Result<Option<Self>, Error> {
        Self::open_matching(dir, None, threads, false)
    }

    /// Pins read-only descriptors for diagnostics, preserving malformed or
    /// incompatible state and exhausted publication races as errors.
    /// As with `open_unpaired`, the host must read and fit a later catalog.
    pub fn inspect_unpaired(dir: &Path, threads: usize) -> Result<Option<Self>, Error> {
        Self::open_matching(dir, None, threads, true)
    }

    /// Whether this index can serve a catalog's incarnation and next DocId.
    /// This checks compatibility, not read ordering: the host must also pin
    /// this index before reading that catalog, or hold writer ownership.
    pub fn fits_catalog(&self, incarnation: [u8; 16], next_doc: u32) -> bool {
        fits_bounds(&self.manifest, incarnation, next_doc)
    }

    fn open_matching(
        dir: &Path,
        catalog: Option<&CatalogView>,
        threads: usize,
        strict: bool,
    ) -> Result<Option<Self>, Error> {
        for _ in 0..3 {
            let manifest = if strict {
                Manifest::inspect(dir)?
            } else {
                Manifest::read(dir)?
            };
            let Some(manifest) = manifest else {
                return Ok(None);
            };
            let compatible = match catalog {
                Some(catalog) => fits(&manifest, catalog),
                None => {
                    manifest.tokenizer_version == TERM_VERSION
                        && manifest.trigram_version == TRIGRAM_VERSION
                }
            };
            if !compatible {
                if strict {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "incompatible content index versions",
                    )
                    .into());
                }
                return Ok(None);
            }
            match open_pairs(dir, &manifest, threads) {
                Ok((segments, trigrams, pairs, bad_pairs)) => {
                    return Ok(Some(Self {
                        manifest,
                        segments,
                        trigrams,
                        pairs,
                        bad_pairs,
                        pending_merge: OnceLock::new(),
                    }));
                }
                Err(Error::Io(error)) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error),
            }
        }
        if strict {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "content publication changed or a selected segment is missing; retry inspection",
            )
            .into());
        }
        Ok(None)
    }

    /// [`View::uncovered`] as a set, built without an intermediate list:
    /// during a first build it holds every live document.
    pub fn uncovered_set(&self, live: &DocSet) -> DocSet {
        match self.uncovered_set_until(live, &|| false) {
            Some(set) => set,
            None => unreachable!("a build that is never cancelled completes"),
        }
    }

    /// As [`View::uncovered_set`], `None` once `stopped` answers true
    /// (asked as [`DocSet::tail`] asks it).
    pub fn uncovered_set_until(&self, live: &DocSet, stopped: &dyn Fn() -> bool) -> Option<DocSet> {
        live.tail(
            self.manifest.frontier,
            self.manifest.unreadable.iter().copied(),
            stopped,
        )
    }

    /// The live documents this view does not cover, ascending: the
    /// unreadable ones, and every live one at or above the frontier.
    pub fn uncovered(&self, live: &DocSet) -> Vec<u32> {
        let unreadable = self.manifest.unreadable.iter().copied();
        unreadable
            .filter(|&doc| live.contains(doc))
            .chain(live.range(self.manifest.frontier, live.bound()))
            .collect()
    }

    /// Bytes of every segment file.
    pub fn bytes(&self) -> u64 {
        self.manifest
            .segments
            .iter()
            .map(SegmentEntry::total_bytes)
            .sum()
    }
}
