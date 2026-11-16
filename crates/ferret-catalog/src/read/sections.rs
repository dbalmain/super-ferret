//! Reading a view's sections.

use intpack::column::Blocked;

use super::*;
use crate::format::View;

impl Catalog {
    /// Bytes read from the file to load this view: the head of the file,
    /// each section and the log payloads. For a reader from
    /// [`Catalog::from_bytes`], the whole file.
    pub fn bytes_read(&self) -> u64 {
        self.source_read() + self.overlay.as_ref().map_or(0, |o| o.bytes_read())
    }

    pub(super) fn source_read(&self) -> u64 {
        match self.source.as_ref() {
            Source::Whole(bytes) => bytes.len() as u64,
            Source::Sections { read, .. } => *read,
        }
    }

    pub(super) fn column(&self, column: Column) -> View<'_> {
        self.layout.view(column, self.section(column.section()))
    }

    pub(super) fn blocked(&self, column: Column) -> Blocked<'_> {
        self.layout.blocked(column, self.section(column.section()))
    }

    pub(super) fn string(&self, offset: u32) -> &[u8] {
        let rest = &self.section(Section::Strings)[offset as usize..];
        &rest[..rest.iter().position(|&b| b == 0).unwrap_or(0)]
    }

    pub(super) fn section(&self, section: Section) -> &[u8] {
        match self.source.as_ref() {
            Source::Whole(bytes) => self.layout.section(bytes, section),
            Source::Sections {
                sections, loaded, ..
            } => {
                // A projection that reads a section it did not load would
                // see it empty; name the section rather than misread it.
                debug_assert!(
                    loaded & 1 << section as usize != 0,
                    "catalog section {section:?} read but not loaded"
                );
                &sections[section as usize]
            }
        }
    }
}
