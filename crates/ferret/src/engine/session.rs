//! A pinned query session: searching its catalog view and content, the
//! derived name and document indexes it builds on demand, and grep's
//! candidate documents.

use std::ops::ControlFlow;

use ferret_index::Pinned;
use ferret_query::find::{Effects, Outcome, Plan, Unsupported};
use ferret_query::{Content, Query, Row, RunError, Stats, UNCOVERED_BOUND};

use super::*;

/// Search policy for a pinned catalog and content view.
pub struct SearchOptions<'a> {
    /// Restrict names to this checked directory. Content queries return
    /// [`RunError::ScopeUnavailable`] when this is set.
    pub scope: Option<ferret_catalog::Handle<ferret_catalog::InoId>>,
    /// Most uncovered documents to verify; `None` permits any number.
    pub uncovered_limit: Option<u32>,
    /// Verifying threads; `None` uses the engine's configured count.
    pub threads: Option<usize>,
    /// Host cancellation, checked at entry and candidate boundaries.
    /// `None` selects cursors without internal cancellation bookkeeping;
    /// even an always-false predicate selects checked cursors.
    pub stopped: Option<&'a (dyn Fn() -> bool + Sync)>,
}

impl Default for SearchOptions<'_> {
    fn default() -> Self {
        Self {
            scope: None,
            uncovered_limit: Some(UNCOVERED_BOUND),
            threads: None,
            stopped: None,
        }
    }
}

impl QuerySession {
    /// Bytes retained by the fully resident catalog and its name planner.
    pub fn resident_bytes(&self) -> u64 {
        self.catalog.bytes_read() + self.names.get().map_or(0, NameIndex::bytes) as u64
    }

    /// The view's name planner, built here on a one-shot engine's first call.
    pub fn name_index(&self) -> &NameIndex {
        self.names.get_or_init(|| NameIndex::new(&self.catalog))
    }

    /// The pinned content index view, if the engine has a content index.
    pub fn content(&self) -> Option<&ferret_index::View> {
        self.content.as_deref()
    }

    /// Identifies the epoch and sequence in which this pin's ids are valid.
    pub fn generation(&self) -> Generation {
        self.catalog.generation()
    }

    /// Metadata and handles must be read against this pin, never a newer one.
    pub fn catalog(&self) -> &Catalog {
        &self.catalog
    }

    /// Dictionary-only plan for a content query, including one refused by
    /// search. This borrows the same catalog/content pin as execution.
    pub fn explain_content(&self, query: &Query) -> Result<ferret_query::ContentPlan, RunError> {
        let pinned = ferret_index::Pinned::new(self.content.as_deref(), self.live());
        query.explain_content(&self.catalog, self.name_index(), &pinned)
    }

    /// Compatibility wrapper for the CLI host in `search.rs`.
    pub(crate) fn search_content(
        &self,
        query: &Query,
        bound: Option<u32>,
        cancelled: Option<&AtomicBool>,
        emit: impl FnMut(&Row<'_>) -> ControlFlow<()>,
    ) -> Result<Stats, RunError> {
        let stopped = || cancelled.is_some_and(|flag| flag.load(Ordering::Acquire));
        self.search(
            query,
            &SearchOptions {
                uncovered_limit: bound,
                stopped: cancelled.map(|_| &stopped as &(dyn Fn() -> bool + Sync)),
                ..Default::default()
            },
            emit,
        )
    }

    /// Threads [`QuerySession::search`] verifies on, from
    /// `FERRET_SEARCH_THREADS`, the index's settings file and
    /// `available_parallelism` ([`search_threads`]). Resolved once per
    /// engine, by the first call.
    pub fn search_threads(&self) -> usize {
        self.threads.get()
    }

    /// Streams rows against this pin, stopping at cancellation or a callback
    /// break. Content queries verify at most `uncovered_limit` uncovered
    /// documents; `None` permits a scan. Multiple threads may read ahead of
    /// callbacks. A cancelled query returns no rows and default stats.
    /// A cancelled derived-state build leaves nothing cached.
    pub fn search(
        &self,
        query: &Query,
        options: &SearchOptions<'_>,
        emit: impl FnMut(&Row<'_>) -> ControlFlow<()>,
    ) -> Result<Stats, RunError> {
        let stopped = options.stopped.unwrap_or(&|| false);
        if stopped() {
            return Ok(Stats::default());
        }
        if !query.has_content() {
            return query.run(
                &self.catalog,
                Some(self.name_index()),
                &ferret_query::RunOptions {
                    scope: options.scope,
                    stopped: options.stopped,
                    ..Default::default()
                },
                emit,
            );
        }
        if options.scope.is_some() {
            return Err(RunError::ScopeUnavailable);
        }
        let catalog = &self.catalog;
        let Some(docs) = self.doc_names(stopped)? else {
            return Ok(Stats::default());
        };
        let Some(pinned) = self
            .live_until(stopped)
            .and_then(|live| Pinned::new_until(self.content.as_deref(), live, &stopped))
        else {
            return Ok(Stats::default());
        };
        let content = Content {
            pinned: &pinned,
            docs,
        };
        let documents = ferret_crawl::Documents::by_name(catalog)?;
        let fork = || -> Box<ferret_query::Reader<'_>> {
            let mut checked = reader::checked(catalog, &documents);
            Box::new(move |name, request| match checked(name, request) {
                ferret_query::ReadOutcome::Stable(version) => Some(version),
                _ => None,
            })
        };
        query.run_content(
            catalog,
            self.name_index(),
            &content,
            ferret_query::Readers::Pool {
                fork: &fork,
                threads: match options.threads {
                    Some(n) => n,
                    None => self.search_threads(),
                },
            },
            &ferret_query::RunOptions {
                uncovered_limit: options.uncovered_limit,
                stopped: options.stopped,
                ..Default::default()
            },
            emit,
        )
    }

    /// Grep's necessary candidates, including uncovered documents. Missing
    /// trigram sources automatically enumerate; there is no scan refusal.
    /// Reads the posting lists now and decodes them on demand.
    pub(crate) fn grep_candidates(
        &self,
        grep: &ferret_verify::Grep,
        stopped: &dyn Fn() -> bool,
    ) -> Result<GrepCandidates<'_>, ferret_index::ReadError> {
        let live = self
            .live_until(stopped)
            .ok_or(ferret_index::ReadError::Cancelled)?;
        let pinned = Pinned::new_until(self.content.as_deref(), live, &stopped)
            .ok_or(ferret_index::ReadError::Cancelled)?;
        let atom = ferret_query::GrepAtom::read(grep.clone(), &pinned, stopped)?;
        Ok(GrepCandidates {
            atom,
            probed: DocSet::empty(0),
            found: DocSet::empty(0),
            all: OnceLock::new(),
            pinned,
        })
    }

