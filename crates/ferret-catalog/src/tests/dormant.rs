//! Dormant document permissions through transactions, log replay and
//! checkpoints.
use super::{SNIFFER, Scratch, commit, dir_stat, file_stat, hash, reopen};
use crate::log::{ChangeSet, Record};
use crate::{Catalog, Content, ContentState, Coverage, DocId, InoId, Kind, WriterSession};

fn fixture(label: &str, count: u8) -> Scratch {
    let scratch = Scratch::new(label);
    commit(&scratch.path, |tx| {
        let mut batch = tx.batch();
        let root = batch.root(b"/r", dir_stat(1));
        for n in 0..count {
            batch.file(
                root,
                &[b'a' + n],
                file_stat(u64::from(n) + 2),
                Content::Hashed(hash(n)),
            );
        }
        tx.add(batch);
    });
    scratch
}

fn session(s: &Scratch) -> WriterSession {
    let mut session = WriterSession::open(&s.path).unwrap();
    session.set_compaction_limits(crate::CompactionLimits {
        log_bytes: u64::MAX,
        records: u64::MAX,
        dirty_percent: u32::MAX,
        dead_percent: u32::MAX,
    });
    session.set_coverage(Some(Coverage::new(u32::MAX, vec![])));
    session
}

fn changes(view: &Catalog, records: Vec<Record>, live: u32) -> ChangeSet {
    ChangeSet {
        records,
        counters: [view.next_inode().0, view.next_name().0, view.next_doc().0],
        counts: [
            view.inode_count(),
            view.name_count(),
            view.dir_count(),
            live,
        ],
    }
}

fn inode(view: &Catalog, doc: u32, content: bool) -> Record {
    let id = InoId(doc + 1);
    Record::InodePut {
        id: id.0,
        kind: Kind::File,
        state: if content {
            ContentState::Hashed
        } else {
            ContentState::Unindexed
        },
        doc: content.then_some(doc),
        stat: view.inode(id).stat,
    }
}
fn die(session: &mut WriterSession, doc: u32) {
    die_together(session, &[doc]);
}
/// Kills `docs` in one transaction.
fn die_together(session: &mut WriterSession, docs: &[u32]) {
    let view = session.view();
    let records = docs
        .iter()
        .flat_map(|&doc| [inode(&view, doc, false), Record::DocDelete { id: doc }])
        .collect();
    let live = view.doc_count() - docs.len() as u32;
    session
        .commit(&changes(&view, records, live), SNIFFER)
        .unwrap();
}
fn retained(view: &Catalog) -> Vec<u32> {
    assert_eq!(view.dormant_count(), view.dormant_docs().count());
    view.dormant_docs().map(|row| row.0.0).collect()
}
fn revive(
    session: &mut WriterSession,
    doc: u32,
    hash: crate::Hash,
) -> Result<Catalog, crate::log::Error> {
    let view = session.view();
    session.commit(
        &changes(
            &view,
            vec![
                inode(&view, doc, true),
                Record::DocPut {
                    id: doc,
                    references: 1,
                    hash,
                },
            ],
            view.doc_count() + 1,
        ),
        SNIFFER,
    )
}

#[test]
fn revival_consumes_permission_without_allocating_and_replays_after_compaction() {
    let s = fixture("dormant-replay", 2);
    let mut session = session(&s);
    let next = session.view().next_doc();
    die(&mut session, 0);
    let dead = reopen(&s.path);
    assert_eq!(dead.docs().count(), 1);
    assert_eq!(
        dead.dormant_docs().collect::<Vec<_>>(),
        [(DocId(0), hash(0))]
    );
    assert_eq!(session.returning_document(hash(0)), Some(DocId(0)));
    assert_eq!(session.document(hash(0)), None);
    assert!(revive(&mut session, 0, hash(9)).is_err());
    let live = revive(&mut session, 0, hash(0)).unwrap();
    assert_eq!(live.next_doc(), next);
    assert_eq!(live.doc_references(DocId(0)), Some(1));
    assert_eq!(live.dormant_docs().count(), 0);
    assert_eq!(reopen(&s.path).doc_hash(DocId(0)), Some(hash(0)));
    die(&mut session, 0);
    session.compact().unwrap();
    drop(session);
    let mut session = WriterSession::open(&s.path).unwrap();
    assert_eq!(session.view().dormant_hash(DocId(0)), Some(hash(0)));
    revive(&mut session, 0, hash(0)).unwrap();
    session.compact().unwrap();
    assert_eq!(reopen(&s.path).next_doc(), next);
}

