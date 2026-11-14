//! The catalog's work trees and its documents' content hashes.

use std::cell::Cell;

use super::*;
use crate::format::{HASH_ROW, WORK_TREE_ROW, u64_at};

impl Catalog {
    /// Every work tree whose top is at or below a root, by top directory.
    /// Needs [`Section::WorkTrees`].
    pub fn work_trees(&self) -> impl Iterator<Item = WorkTree<'_>> + '_ {
        let base = self
            .section(Section::WorkTrees)
            .chunks_exact(WORK_TREE_ROW)
            .map(|row| self.work_tree_row(row))
            .filter(|w| {
                self.is_live_inode(w.dir)
                    && self
                        .family_record(Family::Aux, overlay::WORKTREE, w.dir.0)
                        .is_none()
            });
        let delta = self
            .overlay
            .iter()
            .flat_map(|o| o.projection(Family::Aux).records(overlay::WORKTREE))
            .filter_map(|r| match r {
                Record::WorkTreePut {
                    id,
                    kind,
                    common_id,
                    path,
                } => Some(WorkTree {
                    dir: InoId(*id),
                    kind: *kind,
                    common_id: *common_id,
                    common_dir: path,
                }),
                _ => None,
            });
        base.chain(delta)
    }

    /// The work tree whose top is `dir`, if it is one. Needs
    /// [`Section::WorkTrees`].
    pub fn work_tree(&self, dir: InoId) -> Option<WorkTree<'_>> {
        match self.family_record(Family::Aux, overlay::WORKTREE, dir.0) {
            Some(Record::WorkTreePut {
                id,
                kind,
                common_id,
                path,
            }) => {
                return Some(WorkTree {
                    dir: InoId(*id),
                    kind: *kind,
                    common_id: *common_id,
                    common_dir: path,
                });
            }
            Some(Record::WorkTreeDelete { .. }) => return None,
            _ => {}
        }
        let rows = self.section(Section::WorkTrees);
        let n = rows.len() / WORK_TREE_ROW;
        let at = partition_point(n, |i| u32_at(rows, i * WORK_TREE_ROW) < dir.0);
        (at < n)
            .then(|| self.work_tree_row(&rows[at * WORK_TREE_ROW..][..WORK_TREE_ROW]))
            .filter(|wt| wt.dir == dir)
    }

    fn work_tree_row(&self, row: &[u8]) -> WorkTree<'_> {
        WorkTree {
            dir: InoId(u32_at(row, 0)),
            // Decoding checked the kind byte.
            kind: WorkTreeKind::from_byte(row[24]).unwrap_or(WorkTreeKind::Main),
            common_id: (u64_at(row, 8), u64_at(row, 16)),
            common_dir: self.string(u32_at(row, 4)),
        }
    }

    /// Writer lookup ordinals address immutable base rows, including deaths.
    pub(crate) fn base_doc_count(&self) -> u32 {
        self.layout.docs as u32
    }
    pub(crate) fn base_doc(&self, row: u32) -> DocId {
        DocId(self.column(Column::DocId).sequence(row as usize) as u32)
    }
    pub(crate) fn base_hash(&self, row: u32) -> Hash {
        self.hash(row as usize)
    }
    /// Document rows the selected overlay replaced since the checkpoint,
    /// each with whether it is live in this view. Bounded by the overlay's
    /// document rows; the checkpoint's table is not read. Requires
    /// [`Section::Docs`].
    pub fn changed_docs(&self) -> impl Iterator<Item = (DocId, bool)> + '_ {
        self.overlay
            .iter()
            .flat_map(|o| o.projection(Family::Docs).records(overlay::DOC))
            .filter_map(|record| match record {
                Record::DocPut { id, .. } => Some((DocId(*id), true)),
                Record::DocDelete { id }
                | Record::DocDormant { id, .. }
                | Record::DocForget { id } => Some((DocId(*id), false)),
                _ => None,
            })
    }
    pub(crate) fn changed_doc_records(&self) -> impl Iterator<Item = &Record> {
        self.overlay
            .iter()
            .flat_map(|o| o.projection(Family::Docs).records(overlay::DOC))
    }
    pub(crate) fn base_doc_hash(&self, doc: DocId) -> Option<Hash> {
        self.column(Column::DocId)
            .sequence_row(u64::from(doc.0), self.layout.docs)
            .map(|row| self.hash(row))
    }

    /// Every live document with its hash: base then replacements, each by id.
    /// Needs [`Section::Docs`].
    pub fn docs(&self) -> impl Iterator<Item = (DocId, Hash)> + '_ {
        let ids = self.column(Column::DocId);
        let base = (0..self.layout.docs)
            .map(move |row| (DocId(ids.sequence(row) as u32), self.hash(row)))
            .filter(|(id, _)| {
                self.family_record(Family::Docs, overlay::DOC, id.0)
                    .is_none()
            });
        let delta = self
            .overlay
            .iter()
            .flat_map(|o| o.projection(Family::Docs).records(overlay::DOC))
            .filter_map(|r| match r {
                Record::DocPut { id, hash, .. } => Some((DocId(*id), *hash)),
                _ => None,
            });
        base.chain(delta)
    }

    /// Scanned document rows between cooperative cancellation checks.
    pub const CHECK_EVERY: usize = 4096;

    /// Calls `f` with each live document id [`Catalog::docs`] yields, in its
    /// order, asking `stopped` every [`Catalog::CHECK_EVERY`] scan steps,
    /// dead and superseded rows and the overlay's sort boundary included.
    /// False once `stopped` answers true, the scan unfinished.
    /// Needs [`Section::Docs`].
    pub fn for_each_doc(&self, stopped: &dyn Fn() -> bool, mut f: impl FnMut(DocId)) -> bool {
        let scanned = Cell::new(0usize);
        let checkpoint = || {
            let count = scanned.get() + 1;
            scanned.set(count);
            count.is_multiple_of(Self::CHECK_EVERY) && stopped()
        };
        let ids = self.column(Column::DocId);
        for row in 0..self.layout.docs {
            if checkpoint() {
                return false;
            }
            let id = DocId(ids.sequence(row) as u32);
            if self
                .family_record(Family::Docs, overlay::DOC, id.0)
                .is_none()
            {
                f(id);
            }
        }
        if let Some(o) = &self.overlay {
            let Some(records) = o
                .projection(Family::Docs)
                .records_until(overlay::DOC, &checkpoint)
            else {
                return false;
            };
            for r in records {
                if checkpoint() {
                    return false;
                }
                if let Record::DocPut { id, .. } = r {
                    f(DocId(*id));
                }
            }
        }
        true
    }

    /// A live document's hash; `None` if the id is dead or never assigned.
    /// Needs [`Section::Docs`]. Where the generation's ids have no holes, the
    /// row is the id less the first; otherwise a binary search.
    pub fn doc_hash(&self, doc: DocId) -> Option<Hash> {
        match self.family_record(Family::Docs, overlay::DOC, doc.0) {
            Some(Record::DocPut { hash, .. }) => return Some(*hash),
            Some(
                Record::DocDelete { .. } | Record::DocDormant { .. } | Record::DocForget { .. },
            ) => return None,
            _ => {}
        }
        self.base_doc_hash(doc)
    }

    /// Document row `row`'s hash.
    fn hash(&self, row: usize) -> Hash {
        let at = self.layout.hashes + row * HASH_ROW;
        let mut hash = [0; HASH_ROW];
        hash.copy_from_slice(&self.section(Section::Docs)[at..at + HASH_ROW]);
        hash
    }
}

