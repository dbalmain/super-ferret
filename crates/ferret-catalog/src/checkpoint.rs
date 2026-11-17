//! One snapshot layout and encoder. Sources lend ordered logical rows and
//! release their backing storage at section boundaries; encoded columns use
//! bounded buffers throughout. Build owns walk batches, compact borrows a view.

use std::collections::HashSet;
use std::fs::File;
use std::io::{self, Write};

use intpack::column::{self, BlockSizer};

use crate::batch::Stat;
use crate::format::{
    self, At, COLUMNS, Coding, Column, ColumnWriter, Descriptor, Head, NONE, Output, Range,
    SECTIONS, Section,
};
use crate::names::{self, NameBytes, RowNames};
use crate::{ContentState, DocId, Generation, Hash};

pub(crate) struct Name<'a> {
    pub parent: u32,
    pub child: u32,
    pub bytes: NameBytes<'a>,
    pub revealed: bool,
}

pub(crate) struct Directory {
    pub name: Option<u64>,
    pub entries: Option<u64>,
    pub retained_at: Option<u64>,
    pub traversed: bool,
    pub suppressed: bool,
}

pub(crate) struct Inode {
    pub stat: Stat,
    pub doc: Option<u64>,
    pub state: ContentState,
}

pub(crate) struct WorkTree<'a> {
    pub dir: u32,
    pub path: &'a [u8],
    pub common_id: (u64, u64),
    pub kind: u8,
}

pub(crate) struct Document {
    pub id: u32,
    pub hash: Hash,
    /// Writer-only check against the references counted from inode rows.
    pub references: Option<u32>,
}

/// The last section that needs a source's backing structures. All iterators
/// are dropped before release, so an owning source can free whole columns.
pub(crate) enum Finished {
    Names,
    Directories,
    Strings,
    Inodes,
}

/// Validated logical rows, repeatable until their section is released.
/// Each iterator must yield the same ordered sequence on every call: sizing
/// and writing revisit names, directories, inodes and documents. Releases may
/// discard only rows no subsequent writer operation needs.
///
/// `doc_row`, the dormant count/materialization pair and Document::references
/// serve the writer rather than describe another encoded row sequence.
pub(crate) trait Source {
    fn sniffer(&self) -> u32;
    fn next_doc(&self) -> u32;
    fn policy(&self) -> Hash;
    fn names(&self) -> impl Iterator<Item = Name<'_>>;
    fn directories(&self) -> impl Iterator<Item = Directory>;
    fn inodes(&self) -> impl Iterator<Item = Inode>;
    fn roots(&self) -> impl Iterator<Item = (u32, &[u8])>;
    fn links(&self) -> impl Iterator<Item = (u32, &[u8])>;
    fn specials(&self) -> impl Iterator<Item = (u32, u32)>;
    fn work_trees(&self) -> impl Iterator<Item = WorkTree<'_>>;
    fn documents(&self) -> impl Iterator<Item = Document>;
    fn doc_row(&self, id: u32) -> Option<usize>;
    fn dormant_count(&self) -> usize;
    fn dormant(&mut self) -> &[(DocId, Hash)];
    fn release(&mut self, finished: Finished);
}

pub(crate) fn invalid(label: &'static str) -> io::Error {
    io::Error::other(crate::DecodeError::Corrupt(label))
}

pub(crate) fn known(id: u32) -> Option<u64> {
    (id != NONE).then_some(u64::from(id))
}

pub(crate) fn write(mut source: impl Source, out: &File, generation: Generation) -> io::Result<()> {
    let (head, dicts, table) = head(&source, generation)?;
    let file = Output::start(out, &head, dicts)?;
    write_names(&source, &file, table)?;
    source.release(Finished::Names);
    write_dirs(&source, &file)?;
    source.release(Finished::Directories);
    write_strings(&source, &file)?;
    source.release(Finished::Strings);
    let references = write_inodes(&source, &file)?;
    source.release(Finished::Inodes);
    write_docs(&source, &file, references)?;
    let mut policy = file.section(Section::Policy);
    policy.write_all(&source.policy())?;
    policy.finish()?;
    crate::dormant::write(source.dormant(), &file)?;
    format::seal(out)
}

