//! Phrase latency with and without pair filters (PAIRFILTER.md § M4).
//!
//! `pair-query <catalog-dir> <fresh-work-dir>` follows every hashed
//! document of the catalog into `<work>/pairs` and merges it to one
//! segment, then copies that index without its `.pair` files to
//! `<work>/plain`. The product reads a missing pair file as absent (Rule 3),
//! so the two arms differ only in the filters: same segments, same
//! postings, same candidates before the probe.
//!
//! The workload is [`PHRASES`] phrases from `content_query::pick_phrases`:
//! two adjacent units of a sampled live document, as one argument, with the
//! seed D66's workload A used. Each runs through [`Query::run_content`] on
//! one verifying thread, in both arms, alternating which goes first:
//!
//! - **index evicted**: every file of the arm's index dropped from the page
//!   cache (`posix_fadvise` `DONTNEED`), documents warm;
//! - **all evicted**: the index and every document the plain arm would read,
//!   found by a discovery pass that reads nothing;
//! - **warm**: the median of [`WARM`] runs after those.
//!
//! Rows must be the same in both arms. The plain arm's documents are the
//! units' candidates; the filtered arm's are those the probe admitted, so
//! the difference is what it dropped. Only counts and times are printed:
//! never a phrase, a path or a byte of content.

use std::collections::BTreeSet;
use std::fs::{self, File};
use std::ops::ControlFlow;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::time::Duration;

use ferret_catalog::{Catalog, NameId, Target};
use ferret_index::{CatalogView, DocSet, Pinned};
use ferret_query::{Content, DocNames, NameIndex, Query};

use crate::content_query::{self, Once, quantile};
use crate::pair_storage;

/// Phrases in the workload, as many as D66's workload C.
const PHRASES: usize = 200;
/// Warm runs per phrase and arm; the median is kept.
const WARM: usize = 3;

/// One figure of a phrase's two arms, plain then filtered.
type Measure<'a> = &'a dyn Fn(&(Arm, Arm)) -> f64;

/// One arm's measurements of one phrase.
struct Arm {
    index_evicted: Duration,
    all_evicted: Duration,
    warm: Duration,
    run: Once,
}

pub(crate) fn run(dir: &Path, work: &Path) -> crate::Result<()> {
    let (pairs_dir, plain_dir) = (work.join("pairs"), work.join("plain"));
    fs::create_dir(work)?;
    {
        let catalog = crate::open_catalog(dir)?.into_resident()?;
        let (mut writer, live) = pair_storage::follow(&catalog, &pairs_dir)?;
        let view = CatalogView {
            incarnation: catalog.generation().incarnation,
            live: &live,
        };
        pair_storage::merge(&mut writer, &view)?;
    }
    fs::create_dir(&plain_dir)?;
    let (mut pair_bytes, mut index_bytes) = (0u64, 0u64);
    for file in fs::read_dir(&pairs_dir)? {
        let path = file?.path();
        let name = path.file_name().ok_or("index file without a name")?;
        if path.extension().is_some_and(|s| s == "pair") {
            pair_bytes += fs::metadata(&path)?.len();
        } else if name != "lock" {
            index_bytes += fs::copy(&path, plain_dir.join(name))?;
        }
    }

    let crate::paired::Inputs {
        catalog,
        view,
        compare,
        ..
    } = crate::paired::open(dir, &pairs_dir, None, Some(&plain_dir))?;
    let plain = compare.ok_or("no plain index")?;
    let live = DocSet::new(catalog.next_doc().0, catalog.docs().map(|(doc, _)| doc.0));
    let names = NameIndex::new(&catalog);
    let docs = DocNames::new(&catalog)?;
    let (filtered_pinned, plain_pinned) = (
        Pinned::new(Some(&view), &live),
        Pinned::new(Some(&plain), &live),
    );
    let filtered = Content {
        pinned: &filtered_pinned,
        docs: &docs,
    };
    let unfiltered = Content {
        pinned: &plain_pinned,
        docs: &docs,
    };
    println!("live_documents: {}", live.len());
    println!("segments: {}", view.segments().len());
    println!("uncovered: {}", filtered_pinned.uncovered().len());
    // On disk: the manifest's sizes count the pair file in both arms.
    println!("index_bytes_without_pairs: {index_bytes}");
    println!("pair_file_bytes: {pair_bytes}");
    println!("degraded_pairs_filtered: {}", view.degraded_pairs());
    println!("degraded_pairs_plain: {}", plain.degraded_pairs());

    let phrases = content_query::pick_phrases(&catalog, &live, PHRASES)?;
    let mut results: Vec<(Arm, Arm)> = Vec::new();
    for (i, phrase) in phrases.iter().enumerate() {
        let args = [content_query::arg("text:", phrase)];
        let query = Query::from_args(
            args.iter().map(String::as_bytes),
            std::time::SystemTime::now(),
        )?;
        let reads = discover(&catalog, &names, &unfiltered, &query)?;
        let measure = |content: &Content<'_>, index: &Path| -> crate::Result<Arm> {
            evict_dir(index)?;
            let index_evicted = content_query::once(&catalog, &names, content, &query, None)?.wall;
            evict_dir(index)?;
            evict_docs(&catalog, &reads)?;
            let all_evicted = content_query::once(&catalog, &names, content, &query, None)?.wall;
            let mut warm = Vec::new();
            let mut last = None;
            for _ in 0..WARM {
                let run = content_query::once(&catalog, &names, content, &query, None)?;
                warm.push(run.wall);
                last = Some(run);
            }
            warm.sort_unstable();
            Ok(Arm {
                index_evicted,
                all_evicted,
                warm: warm[WARM / 2],
                run: last.ok_or("no warm run")?,
            })
        };
        let (plain_arm, filtered_arm) = if i % 2 == 0 {
            let plain_arm = measure(&unfiltered, &plain_dir)?;
            (plain_arm, measure(&filtered, &pairs_dir)?)
        } else {
            let filtered_arm = measure(&filtered, &pairs_dir)?;
            (measure(&unfiltered, &plain_dir)?, filtered_arm)
        };
        if plain_arm.run.identities != filtered_arm.run.identities {
            return Err("filtered rows differ from the plain arm".into());
        }
        results.push((plain_arm, filtered_arm));
    }
    report(&results);
    Ok(())
}

