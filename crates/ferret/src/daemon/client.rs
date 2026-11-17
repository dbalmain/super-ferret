//! Ordinary client transport, native event rendering and pre-query fallback.
//! Sending a query commits to this transport: failures afterwards never replay.
#![allow(clippy::disallowed_methods)] // daemon-lifetime threads, not pass workers

use std::ffi::OsString;
use std::fs;
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime};

use super::endpoint::Endpoint;
use crate::cli::{self, Context, Exit};
use crate::json::Object;
use crate::protocol::{self, Op, Value};

mod connect;
use connect::{ConnectError, Connected, connect};
pub(crate) use connect::{Probe, probe};

pub(crate) fn search(
    context: &Context,
    atoms: &[OsString],
    json: bool,
    limit: Option<u64>,
    now: SystemTime,
    scan_uncovered: bool,
) -> Option<Exit> {
    query(
        &context.index,
        atoms,
        Op::Search,
        json,
        Options {
            limit,
            scan_uncovered,
            ..Options::default()
        },
        now,
        Some(context),
    )
    .or_else(|| stale_notice(&context.index, now))
}
pub(crate) fn find(index: &Path, args: &[OsString], json: bool, now: SystemTime) -> Option<Exit> {
    query(index, args, Op::Find, json, Options::default(), now, None)
        .or_else(|| stale_notice(index, now))
}

pub(crate) fn grep(
    index: &Path,
    args: &[OsString],
    options: crate::protocol::GrepOptions,
) -> Option<Exit> {
    query(
        index,
        args,
        Op::Grep,
        false,
        Options {
            grep: Some(options),
            ..Options::default()
        },
        SystemTime::now(),
        None,
    )
    .or_else(|| stale_notice(index, SystemTime::now()))
}

/// How old a publication may be before a command that answers it in-process
/// says so (D117 B). Above the 1 s debounce and the 10 s startup deadline, so
/// an index a daemon or `ferret index` just wrote stays quiet.
const STALE_AFTER: Duration = Duration::from_secs(60);

/// Says on stderr that no daemon answered and the catalog in `index` was
/// published more than [`STALE_AFTER`] before `now`, so the answer may miss
/// recent changes. Every publication renames `current` into place, so its
/// mtime is the publication time. `FERRET_STALE_NOTICE=0` silences it. Always
/// returns `None`: the caller answers in-process either way.
fn stale_notice(index: &Path, now: SystemTime) -> Option<Exit> {
    if crate::environment::get()
        .stale_notice
        .as_deref()
        .is_some_and(|value| value == "0")
    {
        return None;
    }
    let published = fs::metadata(index.join("current")).ok()?.modified().ok()?;
    let age = now.duration_since(published).ok()?;
    if age > STALE_AFTER {
        cli::warn(&format!(
            "no daemon answered; this answer comes from the index as published {} ago and may miss later changes (FERRET_STALE_NOTICE=0 silences this)",
            approximate(age)
        ));
    }
    None
}
/// `age` to the nearest whole minute, hour or day.
fn approximate(age: Duration) -> String {
    let minutes = (age.as_secs() + 30) / 60;
    match minutes {
        0..=89 => format!("{minutes} min"),
        90..=2159 => format!("{} h", (minutes + 30) / 60),
        _ => format!("{} days", (minutes + 720) / 1440),
    }
}

pub(crate) fn writer_command(
    context: &Context,
    command: &str,
    change: ferret_crawl::RootChange<'_>,
    global: &str,
) -> Option<Exit> {
    let mut args = vec![OsString::from(global)];
    args.extend(
        change
            .add
            .iter()
            .chain(change.remove)
            .map(|p| p.as_os_str().to_owned()),
    );
    query(
        &context.index,
        &args,
        Op::from_name(command)?,
        false,
        Options::default(),
        SystemTime::now(),
        Some(context),
    )
}
pub(crate) fn daemon_status(context: &Context) -> Exit {
    query(
        &context.index,
        &[],
        Op::Status,
        false,
        Options::default(),
        SystemTime::now(),
        None,
    )
    .unwrap_or_else(|| crate::status::local(context, false))
}

pub(crate) fn daemon_stats(context: &Context) -> Exit {
    query(
        &context.index,
        &["--stats".into()],
        Op::Status,
        false,
        Options::default(),
        SystemTime::now(),
        None,
    )
    .unwrap_or_else(|| crate::status::local(context, true))
}

