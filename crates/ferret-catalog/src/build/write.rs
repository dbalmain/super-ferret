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
    mut plan: Plan,
    batches: Vec<Batch>,
    out: &File,
    generation: Generation,
    policy: Hash,
) -> io::Result<()> {
    plan.batches = batches;
    plan.policy = policy;
    checkpoint::write(plan, out, generation)
}

impl Plan {
    fn string(&self, offset: u32) -> &[u8] {
        self.strings[offset as usize..]
            .split(|&b| b == 0)
            .next()
            .unwrap_or_default()
    }
}

impl Source for Plan {
    fn sniffer(&self) -> u32 {
        self.sniffer
    }
    fn next_doc(&self) -> u32 {
        self.next_doc
    }
    fn policy(&self) -> Hash {
        self.policy
    }

    fn names(&self) -> impl Iterator<Item = Name<'_>> {
        self.order
            .iter()
            .enumerate()
            .flat_map(move |(parent, &dir)| {
                self.children(dir).iter().map(move |&entry| Name {
                    parent: parent as u32,
                    child: self.child(&self.batches, entry),
                    bytes: self.name(&self.batches, entry),
                    revealed: self.revealed(&self.batches, entry)
                        && self.child(&self.batches, entry) != crate::Kind::Dir.ignored_child(),
                })
            })
    }

    fn directories(&self) -> impl Iterator<Item = Directory> {
        self.order.iter().map(|&dir| {
            let (b, d) = self.index.dir(dir as usize);
            let row = &self.batches[b].dirs[d];
            Directory {
                name: known(self.name_of_dir[dir as usize]),
                entries: known(self.entry_count[dir as usize]),
                retained_at: row.retained_at,
                traversed: row.traversed,
                suppressed: row.search_suppressed,
            }
        })
    }

    fn inodes(&self) -> impl Iterator<Item = Inode> {
        self.inode_rows(&self.batches)
            .map(|(stat, doc, state)| Inode {
                stat: *stat,
                doc: known(doc),
                state,
            })
    }

    fn roots(&self) -> impl Iterator<Item = (u32, &[u8])> {
        self.roots
            .iter()
            .map(|&(id, offset)| (id, self.string(offset)))
    }
    fn links(&self) -> impl Iterator<Item = (u32, &[u8])> {
        self.links
            .iter()
            .map(|&(id, offset)| (id, self.string(offset)))
    }
    fn specials(&self) -> impl Iterator<Item = (u32, u32)> {
        self.specials.iter().copied()
    }
    fn work_trees(&self) -> impl Iterator<Item = WorkTree<'_>> {
        self.work_trees
            .iter()
            .map(|&(dir, offset, common_id, kind)| WorkTree {
                dir,
                path: self.string(offset),
                common_id,
                kind,
            })
    }
    fn documents(&self) -> impl Iterator<Item = Document> {
        self.docs.iter().map(|&((hi, lo), id)| {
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
        self.docs.binary_search_by_key(&id, |row| row.1).ok()
    }
    fn dormant_count(&self) -> usize {
        self.dormant.len()
    }
    fn dormant(&mut self) -> &[(DocId, Hash)] {
        &self.dormant
    }

    fn release(&mut self, finished: Finished) {
        match finished {
            Finished::Names => {
                self.edges = Vec::new();
                self.edge_start = Vec::new();
                self.inode_of_file = Vec::new();
                self.dir_id = Vec::new();
                self.batches.iter_mut().for_each(Batch::drop_structure);
            }
            Finished::Directories => {
                self.entry_count = Vec::new();
                self.name_of_dir = Vec::new();
            }
            Finished::Strings => {
                self.roots = Vec::new();
                self.strings = Vec::new();
                self.links = Vec::new();
                self.specials = Vec::new();
                self.work_trees = Vec::new();
            }
            Finished::Inodes => {
                self.batches = Vec::new();
                self.order = Vec::new();
                self.winner = Vec::new();
                self.state = Vec::new();
                self.doc = Vec::new();
            }
        }
    }
}
