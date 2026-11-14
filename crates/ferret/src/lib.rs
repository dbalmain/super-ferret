//! The `ferret` crate holds the CLI hosts for search, grep and find, their
//! output and query log, and the resident daemon. Its engine owns the rule
//! that keeps the catalog and content index consistent: lock writer before
//! content, revoke dormant permissions before merging, and clear them when
//! the index resets.
//!
//! - [`cli`]: the entry point, exit statuses, where the index is, usage.
//! - `batch`: resident query executor and the sequential S1B JSON-lines host.
//! - [`daemon`]: socket host. It retains the writer (watches, catalog refresh,
//!   content follow and merge), the endpoint lifecycle and ordinary clients.
//! - `transport`: shared event destinations; no parallel socket encoder.
//! - [`args`]: the command line, parsed; pure.
//! - [`find`], [`search`], [`index`] (with `roots`), [`stats`]: one module per
//!   command.
//! - [`json`]: the JSON writer, and how non-UTF-8 bytes are encoded.
//! - [`log`]: the query and timing log. No field holds a result path, a root
//!   path or an id, but query text is logged as typed and may contain a path.
//! - [`xdg`] resolves directories from the environment and touches no files;
//!   [`setup`] writes the files a new install starts with.
//! - [`settings`]: the index's settings file, written when the index is created
//!   (D77).
//! - `config_file`: reads a user's configuration file without blocking on a
//!   FIFO or other special file.
//! - `protocol`: the shared bounded reader for batch requests, socket envelopes
//!   and events.
//!
//! **Paths that are not UTF-8.** Human output writes a path's raw bytes. In
//! JSON lines, `path` is always a string: the path's text, with each invalid
//! sequence replaced by U+FFFD. When the path is not valid UTF-8,
//! `path_base64` follows, holding the exact bytes in standard padded base64
//! (RFC 4648 § 4). A consumer that needs the real path reads `path_base64`
//! when present and `path` otherwise. The query log writes query atoms the
//! same way inside its `query` array: a string, or `{"base64":"…"}` for an
//! atom that is not UTF-8. See [`json`].
//!
//! **Exit statuses** are stable ([`cli::Exit`]): 0 success, 1 `search` matched
//! nothing, 2 usage error, 3 runtime error, 4 `index` published only some of
//! its roots. Find uses GNU's convention: 0
//! success (including no matches), 1 invalid syntax or execution error.

pub mod args;
pub(crate) mod batch;
pub mod cli;
mod config;
mod config_file;
pub mod daemon;
pub mod engine;
pub mod find;
mod find_json;
pub mod grep;
mod healthcheck;
pub mod index;
pub mod json;
pub mod log;
mod politeness;
pub(crate) mod protocol;
mod scheduler;
pub mod search;
pub mod settings;
pub mod setup;
pub mod stats;
mod status;
mod transport;
pub mod xdg;

use std::sync::{Mutex, MutexGuard, PoisonError};

/// Locks `mutex`, taking the guard even if a panicking holder poisoned it,
/// as every lock in this crate does.
pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}
