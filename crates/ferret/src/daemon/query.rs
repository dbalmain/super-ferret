//! Socket query execution, tagged events and bounded line framing.

use std::ffi::OsString;
use std::io::{self, BufRead};
use std::ops::ControlFlow;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::PathBuf;
use std::time::{Instant, SystemTime};

use ferret_query::find::Plan;

use ferret_query::{Query, Row};

use crate::engine::QuerySession;
use crate::find::FindSource;
use crate::find_json::{Failure, FrameOutput, RawStdout, generation};
use crate::json::Object;
use crate::protocol::{self, Request};
use crate::search::{self, Summary, json_row};
use crate::transport::Destination;

pub(super) fn read_line_bounded(
    reader: &mut impl BufRead,
    line: &mut Vec<u8>,
) -> io::Result<usize> {
    let mut total = 0;
    loop {
        let buffer = reader.fill_buf()?;
        if buffer.is_empty() {
            return Ok(total);
        }
        let newline = buffer.iter().position(|byte| *byte == b'\n');
        let consumed = newline.map_or(buffer.len(), |index| index + 1);
        let remaining = protocol::MAX_LINE_BYTES
            .saturating_add(2)
            .saturating_sub(line.len());
        line.extend_from_slice(&buffer[..consumed.min(remaining)]);
        total += consumed;
        reader.consume(consumed);
        if newline.is_some() {
            return Ok(total);
        }
    }
}

pub(super) fn search_request(
    request: &Request,
    session: QuerySession,
    destination: &Destination,
    workers: usize,
) -> io::Result<()> {
    let started = Instant::now();
    let now = request.start_unix_ns.map_or_else(SystemTime::now, |ns| {
        SystemTime::UNIX_EPOCH + std::time::Duration::from_nanos(ns)
    });
    event_to(destination, request, "begin", |o| {
        generation(o, Some(session.generation()))
    })?;
    let atoms: Vec<_> = request
        .args
        .iter()
        .cloned()
        .map(OsString::from_vec)
        .collect();
    let parsed = Query::from_args(atoms.iter().map(|atom| atom.as_bytes()), now);
    let outcome = match &parsed {
        Ok(query) => search_session(request, query, &session, destination, workers, started)?,
        Err(error) => Outcome::failed(2, error.to_string()),
    };
    let Outcome {
        rows,
        status,
        error: query_error,
        read_error,
        first_row,
        stats,
        bytes_read,
        refused,
    } = outcome;
    let elapsed = started.elapsed().as_micros() as i128;
    let summary = Summary {
        plan: parsed.as_ref().map_or_else(
            |_| search::Plan::default(),
            |query| search::Plan::new(query, stats.as_ref(), refused.as_ref()),
        ),
        bytes_read,
        size: Some((
            session.catalog().name_count(),
            session.catalog().inode_count(),
        )),
        stats: stats.as_ref(),
        error: query_error.as_deref(),
    };
    event_to(destination, request, "end", |o| {
        o.int("exit", status)
            .int("rows", rows)
            .bool("read_error", read_error)
            .bool("cancelled", destination.cancelled())
            .int("elapsed_us", elapsed)
            .opt_int("first_row_us", first_row);
        summary.fields(o);
        o.int("workers", workers as u64);
    })
}

/// What a search request reports in its `end` event, besides
/// the rows it sent.
struct Outcome {
    rows: u64,
    status: u8,
    error: Option<String>,
    read_error: bool,
    first_row: Option<i128>,
    stats: Option<ferret_query::Stats>,
    bytes_read: u64,
    refused: Option<ferret_query::ContentPlan>,
}

impl Outcome {
    fn new(status: u8) -> Self {
        Self {
            rows: 0,
            status,
            error: None,
            read_error: false,
            first_row: None,
            stats: None,
            bytes_read: 0,
            refused: None,
        }
    }

    fn failed(status: u8, error: String) -> Self {
        Self {
            error: Some(error),
            ..Self::new(status)
        }
    }

    /// Records how a search with `result` ended: its stats and status, or
    /// the error to report.
    fn settle(
        &mut self,
        result: Result<ferret_query::Stats, ferret_query::RunError>,
        session: &QuerySession,
        query: &Query,
    ) {
        match result {
            Ok(result) => {
                self.stats = Some(result);
                self.status = if self.rows == 0 { 1 } else { 0 };
            }
            Err(error @ ferret_query::RunError::ScanRequired { .. }) => {
                self.refused = session.explain_content(query).ok();
                self.error = Some(error.to_string());
            }
            Err(ferret_query::RunError::IndexIncomplete { uncovered, live }) => {
                self.error = Some(crate::search::incomplete_message(uncovered, live));
            }
            Err(error) => {
                self.read_error = true;
                self.error = Some(error.to_string());
            }
        }
    }
}

