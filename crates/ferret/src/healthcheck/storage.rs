//! Fresh disk pins, root probes and durable coverage. Content is pinned before
//! catalog exactly as in Engine::open_with_content; no writer or recovery is
//! opened.

use std::collections::HashSet;
use std::ffi::OsStr;
use std::fs;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use ferret_catalog::{Catalog, DecodeError, NameId, OpenError, Target};
use ferret_index::{DocSet, View};

use super::{Report, SHOWN, Severity};
use crate::cli::Context;

pub(super) struct Pins {
    pub(super) catalog: Option<Catalog>,
    pub(super) content: Option<View>,
}

const PRESERVE: &str =
    "preserve these files and inspect recovery options; indexing may not repair a corrupt catalog";

pub(super) fn check(context: &Context, report: &mut Report) -> Pins {
    let dir = context.index.join(crate::engine::CONTENT_DIR);
    let content = match View::inspect_unpaired(&dir, 1) {
        Ok(Some(view)) => {
            report.bytes += view.manifest().byte_len()
                + view
                    .segments()
                    .iter()
                    .chain(view.trigrams())
                    .map(|s| s.metadata_bytes())
                    .sum::<u64>();
            report.content_sequence = Some(view.manifest().sequence);
            report.finding(
                "content.metadata",
                Severity::Info,
                "passed",
                Some(&dir),
                format!(
                    "{} term/trigram pairs; sequence {}; frontier {}",
                    view.segments().len(),
                    view.manifest().sequence,
                    view.manifest().frontier
                ),
                "",
            );
            if !report.full {
                pairs(report, &dir, view.degraded_pairs(), None);
            }
            Some(view)
        }
        Ok(None) => {
            report.finding(
                "content.manifest",
                Severity::Info,
                "absent",
                Some(&dir),
                "no content manifest; live documents may be uncovered",
                "run ferret index after checking catalog health",
            );
            None
        }
        Err(error) => {
            report.finding(
                "content.metadata",
                Severity::Error,
                "failed",
                Some(&dir),
                error.to_string(),
                "preserve the index; inspect derived-index recovery and retry if publication raced",
            );
            None
        }
    };
    let catalog = match ferret_catalog::LazyCatalog::open(&context.index) {
        Ok(Some(lazy)) => {
            report.generation = Some(lazy.generation());
            let result = lazy.load_all();
            report.bytes += lazy.bytes_read();
            match result {
                Ok(catalog) => {
                    report.finding(
                        "catalog.sections",
                        Severity::Info,
                        "passed",
                        Some(&context.index),
                        "all 28 sections, committed log families and effective overlay checked",
                        "",
                    );
                    Some(catalog)
                }
                Err(error) => {
                    catalog_error(&context.index, report, error);
                    None
                }
            }
        }
        Ok(None) => {
            report.finding(
                "catalog",
                Severity::Error,
                "absent",
                Some(&context.index),
                "no published catalog",
                "run ferret index DIR to create an index",
            );
            None
        }
        Err(error) => {
            catalog_error(&context.index, report, error);
            None
        }
    };
    if let Some(catalog) = &catalog {
        roots(catalog, report);
        let content = content.as_ref().filter(|view| {
            view.fits_catalog(catalog.generation().incarnation, catalog.next_doc().0)
        });
        if content.is_none() && report.content_sequence.is_some() {
            report.finding(
                "content.identity",
                Severity::Error,
                "failed",
                Some(&dir),
                "content incarnation or bounds do not fit the later catalog pin",
                "retry; if persistent, preserve the index and inspect recovery",
            );
        }
        let live = DocSet::new(catalog.next_doc().0, catalog.docs().map(|(id, _)| id.0));
        let (covered, uncovered, unreadable) = crate::status::coverage(content, &live);
        report.finding(
            "coverage.content",
            if uncovered > 0 || unreadable > 0 {
                Severity::Warning
            } else {
                Severity::Info
            },
            "observed",
            Some(&dir),
            format!(
                "{covered} covered, {uncovered} uncovered, {unreadable} unreadable live documents"
            ),
            if unreadable > 0 {
                "each unreadable document is named below"
            } else if uncovered > 0 {
                "a running daemon follows the backlog; or run ferret index"
            } else {
                ""
            },
        );
        if unreadable > 0 {
            unreadables(catalog, content, &live, report);
        }
        let (protected, opaque) = crate::status::protection(catalog);
        report.finding("coverage.catalog", if protected > 0 || opaque > 0 { Severity::Warning } else { Severity::Info }, "observed", None,
            format!("{protected} retained scopes, {opaque} opaque directories; original fault history is not retained"), if protected > 0 || opaque > 0 { "fix access then retry ferret index DIR" } else { "" });
        for id in catalog
            .dir_ids()
            .filter(|&id| catalog.retained_at(id).is_some())
        {
            let mut path = Vec::new();
            catalog.dir_path(id, &mut path);
            report.finding(
                "coverage.retained",
                Severity::Warning,
                "observed",
                Some(Path::new(OsStr::from_bytes(&path))),
                format!("last trustworthy sequence {:?}", catalog.retained_at(id)),
                "fix access then retry ferret index DIR",
            );
        }
        disk(context, catalog, report);
    } else {
        for check in [
            "roots",
            "coverage.catalog",
            "coverage.content",
            "disk.headroom",
        ] {
            report.finding(
                check,
                Severity::Info,
                "skipped",
                None,
                "requires a valid catalog; catalog failure already reported",
                "",
            );
        }
    }
    inventory(&context.index, content.as_ref(), report);
    Pins { catalog, content }
}