/// Text `ferret stats`. Asks a running daemon and does not start one.
/// The report is the daemon pin's census; no daemon reads the published
/// catalog locally, same as `stats --json`'s fallback.
pub(crate) fn daemon_stats_text(context: &Context) -> Exit {
    query(
        &context.index,
        &[
            OsString::from("--stats-text"),
            context.index.as_os_str().to_owned(),
        ],
        Op::Status,
        false,
        Options {
            text_report: true,
            ..Options::default()
        },
        SystemTime::now(),
        None,
    )
    .unwrap_or_else(|| crate::stats::run(context))
}

fn spawn(endpoint: &Endpoint, index: &Path) -> io::Result<()> {
    let binary = crate::environment::get()
        .daemon_bin
        .as_deref()
        .map(PathBuf::from)
        .unwrap_or(std::env::current_exe()?.with_file_name("ferretd"));
    let log = endpoint.private_file("log")?;
    let mut child = Command::new(binary)
        .arg("--index")
        .arg(index)
        .stdin(Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log)
        .process_group(0)
        .spawn()?;
    // Reap direct-spawn failures while this client is alive; a resident daemon
    // is reparented when its short-lived originating client exits.
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(())
}

/// Starts ferretd for `index` and returns without waiting. The caller must
/// already have dropped the catalog writer lock: this is the same `spawn` a
/// search uses on a miss, and a spawn that overlaps that lock races the new
/// process for it. `FERRET_NO_DAEMON`, or an endpoint that cannot be opened,
/// does not spawn. A spawn error is ignored so a finished index still
/// reports its own outcome.
pub(crate) fn spawn_resident(index: &Path) {
    if crate::environment::get().no_daemon.is_some() {
        return;
    }
    let Ok(index) = fs::canonicalize(index) else {
        return;
    };
    let Ok(endpoint) = Endpoint::open(&index) else {
        return;
    };
    let _ = spawn(&endpoint, &index);
}

fn field_text<'a>(value: &'a Value, field: &str) -> Option<&'a str> {
    value.field(field)?.text()
}
fn field_number(value: &Value, field: &str) -> Option<u64> {
    value.field(field)?.number()
}
fn event(reader: &mut BufReader<UnixStream>, line: &mut Vec<u8>) -> io::Result<Value> {
    line.clear();
    if super::query::read_line_bounded(reader, line)? == 0 {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "daemon closed the connection",
        ));
    }
    protocol::parse_object(line)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "invalid daemon event"))
}
fn cancel(stream: &mut UnixStream) {
    let _ = stream.write_all(b"{\"op\":\"cancel\"}\n");
    let _ = stream.shutdown(std::net::Shutdown::Both);
}
fn status(value: u64) -> io::Result<Exit> {
    match value {
        0 => Ok(Exit::Ok),
        1 => Ok(Exit::NoMatch),
        2 => Ok(Exit::Usage),
        3 => Ok(Exit::Error),
        4 => Ok(Exit::Partial),
        _ => Err(io::Error::other("invalid native status")),
    }
}
fn bytes(value: &Value, plain: &str, base64: &str) -> io::Result<Vec<u8>> {
    if let Some(encoded) = field_text(value, base64) {
        protocol::base64_decode(encoded)
            .ok_or_else(|| io::Error::other("invalid base64 in daemon event"))
    } else {
        field_text(value, plain)
            .map(|s| s.as_bytes().to_vec())
            .ok_or_else(|| io::Error::other("missing byte field in daemon event"))
    }
}
/// Consume a bounded exact-length payload before looking for another JSON
/// envelope. EOF in a payload is a transport failure, never a partial success.
fn read_payload(
    reader: &mut impl Read,
    value: &Value,
    negotiated: bool,
    payload: &mut Vec<u8>,
) -> io::Result<()> {
    if let Some(length) = value.field("length") {
        let length = length
            .number()
            .and_then(|n| usize::try_from(n).ok())
            .filter(|&n| n <= crate::transport::MAX_RAW_BYTES && negotiated)
            .ok_or_else(|| io::Error::other("invalid or unnegotiated raw output length"))?;
        payload.resize(length, 0);
        reader.read_exact(payload)
    } else {
        *payload = bytes(value, "bytes", "bytes_base64")?;
        Ok(())
    }
}