/// Runs a parsed query against an open session, sending each row as it
/// comes. An output error ends the request; a query error is reported.
fn search_session(
    request: &Request,
    query: &Query,
    session: &QuerySession,
    destination: &Destination,
    workers: usize,
    started: Instant,
) -> io::Result<Outcome> {
    let catalog = session.catalog();
    let mut outcome = Outcome {
        bytes_read: catalog.bytes_read(),
        ..Outcome::new(3)
    };
    let mut output_error = None;
    let mut sink = RowSink {
        request,
        destination,
        catalog,
        raw: destination.raw_output(),
        raw_out: RawStdout::new(1),
        encoded: Vec::with_capacity(256),
        framed: Vec::with_capacity(320),
    };
    let stopped = || destination.cancelled();
    let result = if request.limit == Some(0) {
        Ok(ferret_query::Stats::default())
    } else {
        let bound = (!request
            .capabilities
            .iter()
            .any(|c| c == "scan" || c == "scan-uncovered"))
        .then_some(ferret_query::UNCOVERED_BOUND);
        session.search(
            query,
            &crate::engine::SearchOptions {
                uncovered_limit: bound,
                threads: Some(workers),
                stopped: destination
                    .cancellation()
                    .map(|_| &stopped as &(dyn Fn() -> bool + Sync)),
                ..Default::default()
            },
            |row: &Row<'_>| {
                if destination.cancelled() {
                    return ControlFlow::Break(());
                }
                #[cfg(debug_assertions)]
                if request.capabilities.iter().any(|c| c == "test-panic") {
                    panic!("injected query panic");
                }
                if let Err(error) = sink.send(row, outcome.rows == 0) {
                    output_error = Some(error);
                    return ControlFlow::Break(());
                }
                outcome
                    .first_row
                    .get_or_insert_with(|| started.elapsed().as_micros() as i128);
                outcome.rows += 1;
                if request.limit.is_some_and(|limit| outcome.rows >= limit) {
                    ControlFlow::Break(())
                } else {
                    ControlFlow::Continue(())
                }
            },
        )
    };
    if output_error.is_none() {
        sink.finish()?;
    }
    if let Some(error) = output_error {
        return Err(error);
    }
    outcome.settle(result, session, query);
    Ok(outcome)
}

/// Sends a search's rows: plain search appends `path\n` to find's 64 KiB
/// frame buffer and builds no row object; JSON rows reuse two buffers.
/// A newline inside a path is not a row.
struct RowSink<'a> {
    request: &'a Request,
    destination: &'a Destination,
    catalog: &'a ferret_catalog::Catalog,
    raw: bool,
    raw_out: RawStdout,
    encoded: Vec<u8>,
    framed: Vec<u8>,
}

impl RowSink<'_> {
    fn send(&mut self, row: &Row<'_>, first: bool) -> io::Result<()> {
        let (destination, id) = (self.destination, &self.request.id);
        if self.raw {
            self.raw_out.write(destination, id, row.path)?;
            self.raw_out.write(destination, id, b"\n")?;
            // The first path goes out alone, as the first JSON row does;
            // later paths fill parts.
            if first {
                self.raw_out.send_pending(destination, id)?;
            }
            Ok(())
        } else {
            self.encoded.clear();
            json_row(&mut self.encoded, self.catalog, row);
            self.framed.clear();
            let mut object = Object::new(&mut self.framed);
            object.str("id", id).str("event", "row");
            object.raw_fields(&self.encoded[1..self.encoded.len() - 1]);
            object.end();
            destination.send(&self.framed)
        }
    }

    fn finish(mut self) -> io::Result<()> {
        if self.raw {
            self.raw_out.finish(self.destination, &self.request.id)
        } else {
            Ok(())
        }
    }
}

pub(super) fn find_request(
    request: &Request,
    session: QuerySession,
    destination: &Destination,
    workers: usize,
) -> io::Result<()> {
    let started = Instant::now();
    let now = request.start_unix_ns.map_or_else(SystemTime::now, |ns| {
        SystemTime::UNIX_EPOCH + std::time::Duration::from_nanos(ns)
    });
    let cwd = match request.cwd.as_deref() {
        Some(bytes) => PathBuf::from(OsString::from_vec(bytes.to_vec())),
        None => PathBuf::from("/"),
    };
    let args: Vec<_> = request
        .args
        .iter()
        .cloned()
        .map(OsString::from_vec)
        .collect();
    // The socket host's authority: a plan the request's capabilities or
    // stdin do not permit ends the block refused.
    let plan = match Plan::parse_at(&args, &cwd, now, &crate::environment::get().find_process()) {
        Ok(plan) => match crate::find_json::socket_refusal(&plan, request.child_stdin) {
            Some(refusal) => Err(Failure::refused(refusal)),
            None => Ok(plan),
        },
        Err(error) => Err(Failure::new("parse", error.to_string())),
    };
    let host = FrameOutput::new(
        &request.id,
        request.child_stdin.unwrap_or(protocol::ChildStdin::Null),
    )
    .with_destination(destination.clone());
    #[cfg(debug_assertions)]
    let host = host.with_panic(
        request
            .capabilities
            .iter()
            .any(|capability| capability == "test-find-panic"),
    );
    let source = FindSource::Pinned(Box::new(session));
    crate::find_json::run_block(host, source, plan, workers, started).map(drop)
}