/// Names every path of each live document the content index marked
/// unreadable, with what opening it reports now. The index keeps no reason;
/// full index passes and the daemon backstop retry the read.
fn unreadables(catalog: &Catalog, content: Option<&View>, live: &DocSet, report: &mut Report) {
    let Some(view) = content else {
        return;
    };
    let docs: HashSet<u32> = (view.manifest().unreadable.iter().copied())
        .filter(|&doc| live.contains(doc))
        .collect();
    let (mut shown, mut path) = (0, Vec::new());
    for (id, name) in catalog.name_reader().runs_from(NameId(0)) {
        let Target::Inode(inode) = name.target() else {
            continue;
        };
        let Some(doc) = catalog.doc(inode).filter(|doc| docs.contains(&doc.0)) else {
            continue;
        };
        shown += 1;
        if shown > SHOWN {
            continue;
        }
        path.clear();
        catalog.path(id, &mut path);
        let path = Path::new(OsStr::from_bytes(&path));
        let now = match crate::config_file::open_read(path) {
            Ok(_) => "it opens now, so the read or a change during it failed".to_owned(),
            Err(error) => format!("opening it now fails: {error}"),
        };
        report.finding(
            "coverage.unreadable",
            Severity::Warning,
            "observed",
            Some(path),
            format!(
                "document {}, {} bytes: the last content read failed; {now}",
                doc.0,
                catalog.size(inode)
            ),
            "retried on each full pass; fix the cause, then run `ferret index`",
        );
    }
    if shown > SHOWN {
        report.finding(
            "coverage.unreadable",
            Severity::Warning,
            "observed",
            None,
            format!("{} more unreadable paths not shown", shown - SHOWN),
            "",
        );
    }
}

fn catalog_error(dir: &Path, report: &mut Report, error: OpenError) {
    let check = match &error {
        OpenError::Decode(DecodeError::Corrupt(label)) => {
            format!("catalog.{}", label.replace(' ', "_"))
        }
        OpenError::Log { .. } => "catalog.log".into(),
        _ => "catalog".into(),
    };
    report.finding(
        &check,
        Severity::Error,
        "failed",
        Some(dir),
        error.to_string(),
        PRESERVE,
    );
}