fn head(
    source: &impl Source,
    generation: Generation,
) -> io::Result<(Head, [Vec<u64>; COLUMNS.len()], Vec<u8>)> {
    let mut sizes = Sizes::default();
    let mut inodes: u64 = 0;
    for inode in source.inodes() {
        inodes += 1;
        for column in STAT_COLUMNS {
            sizes.value(column, Some(stat_field(column, &inode.stat)));
        }
        sizes.value(Column::Doc, inode.doc);
    }
    let mut names = 0;
    let mut rows = RowNames::default();
    for name in source.names() {
        names += 1;
        sizes.value(Column::NameParent, Some(u64::from(name.parent)));
        sizes.value(Column::NameChild, Some(u64::from(name.child)));
        if !rows.push(name.bytes) {
            return Err(invalid("name table limit"));
        }
        sizes.lens[Section::Revealed as usize] += u64::from(name.revealed) * 4;
    }
    // The table sorts the names, so it is built whole before the file is
    // started, which needs its length.
    let table = names::write(rows).ok_or_else(|| invalid("name table limit"))?;
    sizes.lens[Section::NameTable as usize] = table.len() as u64;
    // Full builds have always framed DirName over all possible name ids.
    // Retaining that frame keeps their snapshots byte-identical.
    sizes.ranges[Column::DirName as usize] = Range((names > 0).then(|| (0, names - 1)));
    let mut dirs: u64 = 0;
    let mut independent = false;
    for dir in source.directories() {
        dirs += 1;
        sizes.value(Column::Entries, dir.entries);
        sizes.value(Column::RetainedAt, dir.retained_at);
        independent |= dir.suppressed != dir.traversed;
    }
    sizes.lens[Section::Traversed as usize] = dirs.div_ceil(8) * if independent { 2 } else { 1 };
    for (_, path) in source.roots() {
        sizes.lens[Section::Roots as usize] += 8;
        sizes.lens[Section::Strings as usize] += path.len() as u64 + 1;
    }
    for (_, target) in source.links() {
        sizes.lens[Section::Links as usize] += 8;
        sizes.lens[Section::Strings as usize] += target.len() as u64 + 1;
    }
    sizes.lens[Section::Specials as usize] = source.specials().count() as u64 * 8;
    for tree in source.work_trees() {
        sizes.lens[Section::WorkTrees as usize] += 32;
        sizes.lens[Section::Strings as usize] += tree.path.len() as u64 + 1;
    }
    if sizes.lens[Section::Strings as usize] > u64::from(u32::MAX) {
        return Err(invalid("strings limit"));
    }
    let mut docs = 0;
    for doc in source.documents() {
        sizes.ranges[Column::DocId as usize].add(u64::from(doc.id) - docs);
        docs += 1;
    }
    sizes.lens[Section::States as usize] = inodes.div_ceil(4);
    sizes.lens[Section::Docs as usize] = docs * 16;
    sizes.lens[Section::DocRefs as usize] = docs * 4;
    sizes.lens[Section::Policy as usize] = 16;
    sizes.lens[Section::Dormant as usize] = source.dormant_count() as u64 * 20;
    let lens = sizes.lens;
    let (columns, dicts) = sizes.descriptors();
    let count = |n| u32::try_from(n).map_err(|_| invalid("row limit"));
    Ok((
        Head {
            generation,
            sniffer: source.sniffer(),
            next_doc: source.next_doc(),
            dirs: count(dirs)?,
            inodes: count(inodes)?,
            names: count(names)?,
            docs: count(docs)?,
            columns,
            lens,
        },
        dicts,
        table,
    ))
}

fn write_names(source: &impl Source, out: &Output, table: Vec<u8>) -> io::Result<()> {
    let (mut parents, mut children) = (
        out.column(Column::NameParent)?,
        out.column(Column::NameChild)?,
    );
    let mut revealed = out.section(Section::Revealed);
    for (id, name) in source.names().enumerate() {
        parents.value(u64::from(name.parent))?;
        children.value(u64::from(name.child))?;
        if name.revealed {
            format::put_u32(&mut revealed, id as u32)?;
        }
    }
    parents.finish()?;
    children.finish()?;
    let mut section = out.section(Section::NameTable);
    section.write_all(&table)?;
    drop(table);
    section.finish()?;
    revealed.finish()?;
    Ok(())
}

