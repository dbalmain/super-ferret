//! Caller configuration, log metadata, find zone and a passive daemon probe.
//! Reads never seed setup, append logs, spawn or drain an owner.

use std::fs;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use ferret_policy::{Config, DirRules, IgnoreFiles, PatternError};

use super::{Report, Severity};
use crate::cli::Context;
use crate::protocol::Value;

pub(super) struct Globals {
    pub(super) ferret: String,
    pub(super) git: String,
    pub(super) known: bool,
}

pub(super) fn check(context: &Context, report: &mut Report) -> Globals {
    settings(context, report);
    let mut known = true;
    let mut global = ferret_policy::DEFAULT_IGNORE.to_owned();
    if let Some(dirs) = &context.dirs {
        let path = dirs.config.join("config");
        match crate::find::read_config(&path) {
            Ok(value) => report.finding(
                "config.find",
                Severity::Info,
                "passed",
                Some(&path),
                format!("find_no_ignore = {value}; absent config uses defaults"),
                "",
            ),
            Err(error) => report.finding(
                "config.find",
                Severity::Warning,
                "failed",
                Some(&path),
                error.to_string(),
                "correct the find config",
            ),
        }
        let path = dirs.ignore_file();
        match crate::index::read_ignore(&path) {
            Ok(Some(text)) => {
                report.bytes += text.len() as u64;
                global = text;
            }
            Ok(None) => {}
            Err(error) => {
                known = false;
                report.finding(
                    "config.ignore",
                    Severity::Error,
                    "failed",
                    Some(&path),
                    error.to_string(),
                    "restore access to the global ignore file before indexing",
                );
            }
        }
        if known {
            let (_, errors) = DirRules::root(
                Path::new("/"),
                Some(&global),
                IgnoreFiles::default(),
                Config::default(),
            );
            if errors.is_empty() {
                report.finding(
                    "config.ignore",
                    Severity::Info,
                    "passed",
                    Some(&path),
                    "global ignore patterns checked; absence uses defaults",
                    "",
                );
            } else {
                for error in errors {
                    pattern(report, "config.ignore", &path, error);
                }
            }
        } else {
            report.finding(
                "config.ignore.patterns",
                Severity::Info,
                "skipped",
                Some(&path),
                "global ignore bytes could not be read",
                "",
            );
        }
        log_metadata(&crate::log::path(&dirs.state), report);
        for path in [&dirs.config, &dirs.state, &dirs.cache] {
            match fs::metadata(path) {
                Ok(meta) if meta.is_dir() => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                _ => report.finding(
                    "installation.paths",
                    Severity::Warning,
                    "unknown",
                    Some(path),
                    "optional XDG location is not an accessible directory",
                    "inspect effective XDG paths and permissions",
                ),
            }
        }
    } else {
        report.finding(
            "installation.paths",
            Severity::Warning,
            "unknown",
            None,
            "cannot resolve config/state/cache paths; no files were created",
            "set absolute XDG directories or HOME",
        );
        report.finding(
            "query_log.metadata",
            Severity::Info,
            "skipped",
            None,
            "state path unavailable",
            "",
        );
    }
    let git = crate::grep::inspect_global_excludes(|path, error| {
        report.finding(
            "config.git_excludes",
            Severity::Warning,
            "failed",
            Some(path),
            error.to_string(),
            "inspect Git global excludes selection and access",
        );
    });
    let git = String::from_utf8_lossy(git.as_deref().unwrap_or_default()).into_owned();
    let (_, errors) = DirRules::root(
        Path::new("/"),
        Some(&git),
        IgnoreFiles::default(),
        Config::default(),
    );
    for error in errors {
        pattern(report, "config.git_excludes", Path::new("/"), error);
    }
    report.finding(
        "config.git_excludes",
        Severity::Info,
        "observed",
        None,
        "rg-compatible global excludes selection inspected; optional absent inputs are normal",
        "",
    );
    zone(report);
    daemon(context, report);
    Globals {
        ferret: global,
        git,
        known,
    }
}

