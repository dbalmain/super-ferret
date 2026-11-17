//! [`IndexWriter`]: the index's own directory of segments under a
//! [`Manifest`], kept in step with the catalog by [`IndexWriter::follow`]
//! and compacted by [`IndexWriter::merge_selected`] or bounded explicit-build
//! waves via [`IndexWriter::merge_selected_batch`]. [`View`] is one
//! published manifest with its segments open, which a query pins beside a
//! catalog view.
//!
//! **Seam.** This crate never opens a document. A follow pass asks the
//! host's `read` callback for each document's bytes by DocId; the host
//! opens it through the crawl's checked path and catalog key and
//! paces it. Liveness and the catalog's identity arrive as a
//! [`CatalogView`], since this crate cannot see the catalog. The files this
//! module does open are the index's own: segments and the manifest, all
//! inside the directory the host names.
//!
//! **Commit.** All three files of a segment group are written to temporaries,
//! synced, checked against their intended heads and renamed
//! into place, and only then named by a new manifest (write, fsync, rename,
//! directory fsync). A crash at any point leaves the old manifest or the
//! new one, never a manifest naming a missing file; files no manifest names
//! are removed when the next writer opens. Old [`View`]s keep their
//! descriptors, so a merge may unlink its inputs under a reader (D32).
//!
//! **Invariant.** Each DocId is permanently bound to one content hash and
//! fresh allocation is monotonic. The host may revive a dead id only by
//! consuming a dormant permission granted at a covered live→dead transition.
//! Before any merge pins an id dead and may omit it, the host durably revokes
//! its permission. For the writer's compatible catalog/index pair, live ids
//! below frontier are therefore fully indexed except those marked unreadable.
//! Historical catalog/new-index reader pairings require separate compatibility
//! handling (D60 A′).

use std::cell::RefCell;
use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use ferret_text::{TERM_VERSION, TRIGRAM_VERSION};

use crate::live::DocSet;
use crate::manifest::{Manifest, SegmentEntry};
use crate::merge;
use crate::pair::{PairFile, PairFilter};
use crate::segment::{Inverter, ReadError, Segment, Sizes, TrigramInverter, WriteError, Writer};

mod files;
mod follow;
mod merging;
mod paced;
mod retry;
mod view;
use files::{available_threads, open_pairs, remove_unnamed, write_output};
#[cfg(test)]
use paced::input_trace;
pub use view::View;

/// Follow flush charge for terms, pair filters and their document slots,
/// plus 16 bytes per buffered trigram pair.
/// The fixed trigram allocation is separate from this charge (D70).
pub const BUFFER: usize = 64 << 20;

/// This seam owns admission and the fixed reservation.
struct PairBuffer;
impl PairBuffer {
    const CAPACITY: usize = 3_145_728;

    fn full(terms: &Inverter, trigrams: &TrigramInverter, pair_bytes: usize, bound: usize) -> bool {
        terms
            .memory()
            .saturating_add(trigrams.len().saturating_mul(16))
            .saturating_add(pair_bytes)
            >= bound
    }

    fn fits(buffered: usize, distinct: usize) -> bool {
        buffered.saturating_add(distinct) <= Self::CAPACITY
    }

    fn admit(
        trigrams: &mut TrigramInverter,
        doc: u32,
        keys: &[u32],
    ) -> Result<Option<usize>, WriteError> {
        let buffered = trigrams.len();
        let remaining = Self::CAPACITY.saturating_sub(buffered);
        let admitted = trigrams.add_keys(doc, keys, remaining, |_| {})?;
        if let Some(distinct) = admitted {
            debug_assert!(Self::fits(buffered, distinct));
        }
        Ok(admitted)
    }
}

/// What a pass needs from one published catalog view.
#[derive(Clone, Copy, Debug)]
pub struct CatalogView<'a> {
    /// The catalog incarnation; a new one (an explicit reset) discards the
    /// index.
    pub incarnation: [u8; 16],
    /// The view's live documents; its bound is the view's `next_doc`.
    pub live: &'a DocSet,
}