/// Client event, output and failure rules for each operation.
#[derive(Clone, Copy)]
struct OpFacts {
    /// Use writer connection handling and accept log events.
    writer: bool,
    /// Start a daemon on a miss and negotiate raw output for text requests.
    starts_daemon: bool,
    /// Accept rows and track their count and first-output time.
    search_rows: bool,
    /// Write the search query log after the relay finishes.
    log_search: bool,
    /// Report end errors in JSON and prefix read errors with the index path.
    search_end_errors: bool,
    /// Copy every event frame for JSON find.
    copy_json_frames: bool,
    /// Accept and render find diagnostic events.
    find_diagnostics: bool,
    /// Ignore errors writing and flushing stderr.
    ignore_stderr_failure: bool,
    /// Accept the status event as the complete response.
    status_event: bool,
    /// Prefix end errors with the operation name.
    prefix_end_error: bool,
    /// Choose the exit for a broken stdout pipe.
    broken_pipe: BrokenPipe,
    /// Exit for other stdout failures.
    output_error: Exit,
    /// Exit for transport failures.
    transport_error: Exit,
}

#[derive(Clone, Copy)]
enum BrokenPipe {
    Error,
    Success,
    TextSuccess,
    SearchRows,
}

impl OpFacts {
    fn for_op(op: Op) -> Self {
        let base = Self {
            output_error: Exit::Error,
            transport_error: Exit::Error,
            writer: false,
            starts_daemon: false,
            search_rows: false,
            log_search: false,
            search_end_errors: false,
            copy_json_frames: false,
            find_diagnostics: false,
            ignore_stderr_failure: false,
            status_event: false,
            prefix_end_error: false,
            broken_pipe: BrokenPipe::Error,
        };
        match op {
            Op::Search => Self {
                starts_daemon: true,
                search_rows: true,
                log_search: true,
                search_end_errors: true,
                broken_pipe: BrokenPipe::SearchRows,
                ..base
            },
            Op::Find => Self {
                starts_daemon: true,
                copy_json_frames: true,
                find_diagnostics: true,
                prefix_end_error: true,
                broken_pipe: BrokenPipe::TextSuccess,
                output_error: Exit::NoMatch,
                ..base
            },
            Op::Grep => Self {
                starts_daemon: true,
                ignore_stderr_failure: true,
                prefix_end_error: true,
                broken_pipe: BrokenPipe::Success,
                output_error: Exit::Usage,
                transport_error: Exit::Usage,
                ..base
            },
            Op::Status => Self {
                status_event: true,
                ..base
            },
            Op::Reload => base,
            Op::Index | Op::IndexRebuild | Op::RootsRemove => Self {
                writer: true,
                ..base
            },
        }
    }

    /// Whether the operation accepts stdout and stderr events.
    fn accepts_parts(self) -> bool {
        self.starts_daemon || self.writer
    }
}

#[derive(Default)]
struct Options {
    limit: Option<u64>,
    scan_uncovered: bool,
    grep: Option<crate::protocol::GrepOptions>,
    /// Print the status event's `report` text instead of its JSON line.
    text_report: bool,
}
fn query(
    index: &Path,
    args: &[OsString],
    op: Op,
    json: bool,
    options: Options,
    now: SystemTime,
    context: Option<&Context>,
) -> Option<Exit> {
    let started = Instant::now();
    let grep_tty = options.grep.as_ref().is_some_and(|grep| grep.tty);
    if crate::environment::get().no_daemon.is_some() {
        return None;
    }
    let index = fs::canonicalize(index).ok()?;
    let endpoint = Endpoint::open(&index).ok()?;
    let facts = OpFacts::for_op(op);
    // Build and validate before connecting: a request the protocol rejects
    // (an argv past its line or element limit) answers in-process, and must
    // neither reach a daemon nor start one.
    let request = encode(op, args, json, &options, now)?;
    let Options {
        limit, text_report, ..
    } = options;
    let Connected {
        mut reader,
        raw_output,
    } = match connect(&endpoint, &index, facts.starts_daemon, facts.writer) {
        Ok(reader) => reader,
        Err(ConnectError::NoOwner(_)) => return None,
        Err(error) if facts.writer => {
            cli::error(&format!("writer command: {error}"));
            return Some(Exit::Error);
        }
        Err(_) => return None,
    };
    let mut tally = Tally::default();
    let result = Relay {
        op,
        json,
        text_report,
        grep_tty,
        raw_output,
        context,
        started,
        out: BufWriter::with_capacity(64 * 1024, io::stdout().lock()),
        err: io::stderr().lock(),
        line: Vec::new(),
        payload: Vec::new(),
        first_frame: true,
        tally: &mut tally,
    }
    .run(&mut reader, &request);
    let exit = match result {
        Ok(exit) => exit,
        Err(error) => {
            cancel(reader.get_mut());
            failure_exit(op, json, tally.rows, tally.output_failure, &error)
        }
    };
    if let Some(context) = context.filter(|_| facts.log_search) {
        let run = crate::search::Run {
            limit,
            exit: exit as u8,
            rows: tally.rows,
            first_row_us: tally.first_row,
            total_us: started.elapsed().as_micros() as i128,
        };
        log_search(context, args, now, &run, tally.summary.as_ref());
    }
    Some(exit)
}

