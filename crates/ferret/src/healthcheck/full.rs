//! The full tier (D141 B): every stored content-index byte, every record and
//! posting of the catalog's name table, the query log's complete lines and
//! the ignore inputs of catalogued directories. It still
//! reads no source-file content and discovers no uncatalogued directory.

use std::collections::HashSet;
use std::ffi::OsStr;
use std::io::{BufRead, BufReader, Read};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use ferret_catalog::{Catalog, InoId, Target};
use ferret_crawl::Event;
use ferret_index::View;
use ferret_policy::{Config, DirRules};

use super::{Report, SHOWN, Severity};
use crate::cli::Context;
use crate::protocol::{MAX_LINE_BYTES, Value, parse_object};

pub(super) fn check(
    context: &Context,
    catalog: Option<&Catalog>,
    content: Option<&View>,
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
        Some(catalog) => {
            names(catalog, report);
            scoped(catalog, report);
        }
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
    let verified: Vec<_> = quietly(|| {
        view.segments()
            .iter()
            .chain(view.trigrams())
            .map(|segment| segment.verify())
            .collect()
    });
    for (result, name) in verified.into_iter().zip(names) {
        match result {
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
    match view.verify_pairs() {
        Ok((bytes, chunks)) => {
            swept += bytes;
            super::storage::pairs(report, dir, view.degraded_pairs(), Some(chunks));
        }
        Err(error) => report.finding(
            "content.pairs",
            Severity::Error,
            "failed",
            Some(dir),
            error.to_string(),
            "retry; if persistent, inspect the filesystem holding the index",
        ),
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

/// The name table's full check, which the open leaves out (D149): names in
/// order, keys on records, each row posted once under its key's name.
fn names(catalog: &Catalog, report: &mut Report) {
    let table = catalog.name_table();
    let result = quietly(|| {
        std::panic::catch_unwind(|| table.verify())
            .unwrap_or(Err(ferret_catalog::DecodeError::Corrupt("names")))
    });
    match result {
        Ok(()) => report.finding(
            "catalog.names",
            Severity::Info,
            "passed",
            None,
            format!(
                "{} name table bytes checked record by record",
                table.bytes()
            ),
            "",
        ),
        Err(error) => report.finding(
            "catalog.names",
            Severity::Error,
            "failed",
            None,
            error.to_string(),
            "preserve the index; ferret index DIR rebuilds the catalog",
        ),
    }
}

/// Runs `sweep` with the process's panic hook silenced. `verify` catches
/// intpack's panics on malformed lists and returns them as corruption, so
/// the default hook would print a report for an error already handled. Any
/// other panic is caught here so the hook can be restored outside the
/// unwind (`set_hook` itself panics while unwinding), then resumed; its
/// own report was already silenced and is not replayed.
fn quietly<T>(sweep: impl FnOnce() -> T) -> T {
    let hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(|_| {}));
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(sweep));
    std::panic::set_hook(hook);
    match result {
        Ok(value) => value,
        Err(payload) => std::panic::resume_unwind(payload),
    }
}

fn history(path: &Path, report: &mut Report) {
    let failed = |report: &mut Report, error: std::io::Error| {
        report.finding(
            "query_log.history",
            Severity::Warning,
            "failed",
            Some(path),
            error.to_string(),
            "restore log access/type; no query text was printed",
        );
    };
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
        Err(error) => return failed(report, error),
    };
    // Capture the length first: an append racing this read is not examined.
    let captured = match file.metadata() {
        Ok(meta) => meta.len(),
        Err(error) => return failed(report, error),
    };
    let mut reader = BufReader::new(file.take(captured));
    let mut tally = Tally::default();
    // One line at a time, held only up to the parser's own limit.
    let (mut line, mut oversized, mut fragment) = (Vec::new(), false, 0u64);
    loop {
        let buffer = match reader.fill_buf() {
            Ok([]) => break,
            Ok(buffer) => buffer,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => return failed(report, error),
        };
        let newline = buffer.iter().position(|&b| b == b'\n');
        let piece = &buffer[..newline.unwrap_or(buffer.len())];
        oversized |= line.len() + piece.len() > MAX_LINE_BYTES;
        if oversized {
            line.clear();
        } else {
            line.extend_from_slice(piece);
        }
        fragment += piece.len() as u64;
        let used = newline.map_or(piece.len(), |at| at + 1);
        reader.consume(used);
        if newline.is_some() {
            tally.line(&line, oversized);
            (oversized, fragment) = (false, 0);
            line.clear();
        }
    }
    report.bytes += captured;
    let Tally {
        lines,
        malformed,
        unsupported,
        oversized,
    } = tally;
    let warn = malformed > 0 || unsupported > 0;
    report.finding(
        "query_log.history",
        if warn {
            Severity::Warning
        } else {
            Severity::Info
        },
        "observed",
        Some(path),
        format!(
            "{lines} complete lines in {captured} bytes: {malformed} malformed or missing the \
             v{} envelope, {unsupported} of another version, {oversized} over \
             {MAX_LINE_BYTES} bytes left unparsed; a {fragment}-byte trailing fragment \
             (an append in flight, or a torn write) is unchecked; line contents are never \
             printed",
            crate::log::VERSION
        ),
        if warn {
            "malformed lines only lose their own records; move the log aside to start afresh"
        } else {
            ""
        },
    );
}

/// Complete query-log lines by outcome.
#[derive(Default)]
struct Tally {
    lines: u64,
    malformed: u64,
    unsupported: u64,
    oversized: u64,
}

impl Tally {
    /// Counts one complete line, its newline removed; `oversized` lines were
    /// not kept.
    fn line(&mut self, line: &[u8], oversized: bool) {
        self.lines += 1;
        if oversized {
            self.oversized += 1;
            return;
        }
        let Some(value) = parse_object(line) else {
            self.malformed += 1;
            return;
        };
        match value.field("v").and_then(Value::number) {
            Some(v) if v == u64::from(crate::log::VERSION) => {
                let envelope = value.field("cmd").and_then(Value::text).is_some()
                    && value.field("at_ms").and_then(Value::number).is_some();
                self.malformed += u64::from(!envelope);
            }
            Some(_) => self.unsupported += 1,
            None => self.malformed += 1,
        }
    }
}

/// Loads each catalogued directory's ignore inputs with the crawler's and
/// grep's loaders, parents first, and reports unreadable inputs, dropped
/// patterns and directories that no longer open. Grep follows a symlinked
/// `.git` that the crawler leaves alone, so the two read different inputs;
/// a fault both report is counted once. Global patterns are the fast
/// tier's `config.*` checks, so neither loader is given them here.
fn scoped(catalog: &Catalog, report: &mut Report) {
    let (mut dirs, mut faults, mut unopened, mut uninspected) = (0u64, 0usize, 0u64, 0u64);
    let mut seen = HashSet::new();
    let mut stack: Vec<(InoId, PathBuf, Option<Parents>)> = catalog
        .roots()
        .map(|(id, bytes)| (id, PathBuf::from(OsStr::from_bytes(bytes)), None))
        .collect();
    while let Some((id, path, parents)) = stack.pop() {
        let mut fault = |at: PathBuf, evidence: String| {
            if seen.insert((at.clone(), evidence.clone())) {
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
            }
        };
        let mut visit = |event: Event<'_, ()>| match event {
            Event::Io {
                path: input, error, ..
            } => fault(path.join(input), error.to_string()),
            Event::Pattern(ferret_policy::PatternError::Line { line, detail, .. }) => fault(
                path.clone(),
                format!("invalid ignore pattern at line {line}: {detail}"),
            ),
            _ => {}
        };
        let (crawl, grep) = match &parents {
            Some(parents) => (Some(&*parents.crawl), Some(&*parents.grep)),
            None => (None, None),
        };
        let loaded =
            ferret_crawl::load_policy(&path, crawl, None, Config::default(), None, &mut visit)
                .and_then(|crawl| {
                    ferret_crawl::load_grep_policy(&path, grep, None, None, &mut visit)
                        .map(|grep| (crawl, grep))
                });
        let rules = match loaded {
            Ok((crawl, grep)) => Rc::new(Parents {
                crawl: Rc::new(crawl),
                grep: Rc::new(grep),
            }),
            Err(error) => {
                // A directory replaced, unmounted or denied since indexing:
                // neither its inputs nor its descendants' can be read, so the
                // requested check is incomplete and fails (D141). A crawl
                // open failure also skips the grep loader's attempt.
                let below = descendants(catalog, id);
                unopened += 1;
                uninspected += below;
                if unopened as usize <= SHOWN {
                    report.finding(
                        "policy.scoped",
                        Severity::Error,
                        "unopened",
                        Some(&path),
                        format!(
                            "{error}; this directory and {below} catalogued directories \
                             below it were not inspected"
                        ),
                        "restore access, or let the next refresh record the change",
                    );
                }
                continue;
            }
        };
        dirs += 1;
        for name in catalog.children(id) {
            let name = catalog.name(name);
            if let Target::Inode(child) = name.target()
                && catalog.is_directory(child)
            {
                stack.push((
                    child,
                    path.join(OsStr::from_bytes(&name.bytes.to_vec())),
                    Some(Parents::clone(&rules)),
                ));
            }
        }
    }
    report.finding(
        "policy.scoped",
        if unopened > 0 {
            Severity::Error
        } else if faults > 0 {
            Severity::Warning
        } else {
            Severity::Info
        },
        "observed",
        None,
        format!(
            "{dirs} catalogued directories' crawl and grep ignore inputs loaded; \
             {faults} faults; {unopened} directories did not open, hiding \
             {uninspected} below them{}; uncatalogued directories are not \
             discovered",
            if faults > SHOWN || unopened as usize > SHOWN {
                format!("; first {SHOWN} of each shown")
            } else {
                String::new()
            }
        ),
        "",
    );
}

/// A directory's rules under both loaders, shared by its children.
#[derive(Clone)]
struct Parents {
    crawl: Rc<DirRules>,
    grep: Rc<DirRules>,
}

/// Catalogued directories strictly below `id`.
fn descendants(catalog: &Catalog, id: InoId) -> u64 {
    let (mut count, mut stack) = (0, vec![id]);
    while let Some(id) = stack.pop() {
        for name in catalog.children(id) {
            if let Target::Inode(child) = catalog.name(name).target()
                && catalog.is_directory(child)
            {
                count += 1;
                stack.push(child);
            }
        }
    }
    count
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An unexpected panic in the sweep reaches the caller as a panic, not a
    /// process abort from restoring the hook mid-unwind.
    #[test]
    fn quietly_resumes_an_unexpected_panic() {
        assert_eq!(quietly(|| 7), 7);
        let caught = std::panic::catch_unwind(|| quietly(|| panic!("unexpected")));
        let payload = caught.err().and_then(|p| p.downcast::<&str>().ok());
        assert_eq!(payload.as_deref(), Some(&"unexpected"));
    }
}
