//! A corrupt or truncated snapshot is an error, never a panic.

use super::{SNIFFER, Scratch, commit, dir_stat, file_stat, hash, link_stat};
use std::path::Path;

use crate::format::{self, COLUMNS, Column, HEADER, SECTIONS, TABLE_END};
use crate::packed;
use crate::{
    BeginError, Catalog, Content, DecodeError, InoId, LazyCatalog, NameId, OpenError, Section,
    Stat, Transaction, WorkTreeKind,
};

/// A small snapshot with every section non-empty and every column wider
/// than 0 bits, built in its own scratch directory `name`. Dev and mode have
/// three and five values, so their dictionary checks read every index; owner
/// has two, so its check reads none.
fn sample(name: &str) -> Vec<u8> {
    let scratch = Scratch::new(name);
    sample_in(&scratch.path);
    std::fs::read(super::snapshot(&scratch.path)).unwrap()
}

/// Commits the sample to `dir`.
fn sample_in(dir: &Path) {
    commit(dir, |txn| {
        txn.set_policy(hash(9));
        let mut w = txn.batch();
        let root = w.root(b"/s", dir_stat(1));
        w.retained_at(root, Some(0));
        let sub = w.dir(root, b"sub", dir_stat(2));
        let skip = w.traversed_dir(sub, b"skip", dir_stat(3));
        w.file(sub, b"a.rs", file_stat(10), Content::Hashed(hash(1)));
        let odd = Stat {
            dev: 8,
            uid: 100_000,
            gid: 100_000,
            mtime_sec: -86_400,
            nlink: 3,
            ..file_stat(11)
        };
        w.file(skip, b"b.bin", odd, Content::Binary);
        w.revealing(true)
            .file(root, b"c", file_stat(12), Content::Hashed(hash(2)));
        w.revealing(true)
            .symlink(root, b"d", link_stat(13), b"sub/a.rs");
        w.work_tree(sub, WorkTreeKind::Linked, b"/repo/.git", (1, 2));
        w.entry_count(sub, 2);
        let other = w.root(
            b"/t",
            Stat {
                dev: 9,
                ..dir_stat(4)
            },
        );
        w.file(other, b"e", file_stat(14), Content::Fault);
        w.file(
            other,
            b"pipe",
            Stat {
                mode: 0o010_600,
                ..file_stat(15)
            },
            Content::Unindexed,
        );
        w.file(
            other,
            b"z-mode",
            Stat {
                mode: 0o100_600,
                ..file_stat(16)
            },
            Content::Unindexed,
        );
        txn.add(w);
    });
}

/// Where `section` starts in `bytes`, from its table.
fn section_start(bytes: &[u8], section: Section) -> usize {
    let at = HEADER + section as usize * 32;
    u64::from_le_bytes(bytes[at..at + 8].try_into().unwrap()) as usize
}

/// Where `column`'s descriptor lies in `bytes`.
fn descriptor(column: Column) -> usize {
    TABLE_END - 16 - (COLUMNS.len() - column as usize) * 16
}

/// Where row `row` of `column` is packed: the start of its values, their
/// width, the row's index among them, and in a blocked column the byte
/// where its block's base is stored.
fn packed_row(bytes: &[u8], column: Column, row: usize) -> (usize, usize, usize, Option<usize>) {
    let signed = resigned(bytes.to_vec());
    let layout = format::decode_table(&signed, bytes.len() as u64).unwrap();
    let placed = layout.columns[column as usize];
    let start =
        section_start(bytes, column.section()) + placed.start + placed.desc.dict_len as usize * 8;
    match column.coding() {
        coding if coding.is_blocked() => {
            let count = layout.count(column.rows()) as u32;
            let entry = start + row / packed::BLOCK_ROWS * packed::BLOCK_ENTRY as usize;
            let word = u64::from_le_bytes(bytes[entry + 8..entry + 16].try_into().unwrap());
            let table = (packed::blocks(count) * packed::BLOCK_ENTRY) as usize;
            let values = start + table + (word >> 8) as usize;
            let width = (word & 0x7F) as usize;
            (values, width, row % packed::BLOCK_ROWS, Some(entry))
        }
        _ => (start, placed.desc.width as usize, row, None),
    }
}

/// Overwrites row `row` of `column` with the packed value `raw`, leaving
/// everything else as it was. In a blocked column, `raw` is above the row's
/// block's base, at its block's width.
fn set_raw(bytes: &mut [u8], column: Column, row: usize, raw: u64) {
    let (values, width, row, _) = packed_row(bytes, column, row);
    assert!(
        raw <= packed::mask(width as u32),
        "{raw} does not fit {width} bits"
    );
    for bit in 0..width {
        let at = row * width + bit;
        let byte = &mut bytes[values + at / 8];
        *byte = (*byte & !(1 << (at % 8))) | (((raw >> bit) & 1) as u8) << (at % 8);
    }
}

/// Makes row `row` of the blocked column `column` read `value`: its packed
/// value when that fits above its block's base, else by moving the base,
/// which moves the rest of the block with it. False when neither can.
fn set_value(bytes: &mut [u8], column: Column, row: usize, value: u64) -> bool {
    let (values, width, at, entry) = packed_row(bytes, column, row);
    let Some(entry) = entry else {
        panic!("{column:?} is not blocked")
    };
    let base = u64::from_le_bytes(bytes[entry..entry + 8].try_into().unwrap());
    if value >= base && value - base <= packed::mask(width as u32) {
        set_raw(bytes, column, row, value - base);
        return true;
    }
    let raw = (0..width).fold(0, |raw, bit| {
        let bit_at = at * width + bit;
        raw | u64::from(bytes[values + bit_at / 8] >> (bit_at % 8) & 1) << bit
    });
    let Some(base) = value.checked_sub(raw) else {
        return false;
    };
    bytes[entry..entry + 8].copy_from_slice(&base.to_le_bytes());
    true
}

/// Overwrites the base of block `block` of the blocked column `column`: every
/// row of the block moves with it.
fn set_block_base(bytes: &mut [u8], column: Column, block: usize, base: u64) {
    let signed = resigned(bytes.to_vec());
    let layout = format::decode_table(&signed, bytes.len() as u64).unwrap();
    let placed = layout.columns[column as usize];
    let entry = section_start(bytes, column.section())
        + placed.start
        + block * packed::BLOCK_ENTRY as usize;
    bytes[entry..entry + 8].copy_from_slice(&base.to_le_bytes());
}

/// Reads everything a catalog offers through every accessor whose sections
/// are loaded. A panic anywhere here is the failure validation exists to
/// prevent.
fn exercise(loaded: &dyn Fn(Section) -> bool, catalog: &Catalog) -> usize {
    use Section::*;
    let has = |sections: &[Section]| sections.iter().all(|&s| loaded(s));
    let mut touched = 0;
    let mut path = Vec::new();
    if has(&[Names, NameHeap]) {
        let paths = has(&[DirNames, Roots, Strings]);
        for (id, bytes) in catalog.names() {
            if paths {
                path.clear();
                catalog.path(id, &mut path);
            }
            let name = catalog.name(id);
            touched += bytes.len()
                + path.len()
                + usize::from(catalog.lookup(name.parent, bytes).is_some());
        }
        for dir in 0..catalog.dir_count() {
            touched += catalog.children(InoId(dir)).count();
        }
    }
    for id in (0..catalog.inode_count()).map(InoId) {
        if has(&Section::INODE) {
            touched = touched.wrapping_add(catalog.inode(id).stat.dev as usize);
        }
        if has(&[Dev, Ino]) {
            touched = touched.wrapping_add(catalog.identity(id).0 as usize);
        }
        if has(&[Size]) {
            touched = touched.wrapping_add(catalog.size(id) as usize);
        }
        if has(&[Mtime]) {
            touched = touched.wrapping_add(catalog.mtime(id) as usize);
        }
        if has(&[Ctime]) {
            touched = touched.wrapping_add(catalog.ctime(id) as usize);
        }
        if has(&[Mode]) {
            touched = touched.wrapping_add(catalog.mode(id) as usize);
        }
        if has(&[Owner]) {
            touched = touched.wrapping_add(catalog.owner(id).0 as usize);
        }
        if has(&[Nlink]) {
            touched = touched.wrapping_add(catalog.nlink(id) as usize);
        }
        if has(&[States]) {
            touched = touched.wrapping_add(catalog.state(id) as usize);
        }
        if has(&[Doc, Docs]) {
            touched = touched.wrapping_add(
                catalog
                    .doc(id)
                    .and_then(|d| catalog.doc_hash(d))
                    .map_or(0, |h| h[0] as usize),
            );
        }
        if has(&[Links, Strings]) {
            touched += catalog.link_target(id).map_or(0, <[u8]>::len);
            touched += catalog.kind(id) as usize;
        }
        if has(&[WorkTrees, Strings]) {
            touched += catalog.work_tree(id).map_or(0, |w| w.common_dir.len());
        }
    }
    for dir in (0..catalog.dir_count()).map(InoId) {
        if has(&[DirNames, Names, NameHeap, Roots, Strings]) {
            path.clear();
            catalog.dir_path(dir, &mut path);
            touched += path.len();
        }
        if has(&[Traversed]) {
            touched += usize::from(catalog.is_traversed(dir));
        }
        if has(&[Entries]) {
            touched += catalog.entry_count(dir).map_or(0, |n| n as usize);
        }
        if has(&[DirNames]) {
            touched += catalog.dir_name(dir).map_or(0, |n| n.0 as usize);
        }
    }
    if has(&[Roots, Strings]) {
        touched += catalog.roots().count();
    }
    if has(&[Revealed]) {
        touched += (0..catalog.name_count())
            .filter(|&id| catalog.is_revealed(NameId(id)))
            .count();
    }
    if has(&[WorkTrees, Strings]) {
        touched += catalog.work_trees().count();
    }
    if has(&[Docs]) {
        touched += catalog.docs().count();
    }
    touched
}