/// Logs a search the daemon answered, with its `end` summary, or as a
/// transport error when none arrived.
fn log_search(
    context: &Context,
    args: &[OsString],
    now: SystemTime,
    run: &crate::search::Run,
    summary: Option<&Value>,
) {
    let line = crate::search::log_line(now, args.iter().map(|a| a.as_bytes()), run, |o| {
        o.str("host", "socket");
        if let Some(end) = summary {
            o.int("server_us", field_number(end, "elapsed_us").unwrap_or(0));
            crate::search::copy_summary(o, end);
        } else {
            o.str("error", "transport");
        }
    });
    context.log(&line);
}

/// What a query's relay records for the search log.
#[derive(Default)]
struct Tally {
    rows: u64,
    first_row: Option<i128>,
    /// The `end` event.
    summary: Option<Value>,
    output_failure: bool,
}

/// Relays one query's daemon events to stdout and stderr. Dropping it
/// flushes stdout.
struct Relay<'a> {
    op: Op,
    json: bool,
    /// Print the status event's `report` text instead of its JSON line.
    text_report: bool,
    grep_tty: bool,
    raw_output: bool,
    context: Option<&'a Context>,
    started: Instant,
    out: BufWriter<io::StdoutLock<'static>>,
    err: io::StderrLock<'static>,
    line: Vec<u8>,
    payload: Vec<u8>,
    first_frame: bool,
    tally: &'a mut Tally,
}

