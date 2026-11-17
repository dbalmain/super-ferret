//! Names, inodes and documents: the only mutable state in Super Ferret.
//!
//! `(parent inode, name) → inode → document → content hash`, with dense ids
//! assigned here. Ignored names carry type tags and have no inode row. A
//! rename, move or duplicate changes this crate's tables and nothing else. Also
//! owns the name table that filename search reads (D14, D149), and document
//! liveness.
//!
//! Knows nothing about tokens, postings, the walker, or content hashing: the
//! crawler fills [`Batch`]es and hands over finished hashes.
//!
//! - [`batch`]: the rows a walk worker produces.
//! - `build`: merges batches and carried roots into tables.
//! - `format`: the snapshot file, its encoder and its validating decoder.
//! - [`read`]: [`Catalog`], one opened generation, and its accessors.
//! - [`transaction`]: checkpoint writer: lock, carry-over, commit.
//! - [`log`]: durable changes, published prefixes and lazy family checks.

pub mod batch;
mod budget;
mod build;
pub mod bulk;
mod checkpoint;
mod compact;
mod dormant;
mod format;
mod generation;
mod input;
mod lock;
pub mod log;
mod names;
mod overlay;
mod packed;
mod packed_lists;
mod publication;
pub mod read;
mod regular;
mod seek;
mod session;
pub mod transaction;

/// Every lock in this crate takes its guard even if a panicking holder
/// poisoned it.
pub(crate) use ferret_threads::lock;

/// [`ferret_threads::fan_out`], on helpers named for this crate.
pub(crate) fn fan_out<I: Send, T: Send>(
    items: Vec<I>,
    threads: usize,
    work: impl Fn(I) -> T + Sync,
) -> Vec<T> {
    ferret_threads::fan_out("ferret-catalog", items, threads, work)
}

#[cfg(test)]
mod tests;

pub use batch::{Batch, Content, DirToken, Stat, WorkTreeKind};
pub use budget::{BudgetUsage, CompactionLimits};
pub use build::BuildError;
pub use format::DecodeError;
pub(crate) use format::Section;

/// Checkpoint format understood by this reader, for host compatibility hello.
pub const FORMAT_VERSION: u32 = format::VERSION;

pub use dormant::Coverage;
pub use generation::{Generation, Handle, RetryFromCurrent};
pub use input::{InputBudget, InputLimits, InputUsage};
pub use names::{NameBytes, NameKey, Names};
pub use packed_lists::{PackedNameLists, PackedStrings};
pub use read::{
    Catalog, Contents, Entry, Fields, Inode, Kind, Kinds, LazyCatalog, Name, NameReader, NameRuns,
    OpenError, RUN, Resolved, SectionName, Target, Tree, WorkTree,
};
pub use session::WriterSession;
pub use transaction::{BeginError, CommitError, KeepError, Transaction};

/// A content hash: the first 128 bits of BLAKE3, computed by the crawler.
pub type Hash = [u8; 16];

/// An inode row in a checkpoint epoch. Dense at its base, renumbered by
/// checkpoint publication (D52). Retained references use [`Handle`].
/// Base directories form a prefix; log-created directories can follow files.
/// Use the effective live iterators and kind checks (D52).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct InoId(pub u32);

/// A name edge in a checkpoint epoch. Retained references use [`Handle`].
/// Dense at the base, renumbered by checkpoint publication, and in
/// (parent, name) order (D28).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct NameId(pub u32);

/// A document permanently bound to one content hash in its incarnation.
/// Fresh allocation is monotonic; a covered death can retain a dormant
/// permission for revival. Forgotten ids stay holes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct DocId(pub u32);

/// What the last observation learnt about an inode's content (D37). Current
/// policy still decides eligibility each run; this records only what was
/// found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ContentState {
    /// Not sent to the index: a directory, a symlink, or a file the policy
    /// catalogues only (over the size cap).
    Unindexed = 0,
    /// Sent to the index, and the sniffer said binary.
    Binary = 1,
    /// Hashed; the inode has a document.
    Hashed = 2,
    /// Could not be read, or changed while it was read.
    Fault = 3,
}

impl ContentState {
    fn from_bits(bits: u8) -> Self {
        match bits & 3 {
            0 => Self::Unindexed,
            1 => Self::Binary,
            2 => Self::Hashed,
            _ => Self::Fault,
        }
    }
}

/// BLAKE3-128 used by checkpoint heads, section payloads and manifests.
/// Exposed for offline format tools and the benchmark driver; no third-party
/// hash types cross the catalog boundary.
pub fn checkpoint_checksum(bytes: &[u8]) -> Hash {
    generation::checksum(bytes)
}

/// Debug-only process seams shared by publication and lock diagnostics.
/// Keeping these here avoids threading test controls through every writer.
#[cfg(debug_assertions)]
struct FaultEnvironment {
    publication: Option<std::ffi::OsString>,
    lock_diagnostic: Option<std::ffi::OsString>,
}

#[cfg(debug_assertions)]
fn fault_environment() -> FaultEnvironment {
    FaultEnvironment {
        publication: std::env::var_os("FERRET_CATALOG_TEST_FAIL"),
        lock_diagnostic: std::env::var_os("FERRET_LOCK_DIAG"),
    }
}
