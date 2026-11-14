//! Effective-view checkpoint encoding. Only ids are planned; observations and
//! encoded sections stay in their source view or bounded column buffers.
use std::fs::File;
use std::io;

use crate::checkpoint::{
    self, Directory, Document, Finished, Inode, Name, Source, WorkTree, invalid,
};
use crate::format::NONE;
use crate::{Catalog, DocId, Generation, Hash, InoId, Kind, Target};

struct Plan<'a> {
    view: &'a Catalog,
    dormant: Vec<(DocId, Hash)>,
    order: Vec<InoId>,
    remap: Vec<u32>,
    dir_names: Vec<u32>,
    docs: Vec<DocId>,
    roots: Vec<(InoId, &'a [u8])>,
    work_trees: Vec<InoId>,
    dirs: usize,
}

impl<'a> Plan<'a> {
    fn new(view: &'a Catalog) -> io::Result<Self> {
        let mut roots: Vec<_> = view.roots().collect();
        roots.sort_by(|a, b| a.1.cmp(b.1));
        let mut order: Vec<_> = roots.iter().map(|&(id, _)| id).collect();
        let mut remap = vec![NONE; view.next_inode().0 as usize];
        let mut dir_names = vec![NONE; roots.len()];
        for (new, (old, _)) in roots.iter().enumerate() {
            remap[old.0 as usize] = new as u32;
        }
        let mut files = Vec::new();
        let mut name = 0u32;
        let mut at = 0;
        while at < order.len() {
            for id in view.children(order[at]) {
                if let Target::Inode(child) = view.name(id).target() {
                    if view.is_directory(child) {
                        if remap[child.0 as usize] != NONE {
                            return Err(invalid("compaction directory reached twice"));
                        }
                        remap[child.0 as usize] = order.len() as u32;
                        order.push(child);
                        dir_names.push(name);
                    } else if remap[child.0 as usize] == NONE {
                        // Provisional file indices only mark visited aliases.
                        remap[child.0 as usize] = files.len() as u32;
                        files.push(child);
                    }
                }
                name = name.checked_add(1).ok_or_else(|| invalid("name limit"))?;
            }
            at += 1;
        }
        let dirs = order.len();
        order.extend(files);
        for (new, old) in order.iter().enumerate().skip(dirs) {
            remap[old.0 as usize] = new as u32;
        }
        if order.len() != view.inode_count() as usize || name != view.name_count() {
            return Err(invalid("compaction unreachable rows"));
        }
        let mut docs: Vec<_> = view.docs().map(|(id, _)| id).collect();
        docs.sort_unstable();
        let mut work_trees: Vec<_> = view.work_trees().map(|row| row.dir).collect();
        work_trees.sort_unstable_by_key(|id| remap[id.0 as usize]);
        let plan = Self {
            view,
            dormant: Vec::new(),
            order,
            remap,
            dir_names,
            docs,
            roots,
            work_trees,
            dirs,
        };
        plan.validate()?;
        Ok(plan)
    }

    /// A pinned view can contain a symlink whose overlay deleted its target.
    /// Check all fallible row lookups before the encoder starts the output.
    fn validate(&self) -> io::Result<()> {
        let mut references = vec![0u32; self.docs.len()];
        for &id in &self.order {
            if self.view.kind(id) == Kind::Symlink && self.view.link_target(id).is_none() {
                return Err(invalid("missing link target"));
            }
            if let Some(doc) = self.view.doc(id) {
                let row = self
                    .doc_row(doc)
                    .ok_or_else(|| invalid("compaction missing document"))?;
                references[row] = references[row]
                    .checked_add(1)
                    .ok_or_else(|| invalid("document refcount overflow"))?;
            }
        }
        for &id in &self.work_trees {
            self.view
                .work_tree(id)
                .ok_or_else(|| invalid("missing work tree"))?;
        }
        for (&id, count) in self.docs.iter().zip(references) {
            self.view
                .doc_hash(id)
                .ok_or_else(|| invalid("missing document hash"))?;
            if count == 0 || self.view.doc_references(id) != Some(count) {
                return Err(invalid("compaction document refcounts"));
            }
        }
        Ok(())
    }

    fn child(&self, target: Target) -> u32 {
        match target {
            Target::Inode(id) => self.remap[id.0 as usize],
            Target::Ignored(kind) => kind.ignored_child(),
        }
    }

