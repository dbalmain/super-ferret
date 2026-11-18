//! Reaching the daemon: connecting to the index's endpoint, starting an
//! owner when none answers, and the hello handshake that checks its build
//! and capabilities.

use std::fs;
use std::io::{self, BufReader, Write};
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::{Duration, Instant};

use crate::daemon::endpoint::{self, Endpoint};
use crate::daemon::{BUILD, FORMAT, MAJOR, duration};
use crate::protocol::Value;

use super::*;

pub(super) enum ConnectError {
    NoOwner(io::Error),
    Owner(io::Error),
    OwnerTimeout,
}
impl std::fmt::Display for ConnectError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoOwner(error) | Self::Owner(error) => error.fmt(f),
            Self::OwnerTimeout => f.write_str("daemon owner did not become ready before the startup deadline; it may still be loading or draining; check ferret status --json and retry"),
        }
    }
}
pub(super) struct Connected {
    pub(super) reader: BufReader<UnixStream>,
    pub(super) raw_output: bool,
}
pub(super) fn connect(
    endpoint: &Endpoint,
    index: &Path,
    can_spawn: bool,
    writer: bool,
) -> Result<Connected, ConnectError> {
    let mut observed_owner = false;
    connect_owner(endpoint, index, can_spawn, writer, &mut observed_owner).map_err(|error| {
        if !observed_owner {
            ConnectError::NoOwner(error)
        } else if matches!(
            error.kind(),
            io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
        ) {
            ConnectError::OwnerTimeout
        } else {
            ConnectError::Owner(error)
        }
    })
}
fn connect_owner(
    endpoint: &Endpoint,
    index: &Path,
    can_spawn: bool,
    writer: bool,
    observed_owner: &mut bool,
) -> io::Result<Connected> {
    // The incarnation lives in the fixed-length manifest. Opening the catalog
    // also walks every change-log transaction, which a long-lived index
    // accumulates without bound.
    let incarnation = ferret_catalog::Catalog::published_generation(index)
        .ok()
        .flatten()
        .map(|generation| crate::find_json::hex(&generation.incarnation));
    let until = Instant::now()
        + duration(
            crate::environment::get().daemon_startup_ms.as_deref(),
            10_000,
        );
    let handshake = Handshake {
        endpoint,
        context: endpoint::context()?,
        incarnation,
        until,
        can_spawn,
        writer,
    };
    let mut draining_socket = None;
    while Instant::now() < handshake.until {
        if let Some(identity) = draining_socket {
            if endpoint.socket_identity() == Some(identity) {
                std::thread::sleep(Duration::from_millis(20));
                continue;
            }
            // The leaving owner is gone: carry on as if it had never been
            // seen, so a writer with nobody listening runs in-process.
            *observed_owner = false;
        }
        match open_socket(endpoint) {
            Ok((stream, identity)) => {
                *observed_owner = true;
                match handshake.greet(stream, identity)? {
                    Greeting::Draining(identity) => draining_socket = identity,
                    Greeting::Ready(connected) => return Ok(connected),
                }
            }
            Err(error) if !can_spawn || *observed_owner && writer => return Err(error),
            Err(_) => {
                spawn(endpoint, index)?;
                return Err(io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "daemon started; using the in-process engine for this query",
                ));
            }
        }
    }
    Err(io::Error::new(
        io::ErrorKind::TimedOut,
        "daemon startup deadline",
    ))
}

/// Connects to the daemon's socket, if it is one only this user can use,
/// with the socket's identity.
fn open_socket(endpoint: &Endpoint) -> io::Result<(UnixStream, (u64, u64))> {
    let metadata = fs::symlink_metadata(endpoint.socket())?;
    if !metadata.file_type().is_socket()
        || metadata.uid() != endpoint::uid()?
        || metadata.mode() & 0o7777 != 0o600
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "unusable daemon socket",
        ));
    }
    let identity = (metadata.dev(), metadata.ino());
    UnixStream::connect(endpoint.socket()).map(|stream| (stream, identity))
}

/// What a client checks an owner's greeting against, until its deadline.
struct Handshake<'a> {
    endpoint: &'a Endpoint,
    context: String,
    /// The published catalog's incarnation, in hex.
    incarnation: Option<String>,
    until: Instant,
    can_spawn: bool,
    writer: bool,
}

/// What an owner's greeting leaves the client to do.
enum Greeting {
    /// Wait for the leaving owner's socket, with this identity, to go.
    Draining(Option<(u64, u64)>),
    Ready(Connected),
}

