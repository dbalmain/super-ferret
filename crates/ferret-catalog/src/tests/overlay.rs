//! Semantic damage has valid wire checksums. Both the writer and the ordinary
//! effective reader must reject it, after the real shared record decoder.
use super::{SNIFFER, Scratch, commit, dir_stat, file_stat, hash};
use crate::log::{ChangeSet, Family, Published, Record, Writer};
use crate::{Catalog, Content, ContentState, InoId, Kind, NameId, Section, Transaction};
use std::fs;
fn fixture(label: &str) -> Scratch {
    let s = Scratch::new(label);
    commit(&s.path, |tx| {
        let mut b = tx.batch();
        let r = b.root(b"/r", dir_stat(1));
        b.entry_count(r, 2);
        b.file(r, b"old", file_stat(2), Content::Hashed(hash(1)));
        b.ignored(r, b"zz-ignored", Kind::File);
        tx.add(b);
    });
    s
}
fn changes(s: &Scratch, records: Vec<Record>) -> ChangeSet {
    let p = Published::open(&s.path).unwrap().unwrap();
    ChangeSet {
        records,
        counters: p.counters(),
        counts: p.counts(),
    }
}
/// Births and deaths the damage rows already contain. Applied to the
/// published counts so a live-count check does not report instead of the
/// row's label. Inodes, names, directories, documents.
fn count_delta(case: &str) -> [i32; 4] {
    match case {
        "deleted inode still named" | "name points at deleted inode" => [-1, 0, 0, -1],
        "live file with zero names" => [0, -1, 0, 0],
        _ => [0, 0, 0, 0],
    }
}
fn shift_counts(c: &mut ChangeSet, delta: [i32; 4]) {
    for (count, delta) in c.counts.iter_mut().zip(delta) {
        *count = count.checked_add_signed(delta).unwrap();
    }
}
fn signed(s: &Scratch, c: &ChangeSet) {
    let mut m = crate::read::read_manifest(&s.path).unwrap().unwrap();
    let seq = m.generation.sequence + 1;
    let bytes = crate::log::encode(c, seq, m.generation.sequence).unwrap();
    let mut file = fs::read(s.path.join("changes.0")).unwrap();
    file.extend(bytes);
    m.generation.sequence = seq;
    m.counters = c.counters;
    m.counts = c.counts;
    m.log_end = file.len() as u64;
    fs::write(s.path.join("changes.0"), file).unwrap();
    fs::write(s.path.join("current"), m.encode()).unwrap();
}
/// The label of a corruption error, `None` for any other result.
fn corrupt(result: Result<(), crate::OpenError>) -> Option<&'static str> {
    match result {
        Err(crate::OpenError::Decode(crate::DecodeError::Corrupt(label))) => Some(label),
        _ => None,
    }
}
fn commit_label(w: &mut Writer, c: &ChangeSet) -> Option<&'static str> {
    match w.commit(w.generation(), c) {
        Err(crate::log::Error::Previous(e)) => corrupt(Err(e)),
        Err(crate::log::Error::Invalid(e)) => corrupt(Err(crate::OpenError::Decode(e))),
        Ok(_) => corrupt(Ok(())),
        Err(_) => None,
    }
}
/// Each case names the label of the check that must report it, so deleting
/// that check fails the case even when a later check also rejects the
/// damage. Each is committed over the checkpoint alone, over a checked
/// predecessor (which validates only the new transaction), and read from
/// disk.
#[test]
fn signed_semantic_damage_drives_real_effective_reader_and_writer() {
    let cases: Vec<(&str, &str, Vec<Record>, bool)> = vec![
        (
            "missing root",
            "directory has no root",
            vec![Record::RootDelete { id: 0 }],
            false,
        ),
        (
            "wrong incoming edge",
            "root liveness/incoming edge/duplicate path",
            vec![Record::DirPut {
                id: 0,
                name: Some(0),
                entries: Some(1),
                flags: 4,
                retained_at: None,
            }],
            false,
        ),
        (
            "wrong name references",
            "namespace inode reference count",
            vec![Record::LifePut {
                id: 1,
                kind: Kind::File,
                flags: 0,
                names: 2,
            }],
            // `load_all`, so the reader reaches `validate_all` when the
            // per-transaction reference check does not report first.
            true,
        ),
        // The file's document and the live counts move with the deletion,
        // so the reference-count check is the one that reports. A `NamePut`
        // in the same transaction is rejected as a dead target before that
        // check; the checkpoint name left in place is the edge it sees.
        (
            "deleted inode still named",
            "namespace inode reference count",
            vec![Record::InodeDelete { id: 1 }, Record::DocDelete { id: 0 }],
            true,
        ),
        // A non-directory cannot declare `names: 0` on the wire. Deleting
        // its only name leaves it live with a real count of zero.
        (
            "live file with zero names",
            "namespace inode reference count",
            vec![Record::NameDelete { id: 0 }],
            true,
        ),
        (
            "name points at deleted inode",
            "name references dead/non-directory inode",
            vec![
                Record::NamePut {
                    revealed: false,
                    id: 0,
                    parent: 0,
                    child: 1,
                    name: b"ghost".to_vec(),
                },
                Record::InodeDelete { id: 1 },
                Record::DocDelete { id: 0 },
            ],
            true,
        ),
        (
            "dead parent",
            "name references dead/non-directory inode",
            vec![Record::NamePut {
                revealed: false,
                id: 0,
                parent: 1,
                child: 1,
                name: b"bad".to_vec(),
            }],
            false,
        ),
        (
            "root is a file",
            "root liveness/incoming edge/duplicate path",
            vec![Record::RootPut {
                id: 1,
                path: b"/file".to_vec(),
            }],
            false,
        ),
        (
            "document hash changed",
            "document hash changed",
            vec![Record::DocPut {
                id: 0,
                references: 1,
                hash: hash(2),
            }],
            true,
        ),
        (
            "wrong document references",
            "document reference count",
            vec![Record::DocPut {
                id: 0,
                references: 2,
                hash: hash(1),
            }],
            true,
        ),
        (
            "link target on file",
            "link target on non-symlink",
            vec![Record::LinkPut {
                id: 1,
                target: b"target".to_vec(),
            }],
            true,
        ),
        (
            "worktree on file",
            "work tree on non-directory inode",
            vec![Record::WorkTreePut {
                id: 1,
                kind: crate::WorkTreeKind::Main,
                common_id: (1, 2),
                path: b"/git".to_vec(),
            }],
            true,
        ),
        (
            "live document count",
            "live document count",
            vec![Record::DocDelete { id: 0 }],
            true,
        ),
        (
            "file inode stored as a symlink",
            "inode/life kind mismatch",
            vec![Record::InodePut {
                id: 1,
                kind: Kind::Symlink,
                state: ContentState::Unindexed,
                doc: None,
                stat: crate::Stat {
                    mode: 0o120777,
                    ..file_stat(2)
                },
            }],
            true,
        ),
    ];
    let mut wrong = Vec::new();
    let expect = |wrong: &mut Vec<_>, case: &str, path: &str, got: Option<&str>, label: &str| {
        if got != Some(label) {
            wrong.push(format!("{case}, {path}: {got:?}"));
        }
    };
    for (case, label, records, full) in cases {
        let s = fixture(&format!("overlay-invalid-{case}"));
        let mut c = changes(&s, records.clone());
        shift_counts(&mut c, count_delta(case));
        let before = fs::read(s.path.join("current")).unwrap();
        let mut w = Writer::open(&s.path).unwrap();
        expect(&mut wrong, case, "writer", commit_label(&mut w, &c), label);
        if fs::read(s.path.join("current")).unwrap() != before {
            wrong.push(format!("{case}: the writer published it"));
        }
        // Over a checked predecessor: a rename that touches nothing the
        // damage does.
        let first = changes(
            &s,
            vec![Record::NamePut {
                revealed: false,
                id: 0,
                parent: 0,
                child: 1,
                name: b"first".to_vec(),
            }],
        );
        w.commit(w.generation(), &first).unwrap();
        let mut after = changes(&s, records);
        shift_counts(&mut after, count_delta(case));
        expect(
            &mut wrong,
            case,
            "after predecessor",
            commit_label(&mut w, &after),
            label,
        );
        drop(w);
        let s = fixture(&format!("overlay-invalid-read-{case}"));
        signed(&s, &c);
        let view = crate::LazyCatalog::open(&s.path).unwrap().unwrap();
        let result = if full {
            view.load_all().map(drop)
        } else {
            view.project(&[Section::Roots]).map(drop)
        };
        expect(&mut wrong, case, "reader", corrupt(result), label);
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}
#[test]
fn birth_fields_and_declared_live_counts_are_checked_before_access() {
    for case in 0..3 {
        let s = fixture(&format!("overlay-birth-{case}"));
        let mut c = changes(
            &s,
            vec![
                Record::LifePut {
                    id: 2,
                    kind: Kind::File,
                    flags: 0,
                    names: 1,
                },
                Record::NamePut {
                    revealed: false,
                    id: 2,
                    parent: 0,
                    child: 2,
                    name: b"new".to_vec(),
                },
            ],
        );
        c.counters[0] += 1;
        c.counters[1] += 1;
        c.counts[0] += 1;
        c.counts[1] += 1;
        if case == 1 {
            c.counts[0] -= 1;
        }
        if case == 2 {
            c.records.retain(|r| !matches!(r, Record::LifePut { .. }));
        }
        signed(&s, &c);
        let view = crate::LazyCatalog::open(&s.path).unwrap().unwrap();
        assert!(view.project(&[Section::Size]).is_err(), "case {case}");
        assert!(!view.is_loaded(Section::Size));
        assert!(!view.is_loaded(Section::Names));
        assert!(!view.is_loaded(Section::NameTable));
    }
}
#[test]
fn unused_payload_damage_does_not_fail_a_name_or_metadata_query() {
    let s = fixture("overlay-lazy-damage");
    let mut w = Writer::open(&s.path).unwrap();
    let c = changes(
        &s,
        vec![
            Record::NamePut {
                revealed: false,
                id: 0,
                parent: 0,
                child: 1,
                name: b"renamed".to_vec(),
            },
            Record::InodePut {
                id: 1,
                kind: Kind::File,
                state: ContentState::Hashed,
                doc: Some(0),
                stat: file_stat(2),
            },
            Record::DocPut {
                id: 0,
                references: 1,
                hash: hash(1),
            },
            Record::WorkTreePut {
                id: 0,
                kind: crate::WorkTreeKind::Main,
                common_id: (1, 2),
                path: b"/git".to_vec(),
            },
        ],
    );
    w.commit(w.generation(), &c).unwrap();
    drop(w);
    let path = s.path.join("changes.0");
    let original = fs::read(&path).unwrap();
    let tx = 64;
    let count = crate::format::u32_at(&original, tx + 12) as usize;
    for family in [Family::Namespace, Family::Inodes, Family::Docs, Family::Aux] {
        let mut bad = original.clone();
        let d = (0..count)
            .map(|i| tx + 64 + i * 48)
            .find(|&d| u16::from_le_bytes([bad[d], bad[d + 1]]) == family as u16)
            .unwrap();
        let offset = tx + crate::format::u64_at(&bad, d + 8) as usize;
        bad[offset] ^= 1;
        fs::write(&path, bad).unwrap();
        let names = crate::LazyCatalog::open(&s.path).unwrap().unwrap();
        if family == Family::Namespace {
            assert!(names.project(&[Section::Roots]).is_err());
            continue;
        }
        let view = names.project(&[Section::Roots]).unwrap();
        assert_eq!(view.name(NameId(0)).bytes, b"renamed");
        assert!(!names.is_loaded(Section::Size));
        assert!(
            names
                .project(&[if family == Family::Inodes {
                    Section::Size
                } else if family == Family::Docs {
                    Section::Docs
                } else {
                    Section::WorkTrees
                }])
                .is_err()
        );
        if matches!(family, Family::Docs | Family::Aux) {
            let meta = crate::LazyCatalog::open(&s.path).unwrap().unwrap();
            let view = meta.project(&[Section::Size]).unwrap();
            assert_eq!(view.size(InoId(1)), file_stat(2).size);
            assert!(!meta.is_loaded(Section::Names));
        }
    }
    fs::write(path, original).unwrap();
}
#[test]
fn pinned_effective_views_and_keep_survive_later_append_and_epoch_unlink() {
    let s = fixture("overlay-pinned-keep");
    let c = changes(
        &s,
        vec![Record::NamePut {
            revealed: false,
            id: 0,
            parent: 0,
            child: 1,
            name: b"first".to_vec(),
        }],
    );
    let mut w = Writer::open(&s.path).unwrap();
    w.commit(w.generation(), &c).unwrap();
    let old = Catalog::open(&s.path).unwrap().unwrap();
    let mut c = c;
    c.records = vec![Record::NamePut {
        revealed: false,
        id: 0,
        parent: 0,
        child: 1,
        name: b"second".to_vec(),
    }];
    w.commit(w.generation(), &c).unwrap();
    drop(w);
    let mut tx = Transaction::begin(&s.path, SNIFFER).unwrap();
    assert_eq!(tx.previous().unwrap().name(NameId(0)).bytes, b"second");
    tx.keep(b"/r").unwrap();
    let new = tx.commit().unwrap();
    assert!(!s.path.join("snapshot.0").exists());
    assert!(!s.path.join("changes.0").exists());
    assert_eq!(old.name(NameId(0)).bytes, b"first");
    assert_eq!(new.name(NameId(0)).bytes, b"second");
    assert_ne!(old.generation().checkpoint, new.generation().checkpoint);
}

#[test]
fn incremental_orphan_and_type_damage_is_rejected_after_a_checked_predecessor() {
    for case in 0..2 {
        let s = fixture(&format!("overlay-incremental-damage-{case}"));
        let mut w = Writer::open(&s.path).unwrap();
        let first = changes(
            &s,
            vec![Record::NamePut {
                revealed: false,
                id: 0,
                parent: 0,
                child: 1,
                name: b"first".to_vec(),
            }],
        );
        w.commit(w.generation(), &first).unwrap();
        let mut bad = changes(
            &s,
            if case == 0 {
                vec![Record::NameDelete { id: 0 }]
            } else {
                vec![
                    Record::InodePut {
                        id: 1,
                        kind: Kind::Symlink,
                        state: ContentState::Unindexed,
                        doc: None,
                        stat: crate::Stat {
                            mode: 0o120777,
                            ..file_stat(2)
                        },
                    },
                    Record::DocDelete { id: 0 },
                ]
            },
        );
        if case == 0 {
            bad.counts[1] -= 1;
        } else {
            bad.counts[3] -= 1;
        }
        let before = fs::read(s.path.join("current")).unwrap();
        assert!(
            w.commit(w.generation(), &bad).is_err(),
            "writer case {case}"
        );
        assert_eq!(fs::read(s.path.join("current")).unwrap(), before);
        drop(w);
        signed(&s, &bad);
        let view = crate::LazyCatalog::open(&s.path).unwrap().unwrap();
        assert!(view.load_all().is_err(), "reader case {case}");
    }
}
#[test]
fn same_sequence_key_removals_and_additions_form_one_run() {
    let s = fixture("overlay-same-sequence-keys");
    let mut w = Writer::open(&s.path).unwrap();
    // Two old keys and one addition occupy different geometric levels if
    // inserted separately. Their equal sequences must still retain the put.
    let mut c = changes(
        &s,
        vec![
            Record::NamePut {
                revealed: false,
                id: 0,
                parent: 0,
                child: 1,
                name: b"old".to_vec(),
            },
            Record::NameDelete { id: 1 },
        ],
    );
    c.counts[1] -= 1;
    w.commit(w.generation(), &c).unwrap();
    for view in [w.view(), Catalog::open(&s.path).unwrap().unwrap()] {
        assert_eq!(view.lookup(InoId(0), b"old"), Some(NameId(0)));
        assert_eq!(view.children(InoId(0)).collect::<Vec<_>>(), vec![NameId(0)]);
        assert_eq!(view.lookup(InoId(0), b"zz-ignored"), None);
    }
}

#[test]
fn listings_follow_the_overlay_only_in_directories_it_touched() {
    let s = Scratch::new("overlay-touched-directories");
    commit(&s.path, |tx| {
        let mut b = tx.batch();
        let r = b.root(b"/r", dir_stat(1));
        let tree: [(&[u8], [&[u8]; 2]); 3] = [
            (b"a", [b"x", b"y"]),
            (b"b", [b"z", b"zz"]),
            (b"c", [b"w", b"ww"]),
        ];
        for (i, (dir, files)) in tree.into_iter().enumerate() {
            let d = b.dir(r, dir, dir_stat(10 + i as u64));
            for (j, file) in files.into_iter().enumerate() {
                let stat = file_stat(20 + 2 * i as u64 + j as u64);
                b.file(d, file, stat, Content::Hashed(hash(i as u8 * 2 + j as u8)));
            }
            b.entry_count(d, 2);
        }
        b.entry_count(r, 3);
        tx.add(b);
    });
    let mut w = Writer::open(&s.path).unwrap();
    let view = w.view();
    let dir = |name: &[u8]| view.name(view.lookup(InoId(0), name).unwrap()).child;
    let (a, b, c) = (dir(b"a"), dir(b"b"), dir(b"c"));
    let x = view.lookup(a, b"x").unwrap();
    let w_name = view.lookup(c, b"w").unwrap();
    let names = |view: &Catalog, dir: InoId| -> Vec<Vec<u8>> {
        view.children(dir)
            .map(|id| view.name(id).bytes.to_vec())
            .collect()
    };
    // `a` only loses a name: its sole key row is the removal.
    let moved = Record::NamePut {
        revealed: false,
        id: x.0,
        parent: b.0,
        child: view.name(x).child.0,
        name: b"x".to_vec(),
    };
    w.commit(w.generation(), &changes(&s, vec![moved])).unwrap();
    // A later transaction touches only `c`; `a` and `b` stay touched.
    let renamed = Record::NamePut {
        revealed: false,
        id: w_name.0,
        parent: c.0,
        child: w.view().name(w_name).child.0,
        name: b"wx".to_vec(),
    };
    w.commit(w.generation(), &changes(&s, vec![renamed]))
        .unwrap();
    for view in [w.view(), Catalog::open(&s.path).unwrap().unwrap()] {
        assert_eq!(names(&view, a), [b"y".to_vec()]);
        assert_eq!(
            names(&view, b),
            [b"x".to_vec(), b"z".to_vec(), b"zz".to_vec()]
        );
        assert_eq!(names(&view, c), [b"ww".to_vec(), b"wx".to_vec()]);
        assert_eq!(
            names(&view, InoId(0)),
            [b"a".to_vec(), b"b".to_vec(), b"c".to_vec()]
        );
    }
}

#[test]
fn removing_a_directory_incoming_edge_requires_retiring_or_reparenting_it() {
    let s = Scratch::new("overlay-dir-orphan");
    commit(&s.path, |tx| {
        let mut b = tx.batch();
        let r = b.root(b"/r", dir_stat(1));
        let d = b.dir(r, b"dir", dir_stat(2));
        b.entry_count(r, 1);
        b.entry_count(d, 0);
        tx.add(b);
    });
    let mut w = Writer::open(&s.path).unwrap();
    let name = w.view().lookup(InoId(0), b"dir").unwrap();
    let mut c = changes(&s, vec![Record::NameDelete { id: name.0 }]);
    c.counts[1] -= 1;
    assert!(w.commit(w.generation(), &c).is_err());
    drop(w);
    signed(&s, &c);
    let view = crate::LazyCatalog::open(&s.path).unwrap().unwrap();
    assert!(view.project(&[Section::Roots]).is_err());
}

#[test]
fn document_reference_dependencies_load_effective_fields_and_check_bindings() {
    for bad_refs in [false, true] {
        let s = fixture(&format!("overlay-partial-docs-{bad_refs}"));
        let c = changes(
            &s,
            vec![
                Record::DocPut {
                    id: 0,
                    references: if bad_refs { 2 } else { 1 },
                    hash: hash(1),
                },
                Record::InodePut {
                    id: 1,
                    kind: Kind::File,
                    state: ContentState::Hashed,
                    doc: Some(0),
                    stat: file_stat(2),
                },
            ],
        );
        if bad_refs {
            signed(&s, &c);
        } else {
            let mut w = Writer::open(&s.path).unwrap();
            w.commit(w.generation(), &c).unwrap();
        }
        for sections in [
            &[Section::DocRefs][..],
            &[Section::Size, Section::Docs],
            &[Section::Docs, Section::Size],
        ] {
            let view = crate::LazyCatalog::open(&s.path).unwrap().unwrap();
            let result = view.project(sections);
            if bad_refs {
                assert!(result.is_err(), "{sections:?}");
                assert!(!view.is_loaded(Section::DocRefs));
            } else {
                let loaded = result.unwrap();
                assert_eq!(loaded.doc(InoId(1)), Some(crate::DocId(0)));
                assert_eq!(loaded.doc_references(crate::DocId(0)), Some(1));
                assert!(!view.is_loaded(Section::Names));
            }
        }
    }
}

#[test]
fn root_paths_apply_committed_root_changes_without_loading_names() {
    let s = fixture("routing-root-delta");
    let c = changes(
        &s,
        vec![Record::RootPut {
            id: 0,
            path: b"/moved".to_vec(),
        }],
    );
    let mut writer = Writer::open(&s.path).unwrap();
    writer.commit(writer.generation(), &c).unwrap();
    let view = crate::LazyCatalog::open(&s.path).unwrap().unwrap();
    assert_eq!(view.root_paths().unwrap(), [b"/moved".to_vec()]);
    assert!(!view.is_loaded(Section::Names));
    let loaded = view.project(&[Section::Roots]).unwrap();
    assert_eq!(
        loaded
            .roots()
            .map(|(_, path)| path.to_vec())
            .collect::<Vec<_>>(),
        view.root_paths().unwrap()
    );
}
