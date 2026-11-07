//! The full tier (D141 B): every stored content-index byte, the query log's
//! complete lines and the ignore inputs of catalogued directories. It still
//! reads no source-file content and discovers no uncatalogued directory.

use std::ffi::OsStr;
use std::io::Read;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use ferret_catalog::{Catalog, InoId, Target};
use ferret_crawl::Event;
use ferret_index::View;
use ferret_policy::{Config, DirRules};

use super::{Report, Severity};
use crate::cli::Context;

/// Findings per check before the rest are only counted.
const SHOWN: usize = 50;

pub(super) fn check(
    context: &Context,
    catalog: Option<&Catalog>,
    content: Option<&View>,
    global: Option<&str>,
    report: &mut Report,
) {
    match content {
        Some(view) => payload(
            &context.index.join(crate::engine::CONTENT_DIR),
            view,
            report,
        ),
        None => report.finding(
            "content.payload",
            Severity::Info,
            "skipped",
            None,
            "no pinned content index; its metadata finding says why",
            "",
        ),
    }
    match &context.dirs {
        Some(dirs) => history(&crate::log::path(&dirs.state), report),
        None => report.finding(
            "query_log.history",
            Severity::Info,
            "skipped",
            None,
            "state path unavailable",
            "",
        ),
    }
    match catalog {
        Some(catalog) => scoped(catalog, global, report),
        None => report.finding(
            "policy.scoped",
            Severity::Info,
            "skipped",
            None,
            "requires a valid catalog; catalog failure already reported",
            "",
        ),
    }
}

fn payload(dir: &Path, view: &View, report: &mut Report) {
    let names = view
        .manifest()
        .segments
        .iter()
        .map(|s| s.file_name())
        .chain(
            view.manifest()
                .segments
                .iter()
                .map(|s| s.trigram_file_name()),
        );
    let mut failed = 0;
    let mut swept = 0;
    for (segment, name) in view.segments().iter().chain(view.trigrams()).zip(names) {
        match segment.verify() {
            Ok(bytes) => swept += bytes,
            Err(error) => {
                failed += 1;
                report.finding(
                    "content.payload",
                    Severity::Error,
                    "failed",
                    Some(&dir.join(name)),
                    error.to_string(),
                    "preserve the index; a later ferret index rebuilds derived content \
                     only after the damaged segment is retired",
                );
            }
        }
    }
    report.bytes += swept;
    if failed == 0 {
        report.finding(
            "content.payload",
            Severity::Info,
            "passed",
            Some(dir),
            format!("{swept} stored payload bytes checked chunk by chunk and decoded"),
            "",
        );
    }
}

fn history(path: &Path, report: &mut Report) {
    let file = match crate::config_file::open_read(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            report.finding(
                "query_log.history",
                Severity::Info,
                "absent",
                Some(path),
                "optional query log has not been created",
                "",
            );
            return;
        }
        Err(error) => {
            report.finding(
                "query_log.history",
                Severity::Warning,
                "failed",
                Some(path),
                error.to_string(),
                "restore log access/type; no query text was read",
            );
            return;
        }
    };
    // Capture the length first: an append racing this read is not examined.
    let captured = file.metadata().map_or(0, |meta| meta.len());
    let mut bytes = Vec::new();
    if let Err(error) = file.take(captured).read_to_end(&mut bytes) {
        report.finding(
            "query_log.history",
            Severity::Warning,
            "failed",
            Some(path),
            error.to_string(),
            "restore log access; no query text was read",
        );
        return;
    }
    report.bytes += bytes.len() as u64;
    // A trailing line without its newline may be an append in flight.
    let end = bytes
        .iter()
        .rposition(|&b| b == b'\n')
        .map_or(0, |at| at + 1);
    let (mut lines, mut malformed) = (0u64, 0u64);
    for line in bytes[..end].split_inclusive(|&b| b == b'\n') {
        let line = &line[..line.len() - 1];
        lines += 1;
        let valid = crate::protocol::parse_object(line)
            .is_some_and(|value| value.field("v").and_then(|v| v.number()).is_some());
        malformed += u64::from(!valid);
    }
    report.finding(
        "query_log.history",
        if malformed > 0 {
            Severity::Warning
        } else {
            Severity::Info
        },
        "observed",
        Some(path),
        format!("{lines} complete lines, {malformed} malformed; line contents are never printed"),
        if malformed > 0 {
            "malformed lines only lose their own records; move the log aside to start afresh"
        } else {
            ""
        },
    );
}

/// Loads each catalogued directory's ignore inputs with the crawler's loader,
/// parents first, and reports unreadable inputs and dropped patterns.
fn scoped(catalog: &Catalog, global: Option<&str>, report: &mut Report) {
    let (mut dirs, mut faults) = (0u64, 0usize);
    let mut stack: Vec<(InoId, PathBuf, Option<Rc<DirRules>>)> = catalog
        .roots()
        .map(|(id, bytes)| (id, PathBuf::from(OsStr::from_bytes(bytes)), None))
        .collect();
    while let Some((id, path, parent)) = stack.pop() {
        let mut visit = |event: Event<'_, ()>| {
            let (evidence, at) = match event {
                Event::Io {
                    path: input, error, ..
                } => (error.to_string(), path.join(input)),
                Event::Pattern(error) => {
                    let ferret_policy::PatternError::Line { line, detail, .. } = error;
                    (
                        format!("invalid ignore pattern at line {line}: {detail}"),
                        path.clone(),
                    )
                }
                _ => return,
            };
            faults += 1;
            if faults <= SHOWN {
                report.finding(
                    "policy.scoped",
                    Severity::Warning,
                    "failed",
                    Some(&at),
                    evidence,
                    "correct the reported ignore input; other patterns still apply",
                );
            }
        };
        let global = if parent.is_none() { global } else { None };
        let rules = match ferret_crawl::load_policy(
            &path,
            parent.as_deref(),
            global,
            Config::default(),
            None,
            &mut visit,
        ) {
            Ok(rules) => Rc::new(rules),
            // The root probe and coverage findings already report directories
            // that no longer open; their descendants are not reachable here.
            Err(_) => continue,
        };
        dirs += 1;
        for name in catalog.children(id) {
            let name = catalog.name(name);
            if let Target::Inode(child) = name.target()
                && catalog.is_directory(child)
            {
                stack.push((
                    child,
                    path.join(OsStr::from_bytes(name.bytes)),
                    Some(Rc::clone(&rules)),
                ));
            }
        }
    }
    report.finding(
        "policy.scoped",
        if faults > 0 {
            Severity::Warning
        } else {
            Severity::Info
        },
        "observed",
        None,
        format!(
            "{dirs} catalogued directories' ignore inputs loaded; {faults} faults{}; \
             uncatalogued directories are not discovered",
            if faults > SHOWN {
                format!(", first {SHOWN} shown")
            } else {
                String::new()
            }
        ),
        "",
    );
}