/// How much one call may do.
#[derive(Clone, Copy)]
pub struct Budget<'a> {
    /// Follow: document bytes a pass may read before it stops. Merge: the
    /// most segment bytes one merge may take as input; a larger merge waits.
    pub bytes: u64,
    /// Follow's postings buffer, [`BUFFER`] by default.
    pub buffer: usize,
    /// Follow: the most segments one pass may write, 1 by default. When a
    /// pass may write more, it hands each full buffer's files to a second
    /// thread and reads on, publishing each segment as it completes.
    pub segments: usize,
    /// Cooperative pause checked between documents and merge terms.
    pub stopped: &'a (dyn Fn() -> bool + Sync),
    /// Called before each bounded index-file transfer: the shared background
    /// pacer, or a no-op for explicit commands. An error aborts the transfer.
    /// A merge charges an input page once per run of nearby reads of it.
    /// Document reads are paced separately by the host's reader.
    pub pace: &'a (dyn Fn(usize) -> io::Result<()> + Sync),
}

impl Budget<'static> {
    /// No limit, no pacing: an explicit `ferret index`.
    pub fn unbounded() -> Self {
        Self {
            bytes: u64::MAX,
            buffer: BUFFER,
            segments: 1,
            pace: &|_| Ok(()),
            stopped: &|| false,
        }
    }
}

impl std::fmt::Debug for Budget<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Budget")
            .field("bytes", &self.bytes)
            .field("buffer", &self.buffer)
            .field("segments", &self.segments)
            .finish_non_exhaustive()
    }
}

/// Why the host's `read` callback did not return a document's bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fault {
    /// The document could not be read with its catalog key intact: the file
    /// changed, vanished or failed. Full passes retry it through
    /// [`IndexWriter::retry_unreadable`].
    Unreadable,
    /// Stop the pass here, before this document: a pause request. The pass
    /// still publishes what it covered.
    Stop,
}

/// The host's document reader: fills the buffer with document `doc`'s
/// bytes, or says why it cannot.
pub type Reader<'a> = dyn FnMut(u32, &mut Vec<u8>) -> Result<(), Fault> + Send + 'a;

/// Why a follow pass ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stopped {
    /// Every live document is covered.
    Covered,
    /// The postings buffer filled.
    Buffer,
    /// The byte budget was spent.
    Bytes,
    /// The callback asked to stop.
    Asked,
}

/// What a follow pass did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Followed {
    /// Documents read and tokenized.
    pub docs: u64,
    /// Their bytes.
    pub bytes: u64,
    /// Documents that joined the unreadable set.
    pub unreadable: u64,
    /// Unreadable documents dropped because the catalog dropped them.
    pub pruned: u64,
    /// The last segment published, if the pass reached any document.
    pub segment: Option<SegmentEntry>,
    /// Segment bytes written, over every segment the pass published.
    pub written: u64,
    pub stopped: Stopped,
    /// Live documents still at or above the frontier.
    pub remaining: u64,
}

/// What a merge did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Merged {
    pub inputs: usize,
    /// Input segment bytes.
    pub read: u64,
    /// Output segment bytes.
    pub written: u64,
    /// Indexed documents dropped because they are dead.
    pub purged: u64,
    /// The merged segment; `None` when every input document was dead and
    /// the inputs were simply dropped.
    pub segment: Option<SegmentEntry>,
}

/// Exact immutable merge inputs. The host holds content continuously from
/// selection through permission revocation, filtering and publication.
#[derive(Debug)]
pub struct MergePlan {
    view: Arc<View>,
    run: std::ops::Range<usize>,
}
impl MergePlan {
    /// Catalog id ranges whose dormant permissions must be revoked.
    pub fn ranges(&self) -> Vec<std::ops::RangeInclusive<u32>> {
        self.entries()
            .iter()
            .map(|entry| entry.first..=entry.last)
            .collect()
    }

