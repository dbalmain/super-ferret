//! Generation-bound name planning: counted catalog row postings versus an
//! effective scope walk. Terms are derived here through ferret-text; catalog
//! owns the packed lists. Base state is shared, delta estimates are per view.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ops::ControlFlow;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};

use ferret_catalog::{
    Catalog, DecodeError, Generation, Handle, InoId, NameId, NameKey, Names, OpenError,
    PackedNameLists, PackedStrings, RetryFromCurrent, Target,
};

use crate::RunError;

/// Candidate work, before the ordinary exact evaluator and output transaction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NamePlan {
    Postings,
    ScopeWalk,
}

/// Stored-count estimate. None is an unknown subtree size, requiring a walk.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NameEstimate {
    pub plan: NamePlan,
    pub hits: u64,
    pub scope_rows: Option<u64>,
}

struct Base {
    terms: OnceLock<TermIndex>,
    /// Built by the first scoped selection: an unscoped one-shot search
    /// never reads them (2.9 of its 21 ms on 227k names).
    scopes: OnceLock<Scopes>,
    live_scopes: Vec<InoId>,
}

impl Base {
    /// The base of `checkpoint`.
    fn build(checkpoint: &Catalog) -> Self {
        let live_scopes = checkpoint
            .dir_ids()
            .filter(|&dir| {
                checkpoint.entry_count(dir).is_none() || checkpoint.retained_at(dir).is_some()
            })
            .collect();
        Base {
            terms: OnceLock::new(),
            scopes: OnceLock::new(),
            live_scopes,
        }
    }

    fn scopes(&self, catalog: &Catalog) -> &Scopes {
        self.scopes.get_or_init(|| {
            let started = std::time::Instant::now();
            let counts = scope_counts(&catalog.checkpoint_base());
            Scopes {
                counts,
                build_time: started.elapsed(),
            }
        })
    }
}

struct Scopes {
    counts: Vec<u32>,
    build_time: std::time::Duration,
}

/// Each checkpoint directory's subtree name count: its own rows, which the
/// name table groups by parent, plus its children's, summed from the
/// highest directory id down.
fn scope_counts(checkpoint: &Catalog) -> Vec<u32> {
    let mut scopes = vec![0u32; checkpoint.base_dir_count() as usize];
    let mut current = None;
    let mut count = 0u32;
    for parent in checkpoint.name_reader().parents() {
        if current == Some(parent) {
            count += 1;
        } else {
            if let Some(previous) = current {
                scopes[previous.0 as usize] = count;
            }
            current = Some(parent);
            count = 1;
        }
    }
    if let Some(parent) = current {
        scopes[parent.0 as usize] = count;
    }
    for dir in (0..checkpoint.base_dir_count()).rev().map(InoId) {
        if let Some(edge) = checkpoint.dir_name(dir) {
            scopes[checkpoint.name(edge).parent.0 as usize] += scopes[dir.0 as usize];
        }
    }
    scopes
}

struct TermIndex {
    terms: PackedStrings,
    keys: PackedNameLists,
    build_time: std::time::Duration,
}

/// A resident name index for exactly one generation; old query pins retain
/// their own delta. Name keys and scope ids cannot cross a checkpoint epoch.
pub struct NameIndex {
    generation: Generation,
    base: Arc<Base>,
    delta: BTreeMap<Vec<u8>, Vec<NameId>>,
    /// Each checkpoint name's rows the view suppressed, negated.
    counts: BTreeMap<NameKey, i64>,
    scope_changes: BTreeMap<InoId, i64>,
    unknown_scopes: BTreeSet<InoId>,
    live_scopes: bool,
    counters: Arc<PlanCounters>,
}

#[derive(Default)]
struct PlanCounters {
    postings: AtomicU64,
    walks: AtomicU64,
    hits: AtomicU64,
}

/// Selected distinct keys and delta rows. No postings are decoded until the
/// plan is selected, so common scoped names do not allocate a global hit list.
pub struct NameSelection {
    pub estimate: NameEstimate,
    base: Vec<NameKey>,
    delta: Vec<NameId>,
    generation: Generation,
    scope: Option<InoId>,
}