#[test]
fn forgetting_is_terminal_and_noop_forgetting_does_not_publish() {
    let s = fixture("dormant-forget", 2);
    let mut session = session(&s);
    die(&mut session, 0);
    let before = session.view().generation();
    assert_eq!(
        session.forget_dormant(&[1..=1]).unwrap().generation(),
        before
    );
    session.forget_dormant(&[0..=0]).unwrap();
    assert!(revive(&mut session, 0, hash(0)).is_err());
    assert!(session.view().dormant_hash(DocId(0)).is_none());
    drop(session);
    let mut session = WriterSession::open(&s.path).unwrap();
    assert!(revive(&mut session, 0, hash(0)).is_err());
}

#[test]
fn advancing_coverage_never_authorizes_a_previous_uncovered_or_unreadable_death() {
    for unreadable in [false, true] {
        let s = fixture(&format!("dormant-ineligible-{unreadable}"), 2);
        let mut session = session(&s);
        session.set_coverage(Some(Coverage::new(
            if unreadable { 2 } else { 0 },
            if unreadable { vec![0] } else { vec![] },
        )));
        die(&mut session, 0);
        session.set_coverage(Some(Coverage::new(2, vec![])));
        assert_eq!(session.returning_document(hash(0)), None);
        assert!(revive(&mut session, 0, hash(0)).is_err());
        // An arbitrary dead row cannot be made dormant after its death.
        let view = session.view();
        assert!(
            session
                .commit(
                    &changes(
                        &view,
                        vec![Record::DocDormant {
                            id: 0,
                            hash: hash(0)
                        }],
                        view.doc_count()
                    ),
                    SNIFFER
                )
                .is_err()
        );
    }
}

#[test]
fn cap_evicts_lowest_ids_and_catalog_only_writers_allocate_fresh() {
    let s = fixture("dormant-cap", 4);
    let mut session = session(&s);
    session.set_dormant_cap(2);
    for doc in 0..4 {
        die(&mut session, doc);
    }
    assert_eq!(
        session
            .view()
            .dormant_docs()
            .map(|row| row.0)
            .collect::<Vec<_>>(),
        [DocId(2), DocId(3)]
    );
    assert!(revive(&mut session, 0, hash(0)).is_err());
    session.set_coverage(None);
    assert_eq!(session.returning_document(hash(2)), None);
    drop(session);
    let mut tx = crate::Transaction::begin(&s.path, SNIFFER).unwrap();
    let mut batch = tx.batch();
    let root = batch.root(b"/r", dir_stat(1));
    batch.file(root, b"c", file_stat(4), Content::Hashed(hash(2)));
    tx.add(batch);
    let view = tx.commit().unwrap();
    assert_eq!(view.docs().next().unwrap().0, DocId(4));
    assert_eq!(view.next_doc(), DocId(5));
    assert_eq!(view.dormant_docs().count(), 2);
}

#[test]
fn full_rebuild_preserves_and_consumes_permissions_and_live_hash_wins() {
    let s = fixture("dormant-rebuild", 2);
    let mut session = session(&s);
    die(&mut session, 0);
    for alive in [true, false, true] {
        let mut batch = session.checkpoint_batch(0);
        let root = batch.root(b"/r", dir_stat(1));
        if alive {
            batch.file(root, b"a", file_stat(2), Content::Hashed(hash(0)));
        }
        batch.file(root, b"b", file_stat(3), Content::Hashed(hash(1)));
        let view = session
            .rebuild_checkpoint(vec![batch], SNIFFER, [0; 16])
            .unwrap();
        assert_eq!(view.next_doc(), DocId(2));
        assert_eq!(view.doc_hash(DocId(0)).is_some(), alive);
        assert_eq!(view.dormant_hash(DocId(0)).is_some(), !alive);
        assert_eq!(reopen(&s.path).next_doc(), DocId(2));
    }
}

#[test]
fn dormant_revocation_crash_cuts_never_restore_a_published_permission() {
    use crate::publication::{FAIL, Point};
    for point in [
        Point::PartialLogWrite,
        Point::LogWrite,
        Point::LogSync,
        Point::ManifestSync,
        Point::ManifestRename,
        Point::DirectorySync,
    ] {
        let s = fixture(&format!("dormant-crash-{point:?}"), 2);
        let mut session = session(&s);
        die(&mut session, 0);
        FAIL.set(Some(point));
        let result = session.clear_dormant();
        FAIL.set(None);
        assert!(result.is_err(), "{point:?}");
        let published = result.err().unwrap().published();
        drop(session);
        let mut recovered = WriterSession::open(&s.path).unwrap();
        let permission = recovered.view().dormant_hash(DocId(0)).is_some();
        assert_eq!(permission, !published, "{point:?}");
        assert_eq!(revive(&mut recovered, 0, hash(0)).is_ok(), permission);
    }
}