impl Relay<'_> {
    fn run(mut self, reader: &mut BufReader<UnixStream>, request: &[u8]) -> io::Result<Exit> {
        reader.get_mut().write_all(request)?;
        loop {
            self.line.clear();
            if super::query::read_line_bounded(reader, &mut self.line)? == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "daemon closed the connection",
                ));
            }
            let value = protocol::parse_object(&self.line).ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidData, "invalid daemon event")
            })?;
            if field_text(&value, "id") != Some(self.op.name()) {
                return Err(io::Error::other("wrong daemon query tag"));
            }
            if OpFacts::for_op(self.op).copy_json_frames && self.json {
                self.find_frame(&value)?;
            }
            if let Some(exit) = self.event(reader, value)? {
                return Ok(exit);
            }
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        let failed = &mut self.tally.output_failure;
        self.out.flush().inspect_err(|_| *failed = true)
    }

    fn write(&mut self, bytes: &[u8]) -> io::Result<()> {
        write(&mut self.out, bytes, &mut self.tally.output_failure)
    }

    /// `find --json` copies every event line through.
    fn find_frame(&mut self, value: &Value) -> io::Result<()> {
        write(&mut self.out, &self.line, &mut self.tally.output_failure)?;
        let event_name = field_text(value, "event");
        if (self.first_frame && matches!(event_name, Some("row" | "stdout")))
            || matches!(event_name, Some("diagnostic" | "stderr" | "end"))
        {
            self.flush()?;
        }
        if matches!(event_name, Some("row" | "stdout")) {
            self.first_frame = false;
        }
        Ok(())
    }

    /// Handles one event; `Some` when it ends the query.
    fn event(
        &mut self,
        reader: &mut BufReader<UnixStream>,
        value: Value,
    ) -> io::Result<Option<Exit>> {
        let facts = OpFacts::for_op(self.op);
        match field_text(&value, "event") {
            Some("begin") => {}
            Some("log") if facts.writer => {
                if let Some(context) = self.context {
                    context.log(&bytes(&value, "bytes", "bytes_base64")?);
                }
            }
            Some("status") if facts.status_event => {
                if self.text_report {
                    let report = field_text(&value, "report")
                        .ok_or_else(|| io::Error::other("missing stats report"))?;
                    self.write(report.as_bytes())?;
                } else {
                    write(&mut self.out, &self.line, &mut self.tally.output_failure)?;
                }
                self.flush()?;
                return Ok(Some(Exit::Ok));
            }
            Some("row") if facts.search_rows => self.row(&value)?,
            Some("stdout" | "stderr") if facts.accepts_parts() => {
                if !self.json {
                    self.part(reader, &value)?;
                }
            }
            Some("diagnostic") if facts.find_diagnostics => self.find_diagnostic(&value)?,
            Some("end") => return self.end(value).map(Some),
            _ => return Err(io::Error::other("unexpected daemon event")),
        }
        Ok(None)
    }

    fn row(&mut self, value: &Value) -> io::Result<()> {
        self.tally.rows += 1;
        if self.json {
            // The shared encoder prefixes native row fields with the fixed
            // id/event envelope. Preserve those fields verbatim rather than
            // encoding a second row schema.
            let fields = self
                .line
                .strip_prefix(br#"{"id":"search","event":"row","#)
                .ok_or_else(|| io::Error::other("invalid row envelope"))?;
            let mut native = Vec::with_capacity(fields.len() + 1);
            native.push(b'{');
            native.extend_from_slice(fields);
            self.write(&native)?;
        } else {
            self.write(&bytes(value, "path", "path_base64")?)?;
            self.write(b"\n")?;
        }
        let started = self.started;
        self.tally
            .first_row
            .get_or_insert_with(|| started.elapsed().as_micros() as i128);
        if self.tally.rows == 1 {
            self.flush()?;
        }
        Ok(())
    }

    /// A `stdout` or `stderr` payload.
    fn part(&mut self, reader: &mut BufReader<UnixStream>, value: &Value) -> io::Result<()> {
        read_payload(reader, value, self.raw_output, &mut self.payload)?;
        if field_text(value, "event") == Some("stdout") {
            let empty = self.payload.is_empty();
            // A payload is not a row count: a path may contain a newline,
            // and a long path splits across parts. `end.rows` is the count.
            // A broken pipe arrives before that event, so the first payload
            // still counts as a match.
            if OpFacts::for_op(self.op).search_rows && !empty {
                if self.tally.rows == 0 {
                    self.tally.rows = 1;
                }
                let started = self.started;
                self.tally
                    .first_row
                    .get_or_insert_with(|| started.elapsed().as_micros() as i128);
            }
            write(&mut self.out, &self.payload, &mut self.tally.output_failure)?;
            if self.first_frame
                || self.grep_tty
                || matches!(value.field("flush"), Some(Value::Bool(true)))
            {
                self.flush()?;
                if !empty {
                    self.first_frame = false;
                }
            }
        } else {
            self.flush()?;
            if OpFacts::for_op(self.op).ignore_stderr_failure {
                // Local grep diagnostics ignore a closed stderr.
                let _ = self
                    .err
                    .write_all(&self.payload)
                    .and_then(|()| self.err.flush());
            } else {
                self.err.write_all(&self.payload)?;
                self.err.flush()?;
            }
        }
        Ok(())
    }

    fn find_diagnostic(&mut self, value: &Value) -> io::Result<()> {
        if field_text(value, "code") == Some("warning") {
            cli::error(&format!(
                "find: {}",
                field_text(value, "message").unwrap_or("find warning")
            ));
        }
        if !self.json {
            self.flush()?;
            match field_text(value, "code") {
                Some("permission") => cli::error(crate::find::PERMISSION_WARNING),
                Some("warning") => {}
                Some("walk") => {
                    let path =
                        PathBuf::from(OsString::from_vec(bytes(value, "path", "path_base64")?));
                    cli::error(&format!(
                        "find: {}: {}",
                        path.display(),
                        field_text(value, "message").unwrap_or("walk error")
                    ));
                }
                _ => {}
            }
        }
        Ok(())
    }

    fn end(&mut self, value: Value) -> io::Result<Exit> {
        let op = self.op.name();
        let facts = OpFacts::for_op(self.op);
        self.flush()?;
        if facts.search_rows
            && let Some(reported) = field_number(&value, "rows")
        {
            self.tally.rows = reported;
        }
        let exit = status(
            field_number(&value, "exit")
                .ok_or_else(|| io::Error::other("missing native status"))?,
        )?;
        if (facts.search_end_errors || !self.json)
            && let Some(error) = field_text(&value, "error")
        {
            let message = field_text(&value, "message").unwrap_or(error);
            if facts.search_end_errors
                && matches!(value.field("read_error"), Some(Value::Bool(true)))
                && let Some(context) = self.context
            {
                cli::error(&format!("{}: {message}", context.index.display()));
            } else if facts.prefix_end_error {
                cli::error(&format!("{op}: {message}"));
            } else {
                cli::error(message);
            }
        }
        self.tally.summary = Some(value);
        Ok(exit)
    }
}

