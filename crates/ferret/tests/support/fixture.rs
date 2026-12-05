//! Scratch roots, isolated command environments and daemon lifecycle
//! primitives.

use std::ffi::OsStr;
use std::fs;
use std::io::{self, BufRead, BufReader};
use std::os::fd::AsRawFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

const DAEMON: &str = env!("CARGO_BIN_EXE_ferretd");

/// How long a fixture waits for a step that should finish before calling it a
/// hang. Every wait that guards against a hang, rather than asserting a
/// latency, uses this one value, so a correct run on a loaded machine (other
/// builds sharing the cores) is slow, never failed. A real hang still fails,
/// just later. Latency claims keep their own tight bounds next to the
/// assertion they make.
#[allow(dead_code)] // Integration binaries use different subsets of these entry points.
pub const HANG: Duration = Duration::from_secs(60);

/// [`HANG`] in milliseconds, for product deadlines a fixture sets through the
/// environment (`FERRET_DAEMON_STARTUP_MS`).
#[allow(dead_code)] // Integration binaries use different subsets of these entry points.
pub fn hang_ms() -> String {
    HANG.as_millis().to_string()
}

/// Where a fixture's commands record catalog-lock refusals; see
/// [`lock_refusals`].
const LOCK_DIAG: &str = "lock-refusals.log";

/// What every refused catalog lock under `base` saw at the moment of refusal:
/// the holders in `/proc/locks` and every process with the lock file open.
/// Empty when nothing was refused.
#[allow(dead_code)] // Integration binaries use different subsets of these entry points.
pub fn lock_refusals(base: &Path) -> String {
    std::fs::read_to_string(base.join(LOCK_DIAG)).unwrap_or_default()
}

