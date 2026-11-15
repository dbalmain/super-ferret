//! [`Tree`]: the namespace a walk reads, with only the stored inode
//! [`Fields`] its expression tests.

use std::ops::{BitOr, BitOrAssign};

use super::*;

/// Stored inode fields a [`Tree`] holds beyond its namespace. Each is its
/// own section on disk, so a walk that tests one field reads only that one.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Fields(u16);

impl Fields {
    pub const NONE: Self = Self(0);
    /// `(dev, ino)`: [`Tree::identity`].
    pub const IDENTITY: Self = Self(1);
    pub const SIZE: Self = Self(1 << 1);
    /// Whole seconds: [`Tree::mtime`].
    pub const MTIME: Self = Self(1 << 2);
    /// [`Tree::mtime_nsec`].
    pub const MTIME_NSEC: Self = Self(1 << 3);
    pub const CTIME: Self = Self(1 << 4);
    pub const CTIME_NSEC: Self = Self(1 << 5);
    pub const MODE: Self = Self(1 << 6);
    /// `(uid, gid)`: [`Tree::owner`].
    pub const OWNER: Self = Self(1 << 7);
    pub const NLINK: Self = Self(1 << 8);
    /// Whether a name was revealed by a `!` rule: [`Tree::is_revealed`].
    pub const REVEALED: Self = Self(1 << 9);
    pub const ALL: Self = Self((1 << 10) - 1);

    /// Whether every field in `other` is in `self`.
    pub const fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }

    fn sections(self) -> impl Iterator<Item = Section> {
        const SECTIONS: [(Fields, &[Section]); 10] = [
            (Fields::IDENTITY, &[Section::Dev, Section::Ino]),
            (Fields::SIZE, &[Section::Size]),
            (Fields::MTIME, &[Section::Mtime]),
            (Fields::MTIME_NSEC, &[Section::MtimeNs]),
            (Fields::CTIME, &[Section::Ctime]),
            (Fields::CTIME_NSEC, &[Section::CtimeNs]),
            (Fields::MODE, &[Section::Mode]),
            (Fields::OWNER, &[Section::Owner]),
            (Fields::NLINK, &[Section::Nlink]),
            (Fields::REVEALED, &[Section::Revealed]),
        ];
        SECTIONS
            .into_iter()
            .filter(move |&(field, _)| self.contains(field))
            .flat_map(|(_, sections)| sections.iter().copied())
    }
}

impl BitOr for Fields {
    type Output = Self;
    fn bitor(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }
}

impl BitOrAssign for Fields {
    fn bitor_assign(&mut self, other: Self) {
        self.0 |= other.0;
    }
}

/// The namespace of one generation: roots, names, kinds, link targets and
/// listings, every one infallible. Stored inode fields answer `None` unless
/// the tree holds them ([`Fields`]); a walk falls back to a live stat.
/// Cloning shares the loaded sections.
#[derive(Clone)]
pub struct Tree {
    catalog: Catalog,
    fields: Fields,
}

/// The sections every tree loads: names, kinds, roots and listings, with
/// the sections they need.
const NAMESPACE: [Section; 4] = [
    Section::Names,
    Section::Links,
    Section::Roots,
    Section::Entries,
];

impl LazyCatalog {
    /// Loads the namespace and `fields`, and nothing else.
    pub fn tree(&self, fields: Fields) -> Result<Tree, OpenError> {
        let mut sections: Vec<_> = NAMESPACE.into_iter().chain(fields.sections()).collect();
        sections.sort_unstable_by_key(|&section| section as usize);
        Ok(Tree {
            catalog: self.project(&sections)?,
            fields,
        })
    }

    /// The configured roots' paths, as [`Tree::roots`] gives them, loading
    /// only the sections they need.
    pub fn root_paths(&self) -> Result<Vec<Vec<u8>>, OpenError> {
        let catalog = self.project(&[Section::Roots])?;
        Ok(catalog.roots().map(|(_, path)| path.to_vec()).collect())
    }
}