    /// Exact segment identities, also used to validate resource admission.
    pub fn entries(&self) -> &[SegmentEntry] {
        &self.view.manifest.segments[self.run.clone()]
    }
}

/// Why an index operation failed. Except for cooperative cancellation, an
/// error poisons the writer: reopen to remove the failed operation's files.
#[derive(Debug)]
pub enum Error {
    Io(io::Error),
    /// A segment the manifest names failed to read.
    Segment(ReadError),
    /// A previous operation failed; reopen the writer.
    Poisoned,
    /// The exact input view selected for a merge is no longer current.
    StaleMerge,
    /// A cooperative merge pause; the old manifest remains selected.
    Cancelled,
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(error) => write!(f, "index I/O failed: {error}"),
            Self::Segment(error) => error.fmt(f),
            Self::StaleMerge => f.write_str("merge inputs changed; select and admit again"),
            Self::Cancelled => f.write_str("content merge paused"),
            Self::Poisoned => f.write_str("an earlier index write failed; reopen the index"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            Self::Segment(error) => Some(error),
            Self::Poisoned | Self::StaleMerge | Self::Cancelled => None,
        }
    }
}

impl From<io::Error> for Error {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

impl From<ReadError> for Error {
    fn from(error: ReadError) -> Self {
        Self::Segment(error)
    }
}

impl From<WriteError> for Error {
    // Follow and merge feed the writer DocIds in order by construction; a
    // contract break here is a bug, reported rather than panicking.
    fn from(error: WriteError) -> Self {
        Self::Io(io::Error::other(error))
    }
}

/// Keeps one index directory. The caller must hold the catalog's writer lock
/// for as long as this lives: the index has one writer, the catalog's.
#[derive(Debug)]
pub struct IndexWriter {
    dir: PathBuf,
    current: Arc<View>,
    poisoned: bool,
    trigrams: TrigramInverter,
    publishing: bool,
    reset_at_open: bool,
    /// Whether segments written from now on get a pair file (D150 C).
    pair_filters: bool,
}

impl IndexWriter {
    /// Opens `dir`'s index for `catalog`, creating it if absent. An index
    /// that cannot be used is discarded and starts empty, to be rebuilt
    /// through coverage: one from another catalog incarnation or tokenizer
    /// version, one whose high water exceeds the catalog's `next_doc`, or one
    /// whose manifest or segments do not read back. Files no manifest names
    /// are removed.
    ///
    /// Segments open as [`View::open`] opens them.
    pub fn open(dir: &Path, catalog: &CatalogView) -> Result<Self, Error> {
        Self::open_with(dir, catalog, available_threads())
    }

    /// [`IndexWriter::open`] with segments opened as
    /// [`View::open_with_threads`] opens them.
    pub fn open_with_threads(
        dir: &Path,
        catalog: &CatalogView,
        threads: usize,
    ) -> Result<Self, Error> {
        Self::open_with(dir, catalog, threads)
    }

    fn open_with(dir: &Path, catalog: &CatalogView, threads: usize) -> Result<Self, Error> {
        fs::create_dir_all(dir)?;
        let usable = Manifest::read(dir)?.filter(|m| fits(m, catalog));
        let opened = match usable {
            Some(manifest) => match open_pairs(dir, &manifest, threads) {
                Ok((segments, trigrams, pairs, bad_pairs)) => Some(View {
                    manifest,
                    segments,
                    trigrams,
                    pairs,
                    bad_pairs,
                    pending_merge: OnceLock::new(),
                }),
                Err(Error::Io(error)) if error.kind() != io::ErrorKind::NotFound => {
                    return Err(Error::Io(error));
                }
                Err(_) => None,
            },
            None => None,
        };
        let mut writer = Self {
            dir: dir.to_path_buf(),
            current: Arc::new(View {
                manifest: Manifest::empty(catalog.incarnation),
                segments: Vec::new(),
                trigrams: Vec::new(),
                pairs: Vec::new(),
                bad_pairs: Vec::new(),
                pending_merge: OnceLock::new(),
            }),
            poisoned: false,
            trigrams: TrigramInverter::with_capacity(PairBuffer::CAPACITY),
            publishing: false,
            reset_at_open: opened.is_none(),
            pair_filters: false,
        };
        match opened {
            Some(view) => writer.current = Arc::new(view),
            None => writer.manifest_only(Manifest::empty(catalog.incarnation))?,
        }
        remove_unnamed(dir, &writer.current.manifest)?;
        Ok(writer)
    }