/// A new, empty directory under the temporary directory, named `prefix`, the
/// process id and a per-process sequence number. Two fixtures never share
/// one: a clock-based name repeats when threads ask at the same moment (a
/// 32-thread burst of `SystemTime::now()` produced a duplicate in about 3% of
/// tries), and two tests sharing a base race each other's first `ferret index`
/// for its catalog lock. `create_dir` also skips a leftover from an earlier
/// process that had this id. The number is fixed-width so that no base is a
/// prefix of another: fixtures find their daemons by the base in argv.
#[allow(dead_code)] // Integration binaries use different subsets of these entry points.
pub fn reserve(prefix: &str) -> PathBuf {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    loop {
        let base = std::env::temp_dir().join(format!(
            "{prefix}-{}-{:08}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        match std::fs::create_dir(&base) {
            Ok(()) => return base,
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => panic!("reserve fixture {base:?}: {error}"),
        }
    }
}

#[allow(dead_code)] // Integration binaries use different subsets of these entry points.
pub fn command(binary: impl AsRef<OsStr>, base: &Path) -> Command {
    let mut command = Command::new(binary);
    isolate(&mut command, base);
    command
}

/// Runs `binary` under `timeout(1)`. The process bound is twice [`HANG`], so a
/// deadline inside the command (a client waiting [`HANG`] for its daemon)
/// reports first, with its own message, rather than as exit 124.
#[allow(dead_code)] // Integration binaries use different subsets of these entry points.
pub fn bounded_command(binary: impl AsRef<OsStr>, base: &Path) -> Command {
    let mut command = command("timeout", base);
    command.arg(format!("{}s", 2 * HANG.as_secs())).arg(binary);
    command
}

fn isolate(command: &mut Command, base: &Path) {
    let home = base.join("home");
    // Lifecycle/semantic fixtures must not depend on the machine's current
    // pressure or battery. These are real procfs-shaped inputs to the
    // production Signals reader, not a policy bypass. Transition tests
    // inject the trait.
    // One directory serves every test process, so none is left behind per
    // run. Each file is renamed into place, so a concurrent process reads
    // either the previous copy or this one, never a partial write.
    static SIGNALS: std::sync::OnceLock<std::path::PathBuf> = std::sync::OnceLock::new();
    let signals = SIGNALS.get_or_init(|| {
        let path = Path::new(env!("CARGO_TARGET_TMPDIR")).join("fixture-signals");
        std::fs::create_dir_all(path.join("proc/pressure"))
            .unwrap_or_else(|e| panic!("signal fixture: {e}"));
        std::fs::create_dir_all(path.join("power"))
            .unwrap_or_else(|e| panic!("signal fixture: {e}"));
        for (file, value) in [
            ("pressure/cpu", "some avg10=0.00 avg60=0.00\n"),
            ("pressure/io", "some avg10=0.00 avg60=0.00\n"),
            ("meminfo", "MemAvailable: 1073741824 kB\n"),
            ("loadavg", "0.00 0.00 0.00 1/100 1\n"),
        ] {
            let target = path.join("proc").join(file);
            let partial = target.with_extension(format!("{}.partial", std::process::id()));
            std::fs::write(&partial, value)
                .and_then(|()| std::fs::rename(&partial, &target))
                .unwrap_or_else(|e| panic!("signal fixture: {e}"));
        }
        path
    });
    xdg(command, base);
    command
        .current_dir(base)
        .env("XDG_CACHE_HOME", home.join("cache"))
        .env("FERRET_INDEX", base.join("index"))
        // Debug builds record who held the catalog lock when one refuses it.
        .env("FERRET_LOCK_DIAG", base.join(LOCK_DIAG))
        .env("FERRET_NO_DAEMON", "1")
        // The notice depends on the index's wall-clock age: a slow run
        // passes its minute and gains a line no expectation includes.
        .env("FERRET_STALE_NOTICE", "0")
        // A daemon a test spawns must not outlive the run by default.
        .env("FERRET_DAEMON_IDLE_MS", "60000")
        .env("FERRET_SIGNAL_PROC", signals.join("proc"))
        .env("FERRET_SIGNAL_POWER", signals.join("power"))
        // Background index threads keep normal priority, so deadlines hold
        // while other work loads the machine. Tests of the nice drop set 19.
        .env("FERRET_INDEX_NICE", "0")
        .env("GIT_CONFIG_GLOBAL", home.join("gitconfig"))
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .env("LC_ALL", "C")
        .env("TZ", "UTC")
        .stdin(Stdio::null());
}

/// Set the home and XDG directories without changing locale or other policy.
#[allow(dead_code)] // Integration binaries use different subsets of these entry points.
pub fn xdg<'a>(command: &'a mut Command, base: &Path) -> &'a mut Command {
    let home = base.join("home");
    command
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", home.join("config"))
        .env("XDG_DATA_HOME", home.join("data"))
        .env("XDG_STATE_HOME", home.join("state"))
        .env("XDG_RUNTIME_DIR", home.join("runtime"))
}

/// Connect through a directory handle so long TMPDIRs fit `sockaddr_un`.
/// Changing the process working directory would race parallel test threads.
#[allow(dead_code)] // Integration binaries use different subsets of these entry points.
pub fn connect_socket(path: impl AsRef<Path>) -> io::Result<UnixStream> {
    let (_directory, address) = socket_address(path.as_ref())?;
    UnixStream::connect(address)
}

/// Bind through a retained directory handle, including stale/fake sockets.
#[allow(dead_code)] // Integration binaries use different subsets of these entry points.
pub fn bind_socket(path: impl AsRef<Path>) -> io::Result<UnixListener> {
    let (_directory, address) = socket_address(path.as_ref())?;
    UnixListener::bind(address)
}

fn socket_address(path: &Path) -> io::Result<(fs::File, PathBuf)> {
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::other("socket parent"))?;
    let name = path
        .file_name()
        .ok_or_else(|| io::Error::other("socket name"))?;
    let directory = fs::File::open(parent)?;
    let address = Path::new(&format!("/proc/self/fd/{}", directory.as_raw_fd())).join(name);
    Ok((directory, address))
}

