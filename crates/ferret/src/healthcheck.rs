//! Read-only installation diagnostics (D141). Checks share the normal readers;
//! this host owns findings, severity exits and text/JSON rendering, never a
//! writer session. Full scope is stored bytes, not source-file contents.

use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use crate::cli::{Context, Exit};
use crate::json::Object;

mod full;
mod installation;
mod storage;

/// Findings per check before the rest are only counted.
const SHOWN: usize = 50;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Severity {
    Info,
    Warning,
    Error,
}

impl Severity {
    fn label(self) -> &'static str {
        match self {
            Self::Info => "info",
            Self::Warning => "warning",
            Self::Error => "error",
        }
    }
}

struct Finding {
    check: String,
    severity: Severity,
    outcome: &'static str,
    path: Option<PathBuf>,
    evidence: String,
    action: &'static str,
}

struct Report {
    full: bool,
    findings: Vec<Finding>,
    bytes: u64,
    generation: Option<ferret_catalog::Generation>,
    content_sequence: Option<u64>,
    daemon_generation: Option<(String, u64, u64)>,
    started: Instant,
}

impl Report {
    fn new(full: bool) -> Self {
        Self {
            full,
            findings: Vec::new(),
            bytes: 0,
            generation: None,
            content_sequence: None,
            daemon_generation: None,
            started: Instant::now(),
        }
    }

    fn finding(
        &mut self,
        check: &str,
        severity: Severity,
        outcome: &'static str,
        path: Option<&Path>,
        evidence: impl Into<String>,
        action: &'static str,
    ) {
        self.findings.push(Finding {
            check: check.to_owned(),
            severity,
            outcome,
            path: path.map(Path::to_owned),
            evidence: evidence.into(),
            action,
        });
    }

    fn exit(&self) -> Exit {
        if self.findings.iter().any(|f| f.severity == Severity::Error) {
            Exit::Error
        } else if self
            .findings
            .iter()
            .any(|f| f.severity == Severity::Warning)
        {
            Exit::NoMatch
        } else {
            Exit::Ok
        }
    }

    fn render(&self, json: bool) -> Vec<u8> {
        let mut out = Vec::new();
        for f in &self.findings {
            if !json && f.severity == Severity::Info {
                continue;
            }
            if json {
                let mut o = Object::new(&mut out);
                o.int("v", 1)
                    .str("event", "finding")
                    .str("check", &f.check)
                    .str("severity", f.severity.label())
                    .str("outcome", f.outcome)
                    .str("evidence", &f.evidence)
                    .str("action", f.action);
                if let Some(path) = &f.path {
                    o.bytes("path", path.as_os_str().as_bytes());
                }
                o.end();
                out.push(b'\n');
            } else {
                out.extend_from_slice(
                    format!(
                        "{} {} [{}]: {}",
                        f.severity.label(),
                        f.check,
                        f.outcome,
                        f.evidence
                    )
                    .as_bytes(),
                );
                if let Some(path) = &f.path {
                    // Escape controls so a path cannot forge another finding.
                    out.extend_from_slice(format!(" ({:?})", path.as_os_str()).as_bytes());
                }
                if !f.action.is_empty() {
                    out.extend_from_slice(format!("; {}", f.action).as_bytes());
                }
                out.push(b'\n');
            }
        }
        let skipped = self
            .findings
            .iter()
            .filter(|f| f.outcome == "skipped")
            .count();
        let scope = "stored index bytes, log history and known policies; no source-byte audit or new-file discovery";
        if json {
            let mut o = Object::new(&mut out);
            o.int("v", 1)
                .str("event", "summary")
                .str("tier", if self.full { "full" } else { "fast" })
                .str("scope", scope)
                .int("exit", self.exit() as u8)
                .int("checked_bytes", self.bytes)
                .int("skipped_checks", skipped as u64)
                .int("elapsed_us", self.started.elapsed().as_micros() as i128)
                .int(
                    "checked_at_ms",
                    SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .map_or(0, |d| d.as_millis() as i128),
                );
            crate::find_json::generation(&mut o, self.generation);
            o.opt_int("content_sequence", self.content_sequence);
            if let Some((incarnation, checkpoint, sequence)) = &self.daemon_generation {
                o.object("daemon_generation", |o| {
                    o.str("incarnation", incarnation)
                        .int("checkpoint", *checkpoint)
                        .int("sequence", *sequence);
                });
            } else {
                o.null("daemon_generation");
            }
            o.end();
            out.push(b'\n');
        } else {
            let passed = self.findings.len()
                - self
                    .findings
                    .iter()
                    .filter(|f| f.severity != Severity::Info)
                    .count();
            out.extend_from_slice(
                format!(
                    "healthcheck {}: exit {}, {passed} checks without warnings (--json lists \
                     them), {} checked bytes, {skipped} skipped checks; {scope}\n",
                    if self.full { "full" } else { "fast" },
                    self.exit() as u8,
                    self.bytes
                )
                .as_bytes(),
            );
        }
        out
    }
}

pub(crate) fn run(context: &Context, full: bool, json: bool) -> Exit {
    let mut report = Report::new(full);
    let pins = storage::check(context, &mut report);
    report.finding(
        "storage.pin",
        Severity::Info,
        "observed",
        None,
        format!(
            "catalog validated = {}; content pinned = {}; inspection holds no writer lock",
            pins.catalog.is_some(),
            pins.content.is_some()
        ),
        "",
    );
    let globals = installation::check(context, &mut report);
    report.finding(
        "policy.inputs",
        Severity::Info,
        "observed",
        None,
        format!(
            "{} ferret and {} Git global rule bytes selected; ferret input known = {}",
            globals.ferret.len(),
            globals.git.len(),
            globals.known
        ),
        "",
    );
    if full {
        full::check(
            context,
            pins.catalog.as_ref(),
            pins.content.as_ref(),
            &mut report,
        );
    } else {
        for check in [
            "content.payload",
            "catalog.names",
            "query_log.history",
            "policy.scoped",
        ] {
            report.finding(
                check,
                Severity::Info,
                "skipped",
                None,
                "fast tier skips stored content payloads, name order, log history and scoped policies",
                "use --full for stored bytes; neither tier reads source-file content",
            );
        }
    }
    let exit = report.exit();
    match crate::cli::print("healthcheck", &report.render(json)) {
        Exit::Ok => exit,
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn severity_and_json_summary_share_the_exit_contract() {
        let mut report = Report::new(false);
        assert!(matches!(report.exit(), Exit::Ok));
        report.finding("daemon", Severity::Warning, "absent", None, "no owner", "");
        assert!(matches!(report.exit(), Exit::NoMatch));
        report.finding(
            "catalog.size",
            Severity::Error,
            "failed",
            None,
            "bad checksum",
            "",
        );
        assert!(matches!(report.exit(), Exit::Error));
        let output = report.render(true);
        for line in output.split(|&b| b == b'\n').filter(|l| !l.is_empty()) {
            crate::protocol::parse_object(line).unwrap();
        }
        let text = String::from_utf8(output).unwrap();
        assert!(text.contains("\"exit\":3"));
        assert!(text.contains("no source-byte audit"));
    }
}