fn settings(context: &Context, report: &mut Report) {
    match crate::settings::Settings::read(&context.index) {
        Ok(value) => report.finding(
            "config.settings",
            Severity::Info,
            "passed",
            Some(&context.index.join(crate::settings::FILE)),
            format!(
                "search threads {:?}; phrase filter {}; absence uses defaults",
                value.and_then(|s| s.search_threads),
                if value.is_some_and(|s| s.phrase_filter) {
                    "on"
                } else {
                    "off"
                }
            ),
            "",
        ),
        Err(error) => report.finding(
            "config.settings",
            Severity::Warning,
            "failed",
            Some(&context.index.join(crate::settings::FILE)),
            error.to_string(),
            "correct index settings; until then every setting takes its default: \
             search threads as detected, phrase pair files off",
        ),
    }
}

pub(super) fn pattern(report: &mut Report, check: &str, path: &Path, error: PatternError) {
    let PatternError::Line { line, detail, .. } = error;
    report.finding(
        check,
        Severity::Warning,
        "failed",
        Some(path),
        format!("invalid ignore pattern at line {line}: {detail}; other patterns still apply"),
        "correct the reported ignore pattern",
    );
}

fn zone(report: &mut Report) {
    let diagnostic = ferret_query::find::zone_diagnostic();
    report.bytes += diagnostic.bytes;
    if diagnostic.leap_seconds {
        report.finding(
            "find.zone",
            Severity::Warning,
            "unsupported",
            diagnostic.source.as_deref(),
            "find rejects leap-second zones",
            "choose a zone outside right/",
        );
    } else if let Some(reason) = diagnostic.fallback {
        report.finding(
            "find.zone",
            Severity::Warning,
            "fallback",
            diagnostic.source.as_deref(),
            reason,
            "correct TZ/TZDIR or restore the selected TZif file; find is using zero offset",
        );
    } else {
        report.finding(
            "find.zone",
            Severity::Info,
            "passed",
            diagnostic.source.as_deref(),
            "selected local zone decoded, or explicit UTC/POSIX rules; caller environment only",
            "",
        );
    }
}

fn log_metadata(path: &Path, report: &mut Report) {
    match crate::config_file::open_read(path).and_then(|f| f.metadata()) {
        Ok(meta) => {
            let private = meta.mode() & 0o777 == 0o600
                && crate::daemon::effective_uid().is_ok_and(|uid| uid == meta.uid());
            report.finding("query_log.metadata", if private { Severity::Info } else { Severity::Warning }, "observed", Some(path),
                format!("{} bytes; private owner/mode = {private}; read-only metadata cannot prove future append success", meta.len()), if private { "" } else { "restore owner-only mode 0600 and ownership" });
        }
        Err(error)
            if error.kind() == io::ErrorKind::NotFound
                && fs::symlink_metadata(path)
                    .is_err_and(|e| e.kind() == io::ErrorKind::NotFound) =>
        {
            report.finding(
                "query_log.metadata",
                Severity::Info,
                "absent",
                Some(path),
                "optional query log has not been created",
                "",
            );
        }
        Err(error) => report.finding(
            "query_log.metadata",
            Severity::Warning,
            "failed",
            Some(path),
            error.to_string(),
            "restore log access/type; no query text was read",
        ),
    }
}

fn text<'a>(value: &'a Value, name: &str) -> Option<&'a str> {
    value.field(name)?.text()
}
fn number(value: &Value, name: &str) -> Option<u64> {
    value.field(name)?.number()
}