impl NameIndex {
    pub fn new(catalog: &Catalog) -> Self {
        Self::adopt(catalog, None)
    }

    /// Shares the immutable base only within the same checkpoint epoch.
    pub fn adopt(catalog: &Catalog, previous: Option<&Self>) -> Self {
        let checkpoint = catalog.checkpoint_base();
        let base = previous
            .filter(|old| {
                old.generation.checkpoint == catalog.generation().checkpoint
                    && old.generation.incarnation == catalog.generation().incarnation
            })
            .map_or_else(
                || Arc::new(Base::build(&checkpoint)),
                |old| old.base.clone(),
            );
        let mut out = Self {
            generation: catalog.generation(),
            base,
            delta: BTreeMap::new(),
            counts: BTreeMap::new(),
            scope_changes: BTreeMap::new(),
            unknown_scopes: BTreeSet::new(),
            live_scopes: false,
            counters: previous
                .map_or_else(|| Arc::new(PlanCounters::default()), |p| p.counters.clone()),
        };
        out.count_suppressed(catalog, &checkpoint);
        out.count_delta(catalog, &checkpoint);
        out.propagate_scope_changes(catalog, &checkpoint);
        out.live_scopes = out.has_live_scopes(catalog);
        out
    }

    /// Uncounts each checkpoint name the view suppressed.
    fn count_suppressed(&mut self, catalog: &Catalog, checkpoint: &Catalog) {
        let names = checkpoint.name_table();
        for id in catalog.suppressed_base_names() {
            *self.counts.entry(names.key(id)).or_default() -= 1;
            let edge = checkpoint.name(id);
            // A deleted directory's rows are counted where the checkpoint had
            // them (see `propagate_scope_changes`); only a live directory
            // that moved takes an uncounted subtree with it.
            if let Target::Inode(child) = edge.target()
                && checkpoint.is_directory(child)
                && catalog.is_live_inode(child)
                && catalog
                    .dir_name(child)
                    .is_none_or(|id| catalog.name(id).parent != edge.parent)
            {
                self.mark_unknown(checkpoint, edge.parent);
            }
            *self.scope_changes.entry(edge.parent).or_default() -= 1;
        }
    }

    /// Indexes and counts each name the view added.
    fn count_delta(&mut self, catalog: &Catalog, checkpoint: &Catalog) {
        for &(_, row) in catalog.delta_names().1 {
            let id = NameId(row);
            let edge = catalog.name(id);
            if let Target::Inode(child) = edge.target()
                && catalog.is_directory(child)
            {
                // A new directory's rows are all delta names, counted below.
                let moved = child.0 < checkpoint.base_dir_count()
                    && checkpoint
                        .dir_name(child)
                        .is_none_or(|id| checkpoint.name(id).parent != edge.parent);
                if moved {
                    self.mark_unknown(catalog, edge.parent);
                }
            }
            self.delta.entry(edge.bytes.to_vec()).or_default().push(id);
            *self.scope_changes.entry(edge.parent).or_default() += 1;
        }
    }

    /// Whether any live directory has an unknown or retained listing.
    fn has_live_scopes(&self, catalog: &Catalog) -> bool {
        self.base
            .live_scopes
            .iter()
            .copied()
            .chain(catalog.changed_directory_scopes())
            .any(|dir| {
                catalog.is_live_inode(dir)
                    && (catalog.entry_count(dir).is_none() || catalog.retained_at(dir).is_some())
            })
    }

    fn mark_unknown(&mut self, catalog: &Catalog, mut dir: InoId) {
        loop {
            self.unknown_scopes.insert(dir);
            let Some(edge) = catalog.dir_name(dir) else {
                break;
            };
            dir = catalog.name(edge).parent;
        }
    }