impl Catalog {
    /// Retained revival permissions, excluding live and forgotten documents.
    /// Needs [`Section::Dormant`]. Iteration is base then replacements.
    pub fn dormant_docs(&self) -> impl Iterator<Item = (DocId, Hash)> + '_ {
        let base = crate::dormant::rows(self.section(Section::Dormant)).filter(|(id, _)| {
            self.family_record(Family::Docs, overlay::DOC, id.0)
                .is_none()
        });
        let delta = self
            .changed_doc_records()
            .filter_map(|record| match record {
                Record::DocDormant { id, hash } => Some((DocId(*id), *hash)),
                _ => None,
            });
        base.chain(delta)
    }

    /// Number of retained permissions, kept by each checked transaction
    /// rather than counted. Needs [`Section::Dormant`].
    pub(crate) fn dormant_count(&self) -> usize {
        match &self.overlay {
            Some(overlay) => self.dormant_state_from(overlay).count(),
            None => {
                let (start, end) = self.layout.range(Section::Dormant);
                (end - start) / 20
            }
        }
    }

    /// The checked hash lookup for retained permissions. A checkpoint sorts
    /// its rows by hash once; overlays carry it forward per transaction.
    /// Needs [`Section::Dormant`].
    pub(crate) fn dormant_state(&self) -> &crate::dormant::State {
        if let Some(overlay) = &self.overlay {
            return self.dormant_state_from(overlay);
        }
        self.dormant_base.get_or_init(|| {
            let bytes = match self.source.as_ref() {
                Source::File { sections, .. } => {
                    let Some(bytes) = sections[Section::Dormant as usize].get() else {
                        unreachable!("Dormant loaded before metadata");
                    };
                    bytes.clone()
                }
                Source::Resident { sections, .. } => sections[Section::Dormant as usize].clone(),
                Source::Whole(_) => Arc::from(self.section(Section::Dormant)),
            };
            crate::dormant::State::new(bytes)
        })
    }

    fn dormant_state_from<'a>(&self, overlay: &'a Overlay) -> &'a crate::dormant::State {
        let Some(state) = &overlay.projection(Family::Docs).dormant else {
            unreachable!("loaded Docs projection owns retained metadata");
        };
        state
    }

    /// Additional memory and checkpoint disk headroom for retained identities.
    /// Includes compact columns, lookup ordinals, sorting/validation scratch,
    /// sparse session and overlay records, and old/new checkpoint columns.
    /// Needs [`Section::Dormant`]; intended for bulk admission boundaries.
    pub fn dormant_resources(&self) -> (u64, u64) {
        let rows = self.dormant_count() as u64;
        let columns = rows * 20;
        let scratch = rows
            * (3 * std::mem::size_of::<(DocId, Hash)>()
                + std::mem::size_of::<Hash>()
                + std::mem::size_of::<u32>()
                + 2 * std::mem::size_of::<Record>()
                + 64) as u64;
        (columns + scratch, columns * 2)
    }

    /// The retained hash for a dead id; absence never authorizes revival.
    /// Needs [`Section::Dormant`].
    pub fn dormant_hash(&self, id: DocId) -> Option<Hash> {
        match self.family_record(Family::Docs, overlay::DOC, id.0) {
            Some(Record::DocDormant { hash, .. }) => Some(*hash),
            Some(_) => None,
            None => self.base_dormant_hash(id),
        }
    }

    pub(crate) fn base_dormant_hash(&self, id: DocId) -> Option<Hash> {
        let bytes = self.section(Section::Dormant);
        let count = bytes.len() / 20;
        let row = partition_point(count, |row| u32_at(bytes, row * 4) < id.0);
        if row == count || u32_at(bytes, row * 4) != id.0 {
            return None;
        }
        let mut hash = [0; 16];
        hash.copy_from_slice(&bytes[count * 4 + row * 16..count * 4 + (row + 1) * 16]);
        Some(hash)
    }
}