/// Encode the previous published format from an empty-dormant fixture. Section
/// payloads and log records are byte-identical in v5; only framing changes.
fn downgrade_fixture_to_v5(s: &Scratch) {
    use crate::format::{HEADER, TABLE_END, u32_at, u64_at};
    use crate::generation::checksum;
    let path = super::snapshot(&s.path);
    let current = std::fs::read(&path).unwrap();
    let table = HEADER + 27 * 32;
    let mut legacy = current[..table].to_vec();
    legacy.extend_from_slice(&current[table + 32..TABLE_END - 16]);
    legacy.extend_from_slice(&[0; 16]);
    let end = legacy.len();
    legacy[8..12].copy_from_slice(&5u32.to_le_bytes());
    legacy[20..24].copy_from_slice(&27u32.to_le_bytes());
    for i in 0..27 {
        let at = HEADER + i * 32;
        let offset = u64_at(&legacy, at) - 32;
        legacy[at..at + 8].copy_from_slice(&offset.to_le_bytes());
    }
    let digest = checksum(&legacy[..end - 16]);
    legacy[end - 16..].copy_from_slice(&digest);
    legacy.extend_from_slice(&current[TABLE_END..]);
    std::fs::write(path, legacy).unwrap();
    let manifest_path = s.path.join("current");
    let mut manifest = std::fs::read(&manifest_path).unwrap();
    let checkpoint = u64_at(&manifest, 32);
    let path = s.path.join(format!("changes.{checkpoint}"));
    let mut log = std::fs::read(&path).unwrap();
    log[8..12].copy_from_slice(&5u32.to_le_bytes());
    let digest = checksum(&log[..48]);
    log[48..64].copy_from_slice(&digest);
    let mut at = 64;
    while at < log.len() {
        let len = u64_at(&log, at + 16) as usize;
        let framing = 64 + u32_at(&log, at + 12) as usize * 48;
        log[at + 8..at + 12].copy_from_slice(&5u32.to_le_bytes());
        let digest = checksum(&log[at..at + framing]);
        log[at + len - 16..at + len].copy_from_slice(&digest);
        at += len;
    }
    std::fs::write(path, log).unwrap();
    manifest[..8].copy_from_slice(b"FERRETCR");
    manifest[8..12].copy_from_slice(&5u32.to_le_bytes());
    let digest = checksum(&manifest[..112]);
    manifest[112..].copy_from_slice(&digest);
    std::fs::write(manifest_path, manifest).unwrap();
}

#[test]
fn v5_checkpoint_and_log_migrate_without_invalidating_legacy_docids() {
    let s = fixture("dormant-migration", 2);
    let mut session = session(&s);
    let view = session.view();
    let record = match inode(&view, 0, true) {
        Record::InodePut {
            id,
            kind,
            state,
            doc,
            mut stat,
        } => {
            stat.ctime_nsec += 1;
            Record::InodePut {
                id,
                kind,
                state,
                doc,
                stat,
            }
        }
        _ => unreachable!(),
    };
    session
        .commit(
            &changes(
                &view,
                vec![
                    record,
                    Record::NamePut {
                        id: 0,
                        parent: 0,
                        child: 1,
                        name: b"a".to_vec(),
                        revealed: true,
                    },
                ],
                view.doc_count(),
            ),
            SNIFFER,
        )
        .unwrap();
    let before = session.view();
    drop(session);
    downgrade_fixture_to_v5(&s);
    let legacy = reopen(&s.path);
    assert_eq!(legacy.format_version(), 5);
    assert_eq!(legacy.generation(), before.generation());
    let mut session = WriterSession::open(&s.path).unwrap();
    let migrated = session.view();
    assert_eq!(migrated.format_version(), 6);
    assert_eq!(
        migrated.generation().incarnation,
        before.generation().incarnation
    );
    assert_eq!(migrated.generation().sequence, before.generation().sequence);
    assert_eq!(migrated.next_doc(), before.next_doc());
    assert_eq!(
        migrated.docs().collect::<Vec<_>>(),
        before.docs().collect::<Vec<_>>()
    );
    assert_eq!(migrated.dormant_docs().count(), 0);
    assert!(migrated.is_revealed(crate::NameId(0)));
    // Old live coverage can authorize a subsequent death; migration itself
    // creates no permissions for historical holes.
    session.set_coverage(Some(Coverage::new(2, vec![])));
    die(&mut session, 0);
    assert_eq!(session.view().dormant_hash(DocId(0)), Some(hash(0)));
}

