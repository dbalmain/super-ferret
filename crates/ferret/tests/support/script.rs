//! Executable stand-in scripts for integration tests.

use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

/// Writes `body` to `path` as a script with permission bits `mode`.
///
/// A child process writes the file, never this one. Tests run in parallel
/// threads, and a thread's fork inherits every descriptor this process has
/// open until the child execs. Had this process held the script open for
/// writing, a fork in that window would keep a writable descriptor alive, and
/// executing the script then fails with "Text file busy" (ETXTBSY).
pub fn write_script(path: &Path, body: &[u8], mode: u32) {
    let mut child = Command::new("sh")
        .arg("-c")
        .arg("cat > \"$1\" && chmod \"$2\" \"$1\"")
        .arg("sh")
        .arg(path)
        .arg(format!("{mode:o}"))
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(body).unwrap();
    let status = child.wait().unwrap();
    assert!(status.success(), "writing {}: {status}", path.display());
}
