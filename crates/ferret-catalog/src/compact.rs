//! Effective-view checkpoint encoding. Only ids are planned; observations and
//! encoded sections stay in their source view or bounded column buffers.
use std::collections::HashSet;
use std::fs::File;
use std::io::{self, Write};

use crate::build::{STAT_COLUMNS, StatColumns, stat_field};
use crate::format::{
    self, At, Bits, COLUMNS, Coding, Column, Descriptor, Head, NONE, Output, Range, SECTIONS,
    Section,
};
use crate::packed::BlockSizer;
use crate::{Catalog, DocId, Generation, InoId, Kind, Target};

struct Plan {
    order: Vec<InoId>,
    remap: Vec<u32>,
    dir_names: Vec<u32>,
    docs: Vec<DocId>,
    refs: Vec<u32>,
    roots: Vec<InoId>,
    work_trees: Vec<InoId>,
    dirs: usize,
}

fn invalid(label: &'static str) -> io::Error {
    io::Error::other(crate::DecodeError::Corrupt(label))
}

impl Plan {
    fn new(view: &Catalog) -> io::Result<Self> {
        let mut roots: Vec<_> = view.roots().collect();
        roots.sort_by(|a, b| a.1.cmp(b.1));
        let roots: Vec<_> = roots.into_iter().map(|(id, _)| id).collect();
        let mut order = roots.clone();
        let mut remap = vec![NONE; view.next_inode().0 as usize];
        let mut dir_names = vec![NONE; roots.len()];
        for (new, old) in roots.iter().enumerate() {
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
        let refs = vec![0; docs.len()];
        let mut work_trees: Vec<_> = view.work_trees().map(|row| row.dir).collect();
        work_trees.sort_unstable_by_key(|id| remap[id.0 as usize]);
        Ok(Self {
            order,
            remap,
            dir_names,
            docs,
            refs,
            roots,
            work_trees,
            dirs,
        })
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

    fn head(
        &mut self,
        view: &Catalog,
        generation: Generation,
    ) -> io::Result<(Head, [Vec<u64>; COLUMNS.len()])> {
        let mut sizes = Sizes::default();
        self.size_inodes(view, &mut sizes)?;
        self.size_names(view, &mut sizes)?;
        self.size_sections(view, &mut sizes)?;
        let lens = sizes.lens;
        let (columns, dicts) = sizes.descriptors();
        Ok((
            Head {
                generation,
                sniffer: view.sniffer_version(),
                next_doc: view.next_doc().0,
                dirs: self.dirs as u32,
                inodes: self.order.len() as u32,
                names: view.name_count(),
                docs: self.docs.len() as u32,
                columns,
                lens,
            },
            dicts,
        ))
    }

    /// Sizes each inode's stat and document columns and its link or special
    /// row, counting its document's references as it goes.
    fn size_inodes(&mut self, view: &Catalog, sizes: &mut Sizes) -> io::Result<()> {
        for &id in &self.order {
            let inode = view.inode(id);
            for column in STAT_COLUMNS {
                let c = column as usize;
                let value = stat_field(column, &inode.stat);
                match column.coding() {
                    Coding::Dictionary => {
                        if sizes.last[c] != Some(value) {
                            sizes.sets[c].insert(value);
                            sizes.last[c] = Some(value);
                        }
                    }
                    _ => sizes.blocks[c].push(value),
                }
            }
            match inode.doc {
                Some(doc) => {
                    sizes.blocks[Column::Doc as usize].push(u64::from(doc.0));
                    let row = self
                        .doc_row(doc)
                        .ok_or_else(|| invalid("compaction missing document"))?;
                    self.refs[row] = self.refs[row]
                        .checked_add(1)
                        .ok_or_else(|| invalid("document refcount overflow"))?;
                }
                None => sizes.blocks[Column::Doc as usize].push_null(),
            }
            match view.kind(id) {
                Kind::Symlink => {
                    sizes.lens[Section::Links as usize] += 8;
                    sizes.lens[Section::Strings as usize] += view
                        .link_target(id)
                        .ok_or_else(|| invalid("missing link target"))?
                        .len() as u64
                        + 1;
                }
                Kind::Dir | Kind::File => {}
                _ => sizes.lens[Section::Specials as usize] += 8,
            }
        }
        for (&id, &count) in self.docs.iter().zip(&self.refs) {
            if count == 0 || view.doc_references(id) != Some(count) {
                return Err(invalid("compaction document refcounts"));
            }
        }
        Ok(())
    }

    /// Sizes each directory's columns and the names under it.
    fn size_names(&self, view: &Catalog, sizes: &mut Sizes) -> io::Result<()> {
        // Match the full builder's frame over all possible name ids.
        let names = view.name_count();
        sizes.ranges[Column::DirName as usize] =
            Range((names > 0).then(|| (0, u64::from(names) - 1)));
        let mut offset = 0;
        for (parent, &dir) in self.order[..self.dirs].iter().enumerate() {
            for (column, value) in [
                (Column::Entries, view.entry_count(dir).map(u64::from)),
                (Column::RetainedAt, view.retained_at(dir)),
            ] {
                match value {
                    Some(n) => sizes.blocks[column as usize].push(n),
                    None => sizes.blocks[column as usize].push_null(),
                }
            }
            for id in view.children(dir) {
                let name = view.name(id);
                if view.is_revealed(id) {
                    sizes.lens[Section::Revealed as usize] += 4;
                }
                sizes.blocks[Column::NameParent as usize].push(parent as u64);
                sizes.blocks[Column::NameChild as usize].push(u64::from(self.child(name.target())));
                sizes.blocks[Column::NameOffset as usize].push(offset);
                offset += name.bytes.len() as u64 + 1;
            }
        }
        if offset > u64::from(u32::MAX) {
            return Err(invalid("compaction name heap limit"));
        }
        sizes.lens[Section::NameHeap as usize] = offset;
        Ok(())
    }

    /// Sizes the document ids, the strings and the sections whose rows are
    /// fixed.
    fn size_sections(&self, view: &Catalog, sizes: &mut Sizes) -> io::Result<()> {
        for (row, &id) in self.docs.iter().enumerate() {
            sizes.ranges[Column::DocId as usize].add(u64::from(id.0) - row as u64);
        }
        for (_, path) in view.roots() {
            sizes.lens[Section::Strings as usize] += path.len() as u64 + 1;
        }
        for tree in view.work_trees() {
            sizes.lens[Section::Strings as usize] += tree.common_dir.len() as u64 + 1;
        }
        if sizes.lens[Section::Strings as usize] > u64::from(u32::MAX) {
            return Err(invalid("compaction strings limit"));
        }
        sizes.lens[Section::Roots as usize] = self.roots.len() as u64 * 8;
        sizes.lens[Section::WorkTrees as usize] = self.work_trees.len() as u64 * 32;
        let independent_suppression = self.order[..self.dirs]
            .iter()
            .any(|&dir| view.is_search_suppressed(dir) != view.is_traversed(dir));
        sizes.lens[Section::Traversed as usize] =
            self.dirs.div_ceil(8) as u64 * if independent_suppression { 2 } else { 1 };
        sizes.lens[Section::States as usize] = self.order.len().div_ceil(4) as u64;
        sizes.lens[Section::Docs as usize] = self.docs.len() as u64 * 16;
        sizes.lens[Section::DocRefs as usize] = self.docs.len() as u64 * 4;
        sizes.lens[Section::Policy as usize] = 16;
        sizes.lens[Section::Dormant as usize] = view.dormant_docs().count() as u64 * 20;
        Ok(())
    }
}

pub(crate) fn write(view: &Catalog, out: &File, generation: Generation) -> io::Result<()> {
    let mut plan = Plan::new(view)?;
    let (head, dicts) = plan.head(view, generation)?;
    let file = Output::start(out, &head, dicts)?;
    plan.write_names(view, &file)?;
    plan.write_dirs(view, &file, head.lens[Section::Traversed as usize])?;
    plan.dir_names = Vec::new();
    plan.write_strings(view, &file)?;
    plan.remap = Vec::new();
    plan.write_inodes(view, &file)?;
    plan.order = Vec::new();
    plan.write_docs(view, &file)?;
    let mut policy = file.section(Section::Policy);
    policy.write_all(&view.policy())?;
    policy.finish()?;
    let mut dormant: Vec<_> = view.dormant_docs().collect();
    dormant.sort_unstable_by_key(|row| row.0);
    crate::dormant::write(&dormant, &file)?;
    format::seal(out)
}

impl Plan {
    /// The name rows, in directory order, with the name heap and the
    /// revealed list.
    fn write_names(&self, view: &Catalog, out: &Output) -> io::Result<()> {
        let (mut parents, mut children, mut offsets) = (
            out.column(Column::NameParent)?,
            out.column(Column::NameChild)?,
            out.column(Column::NameOffset)?,
        );
        let mut heap = out.section(Section::NameHeap);
        // Names are renumbered in this order, so the new ids rise.
        let mut revealed = out.section(Section::Revealed);
        let mut new_name = 0u32;
        let mut offset = 0;
        for (parent, &dir) in self.order[..self.dirs].iter().enumerate() {
            for id in view.children(dir) {
                let name = view.name(id);
                if view.is_revealed(id) {
                    format::put_u32(&mut revealed, new_name)?;
                }
                new_name += 1;
                parents.value(parent as u64)?;
                children.value(u64::from(self.child(name.target())))?;
                offsets.value(offset)?;
                heap.write_all(name.bytes)?;
                heap.write_all(&[0])?;
                offset += name.bytes.len() as u64 + 1;
            }
        }
        parents.finish()?;
        children.finish()?;
        offsets.finish()?;
        heap.finish()?;
        revealed.finish()?;
        Ok(())
    }

    /// The directory columns and the traversed (and search-suppressed) bits.
    fn write_dirs(&self, view: &Catalog, out: &Output, traversed_len: u64) -> io::Result<()> {
        let (mut names, mut entries, mut retained) = (
            out.column(Column::DirName)?,
            out.column(Column::Entries)?,
            out.column(Column::RetainedAt)?,
        );
        let (mut traversed, mut bits) = (out.section(Section::Traversed), Bits::new(1));
        for (row, &dir) in self.order[..self.dirs].iter().enumerate() {
            names.nullable(
                (self.dir_names[row] != NONE).then_some(u64::from(self.dir_names[row])),
            )?;
            entries.nullable(view.entry_count(dir).map(u64::from))?;
            retained.nullable(view.retained_at(dir))?;
            bits.push(&mut traversed, u8::from(view.is_traversed(dir)))?;
        }
        names.finish()?;
        entries.finish()?;
        retained.finish()?;
        bits.finish(&mut traversed)?;
        if traversed_len > self.dirs.div_ceil(8) as u64 {
            let mut suppressed = Bits::new(1);
            for &dir in &self.order[..self.dirs] {
                suppressed.push(&mut traversed, u8::from(view.is_search_suppressed(dir)))?;
            }
            suppressed.finish(&mut traversed)?;
        }
        traversed.finish()?;
        Ok(())
    }

    /// Roots, symlink targets, specials and work trees, which share the
    /// strings section.
    fn write_strings(&self, view: &Catalog, out: &Output) -> io::Result<()> {
        let (mut roots, mut links, mut specials, mut trees, mut strings) = (
            out.section(Section::Roots),
            out.section(Section::Links),
            out.section(Section::Specials),
            out.section(Section::WorkTrees),
            out.section(Section::Strings),
        );
        let mut offset = 0u32;
        let root_paths: std::collections::BTreeMap<_, _> = view.roots().collect();
        for &old in &self.roots {
            let path = root_paths
                .get(&old)
                .ok_or_else(|| invalid("missing root"))?;
            format::put_pair(&mut roots, self.remap[old.0 as usize], offset)?;
            strings.write_all(path)?;
            strings.write_all(&[0])?;
            offset += path.len() as u32 + 1;
        }
        for (new, &old) in self.order.iter().enumerate() {
            match view.kind(old) {
                Kind::Symlink => {
                    let target = view
                        .link_target(old)
                        .ok_or_else(|| invalid("missing link target"))?;
                    format::put_pair(&mut links, new as u32, offset)?;
                    strings.write_all(target)?;
                    strings.write_all(&[0])?;
                    offset += target.len() as u32 + 1;
                }
                Kind::Dir | Kind::File => {}
                kind => format::put_pair(&mut specials, new as u32, kind as u32)?,
            }
        }
        for &old in &self.work_trees {
            let row = view
                .work_tree(old)
                .ok_or_else(|| invalid("missing work tree"))?;
            format::put_work_tree(
                &mut trees,
                self.remap[old.0 as usize],
                offset,
                row.common_id,
                row.kind as u8,
            )?;
            strings.write_all(row.common_dir)?;
            strings.write_all(&[0])?;
            offset += row.common_dir.len() as u32 + 1;
        }
        roots.finish()?;
        links.finish()?;
        specials.finish()?;
        trees.finish()?;
        strings.finish()?;
        Ok(())
    }

    /// The inode stat columns, document bindings and states.
    fn write_inodes(&self, view: &Catalog, out: &Output) -> io::Result<()> {
        let mut stat_columns = StatColumns::start(out)?;
        let (mut doc, mut states, mut bits) = (
            out.column(Column::Doc)?,
            out.section(Section::States),
            Bits::new(2),
        );
        for &old in &self.order {
            let inode = view.inode(old);
            stat_columns.row(&inode.stat, &out.dicts)?;
            doc.nullable(inode.doc.map(|id| u64::from(id.0)))?;
            bits.push(&mut states, inode.state as u8)?;
        }
        stat_columns.finish()?;
        doc.finish()?;
        bits.finish(&mut states)?;
        states.finish()?;
        Ok(())
    }

    /// Document ids, hashes and reference counts.
    fn write_docs(&self, view: &Catalog, out: &Output) -> io::Result<()> {
        let mut ids = out.column(Column::DocId)?;
        let mut hashes = At::new(
            out.file,
            (out.layout.range(Section::Docs).0 + out.layout.hashes) as u64,
        );
        let mut refs = out.section(Section::DocRefs);
        for (&id, &count) in self.docs.iter().zip(&self.refs) {
            ids.value(u64::from(id.0))?;
            hashes.write_all(
                &view
                    .doc_hash(id)
                    .ok_or_else(|| invalid("missing document hash"))?,
            )?;
            format::put_u32(&mut refs, count)?;
        }
        ids.finish()?;
        hashes.finish()?;
        refs.finish()?;
        Ok(())
    }
}

/// What compaction learns of each column and section while it plans them.
#[derive(Default)]
struct Sizes {
    ranges: [Range; COLUMNS.len()],
    sets: [HashSet<u64>; COLUMNS.len()],
    /// Each dictionary column's last value, so a run adds to its set once.
    last: [Option<u64>; COLUMNS.len()],
    blocks: [BlockSizer; COLUMNS.len()],
    lens: [u64; SECTIONS.len()],
}

impl Sizes {
    /// Each column's descriptor, and the sorted dictionary of each
    /// dictionary column.
    fn descriptors(mut self) -> ([Descriptor; COLUMNS.len()], [Vec<u64>; COLUMNS.len()]) {
        let mut dicts: [Vec<u64>; COLUMNS.len()] = Default::default();
        let columns = COLUMNS.map(|column| {
            let c = column as usize;
            match column.coding() {
                Coding::Dictionary => {
                    dicts[c] = std::mem::take(&mut self.sets[c]).into_iter().collect();
                    dicts[c].sort_unstable();
                    Descriptor::dictionary(dicts[c].len() as u32)
                }
                Coding::Nullable => Descriptor::nullable(self.ranges[c]),
                Coding::Sequence => Descriptor::frame(self.ranges[c]),
                _ => Descriptor::blocked(std::mem::take(&mut self.blocks[c]).finish()),
            }
        });
        (columns, dicts)
    }
}