/// Dormant doc 0 and live doc 1 share `hash(0)`: a catalog-only writer
/// follows B and allocates a second identity while preserving the older,
/// still valid content permission.
fn live_beside_dormant(label: &str) -> Scratch {
    let s = fixture(label, 1);
    let mut writer = session(&s);
    die(&mut writer, 0);
    drop(writer);
    let view = commit(&s.path, |tx| {
        let mut batch = tx.batch();
        let root = batch.root(b"/r", dir_stat(1));
        batch.file(root, b"a", file_stat(2), Content::Hashed(hash(0)));
        tx.add(batch);
    });
    assert_eq!(view.doc_hash(DocId(1)), Some(hash(0)));
    assert_eq!(view.dormant_hash(DocId(0)), Some(hash(0)));
    s
}

#[test]
fn live_hash_wins_and_a_later_death_replaces_the_older_same_hash_candidate() {
    let s = live_beside_dormant("dormant-same-hash");
    let mut writer = session(&s);
    assert_eq!(writer.returning_document(hash(0)), Some(DocId(1)));
    let view = writer.view();
    let records = vec![
        Record::InodePut {
            id: 1,
            kind: Kind::File,
            state: ContentState::Unindexed,
            doc: None,
            stat: view.inode(InoId(1)).stat,
        },
        Record::DocDelete { id: 1 },
    ];
    writer.commit(&changes(&view, records, 0), SNIFFER).unwrap();
    assert_eq!(writer.returning_document(hash(0)), Some(DocId(1)));
    assert_eq!(
        writer.view().dormant_docs().collect::<Vec<_>>(),
        [(DocId(1), hash(0))]
    );
    writer.compact().unwrap();
    drop(writer);
    let writer = session(&s);
    assert_eq!(writer.returning_document(hash(0)), Some(DocId(1)));
    assert_eq!(writer.document(hash(0)), None);
}

#[test]
fn cap_evicts_lowest_of_retained_and_dying_ids_across_transactions() {
    let s = fixture("dormant-cap-incremental", 6);
    let mut session = session(&s);
    session.set_dormant_cap(3);
    die(&mut session, 4);
    die(&mut session, 5);
    // A dying id below every retained one is the one evicted.
    die_together(&mut session, &[0, 2]);
    assert_eq!(retained(&session.view()), [2, 4, 5]);
    assert!(revive(&mut session, 0, hash(0)).is_err());
    // A retained id below every dying one is the one evicted.
    die(&mut session, 3);
    assert_eq!(retained(&session.view()), [3, 4, 5]);
    assert_eq!(session.returning_document(hash(2)), None);
    // From a checkpoint's ordering, one transaction evicts from both sides.
    session.compact().unwrap();
    session.set_dormant_cap(2);
    die(&mut session, 1);
    assert_eq!(retained(&session.view()), [4, 5]);
    assert_eq!(retained(&reopen(&s.path)), [4, 5]);
    revive(&mut session, 4, hash(4)).unwrap();
    assert_eq!(retained(&session.view()), [5]);
}

#[test]
fn a_dormant_row_duplicating_a_retained_hash_is_refused() {
    let s = live_beside_dormant("dormant-duplicate-hash");
    // Without coverage the writer passes the record through unprepared, and
    // unlimited budgets keep it in the log, away from the checkpoint's check:
    // only the per-transaction retained-hash check stands in its way.
    let mut writer = session(&s);
    writer.set_coverage(None);
    let view = writer.view();
    let records = vec![
        Record::InodePut {
            id: 1,
            kind: Kind::File,
            state: ContentState::Unindexed,
            doc: None,
            stat: view.inode(InoId(1)).stat,
        },
        Record::DocDormant {
            id: 1,
            hash: hash(0),
        },
    ];
    let Err(refused) = writer.commit(&changes(&view, records, 0), SNIFFER) else {
        panic!("a duplicate retained hash was published");
    };
    assert!(
        format!("{refused:?}").contains("duplicate dormant hash"),
        "{refused:?}"
    );
    drop(writer);
    let disk = reopen(&s.path);
    assert_eq!(retained(&disk), [0]);
    assert_eq!(disk.doc_hash(DocId(1)), Some(hash(0)));
}