fn event_to(
    destination: &Destination,
    id: &Request,
    name: &str,
    fill: impl FnOnce(&mut Object<'_>),
) -> io::Result<()> {
    crate::find_json::emit_to(destination, &id.id, name, fill)
}

pub(super) fn request_error(
    destination: &Destination,
    id: Option<&str>,
    message: &str,
) -> io::Result<()> {
    let mut line = Vec::new();
    let mut o = Object::new(&mut line);
    o.opt_str("id", id)
        .str("event", "error")
        .str("message", message);
    o.end();
    destination.send(&line)
}
/// Grep shares find's byte frames and the connection's cancellation flag.
pub(super) fn grep_request(
    request: &Request,
    session: QuerySession,
    destination: &Destination,
    requests: usize,
    workers: usize,
) -> io::Result<()> {
    event_to(destination, request, "begin", |o| {
        generation(o, Some(session.generation()))
    })?;
    let exit = crate::grep::remote::serve(request, &session, destination, requests, workers)?;
    event_to(destination, request, "end", |o| {
        o.int("exit", exit as u8)
            .bool("cancelled", destination.cancelled());
        o.int("workers", workers as u64);
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounded_reader_preserves_a_partial_request_at_eof() -> io::Result<()> {
        let input = br#"{"id":"eof","op":"search""#;
        let mut reader = input.as_slice();
        let mut line = Vec::new();
        assert_eq!(read_line_bounded(&mut reader, &mut line)?, input.len());
        assert_eq!(line, input);
        assert!(
            protocol::parse_request(&line).is_err_and(|error| error.id.as_deref() == Some("eof"))
        );
        line.clear();
        assert_eq!(read_line_bounded(&mut reader, &mut line)?, 0);
        Ok(())
    }

    // A live socket must not hide a missing SearchOptions predicate behind
    // an output error or the row callback's independent cancellation check.
    #[test]
    fn cancelled_search_skips_content_work_on_a_live_socket() {
        use std::io::Read;
        use std::os::unix::net::UnixStream;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};

        let base =
            std::env::temp_dir().join(format!("ferret-query-host-cancel-{}", std::process::id()));
        let root = base.join("root");
        let index = base.join("index");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("large.txt"), b"alpha ".repeat(1 << 18)).unwrap();
        ferret_crawl::index(
            &index,
            &[root],
            ferret_crawl::Refresh::All,
            &ferret_crawl::IndexOptions::default(),
        )
        .unwrap();
        let engine = crate::engine::Engine::open(&index).unwrap().unwrap();
        let session = engine.pin();
        let request = protocol::parse_request(
            br#"{"id":"cancel","op":"search","args":["text:missing"],"capabilities":["scan"]}"#,
        )
        .unwrap();
        let query = Query::parse("text:missing", SystemTime::now()).unwrap();
        let flag = Arc::new(AtomicBool::new(true));
        let (socket, mut reader) = UnixStream::pair().unwrap();
        let destination = Destination::socket(socket, flag.clone()).unwrap();
        crate::engine::DOC_NAMES_BUILDS.set(0);
        let outcome =
            search_session(&request, &query, &session, &destination, 1, Instant::now()).unwrap();
        assert_eq!(outcome.rows, 0);
        assert_eq!(outcome.status, 1);
        assert!(!outcome.read_error);
        assert!(outcome.stats.unwrap().content.is_none());
        assert_eq!(crate::engine::DOC_NAMES_BUILDS.get(), 0);
        assert!(destination.cancelled());
        // The transport is still writable; cancellation came from the flag.
        destination.send(b"probe\n").unwrap();
        destination.flush().unwrap();
        let mut probe = [0; 6];
        reader.read_exact(&mut probe).unwrap();
        assert_eq!(&probe, b"probe\n");

        flag.store(false, Ordering::Release);
        let outcome =
            search_session(&request, &query, &session, &destination, 1, Instant::now()).unwrap();
        assert!(outcome.stats.unwrap().content.is_some());
        assert!(!outcome.read_error);
        assert!(crate::engine::DOC_NAMES_BUILDS.get() > 0);
        std::fs::remove_dir_all(base).unwrap();
    }
}