/// Writes `bytes` as a catalog file in `dir`, for the lazy reader.
fn write_catalog(dir: &Path, bytes: &[u8]) {
    std::fs::create_dir_all(dir).unwrap();
    if let Ok(layout) = format::decode_table(bytes, bytes.len() as u64) {
        let manifest = crate::generation::Manifest::from_layout(&layout);
        std::fs::write(dir.join("current"), manifest.encode()).unwrap();
        std::fs::write(
            dir.join(format!("snapshot.{}", layout.generation.checkpoint)),
            bytes,
        )
        .unwrap();
    } else {
        if !dir.join("current").exists() {
            let manifest = crate::generation::Manifest {
                generation: crate::Generation {
                    incarnation: [1; 16],
                    checkpoint: 0,
                    sequence: 0,
                },
                log_end: 0,
                checkpoint_sequence: 0,
                sniffer: SNIFFER,
                counters: [0; 3],
                counts: [0; 4],
            };
            std::fs::write(dir.join("current"), manifest.encode()).unwrap();
        }
        std::fs::write(super::snapshot(dir), bytes).unwrap();
    }
}

/// Signs intentionally malformed fixtures, so structural regression tests
/// reach the real decoder behind the integrity checks.
fn resigned(mut bytes: Vec<u8>) -> Vec<u8> {
    for section in SECTIONS {
        let at = HEADER + section as usize * 32;
        let start = format::u64_at(&bytes, at) as usize;
        let len = format::u64_at(&bytes, at + 8) as usize;
        let digest = crate::generation::checksum(&bytes[start..start + len]);
        bytes[at + 16..at + 32].copy_from_slice(&digest);
    }
    let digest = crate::generation::checksum(&bytes[..TABLE_END - 16]);
    bytes[TABLE_END - 16..TABLE_END].copy_from_slice(&digest);
    bytes
}

/// Opens `dir` lazily and loads `sections`: `None` when the open or the load
/// is refused.
fn lazy(dir: &Path, sections: &[Section]) -> Option<(LazyCatalog, Catalog)> {
    let lazy = LazyCatalog::open(dir).ok()??;
    let catalog = lazy.project(sections).ok()?;
    Some((lazy, catalog))
}

/// Every name is found by `lookup` in its parent under its own bytes: the
/// binary search agrees with iteration. Validation must guarantee this for
/// any file it accepts, not only avoid panics.
fn assert_lookups_agree(catalog: &Catalog, context: &str) {
    for (id, bytes) in catalog.names() {
        assert_eq!(
            catalog.lookup(catalog.name(id).parent, bytes),
            Some(id),
            "{context}: lookup of {:?} disagrees with iteration",
            String::from_utf8_lossy(bytes)
        );
    }
}

#[test]
fn the_sample_decodes_and_every_section_is_populated() {
    let catalog = Catalog::from_bytes(sample("decode-populated")).unwrap();
    assert!(exercise(&|_| true, &catalog) > 0);
    assert_lookups_agree(&catalog, "sample");
    assert_eq!(catalog.roots().count(), 2);
    assert_eq!(catalog.work_trees().count(), 1);
    assert_eq!(catalog.doc_count(), 2);
    assert!(catalog.link_target(catalog.name(NameId(1)).child).is_some());
    assert!(catalog.is_revealed(NameId(0)) && catalog.is_revealed(NameId(1)));
    assert!(!catalog.is_revealed(NameId(2)));
}

/// The revealed section is name ids, strictly rising and below the name
/// count (D127); its rows are a binary search's input, so disorder would
/// hide revealed names rather than fail.
#[test]
fn revealed_rows_out_of_order_or_out_of_range_are_rejected() {
    let bytes = sample("decode-revealed");
    let start = section_start(&bytes, Section::Revealed);
    let row = |bytes: &[u8], i: usize| {
        u32::from_le_bytes(bytes[start + i * 4..][..4].try_into().unwrap())
    };
    assert_eq!((row(&bytes, 0), row(&bytes, 1)), (0, 1));
    let set = |value: [u32; 2]| {
        let mut bad = bytes.clone();
        bad[start..start + 4].copy_from_slice(&value[0].to_le_bytes());
        bad[start + 4..start + 8].copy_from_slice(&value[1].to_le_bytes());
        bad
    };
    assert!(Catalog::from_bytes(resigned(set([0, 2]))).is_ok());
    assert_corrupt(set([1, 0]), "revealed");
    assert_corrupt(set([1, 1]), "revealed");
    let names = Catalog::from_bytes(bytes.clone()).unwrap().name_count();
    assert_corrupt(set([0, names]), "revealed");
    assert_corrupt(resize_section(&bytes, Section::Revealed, 1), "revealed");
}

#[test]
fn every_truncation_is_an_error() {
    let bytes = sample("decode-truncate");
    let scratch = Scratch::new("decode-truncate-lazy");
    for len in 0..bytes.len() {
        assert!(
            Catalog::from_bytes(bytes[..len].to_vec()).is_err(),
            "truncated to {len}"
        );
        // The lazy reader refuses at open: the table no longer tiles the
        // file, so no section is ever read from a truncated one.
        write_catalog(&scratch.path, &bytes[..len]);
        assert!(
            Catalog::open(&scratch.path).is_err(),
            "lazily opened truncated to {len}"
        );
    }
    let mut longer = bytes;
    longer.push(0);
    write_catalog(&scratch.path, &longer);
    assert!(matches!(
        Catalog::open(&scratch.path),
        Err(OpenError::Decode(DecodeError::Layout))
    ));
    assert_eq!(Catalog::from_bytes(longer).err(), Some(DecodeError::Layout));
}

#[test]
fn a_file_truncated_under_an_open_reader_is_an_error_on_load() {
    // The writer only renames, but a file truncated in place (by anything
    // else) must fail the next section read, not hand back short bytes.
    let bytes = sample("decode-shrink");
    let scratch = Scratch::new("decode-shrink-lazy");
    write_catalog(&scratch.path, &bytes);
    let catalog = LazyCatalog::open(&scratch.path).unwrap().unwrap();
    catalog.project(&[Section::Names]).unwrap();
    std::fs::OpenOptions::new()
        .write(true)
        .open(super::snapshot(&scratch.path))
        .unwrap()
        .set_len(section_start(&bytes, Section::Docs) as u64 + 1)
        .unwrap();
    assert!(matches!(
        catalog.project(&[Section::Docs]),
        Err(OpenError::Io(e)) if e.kind() == std::io::ErrorKind::UnexpectedEof
    ));
    assert!(catalog.is_loaded(Section::Names) && !catalog.is_loaded(Section::Docs));
}

