//! Adapts a walk plan to checkpoint rows. Batches remain owned here until
//! their last section, so the shared encoder can release them incrementally.

use std::fs::File;
use std::io;

use super::Plan;
use crate::batch::Batch;
use crate::checkpoint::{
    self, Directory, Document, Finished, Inode, Name, Source, WorkTree, known,
};
use crate::{DocId, Generation, Hash};

pub(crate) fn write(
    plan: Plan,
    batches: Vec<Batch>,
    out: &File,
    generation: Generation,
    policy: Hash,
) -> io::Result<()> {
    checkpoint::write(
        Rows {
            plan,
            batches,
            policy,
        },
        out,
        generation,
    )
}

struct Rows {
    plan: Plan,
    batches: Vec<Batch>,
    policy: Hash,
}

impl Rows {
    fn string(&self, offset: u32) -> &[u8] {
        self.plan.strings[offset as usize..]
            .split(|&b| b == 0)
            .next()
            .unwrap_or_default()
    }
}

impl Source for Rows {
    fn sniffer(&self) -> u32 {
        self.plan.sniffer
    }
    fn next_doc(&self) -> u32 {
        self.plan.next_doc
    }
    fn policy(&self) -> Hash {
        self.policy
    }

    fn names(&self) -> impl Iterator<Item = Name<'_>> {
        self.plan
            .order
            .iter()
            .enumerate()
            .flat_map(move |(parent, &dir)| {
                self.plan.children(dir).iter().map(move |&entry| Name {
                    parent: parent as u32,
                    child: self.plan.child(&self.batches, entry),
                    bytes: self.plan.name(&self.batches, entry).into(),
                    revealed: self.plan.revealed(&self.batches, entry)
                        && self.plan.child(&self.batches, entry)
                            != crate::Kind::Dir.ignored_child(),
                })
            })
    }

    fn directories(&self) -> impl Iterator<Item = Directory> {
        self.plan.order.iter().map(|&dir| {
            let (b, d) = self.plan.index.dir(dir as usize);
            let row = &self.batches[b].dirs[d];
            Directory {
                name: known(self.plan.name_of_dir[dir as usize]),
                entries: known(self.plan.entry_count[dir as usize]),
                retained_at: row.retained_at,
                traversed: row.traversed,
                suppressed: row.search_suppressed,
            }
        })
    }

    fn inodes(&self) -> impl Iterator<Item = Inode> {
        self.plan
            .inode_rows(&self.batches)
            .map(|(stat, doc, state)| Inode {
                stat: *stat,
                doc: known(doc),
                state,
            })
    }

    fn roots(&self) -> impl Iterator<Item = (u32, &[u8])> {
        self.plan
            .roots
            .iter()
            .map(|&(id, offset)| (id, self.string(offset)))
    }
    fn links(&self) -> impl Iterator<Item = (u32, &[u8])> {
        self.plan
            .links
            .iter()
            .map(|&(id, offset)| (id, self.string(offset)))
    }
    fn specials(&self) -> impl Iterator<Item = (u32, u32)> {
        self.plan.specials.iter().copied()
    }
    fn work_trees(&self) -> impl Iterator<Item = WorkTree<'_>> {
        self.plan
            .work_trees
            .iter()
            .map(|&(dir, offset, common_id, kind)| WorkTree {
                dir,
                path: self.string(offset),
                common_id,
                kind,
            })
    }
    fn documents(&self) -> impl Iterator<Item = Document> {
        self.plan.docs.iter().map(|&((hi, lo), id)| {
            let mut hash = [0; 16];
            hash[..8].copy_from_slice(&hi.to_be_bytes());
            hash[8..].copy_from_slice(&lo.to_be_bytes());
            Document {
                id,
                hash,
                references: None,
            }
        })
    }
    fn doc_row(&self, id: u32) -> Option<usize> {
        self.plan.docs.binary_search_by_key(&id, |row| row.1).ok()
    }
    fn dormant_count(&self) -> usize {
        self.plan.dormant.len()
    }
    fn dormant(&mut self) -> &[(DocId, Hash)] {
        &self.plan.dormant
    }

    fn release(&mut self, finished: Finished) {
        match finished {
            Finished::Names => {
                self.plan.edges = Vec::new();
                self.plan.edge_start = Vec::new();
                self.plan.inode_of_file = Vec::new();
                self.plan.dir_id = Vec::new();
                self.batches.iter_mut().for_each(Batch::drop_structure);
            }
            Finished::Directories => {
                self.plan.entry_count = Vec::new();
                self.plan.name_of_dir = Vec::new();
            }
            Finished::Strings => {
                self.plan.roots = Vec::new();
                self.plan.strings = Vec::new();
                self.plan.links = Vec::new();
                self.plan.specials = Vec::new();
                self.plan.work_trees = Vec::new();
            }
            Finished::Inodes => {
                self.batches = Vec::new();
                self.plan.order = Vec::new();
                self.plan.winner = Vec::new();
                self.plan.state = Vec::new();
                self.plan.doc = Vec::new();
            }
        }
    }
}