impl Handshake<'_> {
    /// Reads the owner's greeting on `stream`, the socket `identity`, and
    /// asks an owner that cannot answer to drain.
    fn greet(&self, stream: UnixStream, identity: (u64, u64)) -> io::Result<Greeting> {
        let writer = self.writer;
        stream.set_read_timeout(Some(
            self.until
                .saturating_duration_since(Instant::now())
                .max(Duration::from_millis(1)),
        ))?;
        let mut reader = BufReader::new(stream);
        let mut line = Vec::new();
        // A close before a hello, or while loading, is an owner that is
        // exiting, draining or full; a failed load also leaves. A writer
        // waits for its socket to go, as for a build-mismatch drain: the
        // daemon releases its catalog lock before removing the socket
        // (D110). Queries answer in-process at once instead.
        let mut next = |reader: &mut BufReader<UnixStream>| match event(reader, &mut line) {
            Err(error)
                if writer
                    && matches!(
                        error.kind(),
                        io::ErrorKind::UnexpectedEof | io::ErrorKind::ConnectionReset
                    ) =>
            {
                Ok(None)
            }
            hello => hello.map(Some),
        };
        let Some(mut hello) = next(&mut reader)? else {
            return Ok(Greeting::Draining(Some(identity)));
        };
        // Writer commands wait out loading on this connection, within the
        // startup deadline: answering in-process would race the daemon's
        // writer ownership.
        while writer && field_text(&hello, "state") == Some("loading") {
            let Some(later) = next(&mut reader)? else {
                return Ok(Greeting::Draining(Some(identity)));
            };
            hello = later;
        }
        if !self.same_context(&hello) {
            return Err(io::Error::other("incompatible daemon context or protocol"));
        }
        if !self.can_serve(&hello) {
            if !self.can_spawn {
                return Err(io::Error::other(
                    "incompatible writer owner; use ferret status --json",
                ));
            }
            reader.get_mut().write_all(b"{\"op\":\"drain\"}\n")?;
            // Wait for the owning lock and socket to be released. Active
            // queries finish; the same deadline bounds fallback.
            return Ok(Greeting::Draining(self.endpoint.socket_identity()));
        }
        match field_text(&hello, "state") {
            Some("loading") => Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "daemon is still loading; using the in-process engine",
            )),
            Some("ready") => {
                if let Some(incarnation) = &self.incarnation
                    && hello
                        .field("generation")
                        .and_then(|generation| field_text(generation, "incarnation"))
                        != Some(incarnation.as_str())
                {
                    return Err(io::Error::other("incompatible catalog incarnation"));
                }
                reader.get_ref().set_read_timeout(None)?;
                Ok(Greeting::Ready(Connected {
                    reader,
                    raw_output: has_capability(&hello, "raw-output-v1"),
                }))
            }
            // An owner without an engine serves no writer command and is
            // leaving (D110); asking it to drain also retires one from a
            // build that stayed. The writer then runs in process, which is
            // how `ferret index ROOT...` replaces an unreadable catalog.
            _ if self.writer => {
                let _ = reader.get_mut().write_all(b"{\"op\":\"drain\"}\n");
                Ok(Greeting::Draining(Some(identity)))
            }
            _ => Err(io::Error::other("daemon could not open the catalog")),
        }
    }
    /// Whether `hello` is a hello from a daemon for this index and context,
    /// speaking this protocol's major version.
    fn same_context(&self, hello: &Value) -> bool {
        field_text(hello, "event") == Some("hello")
            && field_number(hello, "major") == Some(MAJOR)
            && field_text(hello, "index") == Some(&self.endpoint.identity)
            && field_text(hello, "context") == Some(&self.context)
    }
    /// Whether the daemon behind `hello` is this build, on this format, and
    /// can answer this client's queries and, for a writer, its commands.
    fn can_serve(&self, hello: &Value) -> bool {
        field_text(hello, "build") == Some(BUILD)
            && field_number(hello, "format") == Some(FORMAT)
            && ["query-only", "cancel", "drain"]
                .iter()
                .all(|required| has_capability(hello, required))
            && (!self.writer || has_capability(hello, "writer"))
    }
}
fn has_capability(hello: &Value, capability: &str) -> bool {
    matches!(hello.field("capabilities"), Some(Value::Arr(values)) if values.iter().any(|v| v.text() == Some(capability)))
}

/// Passive observations; only a compatible, ready owner receives `status`.
pub(crate) struct Probe {
    pub(crate) hello: Value,
    pub(crate) status: Option<Value>,
    pub(crate) compatible: bool,
}

/// Bound the whole probe, including connect and partial protocol messages.
/// A timed-out worker owns only read-only discovery and a status connection;
/// it cannot spawn, drain, repair or acquire writer ownership.
pub(crate) fn probe(index: &Path) -> io::Result<Probe> {
    let index = index.to_owned();
    let (send, receive) = std::sync::mpsc::sync_channel(1);
    #[allow(clippy::disallowed_methods)] // a bounded health probe, not a pass worker
    std::thread::Builder::new()
        .name("ferret-health-probe".into())
        .spawn(move || {
            let _ = send.send(probe_now(&index));
        })?;
    receive
        .recv_timeout(Duration::from_millis(500))
        .map_err(|_| {
            io::Error::new(
                io::ErrorKind::TimedOut,
                "daemon health probe exceeded 500 ms",
            )
        })?
}

fn probe_now(index: &Path) -> io::Result<Probe> {
    let endpoint = Endpoint::inspect(index)?;
    let handshake = Handshake {
        endpoint: &endpoint,
        context: endpoint::context()?,
        incarnation: None,
        until: Instant::now() + Duration::from_millis(500),
        can_spawn: false,
        writer: false,
    };
    let (stream, _) = open_socket(&endpoint)?;
    stream.set_read_timeout(Some(Duration::from_millis(500)))?;
    stream.set_write_timeout(Some(Duration::from_millis(500)))?;
    let mut reader = BufReader::new(stream);
    let mut line = Vec::new();
    let hello = event(&mut reader, &mut line)?;
    let compatible = handshake.same_context(&hello) && handshake.can_serve(&hello);
    let mut status = None;
    if compatible && field_text(&hello, "state") == Some("ready") {
        reader
            .get_mut()
            .write_all(b"{\"id\":\"healthcheck\",\"op\":\"status\",\"args\":[]}\n")?;
        for _ in 0..8 {
            let value = event(&mut reader, &mut line)?;
            match field_text(&value, "event") {
                Some("status") => {
                    status = Some(value);
                    break;
                }
                Some("error" | "end") => break,
                _ => {}
            }
        }
        if status.is_none() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "daemon omitted health status",
            ));
        }
    }
    Ok(Probe {
        hello,
        status,
        compatible,
    })
}