    /// Adds each directory's change to its ancestors'. A directory the view
    /// deleted still holds the change for its deleted checkpoint children,
    /// and its own name is deleted too, so it climbs by its checkpoint
    /// edge: where the base counted those rows.
    fn propagate_scope_changes(&mut self, catalog: &Catalog, checkpoint: &Catalog) {
        let mut pending = std::mem::take(&mut self.scope_changes);
        while let Some((&dir, &change)) = pending.last_key_value() {
            pending.pop_last();
            *self.scope_changes.entry(dir).or_default() += change;
            let parent = if catalog.is_live_inode(dir) {
                catalog.dir_name(dir).map(|edge| catalog.name(edge).parent)
            } else {
                (dir.0 < checkpoint.base_dir_count())
                    .then(|| checkpoint.dir_name(dir))
                    .flatten()
                    .map(|edge| checkpoint.name(edge).parent)
            };
            // A parent can have the higher id: a directory created over the
            // overlay and moved under a newer one. Taking the highest id
            // first then reaches that parent again, carrying only the late
            // change, so the sums do not depend on id order. Both trees the
            // climb reads are acyclic, and a live directory never climbs to a
            // deleted one, so it ends.
            if let Some(parent) = parent {
                *pending.entry(parent).or_default() += change;
            }
        }
    }

    /// Uncounts one more row of `key`, as a checkpoint whose counts claim
    /// fewer rows than the view suppressed would: a corrupt counts section
    /// must be signed to load, and this crate cannot sign one.
    #[cfg(test)]
    pub(crate) fn uncount(&mut self, key: NameKey) {
        *self.counts.entry(key).or_default() -= 1;
    }

    /// Cumulative plan selections and estimated candidates across adopted
    /// generations of this resident planner.
    pub fn counters(&self) -> (u64, u64, u64) {
        (
            self.counters.postings.load(Ordering::Relaxed),
            self.counters.walks.load(Ordering::Relaxed),
            self.counters.hits.load(Ordering::Relaxed),
        )
    }
    /// Packed term postings, base scope counts, and changed-name storage.
    pub fn byte_counts(&self) -> (usize, usize, usize) {
        (
            self.base
                .terms
                .get()
                .map_or(0, |t| t.terms.bytes() + t.keys.bytes()),
            self.scope_bytes(),
            self.delta.iter().map(|(n, r)| n.len() + r.len() * 4).sum(),
        )
    }

    /// What the index holds beside the catalog: the name table is the
    /// checkpoint's, read in place.
    pub fn bytes(&self) -> usize {
        let (terms, scopes, delta) = self.byte_counts();
        terms + scopes + delta
    }

    fn scope_bytes(&self) -> usize {
        self.base.scopes.get().map_or(0, |scopes| {
            scopes.counts.capacity() * std::mem::size_of::<u32>()
        })
    }

    /// Builds the base scope counts now rather than at the first scoped
    /// selection: for a resident host, whose queries should not pay for them.
    /// `catalog` must be of this index's generation, as for a selection.
    pub fn warm(&self, catalog: &Catalog) -> Result<(), RetryFromCurrent> {
        catalog.generation().check(self.generation)?;
        self.base.scopes(catalog);
        Ok(())
    }

    /// Time spent building base scope cardinalities, excluding overlay edits,
    /// if they are built.
    pub fn scope_build_time(&self) -> Option<std::time::Duration> {
        self.base.scopes.get().map(|scopes| scopes.build_time)
    }

    /// Time spent constructing the shared lazy term table, if first used.
    pub fn term_build_time(&self) -> Option<std::time::Duration> {
        self.base.terms.get().map(|terms| terms.build_time)
    }