fn write_dirs(source: &impl Source, out: &Output) -> io::Result<()> {
    let (mut names, mut entries, mut retained) = (
        out.column(Column::DirName)?,
        out.column(Column::Entries)?,
        out.column(Column::RetainedAt)?,
    );
    let (mut traversed, mut bits) = (out.section(Section::Traversed), column::Writer::new(1));
    let mut dirs: u64 = 0;
    for dir in source.directories() {
        dirs += 1;
        names.nullable(dir.name)?;
        entries.nullable(dir.entries)?;
        retained.nullable(dir.retained_at)?;
        bits.push(&mut traversed, u64::from(dir.traversed))?;
    }
    names.finish()?;
    entries.finish()?;
    retained.finish()?;
    bits.finish_unpadded(&mut traversed)?;
    let (start, end) = out.layout.range(Section::Traversed);
    if (end - start) as u64 > dirs.div_ceil(8) {
        let mut bits = column::Writer::new(1);
        for dir in source.directories() {
            bits.push(&mut traversed, u64::from(dir.suppressed))?;
        }
        bits.finish_unpadded(&mut traversed)?;
    }
    traversed.finish()?;
    Ok(())
}

fn write_strings(source: &impl Source, out: &Output) -> io::Result<()> {
    let mut strings = out.section(Section::Strings);
    let mut offset = 0;
    write_paths(
        source.roots(),
        Section::Roots,
        out,
        &mut strings,
        &mut offset,
    )?;
    write_paths(
        source.links(),
        Section::Links,
        out,
        &mut strings,
        &mut offset,
    )?;
    let mut specials = out.section(Section::Specials);
    for (id, kind) in source.specials() {
        format::put_pair(&mut specials, id, kind)?;
    }
    specials.finish()?;
    let mut trees = out.section(Section::WorkTrees);
    for tree in source.work_trees() {
        format::put_work_tree(&mut trees, tree.dir, offset, tree.common_id, tree.kind)?;
        strings.write_all(tree.path)?;
        strings.write_all(&[0])?;
        offset += tree.path.len() as u32 + 1;
    }
    trees.finish()?;
    strings.finish()?;
    Ok(())
}

fn write_paths<'a>(
    rows: impl Iterator<Item = (u32, &'a [u8])>,
    section: Section,
    out: &Output,
    strings: &mut At<'_>,
    offset: &mut u32,
) -> io::Result<()> {
    let mut table = out.section(section);
    for (id, bytes) in rows {
        format::put_pair(&mut table, id, *offset)?;
        strings.write_all(bytes)?;
        strings.write_all(&[0])?;
        *offset += bytes.len() as u32 + 1;
    }
    table.finish()?;
    Ok(())
}

fn write_inodes(source: &impl Source, out: &Output) -> io::Result<Vec<u32>> {
    let mut stat_columns = StatColumns::start(out)?;
    let (mut doc, mut states, mut bits) = (
        out.column(Column::Doc)?,
        out.section(Section::States),
        column::Writer::new(2),
    );
    let mut references = vec![0u32; out.layout.docs];
    for inode in source.inodes() {
        if let Some(id) = inode.doc {
            let row = source
                .doc_row(id as u32)
                .ok_or_else(|| invalid("missing document"))?;
            references[row] = references[row]
                .checked_add(1)
                .ok_or_else(|| invalid("document refcount overflow"))?;
        }
        stat_columns.row(&inode.stat, &out.dicts)?;
        doc.nullable(inode.doc)?;
        bits.push(&mut states, inode.state as u64)?;
    }
    stat_columns.finish()?;
    doc.finish()?;
    bits.finish_unpadded(&mut states)?;
    states.finish()?;
    Ok(references)
}

fn write_docs(source: &impl Source, out: &Output, references: Vec<u32>) -> io::Result<()> {
    let mut ids = out.column(Column::DocId)?;
    let mut hashes = out.hashes();
    let mut refs = out.section(Section::DocRefs);
    for (doc, count) in source.documents().zip(references) {
        if count == 0 || doc.references.is_some_and(|expected| expected != count) {
            return Err(invalid("document refcounts"));
        }
        ids.value(u64::from(doc.id))?;
        hashes.write_all(&doc.hash)?;
        format::put_u32(&mut refs, count)?;
    }
    ids.finish()?;
    hashes.finish()?;
    refs.finish()?;
    Ok(())
}