fn roots(catalog: &Catalog, report: &mut Report) {
    for (id, bytes) in catalog.roots() {
        let path = Path::new(OsStr::from_bytes(bytes));
        match ferret_crawl::probe_root(path) {
            Ok(identity) => {
                let previous = catalog.inode(id).stat;
                let changed = identity != (previous.dev, previous.ino);
                report.finding(
                    "roots.access",
                    if changed {
                        Severity::Warning
                    } else {
                        Severity::Info
                    },
                    "observed",
                    Some(path),
                    if changed {
                        "root directory identity changed since indexing"
                    } else {
                        "root opens and permits a directory read; descendants were not probed"
                    },
                    if changed {
                        "inspect the mount/path and retry ferret index DIR"
                    } else {
                        ""
                    },
                );
            }
            // A missing mount or path is as unusable as a denied one (D141).
            Err(error) => report.finding(
                "roots.access",
                Severity::Error,
                "failed",
                Some(path),
                error.to_string(),
                "restore the root/mount/access, or remove the root explicitly",
            ),
        }
    }
}

fn disk(context: &Context, catalog: &Catalog, report: &mut Report) {
    let config = crate::config::Controller::from_env();
    let required = crate::scheduler::required_disk(
        config.disk,
        catalog.name_count(),
        catalog.dormant_resources().1,
        0,
    );
    match ferret_crawl::available_disk(&context.index) {
        Ok(available) => report.finding("disk.headroom", if available < required { Severity::Warning } else { Severity::Info }, "observed", Some(&context.index),
            format!("{available} user-available bytes; {required} controller checkpoint headroom required; future merges and quotas are not certified"), if available < required { "free space before indexing" } else { "" }),
        Err(error) => report.finding("disk.headroom", Severity::Warning, "unknown", Some(&context.index), error.to_string(), "inspect filesystem availability"),
    }
}

/// The `content.pairs` finding: pair files that failed their checks and,
/// under `--full`, filter chunks that failed theirs. Both cost only phrase
/// precision, so it is a warning, never an error.
pub(super) fn pairs(report: &mut Report, dir: &Path, files: usize, chunks: Option<u64>) {
    let damaged = files as u64 + chunks.unwrap_or(0) > 0;
    let swept = chunks.map_or(String::new(), |n| format!(", {n} damaged chunks"));
    report.finding(
        "content.pairs",
        if damaged { Severity::Warning } else { Severity::Info },
        if damaged { "observed" } else { "passed" },
        Some(dir),
        format!(
            "{files} degraded phrase filter files{swept}; their phrase candidates are kept, never dropped"
        ),
        if damaged {
            "a merge that retires the segment or ferret index --rebuild clears them"
        } else {
            ""
        },
    );
}

fn inventory(dir: &Path, view: Option<&View>, report: &mut Report) {
    let selected: Vec<PathBuf> = view
        .into_iter()
        .flat_map(|v| v.manifest().segments.iter())
        .flat_map(|s| {
            let pair = s.has_pair_file().then(|| s.pair_file_name());
            [s.file_name(), s.trigram_file_name()]
                .into_iter()
                .chain(pair)
        })
        .map(|n| dir.join(crate::engine::CONTENT_DIR).join(n))
        .collect();
    for directory in [dir.to_owned(), dir.join(crate::engine::CONTENT_DIR)] {
        let entries = match fs::read_dir(&directory) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => {
                report.finding(
                    "storage.inventory",
                    Severity::Warning,
                    "unknown",
                    Some(&directory),
                    error.to_string(),
                    "inspect directory access",
                );
                continue;
            }
        };
        let mut candidates = 0;
        for entry in entries {
            let Ok(entry) = entry else {
                report.finding(
                    "storage.inventory",
                    Severity::Warning,
                    "unknown",
                    Some(&directory),
                    "directory listing failed",
                    "retry inspection",
                );
                break;
            };
            let name = entry.file_name();
            let bytes = name.as_bytes();
            let temporary = bytes.starts_with(b"tmp-") || bytes.ends_with(b".tmp");
            let unselected = bytes.starts_with(b"seg-") && !selected.contains(&entry.path());
            candidates += usize::from(temporary || unselected);
        }
        report.finding("storage.inventory", Severity::Info, "observed", Some(&directory), format!("{candidates} temporary/unselected candidates; may belong to an active writer; persistent lock files are normal"), "do not delete candidates or lock files without writer coordination");
    }
}