    /// Terms constrain the distinct table first; an empty slice scans all
    /// distinct names. The predicate preserves substring/glob/regex semantics.
    /// A name the view suppressed more rows of than the table counts is a
    /// corrupt name table, which only its full check would otherwise find.
    pub(crate) fn select(
        &self,
        catalog: &Catalog,
        scope: Option<Handle<InoId>>,
        terms: &[&[u8]],
        mut matches: impl FnMut(&[u8]) -> bool,
    ) -> Result<NameSelection, RunError> {
        catalog
            .generation()
            .check(self.generation)
            .map_err(RunError::Stale)?;
        let scope = scope
            .map(|handle| catalog.checked_inode(handle))
            .transpose()
            .map_err(RunError::Stale)?;
        let names = catalog.name_table();
        let mut keys = Vec::new();
        let mut hits = 0u64;
        let mut keep = |key: NameKey, name: &[u8], rows: u32| {
            let count = i64::from(rows) + self.counts.get(&key).copied().unwrap_or(0);
            let Ok(count) = u64::try_from(count) else {
                return ControlFlow::Break(());
            };
            if count != 0 && matches(name) {
                hits += count;
                keys.push(key);
            }
            ControlFlow::Continue(())
        };
        let only = (!terms.is_empty()).then(|| self.term_keys(&names, terms));
        let mut corrupt = false;
        names.scan(only.as_deref(), |key, name, rows| {
            let flow = keep(key, name, rows);
            corrupt = flow.is_break();
            flow
        });
        if corrupt {
            return Err(RunError::Open(OpenError::Decode(DecodeError::Corrupt(
                "names",
            ))));
        }
        let mut delta = Vec::new();
        for (name, rows) in &self.delta {
            if terms.iter().all(|term| ferret_text::has_token(name, term)) && matches(name) {
                hits += rows.len() as u64;
                delta.extend_from_slice(rows);
            }
        }
        let scope_rows = self.scope_rows(catalog, scope);
        // Scoped postings pay for ancestry and merging, while a walk reads one
        // row per scope entry. The factor is provisional, exposed by estimates
        // and the production benchmark rather than always choosing postings.
        let plan = if scope.is_none() && hits < u64::from(catalog.name_count())
            || scope_rows.is_some_and(|rows| hits.saturating_mul(8) < rows)
        {
            NamePlan::Postings
        } else {
            NamePlan::ScopeWalk
        };
        match plan {
            NamePlan::Postings => &self.counters.postings,
            NamePlan::ScopeWalk => &self.counters.walks,
        }
        .fetch_add(1, Ordering::Relaxed);
        self.counters.hits.fetch_add(hits, Ordering::Relaxed);
        Ok(NameSelection {
            estimate: NameEstimate {
                plan,
                hits,
                scope_rows,
            },
            base: keys,
            delta,
            generation: self.generation,
            scope,
        })
    }

    /// The rows below `scope` whose names `matches`, for a find that would
    /// otherwise walk it: `None` when find must walk after all. A live scope
    /// anywhere needs the walk's live fallback and diagnostics; a scope walk
    /// plan's rows are the whole scope, which find would re-test one path at
    /// a time for more than its walk costs; and a stale view falls back like
    /// any other. A corrupt name table is an error, as for
    /// [`NameIndex::select`].
    pub(crate) fn find_rows(
        &self,
        catalog: &Catalog,
        scope: Handle<InoId>,
        matches: impl FnMut(&[u8]) -> bool,
    ) -> Result<Option<Vec<NameId>>, RunError> {
        if self.live_scopes {
            return Ok(None);
        }
        let selection = match self.select(catalog, Some(scope), &[], matches) {
            Ok(selection) => selection,
            Err(RunError::Stale(_)) => return Ok(None),
            Err(error) => return Err(error),
        };
        if selection.estimate.plan != NamePlan::Postings {
            return Ok(None);
        }
        Ok(selection.rows(catalog).ok())
    }

    /// The distinct-name keys holding every one of `terms`, ascending.
    fn term_keys(&self, names: &Names<'_>, terms: &[&[u8]]) -> Vec<NameKey> {
        let mut candidates: Option<Vec<NameKey>> = None;
        let term_index = self.base.terms.get_or_init(|| build_terms(names));
        for term in terms {
            let mut keys = Vec::new();
            if let Ok(list) = term_index.terms.binary_search(term) {
                term_index.keys.get(list as u32, &mut keys);
            }
            match &mut candidates {
                None => candidates = Some(keys),
                Some(current) => current.retain(|key| keys.binary_search(key).is_ok()),
            }
        }
        candidates.unwrap_or_default()
    }