    fn doc_row(&self, id: DocId) -> Option<usize> {
        if let (Some(first), Some(last)) = (self.docs.first(), self.docs.last())
            && last.0 - first.0 + 1 == self.docs.len() as u32
        {
            return id
                .0
                .checked_sub(first.0)
                .map(|n| n as usize)
                .filter(|&n| n < self.docs.len());
        }
        self.docs.binary_search(&id).ok()
    }
}

pub(crate) fn write(view: &Catalog, out: &File, generation: Generation) -> io::Result<()> {
    checkpoint::write(Plan::new(view)?, out, generation)
}

impl Source for Plan<'_> {
    fn sniffer(&self) -> u32 {
        self.view.sniffer_version()
    }
    fn next_doc(&self) -> u32 {
        self.view.next_doc().0
    }
    fn policy(&self) -> Hash {
        self.view.policy()
    }
    fn names(&self) -> impl Iterator<Item = Name<'_>> {
        self.order[..self.dirs]
            .iter()
            .enumerate()
            .flat_map(move |(parent, &dir)| {
                self.view.children(dir).map(move |id| {
                    let name = self.view.name(id);
                    Name {
                        parent: parent as u32,
                        child: self.child(name.target()),
                        bytes: name.bytes,
                        revealed: self.view.is_revealed(id),
                    }
                })
            })
    }
    fn directories(&self) -> impl Iterator<Item = Directory> {
        self.order[..self.dirs]
            .iter()
            .enumerate()
            .map(|(row, &dir)| Directory {
                name: checkpoint::known(self.dir_names[row]),
                entries: self.view.entry_count(dir).map(u64::from),
                retained_at: self.view.retained_at(dir),
                traversed: self.view.is_traversed(dir),
                suppressed: self.view.is_search_suppressed(dir),
            })
    }
    fn inodes(&self) -> impl Iterator<Item = Inode> {
        self.order.iter().map(|&id| {
            let inode = self.view.inode(id);
            Inode {
                stat: inode.stat,
                doc: inode.doc.map(|id| u64::from(id.0)),
                state: inode.state,
            }
        })
    }
    fn roots(&self) -> impl Iterator<Item = (u32, &[u8])> {
        self.roots
            .iter()
            .map(|&(old, path)| (self.remap[old.0 as usize], path))
    }
    // `links`, `work_trees` and `documents` skip a missing row only because
    // `Plan::validate` has already rejected one on this same pinned view;
    // without it a symlink would be published as a plain file.
    fn links(&self) -> impl Iterator<Item = (u32, &[u8])> {
        self.order
            .iter()
            .enumerate()
            .filter(|&(_, &old)| self.view.kind(old) == Kind::Symlink)
            .filter_map(|(new, &old)| {
                self.view
                    .link_target(old)
                    .map(|target| (new as u32, target))
            })
    }

    fn specials(&self) -> impl Iterator<Item = (u32, u32)> {
        self.order
            .iter()
            .enumerate()
            .filter_map(|(new, &old)| match self.view.kind(old) {
                Kind::Dir | Kind::File | Kind::Symlink => None,
                kind => Some((new as u32, kind as u32)),
            })
    }
    fn work_trees(&self) -> impl Iterator<Item = WorkTree<'_>> {
        self.work_trees.iter().filter_map(|&old| {
            self.view.work_tree(old).map(|row| WorkTree {
                dir: self.remap[old.0 as usize],
                path: row.common_dir,
                common_id: row.common_id,
                kind: row.kind as u8,
            })
        })
    }
    fn documents(&self) -> impl Iterator<Item = Document> {
        self.docs.iter().filter_map(|&id| {
            self.view.doc_hash(id).map(|hash| Document {
                id: id.0,
                hash,
                references: self.view.doc_references(id),
            })
        })
    }
    fn doc_row(&self, id: u32) -> Option<usize> {
        self.doc_row(DocId(id))
    }
    fn dormant_count(&self) -> usize {
        self.view.dormant_docs().count()
    }
    fn dormant(&mut self) -> &[(DocId, Hash)] {
        self.dormant = self.view.dormant_docs().collect();
        self.dormant.sort_unstable_by_key(|row| row.0);
        &self.dormant
    }
    fn release(&mut self, finished: Finished) {
        match finished {
            Finished::Names => {}
            Finished::Directories => self.dir_names = Vec::new(),
            Finished::Strings => {
                self.remap = Vec::new();
                self.roots = Vec::new();
                self.work_trees = Vec::new();
            }
            Finished::Inodes => self.order = Vec::new(),
        }
    }
}