#[derive(Default)]
struct Sizes {
    ranges: [Range; COLUMNS.len()],
    sets: [HashSet<u64>; COLUMNS.len()],
    last: [Option<u64>; COLUMNS.len()],
    blocks: [BlockSizer; COLUMNS.len()],
    lens: [u64; SECTIONS.len()],
}

impl Sizes {
    fn value(&mut self, column: Column, value: Option<u64>) {
        let c = column as usize;
        match column.coding() {
            Coding::Dictionary => {
                debug_assert!(value.is_some(), "dictionary rows cannot be null");
                if let Some(value) = value
                    && self.last[c] != Some(value)
                {
                    self.sets[c].insert(value);
                    self.last[c] = Some(value);
                }
            }
            Coding::Blocked | Coding::NullableBlocked => {
                debug_assert!(value.is_some() || column.coding() == Coding::NullableBlocked);
                match value {
                    Some(value) => self.blocks[c].push(value),
                    None => self.blocks[c].push_null(),
                }
            }
            Coding::Nullable | Coding::Sequence => {
                debug_assert!(false, "range and sequence frames are sized directly");
            }
        }
    }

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

/// The inode stat columns, filled a row at a time. A column of width 0 holds
/// nothing per row, so it is only started and finished.
struct StatColumns<'f> {
    live: Vec<(Column, ColumnWriter<'f>)>,
    idle: Vec<ColumnWriter<'f>>,
}

impl<'f> StatColumns<'f> {
    fn start(out: &Output<'f>) -> io::Result<Self> {
        let (mut live, mut idle) = (Vec::new(), Vec::new());
        for field in STAT_COLUMNS {
            let column = out.column(field)?;
            if field.coding().is_blocked() || out.layout.columns[field as usize].desc.width > 0 {
                live.push((field, column));
            } else {
                idle.push(column);
            }
        }
        Ok(Self { live, idle })
    }

    /// One inode's row, a dictionary column storing the value's index in
    /// `dicts`.
    fn row(&mut self, stat: &Stat, dicts: &[Vec<u64>; COLUMNS.len()]) -> io::Result<()> {
        for (field, column) in &mut self.live {
            let value = stat_field(*field, stat);
            match field.coding() {
                Coding::Dictionary => {
                    let dict = &dicts[*field as usize];
                    column.index(dict.partition_point(|&known| known < value))?;
                }
                _ => column.value(value)?,
            }
        }
        Ok(())
    }

    fn finish(self) -> io::Result<()> {
        for (_, column) in self.live {
            column.finish()?;
        }
        for column in self.idle {
            column.finish()?;
        }
        Ok(())
    }
}

/// The inode columns read straight from a [`Stat`]: all but the `DocId`.
pub(crate) const STAT_COLUMNS: [Column; 10] = [
    Column::Dev,
    Column::Ino,
    Column::Size,
    Column::Mtime,
    Column::MtimeNs,
    Column::Ctime,
    Column::CtimeNs,
    Column::Mode,
    Column::Owner,
    Column::Nlink,
];

/// One of [`STAT_COLUMNS`]' values, as the column stores it; the reader's
/// accessors invert it.
pub(crate) fn stat_field(column: Column, stat: &Stat) -> u64 {
    match column {
        Column::Dev => stat.dev,
        Column::Ino => stat.ino,
        Column::Size => stat.size,
        Column::Mtime => format::order(stat.mtime_sec),
        Column::MtimeNs => u64::from(stat.mtime_nsec),
        Column::Ctime => format::order(stat.ctime_sec),
        Column::CtimeNs => u64::from(stat.ctime_nsec),
        Column::Mode => u64::from(stat.mode),
        Column::Owner => u64::from(stat.uid) << 32 | u64::from(stat.gid),
        Column::Nlink => stat.nlink,
        _ => unreachable!("{column:?} is not a stat column"),
    }
}