/// A retained checkpoint must warm its hash ordinal before a one-document
/// transaction, so the first transaction does not sort the whole cache.
#[test]
fn session_boundaries_warm_dormant_lookup_before_a_single_row_transaction() {
    use crate::dormant::State;
    let mut cold = Vec::new();
    for boundary in [
        "compact",
        "open",
        "open_or_create",
        "recover",
        "rebuild",
        "adopt",
        "budgeted",
    ] {
        let s = fixture(&format!("dormant-warm-{boundary}"), 6);
        let mut writer = session(&s);
        die_together(&mut writer, &[0, 1]);
        writer.compact().unwrap();
        match boundary {
            "compact" => {
                writer.compact().unwrap();
            }
            "open" => {
                drop(writer);
                writer = WriterSession::open(&s.path).unwrap();
            }
            "open_or_create" => {
                drop(writer);
                writer = WriterSession::open_or_create(&s.path, SNIFFER, [0; 16]).unwrap();
            }
            "recover" => {
                writer.recover().unwrap();
            }
            "rebuild" => {
                let mut batch = writer.checkpoint_batch(0);
                let root = batch.root(b"/r", dir_stat(1));
                for n in 0..6 {
                    let content = if n < 2 {
                        Content::Unindexed
                    } else {
                        Content::Hashed(hash(n))
                    };
                    batch.file(root, &[b'a' + n], file_stat(u64::from(n) + 2), content);
                }
                writer
                    .rebuild_checkpoint(vec![batch], SNIFFER, [0; 16])
                    .unwrap();
            }
            "adopt" => {
                let mut transaction = writer.into_checkpoint(SNIFFER);
                transaction.keep(b"/r").unwrap();
                writer = transaction.commit_session().unwrap();
            }
            "budgeted" => {
                writer.set_compaction_limits(crate::CompactionLimits {
                    records: 1,
                    ..crate::CompactionLimits::default()
                });
                die(&mut writer, 2);
            }
            _ => unreachable!(),
        }
        writer.set_compaction_limits(crate::CompactionLimits {
            log_bytes: u64::MAX,
            records: u64::MAX,
            dirty_percent: u32::MAX,
            dead_percent: u32::MAX,
        });
        writer.set_coverage(Some(Coverage::new(u32::MAX, vec![])));
        assert_eq!(
            writer.budget_usage().records,
            0,
            "{boundary}: checkpoint-only view"
        );
        let pinned = writer.view();
        let clone = pinned.clone();
        assert!(pinned.dormant_count() >= 2);
        let builds = State::builds();
        die(&mut writer, 3);
        if State::builds() != builds {
            cold.push(boundary);
        }
        // A clone made before the transaction shares the initialized base;
        // checking it cannot allocate another ordinal or see new permissions.
        let builds = State::builds();
        assert!(std::ptr::eq(pinned.dormant_state(), clone.dormant_state()));
        assert_eq!(clone.dormant_state().find(hash(0)), Some(DocId(0)));
        assert_eq!(clone.dormant_state().find(hash(3)), None);
        assert_eq!(writer.view().dormant_state().find(hash(3)), Some(DocId(3)));
        assert_eq!(State::builds(), builds, "{boundary}: cloned lookup rebuilt");
    }
    assert!(
        cold.is_empty(),
        "checkpoint lookup built during tiny transactions after {cold:?}"
    );
}

/// The common writer adoption boundary must also cover raw log users rather
/// than relying solely on WriterSession::rebuild to warm their view.
#[test]
fn log_writer_boundaries_warm_dormant_lookup_before_a_single_row_transaction() {
    use crate::dormant::State;
    let mut cold = Vec::new();
    for boundary in ["open", "checkpoint"] {
        let s = fixture(&format!("dormant-log-warm-{boundary}"), 6);
        let mut writer = session(&s);
        die_together(&mut writer, &[0, 1]);
        writer.compact().unwrap();
        drop(writer);
        let mut writer = crate::log::Writer::open(&s.path).unwrap();
        if boundary == "checkpoint" {
            writer.checkpoint_view(writer.view()).unwrap();
        }
        let view = writer.view();
        let changes = changes(
            &view,
            vec![
                inode(&view, 3, false),
                Record::DocDormant {
                    id: 3,
                    hash: hash(3),
                },
            ],
            view.doc_count() - 1,
        );
        let builds = State::builds();
        writer.commit(writer.generation(), &changes).unwrap();
        if State::builds() != builds {
            cold.push(boundary);
        }
        assert_eq!(retained(&writer.view()), [0, 1, 3]);
    }
    assert!(
        cold.is_empty(),
        "checkpoint lookup built during raw log transactions after {cold:?}"
    );
}