/// The names the plain arm would read for `query`, found without reading.
fn discover(
    catalog: &Catalog,
    names: &NameIndex,
    content: &Content<'_>,
    query: &Query,
) -> crate::Result<Vec<NameId>> {
    let (mut reads, mut seen) = (Vec::new(), BTreeSet::new());
    query.run_content(
        catalog,
        names,
        content,
        ferret_query::Readers::One(&mut |name, request| {
            if matches!(
                request,
                ferret_query::ReadRequest::Bytes(..) | ferret_query::ReadRequest::Stream(..)
            ) && let Target::Inode(inode) = catalog.name(name).target()
                && let Some(doc) = catalog.doc(inode)
                && seen.insert(doc.0)
            {
                reads.push(name);
            }
            None
        }),
        &ferret_query::RunOptions {
            uncovered_limit: None,
            ..Default::default()
        },
        |_| ControlFlow::Continue(()),
    )?;
    Ok(reads)
}

/// Drops every file of the index directory `dir` from the page cache.
fn evict_dir(dir: &Path) -> crate::Result<()> {
    for file in fs::read_dir(dir)? {
        let file = File::open(file?.path())?;
        rustix::fs::fadvise(&file, 0, None, rustix::fs::Advice::DontNeed)?;
    }
    Ok(())
}

/// Drops the documents behind `reads` from the page cache: read-only opens,
/// nothing written. A document that has gone is skipped.
fn evict_docs(catalog: &Catalog, reads: &[NameId]) -> crate::Result<()> {
    let mut path = Vec::new();
    for &name in reads {
        path.clear();
        catalog.path(name, &mut path);
        if let Ok(file) = File::open(Path::new(std::ffi::OsStr::from_bytes(&path))) {
            rustix::fs::fadvise(&file, 0, None, rustix::fs::Advice::DontNeed)?;
        }
    }
    Ok(())
}

fn report(results: &[(Arm, Arm)]) {
    let ms = |d: Duration| d.as_secs_f64() * 1e3;
    let figure = |f: Measure<'_>| -> (f64, f64, f64, f64) {
        let mut values: Vec<f64> = results.iter().map(f).collect();
        let sum = values.iter().sum();
        (
            quantile(&mut values, 0.5),
            quantile(&mut values, 0.9),
            quantile(&mut values, 1.0),
            sum,
        )
    };
    println!("phrases: {}", results.len());
    println!("| measure | median | p90 | max | sum |");
    println!("| --- | --- | --- | --- | --- |");
    let rows: [(&str, Measure<'_>); 14] = [
        ("plain warm ms", &|r| ms(r.0.warm)),
        ("filtered warm ms", &|r| ms(r.1.warm)),
        ("plain index-evicted ms", &|r| ms(r.0.index_evicted)),
        ("filtered index-evicted ms", &|r| ms(r.1.index_evicted)),
        ("plain all-evicted ms", &|r| ms(r.0.all_evicted)),
        ("filtered all-evicted ms", &|r| ms(r.1.all_evicted)),
        ("candidates (plain documents)", &|r| {
            r.0.run.report.documents as f64
        }),
        ("admitted (filtered documents)", &|r| {
            r.1.run.report.documents as f64
        }),
        ("dropped by the probe", &|r| {
            r.0.run
                .report
                .documents
                .saturating_sub(r.1.run.report.documents) as f64
        }),
        ("plain verified", &|r| r.0.run.report.verified as f64),
        ("filtered verified", &|r| r.1.run.report.verified as f64),
        ("plain read MiB", &|r| r.0.run.read_bytes as f64 / 1048576.0),
        ("filtered read MiB", &|r| {
            r.1.run.read_bytes as f64 / 1048576.0
        }),
        ("rows", &|r| r.1.run.rows as f64),
    ];
    for (name, f) in rows {
        let (median, p90, max, sum) = figure(f);
        println!("| {name} | {median:.2} | {p90:.2} | {max:.2} | {sum:.1} |");
    }
    let content_driven = results
        .iter()
        .filter(|r| r.0.run.report.driver == ferret_query::Side::Content)
        .count();
    println!("content_driven: {content_driven}");
    let grew = results
        .iter()
        .filter(|r| r.1.run.report.documents > r.0.run.report.documents)
        .count();
    println!("filtered_documents_above_plain: {grew}");
}