fn daemon(context: &Context, report: &mut Report) {
    let probe: crate::daemon::Probe = match crate::daemon::probe(&context.index) {
        Ok(probe) => probe,
        Err(error) => {
            let absent = matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
            );
            report.finding(
                "daemon.reachable",
                if absent {
                    Severity::Info
                } else {
                    Severity::Warning
                },
                if absent { "absent" } else { "unavailable" },
                Some(&context.index),
                if absent {
                    "no daemon is running for this index; the next query starts one".to_owned()
                } else {
                    error.to_string()
                },
                "inspect ferret status --json; healthcheck never starts a daemon",
            );
            return;
        }
    };
    let hello = &probe.hello;
    let ready = text(hello, "state") == Some("ready");
    report.finding(
        "daemon.identity",
        if probe.compatible && ready {
            Severity::Info
        } else {
            Severity::Warning
        },
        "observed",
        Some(&context.index),
        format!(
            "build {}; index {}; state {}; protocol/context/build/capabilities compatible = {}",
            text(hello, "build").unwrap_or("unknown"),
            text(hello, "index").unwrap_or("unknown"),
            text(hello, "state").unwrap_or("unknown"),
            probe.compatible
        ),
        if probe.compatible && ready {
            ""
        } else {
            "inspect daemon status/build and restart explicitly if appropriate"
        },
    );
    if let Some(generation) = hello.field("generation")
        && let (Some(incarnation), Some(checkpoint), Some(sequence)) = (
            text(generation, "incarnation"),
            number(generation, "checkpoint"),
            number(generation, "sequence"),
        )
        && incarnation.len() == 32
        && incarnation.bytes().all(|b| b.is_ascii_hexdigit())
    {
        report.daemon_generation = Some((incarnation.to_owned(), checkpoint, sequence));
        let mismatch = report
            .generation
            .is_some_and(|g| crate::find_json::hex(&g.incarnation) != incarnation);
        let behind = report.generation.is_some_and(|g| g.sequence > sequence);
        report.finding("daemon.generation", if mismatch || behind { Severity::Warning } else { Severity::Info }, "observed", None,
            format!("incarnation {incarnation}; checkpoint {checkpoint}; sequence {sequence}; incarnation mismatch = {mismatch}; behind disk pin = {behind}; sequence changes can be concurrent publication"),
            if mismatch || behind { "inspect daemon freshness; retry before treating sequence lag as persistent" } else { "" });
    }
    if let Some(status) = probe.status {
        let failed = number(&status, "watch_failed").unwrap_or(0);
        let pending = number(&status, "pending_scopes").unwrap_or(0);
        let age = number(&status, "oldest_pending_ms");
        let refresh_error = text(&status, "refresh_error").is_some();
        let uncovered = matches!(status.field("watch_uncovered"), Some(Value::Bool(true)));
        let polling = match status.field("polling_roots") {
            Some(Value::Arr(roots)) => Some(roots.len()),
            _ => None,
        };
        report.finding("daemon.watches", if uncovered { Severity::Warning } else { Severity::Info }, "observed", None,
            format!("installed {:?}, needed {:?}; uncovered = {uncovered}; polling roots {polling:?}; writer busy {:?}; merge running {:?}", number(&status, "watch_installed"), number(&status, "watch_needed"), status.field("writer_busy"), status.field("merge_running")), "use ferret status --json to inspect freshness coverage");
        if let Some(controller) = status.field("controller") {
            report.finding("daemon.controller", Severity::Info, "observed", None,
                format!("blocked {:?}; admission {:?}; available memory {:?}; required memory {:?}; available disk {:?}; required disk {:?}", text(controller, "blocked_reason"), text(controller, "admission"), number(controller, "available_memory_bytes"), number(controller, "required_memory_bytes"), number(controller, "available_disk_bytes"), number(controller, "required_disk_bytes")), "");
        }
        report.finding("daemon.freshness", if failed > 0 || age.is_some_and(|ms| ms > 60_000) || refresh_error { Severity::Warning } else { Severity::Info }, "observed", None,
            format!("{failed} failed watches; {pending} pending scopes; oldest pending ms {age:?}; refresh error present = {refresh_error}; last refresh {:?}; last backstop {:?}", number(&status, "last_successful_refresh"), number(&status, "last_complete_backstop")),
            "use ferret status --json for watch, polling and controller details; a backstop is not a content scrub");
    } else {
        report.finding(
            "daemon.freshness",
            Severity::Info,
            "skipped",
            None,
            "no compatible ready owner supplied status",
            "",
        );
    }
}