/// A scratch directory removed on ordinary return and unwinding alike.
#[allow(dead_code)] // Integration binaries use different subsets of these entry points.
pub struct Scratch(pub PathBuf);

#[allow(dead_code)] // Only the long-path regression needs this guard.
impl Scratch {
    pub fn new(prefix: &str) -> Self {
        Self(reserve(prefix))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Spawn an isolated daemon command; its caller owns readiness and cleanup.
#[allow(dead_code)] // Integration binaries use different subsets of these entry points.
pub fn spawn_daemon(mut command: Command, base: &Path, extra: &[(&str, &str)]) -> Child {
    command
        .env_remove("FERRET_NO_DAEMON")
        .env("FERRET_DAEMON_IDLE_MS", "30000")
        .stdout(Stdio::null())
        .stderr(
            fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(base.join("daemon.log"))
                .unwrap_or_else(|error| panic!("daemon log: {error}")),
        );
    for (name, value) in extra {
        command.env(name, value);
    }
    command
        .spawn()
        .unwrap_or_else(|error| panic!("daemon spawn: {error}"))
}

/// Read a complete protocol line; EOF is a fixture failure.
#[allow(dead_code)] // Integration binaries use different subsets of these entry points.
pub fn line(reader: &mut BufReader<UnixStream>) -> String {
    let mut line = String::new();
    assert_ne!(
        reader
            .read_line(&mut line)
            .unwrap_or_else(|error| panic!("socket line: {error}")),
        0,
        "unexpected socket EOF"
    );
    line
}

/// Wait through loading hellos until the daemon advertises its ready state.
#[allow(dead_code)] // Integration binaries use different subsets of these entry points.
pub fn ready(stream: UnixStream) -> (BufReader<UnixStream>, String) {
    stream
        .set_read_timeout(Some(HANG))
        .unwrap_or_else(|error| panic!("read timeout: {error}"));
    stream
        .set_write_timeout(Some(HANG))
        .unwrap_or_else(|error| panic!("write timeout: {error}"));
    let mut reader = BufReader::new(stream);
    loop {
        let hello = line(&mut reader);
        if hello.contains("\"state\":\"ready\"") {
            return (reader, hello);
        }
        assert!(hello.contains("\"state\":\"loading\""), "{hello}");
    }
}

/// PIDs of `ferretd` processes whose command line contains `base`.
#[allow(dead_code)] // Integration binaries use different subsets of these entry points.
pub fn fixture_daemons(base: &Path) -> Vec<u32> {
    let prefix = base.as_os_str().as_encoded_bytes();
    fs::read_dir("/proc")
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let pid = entry.file_name().to_string_lossy().parse::<u32>().ok()?;
            let command = fs::read(entry.path().join("cmdline")).ok()?;
            (command.starts_with(DAEMON.as_bytes())
                && command.windows(prefix.len()).any(|part| part == prefix))
            .then_some(pid)
        })
        .collect()
}

/// Signal TERM, wait up to two seconds, then signal KILL for any remaining
/// `ferretd` belonging to `base`.
#[allow(dead_code)] // Integration binaries use different subsets of these entry points.
pub fn terminate_fixture_daemons(base: &Path) {
    for pid in fixture_daemons(base) {
        let _ = Command::new("kill").arg(pid.to_string()).status();
    }
    let until = Instant::now() + Duration::from_secs(2);
    while !fixture_daemons(base).is_empty() && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(10));
    }
    for pid in fixture_daemons(base) {
        let _ = Command::new("kill").args(["-9", &pid.to_string()]).status();
    }
}

/// Poll `condition` until it returns true or [`HANG`] elapses.
#[track_caller]
#[allow(dead_code)] // Integration binaries use different subsets of these entry points.
pub fn wait(mut condition: impl FnMut() -> bool) {
    let until = Instant::now() + HANG;
    while !condition() {
        assert!(Instant::now() < until, "deadline exceeded");
        std::thread::sleep(Duration::from_millis(10));
    }
}