#[test]
fn every_single_bit_flip_is_refused_when_its_section_loads() {
    let bytes = sample("decode-flip");
    let scratch = Scratch::new("decode-flip-lazy");
    let mut rejected = 0;
    for at in 0..bytes.len() {
        for bit in 0..8 {
            let mut flipped = bytes.clone();
            flipped[at] ^= 1 << bit;
            let context = format!("flip at {at} bit {bit}");
            write_catalog(&scratch.path, &flipped);
            if at < TABLE_END {
                assert!(
                    Catalog::open(&scratch.path).is_err(),
                    "{context}: corrupt head opened"
                );
            } else {
                let layout = format::decode_table(&bytes, bytes.len() as u64).unwrap();
                let damaged = SECTIONS
                    .into_iter()
                    .find(|&section| {
                        let (start, end) = layout.range(section);
                        (start..end).contains(&at)
                    })
                    .unwrap();
                let catalog = LazyCatalog::open(&scratch.path).unwrap().unwrap();
                assert!(
                    matches!(catalog.project(&[damaged]),
                    Err(OpenError::Decode(DecodeError::Corrupt(label))) if label == damaged.label()),
                    "{context}: {damaged:?} did not reject its changed byte"
                );
                assert!(!catalog.is_loaded(damaged));
            }
            // Loading any one section (with what it needs) either fails or
            // leaves every accessor it enables safe.
            for section in SECTIONS {
                if let Some((lazy, catalog)) = lazy(&scratch.path, &[section]) {
                    exercise(&|s| lazy.is_loaded(s), &catalog);
                }
            }
            // Loaded lazily, a whole file is accepted exactly when the
            // whole-file decoder accepts it.
            let whole = lazy(&scratch.path, &SECTIONS);
            match Catalog::from_bytes(flipped) {
                Err(_) => {
                    assert!(whole.is_none(), "{context}: accepted only lazily");
                    rejected += 1;
                }
                Ok(_) => panic!("{context}: accepted corrupt bytes"),
            }
        }
    }
    assert!(rejected > 0);
}

#[test]
fn a_corrupt_section_fails_only_the_load_that_reads_it() {
    // Doc ids moved past the next DocId (the id column's base set to it) are
    // invisible to a name query, which never reads the docs; loading them
    // refuses.
    let mut bytes = sample("decode-partial");
    let docs = Catalog::from_bytes(bytes.clone()).unwrap();
    assert_eq!(docs.doc_count(), 2);
    let next = u64::from(docs.next_doc().0);
    set_descriptor(&mut bytes, Column::DocId, 0, &next.to_le_bytes());
    let scratch = Scratch::new("decode-partial-lazy");
    write_catalog(&scratch.path, &resigned(bytes.clone()));

    let catalog = LazyCatalog::open(&scratch.path).unwrap().unwrap();
    let names = [
        Section::Names,
        Section::NameHeap,
        Section::DirNames,
        Section::Roots,
    ];
    let view = catalog.project(&names).unwrap();
    assert!(exercise(&|s| catalog.is_loaded(s), &view) > 0);
    assert!(matches!(
        catalog.project(&[Section::Docs]),
        Err(OpenError::Decode(DecodeError::Corrupt("docs")))
    ));
    assert!(!catalog.is_loaded(Section::Docs));
}

#[test]
fn doc_ids_that_stop_increasing_are_rejected() {
    // Ids 0, 2 and 3 (1 died) are stored as 0, 1, 1 above each row; the last
    // set to 0 reads back as id 2 again, and `doc_hash` would search a
    // column that is not sorted.
    let scratch = Scratch::new("decode-doc-order");
    let file = |name: &[u8], ino, n| (name.to_vec(), file_stat(ino), Content::Hashed(hash(n)));
    let files = [
        file(b"a", 10, 1),
        file(b"b", 11, 2),
        file(b"c", 12, 3),
        file(b"d", 13, 4),
    ];
    for kept in [
        &files[..],
        &[files[0].clone(), files[2].clone(), files[3].clone()],
    ] {
        commit(&scratch.path, |txn| {
            let mut w = txn.batch();
            let root = w.root(b"/s", dir_stat(1));
            for (name, stat, content) in kept {
                w.file(root, name, *stat, *content);
            }
            txn.add(w);
        });
    }
    let mut bytes = std::fs::read(super::snapshot(&scratch.path)).unwrap();
    let catalog = Catalog::from_bytes(bytes.clone()).unwrap();
    let ids: Vec<u32> = catalog.docs().map(|(id, _)| id.0).collect();
    assert_eq!(ids, [0, 2, 3]);
    set_raw(&mut bytes, Column::DocId, 2, 0);
    assert_corrupt(bytes, "docs");
}

#[test]
fn a_blocked_column_whose_table_misplaces_a_block_is_rejected_on_load() {
    // The first block's entry moved one byte on, or made wider than the
    // descriptor's widest block: its reads would land on the wrong bits, or
    // past the column's end.
    let bytes = sample("decode-blocked");
    let layout = format::decode_table(&bytes, bytes.len() as u64).unwrap();
    let scratch = Scratch::new("decode-blocked-lazy");
    let blocked = COLUMNS.into_iter().filter(|c| c.coding().is_blocked());
    assert_eq!(blocked.clone().count(), 13);
    for column in blocked {
        let placed = layout.columns[column as usize];
        let entry = section_start(&bytes, column.section()) + placed.start + 8;
        let width = u64::from(placed.desc.width);
        for (what, word) in [("offset", 1 << 8 | width), ("width", width + 1)] {
            let mut bad = bytes.clone();
            bad[entry..entry + 8].copy_from_slice(&word.to_le_bytes());
            let label = column.section().label();
            let context = format!("{column:?} {what}");
            assert_eq!(
                Catalog::from_bytes(resigned(bad.clone())).err(),
                Some(DecodeError::Corrupt(label)),
                "{context}"
            );
            write_catalog(&scratch.path, &resigned(bad.clone()));
            let catalog = LazyCatalog::open(&scratch.path).unwrap().unwrap();
            assert!(
                matches!(
                    catalog.project(&[column.section()]),
                    Err(OpenError::Decode(DecodeError::Corrupt(l))) if l == label
                ),
                "{context}"
            );
        }
    }
}

#[test]
fn a_section_loads_what_it_is_checked_against() {
    // The dir-names check reads the name rows, which read the heap; roots
    // read dir names and strings. Loading the dependent loads the rest, so a
    // cross-section check never runs against a section that is not there.
    let scratch = Scratch::new("decode-needs");
    write_catalog(&scratch.path, &sample("decode-needs-sample"));
    let catalog = LazyCatalog::open(&scratch.path).unwrap().unwrap();
    assert!(SECTIONS.iter().all(|&s| !catalog.is_loaded(s)));
    assert_eq!(catalog.bytes_read(), TABLE_END as u64);
    catalog.project(&[Section::Roots]).unwrap();
    let loaded: Vec<Section> = SECTIONS
        .into_iter()
        .filter(|&s| catalog.is_loaded(s))
        .collect();
    assert_eq!(
        loaded,
        [
            Section::Names,
            Section::NameHeap,
            Section::DirNames,
            Section::Roots,
            Section::Strings
        ]
    );
}

#[test]
fn a_directory_whose_name_points_upwards_is_rejected() {
    // The one corruption that would make a path walk loop: a directory's
    // name edge whose parent is not lower-numbered. Root 0 holds `a` and
    // `sub` (dir 1), and `sub` holds `x`, so rewriting `sub`'s edge to name
    // itself as parent keeps the name rows sorted, and only the dir-names
    // check can catch it.
    let scratch = Scratch::new("decode-loop");
    let catalog = commit(&scratch.path, |txn| {
        let mut w = txn.batch();
        let root = w.root(b"/s", dir_stat(1));
        w.file(root, b"a", file_stat(10), Content::Unindexed);
        let sub = w.dir(root, b"sub", dir_stat(2));
        w.file(sub, b"x", file_stat(11), Content::Unindexed);
        txn.add(w);
    });
    let sub = catalog.dir_name(InoId(1)).unwrap();
    assert_eq!((sub, catalog.name(sub).parent), (NameId(1), InoId(0)));

    let mut bytes = std::fs::read(super::snapshot(&scratch.path)).unwrap();
    set_raw(&mut bytes, Column::NameParent, sub.0 as usize, 1);
    assert_eq!(
        Catalog::from_bytes(resigned(bytes)).err(),
        Some(DecodeError::Corrupt("dir names"))
    );
}