    /// Whether segments written from now on get a phrase pair file
    /// (docs/PAIRFILTER.md); off until set (D150 C, opt-in). It decides only
    /// what is written, so either change needs no reindex. On, a follow or
    /// retry builds each new document's filter, and a merge carries its
    /// inputs' filters when at least one input has a pair file; a document
    /// indexed while it was off stays without a filter until it is indexed
    /// again. Off, nothing builds or writes a pair file, and a merge or retry
    /// output has none, so existing files stay until their segments are
    /// rewritten. A query reads whatever files exist either way, and a
    /// segment without one reads as absent (Rule 3).
    pub fn set_pair_filters(&mut self, on: bool) {
        self.pair_filters = on;
    }

    /// Whether open replaced an absent, incompatible or unusable index.
    /// Hosts must durably clear dormant permissions before follow or revival.
    pub fn reset_at_open(&self) -> bool {
        self.reset_at_open
    }

    /// Whether the current index is compatible with this catalog.
    pub fn compatible(&self, catalog: &CatalogView) -> bool {
        fits(&self.current.manifest, catalog)
    }

    /// Explicit content reset. An A′ host first holds writer→content and
    /// durably clears all dormant permissions before calling this method.
    pub fn reset(&mut self, catalog: &CatalogView) -> Result<(), Error> {
        self.guard(|writer| {
            writer.manifest_only(Manifest::empty(catalog.incarnation))?;
            remove_unnamed(&writer.dir, &writer.current.manifest)?;
            Ok(())
        })
    }