    /// The catalog view's live documents, built once per view.
    pub fn live(&self) -> &DocSet {
        self.derived
            .live
            .get_or_init(|| live_documents(&self.catalog))
    }

    /// As [`QuerySession::live`], publishing only a completed build: `None`
    /// once `stopped` answers true, leaving the next caller to build it.
    /// Two concurrent builders may both build; the first to finish wins.
    pub(super) fn live_until(&self, stopped: &dyn Fn() -> bool) -> Option<&DocSet> {
        if let Some(live) = self.derived.live.get() {
            return Some(live);
        }
        let built = live_documents_until(&self.catalog, stopped)?;
        Some(self.derived.live.get_or_init(|| built))
    }

    /// Runs find with the plan's captured cwd/time and the host's effects.
    /// Live fallback and actions retain their ordinary find semantics.
    pub fn find<E: Effects + Clone + Send>(
        &self,
        plan: &Plan,
        effects: E,
        workers: usize,
    ) -> Result<Outcome, Unsupported> {
        let source = if plan.no_ignore() || plan.is_information() {
            plan.live_source()
        } else {
            plan.indexed_catalog_source(self.catalog.clone(), self.names.get())
        };
        plan.run_parallel(source, effects, workers)
    }
}

/// Grep's candidates, decoded only as far as the walk needs them (S5).
/// [`GrepCandidates::probe`] decodes those among the documents a walk will
/// ask about, seeking past the rest; asking about any other document
/// decodes every candidate once, so membership never depends on the probe.
pub(crate) struct GrepCandidates<'s> {
    pinned: Pinned<'s>,
    atom: ferret_query::GrepAtom,
    probed: DocSet,
    found: DocSet,
    // `None` when cancelled while decoding: every document is then kept.
    all: OnceLock<Option<DocSet>>,
}

impl GrepCandidates<'_> {
    /// An upper bound on the candidates, from the dictionary.
    pub(crate) fn bound(&self) -> u64 {
        self.atom.bound(&self.pinned)
    }

    /// Decodes the candidates among `docs`.
    pub(crate) fn probe(
        &mut self,
        docs: DocSet,
        stopped: &dyn Fn() -> bool,
    ) -> Result<(), ferret_index::ReadError> {
        self.found =
            ferret_query::line_grep::candidates_among(&self.atom, &self.pinned, &docs, stopped)?;
        self.probed = docs;
        Ok(())
    }

    /// Whether `doc` may hold a match. Cancellation keeps the document.
    pub(crate) fn contains(&self, doc: u32, stopped: &dyn Fn() -> bool) -> bool {
        if self.probed.contains(doc) {
            return self.found.contains(doc);
        }
        self.all
            .get_or_init(|| {
                ferret_query::line_grep::candidates(&self.atom, &self.pinned, stopped).ok()
            })
            .as_ref()
            .is_none_or(|all| all.contains(doc))
    }
}

impl QuerySession {
    /// The document names, publishing only a completed build: `Ok(None)` once
    /// `stopped` answers true, leaving the next caller to build it. Two
    /// concurrent builders may both build; the first to finish wins.
    pub(crate) fn doc_names(
        &self,
        stopped: &dyn Fn() -> bool,
    ) -> Result<Option<&DocNames>, OpenError> {
        if let Some(docs) = self.derived.docs.get() {
            return Ok(Some(docs));
        }
        #[cfg(test)]
        DOC_NAMES_BUILDS.with(|builds| builds.set(builds.get() + 1));
        let Some(built) = DocNames::new_until(&self.catalog, stopped)? else {
            return Ok(None);
        };
        Ok(Some(self.derived.docs.get_or_init(|| built)))
    }
}