#[test]
// A name whose child is a directory other than through that directory's
// recorded edge was accepted: here the root's file `f` is rewritten to name
// the root itself. The root's edge is NONE, so the one-way check passed, and
// `Transaction::keep` then copied the root into itself forever, growing
// memory under the writer lock.
fn a_name_that_makes_a_directory_its_own_descendant_is_rejected() {
    let scratch = Scratch::new("decode-cycle");
    let catalog = commit(&scratch.path, |txn| {
        let mut w = txn.batch();
        let root = w.root(b"/s", dir_stat(1));
        w.file(root, b"f", file_stat(10), Content::Unindexed);
        txn.add(w);
    });
    assert_eq!(catalog.child(NameId(0)), InoId(1));
    drop(catalog);

    let path = super::snapshot(&scratch.path);
    let mut bytes = std::fs::read(&path).unwrap();
    // One name: its child's block is width 0, so the value is the base.
    set_block_base(&mut bytes, Column::NameChild, 0, 0);
    std::fs::write(&path, resigned(bytes.clone())).unwrap();
    // Reject the cyclic directory graph before retention can loop on it.
    assert!(matches!(
        Transaction::begin(&scratch.path, SNIFFER),
        Err(BeginError::Previous(OpenError::Decode(
            DecodeError::Corrupt("dir names")
        )))
    ));
    assert_eq!(
        Catalog::from_bytes(resigned(bytes)).err(),
        Some(DecodeError::Corrupt("dir names"))
    );
}

#[test]
fn siblings_out_of_order_are_rejected() {
    // Root /s holds c, d and sub. Rewriting c to g leaves every offset,
    // parent and terminator valid, but the siblings read g, d, sub, and
    // `lookup(root, "d")` would binary-search past d and miss it.
    let scratch = Scratch::new("decode-order");
    let catalog = commit(&scratch.path, |txn| {
        let mut w = txn.batch();
        let root = w.root(b"/s", dir_stat(1));
        w.file(root, b"c", file_stat(10), Content::Unindexed);
        w.file(root, b"d", file_stat(11), Content::Unindexed);
        w.dir(root, b"sub", dir_stat(2));
        txn.add(w);
    });
    assert_eq!(catalog.name(NameId(0)).bytes, b"c");

    let mut bytes = std::fs::read(super::snapshot(&scratch.path)).unwrap();
    let heap_start = section_start(&bytes, Section::NameHeap);
    assert_eq!(bytes[heap_start], b'c');
    bytes[heap_start] = b'g';
    assert_eq!(
        Catalog::from_bytes(resigned(bytes)).err(),
        Some(DecodeError::Corrupt("name order"))
    );
}

/// A snapshot of root `/s` holding the given files, and its bytes.
fn files_under_root(name: &str, files: &[&[u8]]) -> Vec<u8> {
    let scratch = Scratch::new(name);
    commit(&scratch.path, |txn| {
        let mut w = txn.batch();
        let root = w.root(b"/s", dir_stat(1));
        for (i, file) in files.iter().enumerate() {
            w.file(root, file, file_stat(10 + i as u64), Content::Unindexed);
        }
        txn.add(w);
    });
    std::fs::read(super::snapshot(&scratch.path)).unwrap()
}

fn assert_corrupt(bytes: Vec<u8>, what: &'static str) {
    assert_eq!(
        Catalog::from_bytes(resigned(bytes)).err(),
        Some(DecodeError::Corrupt(what))
    );
}

#[test]
fn a_heap_with_a_nul_inside_a_name_is_rejected() {
    // One file `ab`: heap `ab\0`. Rewritten to `a\0\0` the single name span
    // still starts at 0, is non-empty and ends in NUL, so only the count of
    // NULs against names (two against one) sees the NUL inside it.
    let mut bytes = files_under_root("decode-nul-inside", &[b"ab"]);
    let heap = section_start(&bytes, Section::NameHeap);
    assert_eq!(&bytes[heap..heap + 3], b"ab\0");
    bytes[heap + 1] = 0;
    assert_corrupt(bytes, "name order");
}

#[test]
fn a_first_name_that_does_not_start_the_heap_is_rejected() {
    // Files `ab` and `cd`: heap `ab\0cd\0`, offsets 0 and 3. Offset 0 set to 1
    // is still below offset 1, inside the heap, and names `b` with its NUL
    // last, so only the first-offset-is-zero rule rejects it. Accepted, the
    // heap byte 0 belongs to no name and a scan could misidentify it.
    let mut bytes = files_under_root("decode-first-offset", &[b"ab", b"cd"]);
    set_raw(&mut bytes, Column::NameOffset, 0, 1);
    assert_corrupt(bytes, "names");
}

#[test]
fn a_name_not_ending_in_nul_is_rejected() {
    // Files `abc` and `de`: heap `abc\0de\0`, offsets 0 and 4. Offset 1 set to
    // 5 makes the first span `abc\0d`, ending in `d`, and the second `e`. The
    // heap is untouched so the NUL count holds, both names are non-empty, and
    // they are in order, so only the terminator check rejects it.
    let mut bytes = files_under_root("decode-nul-last", &[b"abc", b"de"]);
    set_raw(&mut bytes, Column::NameOffset, 1, 5);
    assert_corrupt(bytes, "name order");
}

#[test]
fn an_empty_name_is_rejected() {
    // Files `a` and `bc`: heap `a\0bc\0`, offsets 0 and 2. The heap becomes
    // `\0bcd\0` and offset 1 is set to 1: two NULs for two names, each span
    // ending in NUL and in order, but the first span is just the NUL.
    let mut bytes = files_under_root("decode-empty-name", &[b"a", b"bc"]);
    let heap = section_start(&bytes, Section::NameHeap);
    assert_eq!(&bytes[heap..heap + 5], b"a\0bc\0");
    bytes[heap..heap + 5].copy_from_slice(b"\0bcd\0");
    set_raw(&mut bytes, Column::NameOffset, 1, 1);
    assert_corrupt(bytes, "name order");
}

#[test]
fn a_dropped_root_row_is_rejected() {
    // Roots `/s` and `/t` are the two unnamed directories. Dropping the last
    // row leaves a well-formed table of one, so only the count against the
    // unnamed directories sees it; accepted, paths under `/t` read wrong.
    let bytes = sample("decode-roots-dropped");
    assert_corrupt(resize_section(&bytes, Section::Roots, -8), "roots");
}

#[test]
fn directories_with_swapped_name_edges_are_rejected() {
    // Root holds directories `a` (dir 1, name 0) and `b` (dir 2, name 1).
    // Swapping their edges keeps every parent lower and the count of
    // directory-child names, so only the check that a directory's edge names
    // it sees it; accepted, `dir_path` returns the other directory's name.
    let scratch = Scratch::new("decode-swapped-edges");
    let catalog = commit(&scratch.path, |txn| {
        let mut w = txn.batch();
        let root = w.root(b"/s", dir_stat(1));
        w.dir(root, b"a", dir_stat(2));
        w.dir(root, b"b", dir_stat(3));
        txn.add(w);
    });
    assert_eq!(catalog.dir_name(InoId(1)), Some(NameId(0)));
    assert_eq!(catalog.dir_name(InoId(2)), Some(NameId(1)));
    let mut bytes = std::fs::read(super::snapshot(&scratch.path)).unwrap();
    set_raw(&mut bytes, Column::DirName, 1, 1);
    set_raw(&mut bytes, Column::DirName, 2, 0);
    assert_corrupt(bytes, "dir names");
}

/// Resizes `section` by `delta` bytes, keeping the table tiling the file, so
/// only the section's own length check can object. Bytes are added as zeros
/// and removed from the end.
fn resize_section(bytes: &[u8], section: Section, delta: isize) -> Vec<u8> {
    let table = |i: usize| HEADER + i * 32;
    let at = section as usize;
    let read = |i: usize, off: usize| {
        u64::from_le_bytes(bytes[table(i) + off..][..8].try_into().unwrap()) as usize
    };
    let (start, len) = (read(at, 0), read(at, 8));
    let end = start + len;
    let mut out = bytes[..start].to_vec();
    if delta < 0 {
        out.extend_from_slice(&bytes[start..end - delta.unsigned_abs()]);
    } else {
        out.extend_from_slice(&bytes[start..end]);
        out.extend(std::iter::repeat_n(0, delta.unsigned_abs()));
    }
    out.extend_from_slice(&bytes[end..]);
    let new_len = (len as isize + delta) as u64;
    out[table(at) + 8..][..8].copy_from_slice(&new_len.to_le_bytes());
    for i in at + 1..SECTIONS.len() {
        let offset = (read(i, 0) as isize + delta) as u64;
        out[table(i)..][..8].copy_from_slice(&offset.to_le_bytes());
    }
    resigned(out)
}

