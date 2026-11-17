//! M2 aggregate-only storage measurement on a copied catalog. Rebuilds content
//! into a fresh caller-owned output directory; source document reads require
//! their catalog hashes. Follow timing includes checked I/O, extraction and
//! all three synced outputs. Retention is a controlled liveness replay, not
//! a reconstruction of unavailable pre-M2 historical bytes.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::time::Instant;

use ferret_catalog::Catalog;
use ferret_index::{Budget, CatalogView, DocSet, Fault, IndexWriter, Stopped};

pub(crate) fn run(dir: &Path, output: &Path) -> crate::Result<()> {
    let catalog = crate::open_catalog(dir)?.into_resident();
    let (mut writer, live) = follow(&catalog, output)?;
    let view = CatalogView {
        incarnation: catalog.generation().incarnation,
        live: &live,
    };
    let mut pair_bytes = 0u64;
    for file in fs::read_dir(output)? {
        let file = file?;
        if file.path().extension().is_some_and(|s| s == "pair") {
            pair_bytes += file.metadata()?.len();
        }
    }
    println!("stored_pair_file_bytes: {pair_bytes}");
    // RETENTION: the timing-only pre-M2 control omits this call/function.
    retention(&mut writer, &view)?;
    Ok(())
}

/// Follows every hashed document of `catalog` into the fresh directory
/// `output`, reading each against its catalog hash, and prints the follow
/// aggregates. Returns the writer and the live set it covered.
pub(crate) fn follow(catalog: &Catalog, output: &Path) -> crate::Result<(IndexWriter, DocSet)> {
    if output.exists() {
        return Err("measurement output must be a fresh directory".into());
    }
    let docs = crate::census::hashed_documents(catalog);
    let names: BTreeMap<_, _> = docs
        .iter()
        .map(|doc| (doc.doc.0, (doc.name, doc.hash)))
        .collect();
    let live = DocSet::new(catalog.next_doc().0, names.keys().copied());
    let view = CatalogView {
        incarnation: catalog.generation().incarnation,
        live: &live,
    };
    let mut writer = IndexWriter::open(output, &view)?;
    // Pair files are opt-in (D150 C); this measures them.
    writer.set_pair_filters(true);
    let mut path = Vec::new();
    let mut changed = 0u64;
    let mut unreadable = 0u64;
    let mut document_bytes = 0u64;
    let mut seen = BTreeSet::new();
    let mut read_attempts = 0u64;
    // Warm source pages and hashes in both binaries, outside follow timing.
    for &(name, hash) in names.values() {
        path.clear();
        catalog.path(name, &mut path);
        if let Ok(bytes) = fs::read(Path::new(std::ffi::OsStr::from_bytes(&path))) {
            std::hint::black_box(ferret_catalog::checkpoint_checksum(&bytes) == hash);
        }
    }
    let mut read = |doc, out: &mut Vec<u8>| {
        let Some(&(name, hash)) = names.get(&doc) else {
            return Err(Fault::Unreadable);
        };
        path.clear();
        catalog.path(name, &mut path);
        let Ok(bytes) = fs::read(Path::new(std::ffi::OsStr::from_bytes(&path))) else {
            unreadable += 1;
            return Err(Fault::Unreadable);
        };
        if ferret_catalog::checkpoint_checksum(&bytes) != hash {
            changed += 1;
            return Err(Fault::Unreadable);
        }
        read_attempts += 1;
        if seen.insert(doc) {
            document_bytes += bytes.len() as u64;
        }
        out.extend_from_slice(&bytes);
        Ok(())
    };
    let start = Instant::now();
    loop {
        let followed = writer.follow(&view, &Budget::unbounded(), &mut read)?;
        if followed.stopped == Stopped::Covered {
            break;
        }
    }
    let elapsed = start.elapsed();
    println!("documents: {}", seen.len());
    println!("successful_read_attempts: {read_attempts}");
    println!("document_bytes: {document_bytes}");
    println!("unreadable: {unreadable}");
    println!("changed_since_catalog: {changed}");
    println!("follow_ns: {}", elapsed.as_nanos());
    println!(
        "segment_groups: {}",
        writer.view().manifest().segments.len()
    );
    Ok((writer, live))
}

/// Bloom 8 filter bytes M0 forecast (PAIRFILTER.md § M0 census), recorded
/// for comparison rather than measured here.
const M0_FORECAST: u64 = 11_849_344;

// RETENTION FUNCTION
fn retention(writer: &mut IndexWriter, catalog: &CatalogView<'_>) -> crate::Result<()> {
    let view = writer.view();
    let mut payload = 0u64;
    let mut present = 0u64;
    let mut retained = Vec::new();
    let mut retained_payload = 0u64;
    for doc in catalog.live.range(0, catalog.live.bound()) {
        if let Some(filter) = view.pair_filter(doc)? {
            present += 1;
            payload += filter.len() as u64;
            if retained.len() < 545 {
                retained.push(doc);
                retained_payload += filter.len() as u64;
            }
        }
    }
    let stored = view
        .manifest()
        .segments
        .iter()
        .map(|s| s.pair_bytes)
        .sum::<u64>();
    println!("present_filters: {present}");
    println!("filter_payload_bytes: {payload}");
    println!("pair_metadata_bytes: {}", stored - payload);
    println!("m0_forecast_bytes: {M0_FORECAST} (constant from the M0 census note)");
    println!(
        "stored_minus_m0_forecast_bytes: {}",
        i128::from(stored) - i128::from(M0_FORECAST)
    );
    // First remove segment-count differences. Then one single-input purge
    // isolates retention costs in Filters, Offsets and chunk checksums.
    merge(writer, catalog)?;
    let before = writer
        .view()
        .manifest()
        .segments
        .iter()
        .map(|s| s.pair_bytes)
        .sum::<u64>();
    let live = DocSet::new(
        catalog.live.bound(),
        catalog
            .live
            .range(0, catalog.live.bound())
            .filter(|doc| retained.binary_search(doc).is_err()),
    );
    let dead = CatalogView {
        live: &live,
        ..*catalog
    };
    println!("retention_replay_docs: {}", retained.len());
    println!("retention_replay_payload_bytes: {retained_payload}");
    merge(writer, &dead)?;
    let after = writer
        .view()
        .manifest()
        .segments
        .iter()
        .map(|s| s.pair_bytes)
        .sum::<u64>();
    println!(
        "retention_replay_pair_file_overhead_bytes: {}",
        before - after
    );
    println!(
        "retention_replay_live_payload_bytes: {}",
        payload - retained_payload
    );
    Ok(())
}

pub(crate) fn merge(writer: &mut IndexWriter, catalog: &CatalogView<'_>) -> crate::Result<()> {
    let budget = Budget::unbounded();
    if let Some(plan) = writer.prepare_merge(catalog, &budget, true)? {
        writer.merge_selected(catalog, &budget, plan)?;
    }
    Ok(())
}