    /// The published state a query pins with its catalog view.
    pub fn view(&self) -> Arc<View> {
        self.current.clone()
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Covers uncovered live documents of `catalog` in ascending DocId
    /// order, up to `budget`, publishing at most one segment. `read` fills
    /// its buffer with a document's bytes or says why it cannot.
    pub fn follow(
        &mut self,
        catalog: &CatalogView,
        budget: &Budget,
        read: &mut Reader<'_>,
    ) -> Result<Followed, Error> {
        self.follow_with(catalog, budget, &mut [read])
    }

    /// [`IndexWriter::follow`] with a thread per reader reading and
    /// tokenizing documents ahead of this one, which writes the same segment
    /// as one reader would. Readers past a stop have read for nothing.
    ///
    /// # Panics
    ///
    /// If `readers` is empty.
    pub fn follow_with(
        &mut self,
        catalog: &CatalogView,
        budget: &Budget,
        readers: &mut [&mut Reader<'_>],
    ) -> Result<Followed, Error> {
        assert!(!readers.is_empty(), "a follow pass needs a reader");
        self.guard(|writer| writer.follow_inner(catalog, budget, readers))
    }

    /// Selects exact merge inputs using current liveness, checking cancellation
    /// and the byte budget before the host sacrifices dormant permissions.
    /// Keep exclusive content ownership until [`Self::merge_selected`] ends.
    pub fn prepare_merge(
        &self,
        catalog: &CatalogView,
        budget: &Budget,
        all: bool,
    ) -> Result<Option<MergePlan>, Error> {
        if self.poisoned {
            return Err(Error::Poisoned);
        }
        if !self.compatible(catalog) {
            return Err(Error::StaleMerge);
        }
        if (budget.stopped)() {
            return Err(Error::Cancelled);
        }
        let run = if all {
            if self.current.manifest.segments.is_empty() {
                return Ok(None);
            }
            0..self.current.manifest.segments.len()
        } else {
            let Some(run) = self.current.merge_run(catalog.live) else {
                return Ok(None);
            };
            run
        };
        let read: u64 = self.current.manifest.segments[run.clone()]
            .iter()
            .map(SegmentEntry::total_bytes)
            .sum();
        if read > budget.bytes {
            return Ok(None);
        }
        Ok(Some(MergePlan {
            view: self.current.clone(),
            run,
        }))
    }

    /// Executes the exact selected inputs with the host's post-revocation
    /// liveness pin. A′ writers must durably forget dormant ids in
    /// [`MergePlan::ranges`] before taking that pin. No re-selection occurs.
    pub fn merge_selected(
        &mut self,
        catalog: &CatalogView,
        budget: &Budget,
        plan: MergePlan,
    ) -> Result<Option<Merged>, Error> {
        if !Arc::ptr_eq(&self.current, &plan.view) || !self.compatible(catalog) {
            return Err(Error::StaleMerge);
        }
        self.guard(|writer| writer.merge_run(catalog, budget, plan.run))
    }

    /// One merge step if the policy wants one (adjacent levels, or a segment
    /// past the dead-fraction trigger) and it fits `budget.bytes`.
    /// Revival-capable hosts must instead bracket [`Self::merge_selected`]
    /// with durable revocation after [`Self::prepare_merge`]. This convenience
    /// entry assumes dead ids cannot return.
    #[cfg(test)]
    pub(crate) fn merge_if_needed(
        &mut self,
        catalog: &CatalogView,
        budget: &Budget,
    ) -> Result<Option<Merged>, Error> {
        self.guard(|writer| {
            writer.reconcile(catalog)?;
            let Some(run) = writer.current.merge_run(catalog.live) else {
                return Ok(None);
            };
            writer.merge_run(catalog, budget, run)
        })
    }

    /// Merges every segment into one, purging dead documents: a forced full
    /// merge, for measurement and for an explicit optimise. Revival-capable
    /// hosts use [`Self::prepare_merge`] with `all` and revoke permissions
    /// before [`Self::merge_selected`]; this entry assumes dead ids stay dead.
    #[cfg(test)]
    pub(crate) fn merge_all(
        &mut self,
        catalog: &CatalogView,
        budget: &Budget,
    ) -> Result<Option<Merged>, Error> {
        self.guard(|writer| {
            writer.reconcile(catalog)?;
            let count = writer.current.manifest.segments.len();
            if count == 0 {
                return Ok(None);
            }
            writer.merge_run(catalog, budget, 0..count)
        })
    }

    fn guard<T>(&mut self, run: impl FnOnce(&mut Self) -> Result<T, Error>) -> Result<T, Error> {
        if self.poisoned {
            return Err(Error::Poisoned);
        }
        self.publishing = false;
        let result = match run(self) {
            Err(Error::Io(ref error) | Error::Segment(ReadError::Io(ref error)))
                if matches!(
                    error.get_ref().and_then(|e| e.downcast_ref::<Error>()),
                    Some(Error::Cancelled)
                ) =>
            {
                Err(Error::Cancelled)
            }
            result => result,
        };
        if result.is_err()
            && !self.publishing
            && !result.as_ref().err().is_some_and(injected_crash)
            && let Err(error) = remove_unnamed(&self.dir, &self.current.manifest)
        {
            self.poisoned = true;
            return Err(error.into());
        }
        self.poisoned = result.is_err() && !matches!(result, Err(Error::Cancelled));
        self.trigrams.clear();
        if self.trigrams.capacity() > PairBuffer::CAPACITY {
            self.trigrams = TrigramInverter::with_capacity(PairBuffer::CAPACITY);
        }
        result
    }

    /// Discards the index when `catalog` is not the one it was built
    /// against: a new incarnation, or a `next_doc` below the high water.
    fn reconcile(&mut self, catalog: &CatalogView) -> Result<(), Error> {
        if !fits(&self.current.manifest, catalog) {
            self.manifest_only(Manifest::empty(catalog.incarnation))?;
            remove_unnamed(&self.dir, &self.current.manifest)?;
        }
        Ok(())
    }

    /// Writes, checks and installs all three outputs before manifest
    /// publication. The term file is written here while the trigram file is
    /// written on a second thread: the two are independent until both are
    /// renamed.
    fn write_pair(
        dir: &Path,
        number: u64,
        docs: u32,
        first: u32,
        last: u32,
        stopped: &(dyn Fn() -> bool + Sync),
        (terms, trigrams, pairs): (
            impl FnOnce(&File) -> Result<Sizes, Error>,
            impl FnOnce(&File) -> Result<Sizes, Error> + Send,
            Option<impl FnOnce(&File) -> Result<Sizes, Error>>,
        ),
    ) -> Result<WrittenPair, Error> {
        let pair = Self::prepare_pair(
            dir,
            number,
            docs,
            first,
            last,
            stopped,
            (terms, trigrams, pairs),
        )?;
        Self::install_pair(dir, pair, stopped)
    }

    /// Streams and validates a group without installing its final names.
    /// `pairs` is `None` for a group written without a pair file.
    fn prepare_pair(
        dir: &Path,
        number: u64,
        docs: u32,
        first: u32,
        last: u32,
        stopped: &(dyn Fn() -> bool + Sync),
        (terms, trigrams, pairs): (
            impl FnOnce(&File) -> Result<Sizes, Error>,
            impl FnOnce(&File) -> Result<Sizes, Error> + Send,
            Option<impl FnOnce(&File) -> Result<Sizes, Error>>,
        ),
    ) -> Result<WrittenPair, Error> {
        let open = |tri: bool, file: File, sizes: Sizes| -> Result<_, Error> {
            let segment = Segment::open(file)?;
            let info = segment.info();
            let version = if tri { TRIGRAM_VERSION } else { TERM_VERSION };
            if (
                info.first,
                info.last,
                info.terms,
                info.pairs,
                info.tokenizer_version,
            ) != (first, last, sizes.terms, sizes.pairs, version)
                || segment.source().metadata()?.len() != sizes.total()
            {
                return Err(ReadError::Head.into());
            }
            Ok(Arc::new(segment))
        };
        let (term_written, trigram_written) = std::thread::scope(|scope| {
            #[cfg(test)]
            let inherit = input_trace::inherit();
            let trigram = scope.spawn(|| {
                #[cfg(test)]
                {
                    inherit();
                }
                write_output(dir, number, "tri", stopped, trigrams)
            });
            let term = write_output(dir, number, "seg", stopped, terms);
            let trigram = match trigram.join() {
                Ok(result) => result,
                Err(panic) => std::panic::resume_unwind(panic),
            };
            (term, trigram)
        });
        let (_, file, sizes) = term_written?;
        hit(Point::TermSynced)?;
        let (_, trigram_file, trigram_sizes) = trigram_written?;
        hit(Point::TrigramSynced)?;
        let (pair_file, pair_bytes) = match pairs {
            Some(pairs) => {
                let (_, file, sizes) = write_output(dir, number, "pair", stopped, pairs)?;
                let file = PairFile::open(file)?.ok_or(ReadError::Head)?;
                if file.range() != (first, last) || file.source().metadata()?.len() != sizes.total()
                {
                    return Err(ReadError::Head.into());
                }
                (Some(Arc::new(file)), sizes.total())
            }
            None => (None, 0),
        };
        hit(Point::FilterSynced)?;
        let segment = open(false, file, sizes)?;
        let trigram = open(true, trigram_file, trigram_sizes)?;
        let entry = SegmentEntry {
            number,
            first,
            last,
            docs,
            terms: sizes.terms,
            pairs: sizes.pairs,
            bytes: sizes.total(),
            digest: segment.digest(),
            trigram_bytes: trigram_sizes.total(),
            trigram_keys: trigram_sizes.terms,
            trigram_pairs: trigram_sizes.pairs,
            trigram_digest: trigram.digest(),
            pair_bytes,
            pair_digest: pair_file.as_ref().map_or([0; 16], |file| file.digest()),
        };
        if stopped() {
            return Err(Error::Cancelled);
        }
        Ok((entry, segment, trigram, pair_file))
    }

    /// Only the publishing thread installs names, with no workers outstanding.
    fn install_pair(
        dir: &Path,
        pair: WrittenPair,
        stopped: &(dyn Fn() -> bool + Sync),
    ) -> Result<WrittenPair, Error> {
        let (entry, segment, trigram, pair_file) = pair;
        let temp = dir.join(format!("tmp-{}.seg", entry.number));
        let trigram_temp = dir.join(format!("tmp-{}.tri", entry.number));
        if stopped() {
            return Err(Error::Cancelled);
        }
        fs::rename(temp, dir.join(entry.file_name()))?;
        hit(Point::TermRenamed)?;
        fs::rename(trigram_temp, dir.join(entry.trigram_file_name()))?;
        hit(Point::PairRenamed)?;
        if entry.has_pair_file() {
            fs::rename(
                dir.join(format!("tmp-{}.pair", entry.number)),
                dir.join(entry.pair_file_name()),
            )?;
        }
        hit(Point::FilterRenamed)?;
        File::open(dir)?.sync_all()?;
        hit(Point::SegmentWritten)?;
        if stopped() {
            return Err(Error::Cancelled);
        }
        Ok((entry, segment, trigram, pair_file))
    }

    fn publish(
        &mut self,
        mut manifest: Manifest,
        segments: Vec<Arc<Segment<File>>>,
        trigrams: Vec<Arc<Segment<File>>>,
        pairs: Vec<Option<Arc<PairFile<File>>>>,
    ) -> Result<(), Error> {
        manifest.sequence += 1;
        self.publishing = true;
        manifest.publish(&self.dir)?;
        let pending_merge = self
            .current
            .pending_merge
            .get()
            .filter(|selection| {
                manifest.incarnation == self.current.manifest.incarnation
                    && selection.iter().all(|number| {
                        manifest
                            .segments
                            .iter()
                            .any(|entry| entry.number == *number)
                    })
            })
            .cloned()
            .map_or_else(OnceLock::new, OnceLock::from);
        let bad_pairs = self
            .current
            .bad_pairs
            .iter()
            .copied()
            .filter(|number| manifest.segments.iter().any(|e| e.number == *number))
            .collect();
        self.current = Arc::new(View {
            manifest,
            segments,
            trigrams,
            pairs,
            bad_pairs,
            pending_merge,
        });
        self.publishing = false;
        Ok(())
    }

    /// Publishes a manifest with no segments.
    fn manifest_only(&mut self, manifest: Manifest) -> Result<(), Error> {
        let sequence = self.current.manifest.sequence;
        self.publish(
            Manifest {
                sequence,
                ..manifest
            },
            Vec::new(),
            Vec::new(),
            Vec::new(),
        )
    }
}

/// Whether `manifest` belongs to `catalog`'s view: same incarnation, term
/// and trigram versions, and no DocId the view has not published.
fn fits(manifest: &Manifest, catalog: &CatalogView) -> bool {
    fits_bounds(manifest, catalog.incarnation, catalog.live.bound())
}

fn fits_bounds(manifest: &Manifest, incarnation: [u8; 16], next_doc: u32) -> bool {
    manifest.incarnation == incarnation
        && manifest.tokenizer_version == TERM_VERSION
        && manifest.trigram_version == TRIGRAM_VERSION
        && manifest.high_water <= next_doc
}

/// Indexed documents of `segment` still live: the live documents in its
/// range less the unreadable ones, which sit in the range with no postings.
/// Revival consumes a permission revoked before any merge pinned that id
/// dead could omit it. Revivals restore the live count toward the fixed indexed
/// count, never above it; dead unreadable ids have no revival permission.
fn alive(segment: &SegmentEntry, live: &DocSet, unreadable: &[u32]) -> u32 {
    let end = segment.last.saturating_add(1);
    let skipped = unreadable
        .iter()
        .filter(|&&doc| doc >= segment.first && doc < end && live.contains(doc))
        .count() as u32;
    live.count(segment.first, end) - skipped
}

/// This thread's test seams, to set on a thread that writes for it.
#[cfg(test)]
fn seams() -> impl FnOnce() + Send {
    let inherit = (input_trace::inherit(), STOP.with_borrow(Arc::clone));
    move || {
        inherit.0();
        STOP.set(inherit.1);
    }
}

type WrittenPair = (
    SegmentEntry,
    Arc<Segment<File>>,
    Arc<Segment<File>>,
    Option<Arc<PairFile<File>>>,
);
/// Places a test can stop an operation, as a crash would.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Point {
    /// A segment is synced and renamed into place; no manifest names it.
    SegmentWritten,
    TermSynced,
    TrigramSynced,
    FilterSynced,
    FilterRenamed,
    TermRenamed,
    PairRenamed,
    /// The new manifest is renamed into place, before the directory sync.
    ManifestRenamed,
    /// Publication has synced its temporary but has not renamed it yet.
    ManifestSynced,
    /// The manifest's directory sync completed.
    ManifestDirectorySynced,
    /// The merge retired its old input files.
    Retired,
    /// A merge has written part of its output.
    MergeMidway,
}

pub(crate) fn hit(point: Point) -> io::Result<()> {
    #[cfg(test)]
    if STOP.with_borrow(|stop| {
        let mut stop = stop.lock().unwrap_or_else(|e| e.into_inner());
        stop.take_if(|stop| *stop == point).is_some()
    }) {
        return Err(io::Error::other(InjectedStop(point)));
    }
    #[cfg(test)]
    if CANCEL_AT.get() == Some(point) {
        CANCEL_AT.set(None);
        CANCELLED.set(true);
    }
    #[cfg(debug_assertions)]
    if std::env::var_os("FERRET_INDEX_TEST_FAIL")
        .is_some_and(|name| name.to_str() == Some(&format!("{point:?}")))
    {
        return Err(io::Error::other(InjectedStop(point)));
    }
    #[cfg(not(any(test, debug_assertions)))]
    let _ = point;
    Ok(())
}

#[cfg(test)]
thread_local! {
    /// The next [`hit`] of this point fails, once.
    static CANCEL_AT: std::cell::Cell<Option<Point>> = const { std::cell::Cell::new(None) };
    static CANCELLED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Shared with a thread that writes for this one, so that the point
    /// fails once, on whichever thread reaches it first.
    pub(crate) static STOP: RefCell<Arc<std::sync::Mutex<Option<Point>>>> =
        RefCell::new(Arc::default());
}

#[cfg(test)]
mod tests;

fn timestamp() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

// Crash injection leaves files as a terminated process would. Ordinary errors
// still exercise eager cleanup through the same operation and publication path.
#[cfg(any(test, debug_assertions))]
#[derive(Debug)]
struct InjectedStop(Point);
#[cfg(any(test, debug_assertions))]
impl std::fmt::Display for InjectedStop {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "injected crash at {:?}", self.0)
    }
}
#[cfg(any(test, debug_assertions))]
impl std::error::Error for InjectedStop {}

fn injected_crash(error: &Error) -> bool {
    #[cfg(any(test, debug_assertions))]
    if let Error::Io(io) = error {
        return io.get_ref().is_some_and(|e| e.is::<InjectedStop>());
    }
    let _ = error;
    false
}