/// A column section holds exactly its columns' dictionaries and padded
/// values: a byte too few or too many, or a whole value's worth, is refused
/// at open, before any section is read.
#[test]
fn a_column_section_of_the_wrong_length_is_rejected_at_open() {
    let bytes = sample("decode-column-length");
    assert!(Catalog::from_bytes(bytes.clone()).is_ok());
    let scratch = Scratch::new("decode-column-length-lazy");
    let mut sections: Vec<Section> = COLUMNS.iter().map(|c| c.section()).collect();
    sections.dedup();
    for section in sections {
        for delta in [-8, -1, 1, 8] {
            let bad = resize_section(&bytes, section, delta);
            let expect = DecodeError::Corrupt(section.label());
            assert_eq!(
                Catalog::from_bytes(resigned(bad.clone())).err(),
                Some(expect),
                "{section:?} {delta}"
            );
            write_catalog(&scratch.path, &resigned(bad.clone()));
            assert!(
                matches!(
                    Catalog::open(&scratch.path),
                    Err(OpenError::Decode(DecodeError::Corrupt(what))) if what == section.label()
                ),
                "{section:?} {delta}"
            );
        }
    }
}

/// Sets `column`'s descriptor field at `offset` (0 base, 8 width, 12
/// dictionary length) to `value`.
fn set_descriptor(bytes: &mut [u8], column: Column, offset: usize, value: &[u8]) {
    let at = descriptor(column) + offset;
    bytes[at..at + value.len()].copy_from_slice(value);
}

#[test]
fn a_width_over_64_is_rejected_even_where_no_value_is_read() {
    // With no names, a names column is only its padding at any width, so the
    // length check passes; a width of 65 must still not reach a mask.
    let scratch = Scratch::new("decode-width");
    commit(&scratch.path, |txn| {
        let mut w = txn.batch();
        w.root(b"/s", dir_stat(1));
        txn.add(w);
    });
    let mut bytes = std::fs::read(super::snapshot(&scratch.path)).unwrap();
    assert!(Catalog::from_bytes(bytes.clone()).is_ok());
    set_descriptor(&mut bytes, Column::NameParent, 8, &65u32.to_le_bytes());
    assert_eq!(
        Catalog::from_bytes(resigned(bytes)).err(),
        Some(DecodeError::Corrupt("names"))
    );
}

#[test]
fn a_dictionary_on_a_column_that_has_none_is_rejected() {
    // A size column claiming one dictionary value, and 8 bytes longer to
    // match: without the check its values would be read 8 bytes late.
    let mut bytes = resize_section(&sample("decode-stray-dict"), Section::Size, 8);
    set_descriptor(&mut bytes, Column::Size, 12, &1u32.to_le_bytes());
    assert_eq!(
        Catalog::from_bytes(resigned(bytes)).err(),
        Some(DecodeError::Corrupt("size"))
    );
}

#[test]
fn a_dictionary_index_past_the_end_is_rejected_on_load() {
    // Mode has five values in three bits, so index 7 fits the width and
    // misses the dictionary.
    let bytes = sample("decode-dict-index");
    let mut bad = bytes.clone();
    set_raw(&mut bad, Column::Mode, 0, 7);
    let scratch = Scratch::new("decode-dict-index-lazy");
    write_catalog(&scratch.path, &resigned(bad.clone()));
    let catalog = LazyCatalog::open(&scratch.path).unwrap().unwrap();
    assert!(matches!(
        catalog.project(&[Section::Mode]),
        Err(OpenError::Decode(DecodeError::Corrupt("mode")))
    ));
    assert_eq!(
        Catalog::from_bytes(resigned(bad)).err(),
        Some(DecodeError::Corrupt("mode"))
    );
}

#[test]
fn a_dictionary_base_that_reaches_past_the_end_is_rejected() {
    // Owner has two values in one bit, so its check reads no index; a base
    // of 1, or one that wraps, moves the indices past the end and must make
    // it read them all.
    let bytes = sample("decode-dict-base");
    for base in [1, u64::MAX] {
        let mut bad = bytes.clone();
        set_descriptor(&mut bad, Column::Owner, 0, &base.to_le_bytes());
        assert_eq!(
            Catalog::from_bytes(resigned(bad)).err(),
            Some(DecodeError::Corrupt("owner")),
            "base {base}"
        );
    }
}

#[test]
fn counts_that_cannot_hold_are_rejected_at_open() {
    // More directories than inodes, and the id space's "none" as a count.
    let bytes = sample("decode-counts");
    let inodes = u32::from_le_bytes(bytes[28..32].try_into().unwrap());
    for (at, value) in [(24, inodes + 1), (28, u32::MAX), (32, u32::MAX)] {
        let mut bad = bytes.clone();
        bad[at..at + 4].copy_from_slice(&value.to_le_bytes());
        if at == 28 || at == 32 {
            bad[at + 44..at + 48].copy_from_slice(&value.to_le_bytes());
        }
        assert_eq!(
            Catalog::from_bytes(resigned(bad)).err(),
            Some(DecodeError::Corrupt("counts")),
            "at {at}"
        );
    }
}

#[test]
fn header_errors_say_what_is_wrong() {
    let bytes = sample("decode-header");
    let mut magic = bytes.clone();
    magic[0] = b'X';
    assert_eq!(
        Catalog::from_bytes(magic).err(),
        Some(DecodeError::NotACatalog)
    );
    let mut version = bytes;
    version[8..12].copy_from_slice(&99u32.to_le_bytes());
    assert_eq!(
        Catalog::from_bytes(version).err(),
        Some(DecodeError::Version(99))
    );
}

/// Every public accessor of catalog content, keyed by the sections its doc
/// says it needs, exercised over every id the sample has. No sections is an
/// accessor that reads only the head of the file. The load-state probes
/// `is_loaded` and `bytes_read` are left out: they report on the reader and
/// read no section.
type Accessor = (&'static [Section], &'static str, fn(&Catalog) -> usize);