    /// How many name rows `scope` holds, or the whole catalog's for none;
    /// None while a moved directory leaves the count unknown.
    fn scope_rows(&self, catalog: &Catalog, scope: Option<InoId>) -> Option<u64> {
        // A moved/replaced directory changes the membership of an arbitrarily
        // large base subtree. Until a subtree count is known, take the safe
        // effective walk instead of treating the old count as current.
        match scope {
            None => Some(u64::from(catalog.name_count())),
            Some(dir) if self.unknown_scopes.contains(&dir) => None,
            Some(dir) => self
                .base
                .scopes(catalog)
                .counts
                .get(dir.0 as usize)
                .map(|&count| {
                    (i64::from(count) + self.scope_changes.get(&dir).copied().unwrap_or(0)).max(0)
                        as u64
                }),
        }
    }
}

/// Each token's names, as ascending [`NameKey`] values.
fn build_terms(names: &Names<'_>) -> TermIndex {
    let started = std::time::Instant::now();
    let mut terms: BTreeMap<Vec<u8>, Vec<NameKey>> = BTreeMap::new();
    let mut tokens = Vec::new();
    names.scan(None, |key, name, _| {
        tokens.clear();
        ferret_text::tokens(name, |token| tokens.push(token.to_vec()));
        tokens.sort_unstable();
        tokens.dedup();
        for token in tokens.drain(..) {
            terms.entry(token).or_default().push(key);
        }
        ControlFlow::Continue(())
    });
    let strings = terms.keys().cloned().collect::<Vec<_>>();
    let keys = PackedNameLists::new(terms.values().map(Vec::as_slice));
    TermIndex {
        terms: PackedStrings::new(strings),
        keys,
        build_time: started.elapsed(),
    }
}

impl NameSelection {
    /// Effective row candidates in epoch-id order. A caller that observes find
    /// traversal order must use a safe evaluator seam, not reorder effects.
    pub fn rows(&self, catalog: &Catalog) -> Result<Vec<NameId>, RetryFromCurrent> {
        catalog.generation().check(self.generation)?;
        let mut rows = Vec::new();
        match self.estimate.plan {
            NamePlan::Postings => {
                catalog.name_table().rows_of(&self.base, &mut rows);
                rows.retain(|&id| catalog.base_name_live(NameId(id)));
                rows.sort_unstable();
                let mut delta: Vec<_> = self.delta.iter().map(|id| id.0).collect();
                delta.sort_unstable();
                rows.extend(delta);
                if let Some(scope) = self.scope {
                    let mut memo = HashMap::new();
                    rows.retain(|&id| {
                        below(catalog, catalog.name(NameId(id)).parent, scope, &mut memo)
                    });
                }
            }
            NamePlan::ScopeWalk => match self.scope {
                None => rows.extend(catalog.names().map(|(id, _)| id.0)),
                Some(scope) => {
                    let mut pending = vec![scope];
                    while let Some(dir) = pending.pop() {
                        for entry in catalog.entries(dir) {
                            rows.push(entry.name.0);
                            if let Target::Inode(child) = entry.target
                                && catalog.is_directory(child)
                            {
                                pending.push(child);
                            }
                        }
                    }
                    rows.sort_unstable();
                }
            },
        }
        Ok(rows.into_iter().map(NameId).collect())
    }
}

fn below(catalog: &Catalog, mut dir: InoId, scope: InoId, memo: &mut HashMap<InoId, bool>) -> bool {
    let mut chain = Vec::new();
    let answer = loop {
        if dir == scope {
            break true;
        }
        if let Some(&answer) = memo.get(&dir) {
            break answer;
        }
        chain.push(dir);
        let Some(edge) = catalog.dir_name(dir) else {
            break false;
        };
        dir = catalog.name(edge).parent;
    };
    for dir in chain {
        memo.insert(dir, answer);
    }
    answer
}