impl Catalog {
    /// This whole generation as a tree with every field.
    pub fn tree(&self) -> Tree {
        Tree {
            catalog: self.clone(),
            fields: Fields::ALL,
        }
    }
}

impl Tree {
    /// The fields this tree holds.
    pub fn fields(&self) -> Fields {
        self.fields
    }
    pub fn generation(&self) -> Generation {
        self.catalog.generation()
    }
    pub fn next_inode(&self) -> InoId {
        self.catalog.next_inode()
    }
    /// See [`Catalog::roots`].
    pub fn roots(&self) -> impl Iterator<Item = (InoId, &[u8])> + '_ {
        self.catalog.roots()
    }
    /// See [`Catalog::resolve`].
    pub fn resolve<'p>(&self, path: &'p [u8]) -> Option<Resolved<'p>> {
        self.catalog.resolve(path)
    }
    pub fn lookup(&self, dir: InoId, name: &[u8]) -> Option<NameId> {
        self.catalog.lookup(dir, name)
    }
    pub fn name(&self, id: NameId) -> Name<'_> {
        self.catalog.name(id)
    }
    pub fn path(&self, name: NameId, out: &mut Vec<u8>) {
        self.catalog.path(name, out);
    }
    pub fn dir_path(&self, dir: InoId, out: &mut Vec<u8>) {
        self.catalog.dir_path(dir, out);
    }
    pub fn entries(&self, dir: InoId) -> impl Iterator<Item = Entry<'_>> {
        self.catalog.entries(dir)
    }
    pub fn contents(&self, target: Target) -> Option<Contents> {
        self.catalog.contents(target)
    }
    pub fn has_children(&self, dir: InoId) -> Option<bool> {
        self.catalog.has_children(dir)
    }
    pub fn entry_count(&self, dir: InoId) -> Option<u32> {
        self.catalog.entry_count(dir)
    }
    pub fn kind(&self, id: InoId) -> Kind {
        self.catalog.kind(id)
    }
    pub fn is_directory(&self, id: InoId) -> bool {
        self.catalog.is_directory(id)
    }
    pub fn link_target(&self, id: InoId) -> Option<&[u8]> {
        self.catalog.link_target(id)
    }

    fn field<T>(&self, field: Fields, read: impl FnOnce(&Catalog) -> T) -> Option<T> {
        self.fields.contains(field).then(|| read(&self.catalog))
    }
    pub fn identity(&self, id: InoId) -> Option<(u64, u64)> {
        self.field(Fields::IDENTITY, |c| c.identity(id))
    }
    pub fn size(&self, id: InoId) -> Option<u64> {
        self.field(Fields::SIZE, |c| c.size(id))
    }
    pub fn mtime(&self, id: InoId) -> Option<i64> {
        self.field(Fields::MTIME, |c| c.mtime(id))
    }
    pub fn mtime_nsec(&self, id: InoId) -> Option<i64> {
        self.field(Fields::MTIME_NSEC, |c| c.mtime_nsec(id))
    }
    pub fn ctime(&self, id: InoId) -> Option<i64> {
        self.field(Fields::CTIME, |c| c.ctime(id))
    }
    pub fn ctime_nsec(&self, id: InoId) -> Option<i64> {
        self.field(Fields::CTIME_NSEC, |c| c.ctime_nsec(id))
    }
    pub fn mode(&self, id: InoId) -> Option<u32> {
        self.field(Fields::MODE, |c| c.mode(id))
    }
    pub fn owner(&self, id: InoId) -> Option<(u32, u32)> {
        self.field(Fields::OWNER, |c| c.owner(id))
    }
    pub fn nlink(&self, id: InoId) -> Option<u64> {
        self.field(Fields::NLINK, |c| c.nlink(id))
    }
    pub fn is_revealed(&self, name: NameId) -> Option<bool> {
        self.field(Fields::REVEALED, |c| c.is_revealed(name))
    }
}