const ACCESSORS: &[Accessor] = {
    use Section::*;
    fn inodes(c: &Catalog) -> impl Iterator<Item = InoId> {
        (0..c.inode_count()).map(InoId)
    }
    fn dirs(c: &Catalog) -> impl Iterator<Item = InoId> {
        (0..c.dir_count()).map(InoId)
    }
    fn ids(c: &Catalog) -> impl Iterator<Item = NameId> {
        (0..c.name_count()).map(NameId)
    }
    &[
        (&[], "counts", |c| {
            (c.dir_count() + c.inode_count() + c.name_count() + c.doc_count()) as usize
                + c.next_doc().0 as usize
                + c.next_inode().0 as usize
                + c.next_name().0 as usize
                + c.sniffer_version() as usize
                + c.head_len() as usize
                + c.section_sizes()
                    .map(|(_, len)| len as usize)
                    .sum::<usize>()
                + c.column_widths()
                    .map(|(_, width, dict)| (width + dict) as usize)
                    .sum::<usize>()
        }),
        (&[NameHeap], "name_heap", |c| c.name_heap().len()),
        (&[Names], "names", |c| c.names().map(|(_, b)| b.len()).sum()),
        (&[Names], "name", |c| {
            ids(c).map(|i| c.name(i).bytes.len()).sum()
        }),
        (&[Names], "name_start", |c| {
            ids(c).map(|i| c.name_start(i)).sum()
        }),
        (&[Names], "child", |c| {
            ids(c).map(|i| c.child(i).0 as usize).sum()
        }),
        (&[Names], "children", |c| {
            dirs(c).map(|d| c.children(d).count()).sum()
        }),
        (&[Names], "lookup", |c| {
            ids(c)
                .filter(|&i| c.lookup(c.name(i).parent, c.name(i).bytes).is_some())
                .count()
        }),
        (&[DirNames], "dir_name", |c| {
            dirs(c).filter_map(|d| c.dir_name(d)).count()
        }),
        (&[Roots], "roots", |c| c.roots().map(|(_, p)| p.len()).sum()),
        (&[Roots], "dir_path", |c| {
            dirs(c)
                .map(|d| {
                    let mut out = Vec::new();
                    c.dir_path(d, &mut out);
                    out.len()
                })
                .sum()
        }),
        (&[Roots], "path", |c| {
            ids(c)
                .map(|i| {
                    let mut out = Vec::new();
                    c.path(i, &mut out);
                    out.len()
                })
                .sum()
        }),
        (&[Entries], "entry_count", |c| {
            dirs(c).filter_map(|d| c.entry_count(d)).count()
        }),
        (&[Traversed], "is_traversed", |c| {
            dirs(c).filter(|&d| c.is_traversed(d)).count()
        }),
        (&Section::INODE, "inode", |c| {
            inodes(c).map(|i| c.inode(i).stat.ino as usize).sum()
        }),
        (&[Size], "size", |c| {
            inodes(c).map(|i| c.size(i) as usize).sum()
        }),
        (&[Mtime], "mtime", |c| {
            inodes(c).map(|i| c.mtime(i).unsigned_abs() as usize).sum()
        }),
        (&[Ctime], "ctime", |c| {
            inodes(c).map(|i| c.ctime(i).unsigned_abs() as usize).sum()
        }),
        (&[Mode], "mode", |c| {
            inodes(c).map(|i| c.mode(i) as usize).sum()
        }),
        (&[Owner], "owner", |c| {
            inodes(c).map(|i| c.owner(i).1 as usize).sum()
        }),
        (&[Nlink], "nlink", |c| {
            inodes(c).map(|i| c.nlink(i) as usize).sum()
        }),
        (&[Doc], "doc", |c| {
            inodes(c).filter_map(|i| c.doc(i)).count()
        }),
        (&[States], "state", |c| {
            inodes(c).map(|i| c.state(i) as usize).sum()
        }),
        (&[Links], "link_target", |c| {
            inodes(c).filter_map(|i| c.link_target(i)).count()
        }),
        (&[Links], "kind", |c| {
            inodes(c).map(|i| c.kind(i) as usize).sum()
        }),
        (&[WorkTrees], "work_trees", |c| {
            c.work_trees().map(|w| w.common_dir.len()).sum()
        }),
        (&[WorkTrees], "work_tree", |c| {
            dirs(c).filter_map(|d| c.work_tree(d)).count()
        }),
        (&[RetainedAt], "retained_at", |c| {
            dirs(c).filter_map(|d| c.retained_at(d)).count()
        }),
        (&[Policy], "policy", |c| {
            c.policy().into_iter().map(usize::from).sum()
        }),
        (&[DocRefs], "doc_references", |c| {
            c.docs()
                .filter_map(|(id, _)| c.doc_references(id))
                .map(|n| n as usize)
                .sum()
        }),
        (&[Docs], "docs", |c| c.docs().count()),
        (&[Docs], "doc_hash", |c| {
            (0..c.next_doc().0)
                .filter_map(|d| c.doc_hash(crate::DocId(d)))
                .count()
        }),
    ]
};

#[test]
fn every_accessor_needs_only_the_section_it_documents() {
    // A section's load must bring everything its accessors read (as Links
    // brings Strings); otherwise a caller that loads exactly what the doc
    // says panics on a section it never heard of. One fresh open per
    // accessor, so nothing loaded for another can hide a gap.
    let scratch = Scratch::new("decode-accessors");
    write_catalog(&scratch.path, &sample("decode-accessors-src"));
    for &(sections, name, call) in ACCESSORS {
        let catalog = LazyCatalog::open(&scratch.path).unwrap().unwrap();
        let catalog = catalog.project(sections).unwrap();
        let touched = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| call(&catalog)))
            .unwrap_or_else(|_| panic!("{name} read a section loading {sections:?} did not load"));
        assert!(touched > 0, "{name}: the sample must exercise it");
    }
}

/// 4a changes the child interpretation and adds a section; v2 must be
/// rejected by the version check before any old columns are decoded.
#[test]
fn the_previous_packed_format_requires_reindexing() {
    let mut bytes = sample("decode-v2");
    bytes[8..12].copy_from_slice(&2u32.to_le_bytes());
    assert_eq!(
        Catalog::from_bytes(resigned(bytes)).err(),
        Some(DecodeError::Version(2))
    );
}

/// Reserved name tags are accepted only for the seven live file types. The
/// tombstone tag is reserved and has no published read semantics.
#[test]
fn ignored_tags_and_special_rows_validate_before_access() {
    use crate::{Kind, Target};
    let scratch = Scratch::new("decode-ignored");
    let catalog = commit(&scratch.path, |txn| {
        let mut w = txn.batch();
        let root = w.root(b"/r", dir_stat(1));
        w.entry_count(root, 8);
        for (i, kind) in [
            Kind::Dir,
            Kind::File,
            Kind::Symlink,
            Kind::Fifo,
            Kind::Socket,
            Kind::Block,
            Kind::Character,
        ]
        .into_iter()
        .enumerate()
        {
            w.ignored(root, format!("ignored-{i}").as_bytes(), kind);
        }
        w.file(
            root,
            b"visible",
            Stat {
                mode: 0o010_600,
                ..file_stat(2)
            },
            Content::Unindexed,
        );
        txn.add(w);
    });
    for (i, kind) in [
        Kind::Dir,
        Kind::File,
        Kind::Symlink,
        Kind::Fifo,
        Kind::Socket,
        Kind::Block,
        Kind::Character,
    ]
    .into_iter()
    .enumerate()
    {
        assert_eq!(
            catalog.name(NameId(i as u32)).target(),
            Target::Ignored(kind)
        );
    }
    assert_eq!(catalog.inode_count(), 2);
    assert_eq!(catalog.entry(NameId(7)).kind, Kind::Fifo);
    assert_eq!(
        catalog.resolve(b"/r/ignored-1").unwrap().target,
        Target::Ignored(Kind::File)
    );
    for path in [
        b"/r/ignored-1/".as_slice(),
        b"/r/visible/.",
        b"/r/missing",
        b"/r/../r",
    ] {
        assert!(catalog.resolve(path).is_none(), "{path:?}");
    }
    let marker = catalog.resolve(b"/r/.///ignored-0/child").unwrap();
    assert_eq!(marker.target, Target::Ignored(Kind::Dir));
    assert_eq!(marker.remainder, b"child");
    let original = std::fs::read(super::snapshot(&scratch.path)).unwrap();
    let mut tombstone = original.clone();
    // The mixed block spans a real id and high tags, so it has room for all
    // u32 values; set_raw takes the value relative to that block's base.
    let layout = format::decode_table(&tombstone, tombstone.len() as u64).unwrap();
    let placed = layout.columns[Column::NameChild as usize];
    let at = section_start(&tombstone, Section::Names) + placed.start;
    let base = u64::from_le_bytes(tombstone[at..at + 8].try_into().unwrap());
    set_raw(
        &mut tombstone,
        Column::NameChild,
        0,
        u64::from(format::NONE - 8) - base,
    );
    assert_eq!(
        Catalog::from_bytes(resigned(tombstone)).err(),
        Some(DecodeError::Corrupt("names"))
    );
    for kind in [0u32, 2, 7, u32::MAX] {
        let mut bad = original.clone();
        let at = section_start(&bad, Section::Specials) + 4;
        bad[at..at + 4].copy_from_slice(&kind.to_le_bytes());
        assert_eq!(
            Catalog::from_bytes(resigned(bad)).err(),
            Some(DecodeError::Corrupt("specials"))
        );
    }
}