/// The request line for `op`, or `None` when the protocol would reject it
/// or the cwd or clock cannot be read.
fn encode(
    op: Op,
    args: &[OsString],
    json: bool,
    options: &Options,
    now: SystemTime,
) -> Option<Vec<u8>> {
    let cwd = std::env::current_dir().ok()?;
    let mut request = Vec::new();
    let mut object = Object::new(&mut request);
    object
        .str("id", op.name())
        .str("op", op.name())
        .byte_strings("args", args.iter().map(|s| s.as_bytes()))
        .opt_int("limit", options.limit)
        .int(
            "start_unix_ns",
            now.duration_since(SystemTime::UNIX_EPOCH).ok()?.as_nanos() as u64,
        )
        .opt_byte_value("cwd", Some(cwd.as_os_str().as_bytes()));
    object.byte_strings(
        "capabilities",
        options
            .scan_uncovered
            .then_some(b"scan-uncovered".as_slice())
            .into_iter()
            .chain(
                (OpFacts::for_op(op).starts_daemon && !json).then_some(b"raw-output-v1".as_slice()),
            ),
    );
    if let Some(grep) = &options.grep {
        grep.encode(&mut object);
    }
    object.end();
    protocol::parse_request(&request).ok()?;
    request.push(b'\n');
    Some(request)
}

/// The exit for a query that failed after connecting, having reported it:
/// a closed stdout ends quietly where the local command would.
fn failure_exit(op: Op, json: bool, rows: u64, output_failure: bool, error: &io::Error) -> Exit {
    let facts = OpFacts::for_op(op);
    if output_failure {
        if error.kind() == io::ErrorKind::BrokenPipe {
            match facts.broken_pipe {
                BrokenPipe::Success => return Exit::Ok,
                BrokenPipe::TextSuccess if !json => return Exit::Ok,
                BrokenPipe::SearchRows => return if rows > 0 { Exit::Ok } else { Exit::NoMatch },
                // TextSuccess reaches this arm for JSON find.
                BrokenPipe::Error | BrokenPipe::TextSuccess => {}
            }
        }
        cli::error(&format!("{}: writing stdout: {error}", op.name()));
        facts.output_error
    } else {
        cli::error(&format!("daemon transport failure: {error}"));
        facts.transport_error
    }
}

fn write(writer: &mut impl Write, bytes: &[u8], failed: &mut bool) -> io::Result<()> {
    writer.write_all(bytes).inspect_err(|_| *failed = true)
}

#[cfg(test)]
mod tests {
    use super::*;

    // A truncated or unnegotiated raw frame must never turn its prefix into a
    // successful query or make the client allocate an advertised giant length.
    #[test]
    fn output_payloads_are_bounded_negotiated_and_exact() -> io::Result<()> {
        let mut payload = Vec::new();
        for (header, negotiated, input, expected) in [
            (
                br#"{"length":3}"#.as_slice(),
                true,
                b"a\0\xff".as_slice(),
                None,
            ),
            (
                br#"{"length":3}"#,
                true,
                b"a",
                Some(io::ErrorKind::UnexpectedEof),
            ),
            (
                br#"{"length":3}"#,
                false,
                b"abc",
                Some(io::ErrorKind::Other),
            ),
            (
                br#"{"length":65537}"#,
                true,
                b"",
                Some(io::ErrorKind::Other),
            ),
            (br#"{"length":true}"#, true, b"", Some(io::ErrorKind::Other)),
            (br#"{"bytes_base64":"YQD/"}"#, false, b"", None),
        ] {
            let value = protocol::parse_object(header).ok_or_else(|| io::Error::other("header"))?;
            let result = read_payload(&mut &input[..], &value, negotiated, &mut payload);
            assert_eq!(result.err().map(|error| error.kind()), expected);
            if expected.is_none() {
                assert_eq!(payload, b"a\0\xff");
            }
        }
        Ok(())
    }
}