/// Sol round 1, P7: converting a catalog large enough to build its
/// resident names on several threads gives the same names, and for a
/// corrupt section the same first error as a serial load, whether its
/// helper threads start or not.
#[test]
fn a_resident_conversion_is_the_same_whatever_threads_start() {
    use crate::fan_out::seam::Seams;
    use std::sync::Arc;
    use std::sync::atomic::Ordering;

    let scratch = Scratch::new("decode-resident-threads");
    commit(&scratch.path, |txn| {
        let mut w = txn.batch();
        let root = w.root(b"/r", dir_stat(1));
        for i in 0..20_000u64 {
            let name = format!("f{:05}.{}", i * 7919 % 20_000, i % 7);
            let content = Content::Hashed(hash((i % 200) as u8));
            w.file(root, name.as_bytes(), file_stat(10 + i), content);
        }
        txn.add(w);
    });
    let bytes = std::fs::read(super::snapshot(&scratch.path)).unwrap();
    let corrupt = Scratch::new("decode-resident-threads-corrupt");
    // What converting `dir` gives with helpers from `fail_from` refused:
    // the resident names, or the error; and how many spawns were asked.
    let convert = |dir: &Path, fail_from: Option<usize>| {
        // Four cores whatever the machine has, so the build is parallel
        // with one available CPU too.
        let seams = Seams {
            fail_from,
            cores: Some(4),
            ..Seams::default()
        };
        let asked = Arc::clone(&seams.asked);
        let _seams = seams.set();
        let converted = match LazyCatalog::open(dir) {
            Ok(Some(catalog)) => catalog.into_resident(),
            Ok(None) => panic!("no catalog"),
            Err(e) => Err(e),
        };
        let names = converted
            .map(|catalog| {
                let names = catalog.resident_names().unwrap();
                (0..names.distinct_count())
                    .map(|key| names.distinct_name(key).to_vec())
                    .collect::<Vec<_>>()
            })
            .map_err(|e| format!("{e:?}"));
        (names, asked.load(Ordering::Relaxed))
    };
    let (clean, asked) = convert(&scratch.path, None);
    assert!(clean.as_ref().unwrap().len() >= 20_000);
    assert!(asked > 0, "a large catalog builds on several threads");
    for fail_from in [0, 1] {
        assert_eq!(convert(&scratch.path, Some(fail_from)).0, clean);
    }
    let layout = format::decode_table(&bytes, bytes.len() as u64).unwrap();
    let mut refused = 0;
    for section in SECTIONS {
        let (start, end) = layout.range(section);
        if start == end {
            continue;
        }
        let mut flipped = bytes.clone();
        flipped[(start + end) / 2] ^= 0x10;
        write_catalog(&corrupt.path, &flipped);
        let serial = LazyCatalog::open(&corrupt.path)
            .map(|catalog| catalog.unwrap())
            .and_then(|catalog| catalog.load_all())
            .map(drop)
            .map_err(|e| format!("{e:?}"));
        refused += usize::from(serial.is_err());
        for fail_from in [None, Some(0), Some(1)] {
            let (converted, _) = convert(&corrupt.path, fail_from);
            assert_eq!(
                converted.map(drop),
                serial,
                "{section:?}, helpers from {fail_from:?} refused"
            );
        }
    }
    assert!(refused > SECTIONS.len() / 2, "{refused} sections refused");
}

/// A catalog too small to build on several threads converts on the calling
/// thread alone.
#[test]
fn a_small_resident_conversion_starts_no_thread() {
    use crate::fan_out::seam::Seams;
    use std::sync::atomic::Ordering;

    let bytes = sample("decode-resident-small");
    let scratch = Scratch::new("decode-resident-small-lazy");
    write_catalog(&scratch.path, &bytes);
    let seams = Seams::default();
    let asked = std::sync::Arc::clone(&seams.asked);
    let _seams = seams.set();
    let catalog = LazyCatalog::open(&scratch.path).unwrap().unwrap();
    catalog.into_resident().unwrap();
    assert_eq!(asked.load(Ordering::Relaxed), 0);
}

/// A names table checked in row ranges on several threads fails as one pass
/// does. The table is laid out so that each range's edge falls where the
/// seeding rows matter: a parent change between the two seed rows, then
/// at the edge itself, then between the seed rows again, with directory
/// children in every range. Every row near an edge, and the table's ends,
/// gets each corruption below, and each must be rejected the same way; so
/// must one NUL too many in each quarter of the heap, which only the NUL
/// count sees, and pairs of errors in different ranges, where the first in
/// row order, or a wrong NUL count before either, must win.
#[test]
fn a_names_table_checked_in_ranges_fails_as_one_pass_does() {
    use crate::fan_out::seam::Seams;
    use std::sync::Arc;
    use std::sync::atomic::Ordering;

    // Under the root, in name order: directories a to d (ids 1 to 4); then
    // a's files; b's files and directory s (5); c's files and t (6); d's
    // files and z (7); z's files and yy (8). s, t and yy are empty.
    let (a, b, c, d, z) = (10_043, 10_048, 10_046, 4_900, 4_955);
    let files = |count: usize| (0..count).map(|i| format!("f{i:05}").into_bytes());
    let mut rows: Vec<(u64, Vec<u8>)> = [b"a", b"b", b"c", b"d"]
        .into_iter()
        .map(|name| (0, name.to_vec()))
        .collect();
    rows.extend(files(a).map(|name| (1, name)));
    rows.extend(files(b).chain([b"s".to_vec()]).map(|name| (2, name)));
    rows.extend(files(c).chain([b"t".to_vec()]).map(|name| (3, name)));
    rows.extend(files(d).chain([b"z".to_vec()]).map(|name| (4, name)));
    rows.extend(files(z).chain([b"yy".to_vec()]).map(|name| (7, name)));
    assert_eq!(rows.len(), 40_000);
    let scratch = Scratch::new("decode-names-ranges");
    commit(&scratch.path, |txn| {
        let mut w = txn.batch();
        let root = w.root(b"/r", dir_stat(1));
        let mut ino = 10;
        let mut stat = || {
            ino += 1;
            file_stat(ino)
        };
        let [a_dir, b_dir, c_dir, d_dir] = [b"a", b"b", b"c", b"d"]
            .map(|name| w.dir(root, name, dir_stat(2 + u64::from(name[0]))));
        w.dir(b_dir, b"s", dir_stat(200));
        w.dir(c_dir, b"t", dir_stat(201));
        let z_dir = w.dir(d_dir, b"z", dir_stat(202));
        w.dir(z_dir, b"yy", dir_stat(203));
        for (dir, count) in [(a_dir, a), (b_dir, b), (c_dir, c), (d_dir, d), (z_dir, z)] {
            for name in files(count) {
                w.file(dir, &name, stat(), Content::Unindexed);
            }
        }
        txn.add(w);
    });
    let bytes = std::fs::read(super::snapshot(&scratch.path)).unwrap();
    // The decode's result on `cores` cores, and whether it asked for helpers.
    let decode = |bytes: &[u8], cores| {
        let seams = Seams {
            cores: Some(cores),
            ..Seams::default()
        };
        let asked = Arc::clone(&seams.asked);
        let _seams = seams.set();
        let result = Catalog::from_bytes(resigned(bytes.to_vec())).map(drop);
        (result, asked.load(Ordering::Relaxed) > 0)
    };
    assert_eq!(decode(&bytes, 1), (Ok(()), false));
    assert_eq!(decode(&bytes, 4), (Ok(()), true));
    // The heap is the names in row order, each with its NUL.
    let heap = section_start(&bytes, Section::NameHeap);
    let mut offsets = Vec::new();
    let mut expected = Vec::new();
    for (_, name) in &rows {
        offsets.push(expected.len() as u64);
        expected.extend_from_slice(name);
        expected.push(0);
    }
    let len = expected.len() as u64;
    // A heap that splits unevenly in four, so no quarter's NUL count may
    // round its end down.
    assert_eq!(len % 4, 1);
    assert_eq!(&bytes[heap..heap + expected.len()], expected);
    let at = |row: usize| heap + offsets[row] as usize;
    // Four threads take ranges of 10,048 rows, the 40,000 rounded up to
    // whole runs. A parent changes between rows 10,046 and 10,047, at
    // 20,096, and between 30,142 and 30,143.
    let edges = [10_048, 20_096, 30_144];
    assert_eq!(
        edges.map(|edge| (rows[edge - 2].0, rows[edge - 1].0, rows[edge].0)),
        [(1, 2, 2), (2, 2, 3), (3, 4, 4)]
    );
    let near = edges
        .into_iter()
        .flat_map(|edge| edge - 3..edge + 2)
        .chain([1, rows.len() - 2, rows.len() - 1]);
    let mut cases: Vec<(String, Vec<u8>)> = Vec::new();
    let mut case = |label: String, change: &dyn Fn(&mut Vec<u8>) -> bool| {
        let mut corrupt = bytes.clone();
        if change(&mut corrupt) && corrupt != bytes {
            cases.push((label, corrupt));
        }
    };
    for row in near {
        let last = row + 1 == rows.len();
        let offset = offsets[row];
        let mut values = vec![
            offsets[row - 1],
            offsets[row - 1] + 1,
            offset - 1,
            len - 1,
            len,
            len + 7,
            0,
        ];
        if !last {
            values.extend([offset + 1, offsets[row + 1]]);
        }
        for value in values {
            case(format!("row {row} offset {value}"), &|b| {
                set_value(b, Column::NameOffset, row, value)
            });
        }
        let parent = rows[row].0;
        for value in [parent.wrapping_sub(1), parent + 1, 9, u64::from(u32::MAX)] {
            if value == 0 || row + 1 < rows.len() && rows[row + 1].0 > parent {
                // Moving the last of a directory's names to the next
                // parent, or the root, can leave the table in order.
                continue;
            }
            case(format!("row {row} parent {value}"), &|b| {
                set_value(b, Column::NameParent, row, value)
            });
        }
        for byte in [b'a', b'~', 0] {
            let first = rows[row - 1].0 != rows[row].0;
            let closing = last || rows[row + 1].0 != rows[row].0;
            if byte == b'a' && first || byte == b'~' && closing {
                // The first or last of its directory's names: still in
                // order.
                continue;
            }
            case(format!("row {row} first byte {byte}"), &|b| {
                b[at(row)] = byte;
                true
            });
        }
        case(format!("row {row} previous name unterminated"), &|b| {
            b[at(row) - 1] = b'x';
            true
        });
    }
    // One NUL too many in each quarter of the heap, at the end of a name
    // ending in 0 that is not the first of its directory: "f10050" becomes
    // "f1005", still between "f10049" and "f10051".
    for quarter in 0..4 {
        let from = quarter * len / 4 + 64;
        let row = (0..rows.len())
            .find(|&r| {
                offsets[r] >= from
                    && rows[r].1.len() == 6
                    && rows[r].1[5] == b'0'
                    && rows[r - 1].0 == rows[r].0
                    && rows[r + 1].0 == rows[r].0
            })
            .unwrap();
        case(format!("row {row} extra NUL"), &|b| {
            b[at(row) + 5] = 0;
            true
        });
    }
    // A sibling-order error in the first range and an offset error in the
    // second; an offset error in the first and one NUL too many in the last.
    // A one-thread decode runs the same code, so these say what must win.
    let mut two = bytes.clone();
    two[at(5)] = b'a';
    assert!(set_value(
        &mut two,
        Column::NameOffset,
        10_100,
        offsets[10_000]
    ));
    assert_eq!(decode(&two, 4).0, Err(DecodeError::Corrupt("name order")));
    cases.push(("two: order, then offset".into(), two));
    let mut two = bytes.clone();
    assert!(set_value(&mut two, Column::NameOffset, 3, 0));
    assert_eq!(decode(&two, 4).0, Err(DecodeError::Corrupt("names")));
    two[at(35_010) + 5] = 0;
    assert_eq!(decode(&two, 4).0, Err(DecodeError::Corrupt("name order")));
    cases.push(("two: offset, then NUL count".into(), two));
    // Every corruption the loops above make changes the file; one that
    // stopped doing so would drop out here.
    assert_eq!(cases.len(), 274);
    for (label, case) in &cases {
        let (serial, _) = decode(case, 1);
        assert!(serial.is_err(), "{label}: accepted");
        assert_eq!(decode(case, 4).0, serial, "{label}");
    }
}

/// A tree answers every namespace accessor as the whole catalog does, and
/// each stored field exactly when it was opened with it, `None` otherwise;
/// a field it was not opened with is never read from the file.
#[test]
fn a_tree_agrees_with_the_whole_catalog_and_holds_only_its_fields() {
    use crate::{Fields, Target};
    let scratch = Scratch::new("decode-tree");
    sample_in(&scratch.path);
    let whole = Catalog::open(&scratch.path).unwrap().unwrap();
    let singles = [
        Fields::IDENTITY,
        Fields::SIZE,
        Fields::MTIME,
        Fields::MTIME_NSEC,
        Fields::CTIME,
        Fields::CTIME_NSEC,
        Fields::MODE,
        Fields::OWNER,
        Fields::NLINK,
        Fields::REVEALED,
    ];
    let namespace = LazyCatalog::open(&scratch.path).unwrap().unwrap();
    namespace.tree(Fields::NONE).unwrap();
    for fields in [Fields::NONE, Fields::ALL].into_iter().chain(singles) {
        let lazy = LazyCatalog::open(&scratch.path).unwrap().unwrap();
        let tree = lazy.tree(fields).unwrap();
        let read = lazy.bytes_read();
        // Exactly the namespace and the fields' own sections: never a
        // document section, and never a field the walk did not ask for.
        let mut expected = vec![
            Section::Names,
            Section::NameHeap,
            Section::DirNames,
            Section::Entries,
            Section::Roots,
            Section::Strings,
            Section::Links,
            Section::Specials,
        ];
        for (field, sections) in [
            (Fields::IDENTITY, &[Section::Dev, Section::Ino][..]),
            (Fields::SIZE, &[Section::Size]),
            (Fields::MTIME, &[Section::Mtime]),
            (Fields::MTIME_NSEC, &[Section::MtimeNs]),
            (Fields::CTIME, &[Section::Ctime]),
            (Fields::CTIME_NSEC, &[Section::CtimeNs]),
            (Fields::MODE, &[Section::Mode]),
            (Fields::OWNER, &[Section::Owner]),
            (Fields::NLINK, &[Section::Nlink]),
            (Fields::REVEALED, &[Section::Revealed]),
        ] {
            if fields.contains(field) {
                expected.extend_from_slice(sections);
            }
        }
        for section in SECTIONS {
            assert_eq!(
                lazy.is_loaded(section),
                expected.contains(&section),
                "{fields:?} {section:?}"
            );
        }
        if fields == Fields::NONE {
            assert_eq!(read, namespace.bytes_read());
        } else {
            assert!(read > namespace.bytes_read(), "{fields:?} reads its field");
        }
        assert_eq!(tree.fields(), fields);
        assert_eq!(tree.generation(), whole.generation());
        assert!(tree.roots().eq(whole.roots()));
        let mut path = Vec::new();
        for (id, bytes) in whole.names() {
            assert_eq!(tree.lookup(whole.name(id).parent, bytes), Some(id));
            path.clear();
            whole.path(id, &mut path);
            assert_eq!(tree.resolve(&path), whole.resolve(&path));
            let revealed = fields.contains(Fields::REVEALED);
            assert_eq!(
                tree.is_revealed(id),
                revealed.then(|| whole.is_revealed(id))
            );
        }
        for id in (0..whole.next_inode().0).map(InoId) {
            assert_eq!(tree.kind(id), whole.kind(id));
            assert_eq!(tree.link_target(id), whole.link_target(id));
            let target = Target::Inode(id);
            assert_eq!(tree.contents(target), whole.contents(target));
            if whole.is_directory(id) {
                assert!(tree.is_directory(id));
                assert!(tree.entries(id).eq(whole.entries(id)));
                assert_eq!(tree.has_children(id), whole.has_children(id));
                assert_eq!(tree.entry_count(id), whole.entry_count(id));
            }
            let has = |field| fields.contains(field);
            assert_eq!(
                tree.identity(id),
                has(Fields::IDENTITY).then(|| whole.identity(id))
            );
            assert_eq!(tree.size(id), has(Fields::SIZE).then(|| whole.size(id)));
            assert_eq!(tree.mtime(id), has(Fields::MTIME).then(|| whole.mtime(id)));
            assert_eq!(
                tree.mtime_nsec(id),
                has(Fields::MTIME_NSEC).then(|| whole.mtime_nsec(id))
            );
            assert_eq!(tree.ctime(id), has(Fields::CTIME).then(|| whole.ctime(id)));
            assert_eq!(
                tree.ctime_nsec(id),
                has(Fields::CTIME_NSEC).then(|| whole.ctime_nsec(id))
            );
            assert_eq!(tree.mode(id), has(Fields::MODE).then(|| whole.mode(id)));
            assert_eq!(tree.owner(id), has(Fields::OWNER).then(|| whole.owner(id)));
            assert_eq!(tree.nlink(id), has(Fields::NLINK).then(|| whole.nlink(id)));
        }
    }
}
