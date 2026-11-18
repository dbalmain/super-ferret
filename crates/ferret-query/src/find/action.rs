//! Process, deletion and output primaries. Compiled actions are immutable;
//! pending exec batches belong to one run. Workers stage bounded chunks; only
//! the shared batch partitions ordinary exec argv. Output files open during
//! `prepare`'s ordered pass over the expression, not at parse time, so they
//! land in expression order relative to any reference observation sharing
//! the same path (#6).

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::fs::{self, File};
use std::io::{self, BufRead, BufWriter, Write};
use std::os::fd::AsRawFd;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};

use super::output::OutputBuffer;
use super::printf::Format;
use super::{DirectoryHandle, Effects, Entry, EvaluationError, FileKind, WalkError};
use ferret_threads::lock;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Action {
    Exec(Exec),
    Delete,
    Output(Target, Format),
    List(Target, std::time::SystemTime),
}

/// A shared, lazily-opened output file, opaque to hosts: they only pass it
/// back to `Effects::file`. The writer is `None` until
/// `Target::open` runs during `prepare`'s ordered pass (#6). Its errors are
/// labelled with the path as given, and a failed file reports once.
#[derive(Debug)]
pub struct OutputFile {
    label: PathBuf,
    writer: Mutex<Writer>,
}
pub type SharedFile = Arc<OutputFile>;

/// An output file's writer and whether it has failed, under one lock so
/// that concurrent writers cannot both see it healthy and both report.
#[derive(Debug, Default)]
struct Writer {
    file: Option<BufWriter<File>>,
    failed: bool,
}

impl OutputFile {
    pub(super) fn new(label: PathBuf) -> SharedFile {
        Arc::new(Self {
            label,
            writer: Mutex::new(Writer::default()),
        })
    }

    fn unopened() -> io::Error {
        io::Error::other("output file target was not opened during preparation")
    }

    /// Runs a write against the opened writer. A file that already failed
    /// was reported when it did; later work on it is dropped, not repeated.
    fn with_writer(
        &self,
        write: impl FnOnce(&mut BufWriter<File>) -> io::Result<()>,
    ) -> io::Result<()> {
        let mut guard = lock(&self.writer);
        if guard.failed {
            return Ok(());
        }
        let Some(writer) = guard.file.as_mut() else {
            return Err(Self::unopened());
        };
        write(writer).map_err(|error| {
            guard.failed = true;
            super::output::labelled(&self.label, error)
        })
    }

    pub(super) fn write_all(&self, bytes: &[u8]) -> io::Result<()> {
        self.with_writer(|writer| writer.write_all(bytes))
    }

    /// Flushes what was committed; an unopened writer has nothing.
    pub(super) fn flush(&self) -> io::Result<()> {
        if lock(&self.writer).file.is_none() {
            return Ok(());
        }
        self.with_writer(|writer| writer.flush())
    }

    /// Writes a captured record and flushes it.
    pub(super) fn write_record(&self, record: &mut OutputBuffer) -> io::Result<()> {
        self.with_writer(|writer| {
            record.write_to(writer)?;
            writer.flush()
        })
    }
}

#[derive(Clone, Debug)]
pub(super) enum Target {
    Stdout,
    File(PathBuf, SharedFile),
}

impl PartialEq for Target {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Stdout, Self::Stdout) => true,
            (Self::File(a, _), Self::File(b, _)) => a == b,
            _ => false,
        }
    }
}
impl Eq for Target {}

impl Target {
    fn write(&self, bytes: &[u8], effects: &mut impl Effects) -> io::Result<()> {
        match self {
            Self::Stdout => effects.write(bytes),
            Self::File(_, file) => effects.file(file, bytes),
        }
    }

    /// Opens (truncating) a file target in place, if it was not already
    /// opened by an earlier appearance of the same target. Called once, in
    /// expression order, during `prepare` (#6) - never at parse time, so
    /// expression order (not argument-parse order) decides its position
    /// relative to any reference observation sharing the same path.
    pub(super) fn open(&mut self, options: &super::Options) -> io::Result<()> {
        let Self::File(path, file) = self else {
            return Ok(());
        };
        let mut guard = lock(&file.writer);
        if guard.file.is_some() {
            return Ok(());
        }
        let opened = File::create(options.observed_path(path).as_ref())?;
        guard.file = Some(BufWriter::with_capacity(4096, opened));
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Exec {
    pub id: usize,
    pub args: Vec<OsString>,
    pub batch: bool,
    pub directory: bool,
    pub prompt: bool,
}

pub(super) struct Batch {
    exec: Exec,
    directory: Option<PathBuf>,
    handle: Option<DirectoryHandle>,
    paths: Vec<OsString>,
    bytes: usize,
}

/// Batches every task of a run shares, keyed by action.
pub(super) type Shared = Arc<Mutex<BTreeMap<usize, Batch>>>;

#[derive(Default)]
pub(super) struct State {
    batches: BTreeMap<usize, Batch>,
    staged: BTreeMap<usize, Batch>,
    pub shared: Shared,
    buffer: Vec<u8>,
    limit: Option<Budget>,
    pub(super) process: super::ProcessOptions,
    files: Vec<SharedFile>,
    pub errors: u64,
    // Batch commits share the entry record's gate, so a batch's output can
    // never split an entry's and vice versa. Set once per task, including
    // donated ones.
    pub gate: Arc<Mutex<()>>,
}

fn flush_files(files: &[SharedFile]) -> io::Result<()> {
    for file in files {
        file.flush()?;
    }
    Ok(())
}

impl State {
    pub(super) fn new(
        gate: Arc<Mutex<()>>,
        shared: Shared,
        process: &super::ProcessOptions,
    ) -> Self {
        Self {
            batches: BTreeMap::new(),
            staged: BTreeMap::new(),
            shared,
            buffer: Vec::new(),
            limit: None,
            process: process.clone(),
            files: Vec::new(),
            errors: 0,
            gate,
        }
    }

    pub(super) fn flush_files(&self) -> io::Result<()> {
        flush_files(&self.files)
    }

    pub fn flush(&mut self, effects: &mut impl Effects, directories_only: bool) -> io::Result<()> {
        if !directories_only
            || self
                .batches
                .values()
                .any(|batch| batch.exec.directory && !batch.paths.is_empty())
        {
            self.flush_files()?;
        }
        if !directories_only && !self.staged.is_empty() {
            let limit = *self
                .limit
                .get_or_insert_with(|| batch_limit(self.process.environment_bytes));
            for batch in self.staged.values_mut() {
                self.errors +=
                    batch.collect(&self.shared, limit, effects, &self.gate, &self.process)?;
            }
        }
        for batch in self.batches.values_mut() {
            if !directories_only || batch.exec.directory {
                self.errors += u64::from(!batch.run(effects, &self.gate, &self.process)?);
            }
        }
        Ok(())
    }

    pub fn change_directory(&mut self, path: &Path, effects: &mut impl Effects) -> io::Result<()> {
        // Called for every entry; without an -execdir batch there is nothing
        // to flush, so skip splitting the path.
        if !self.batches.values().any(|batch| batch.exec.directory) {
            return Ok(());
        }
        let (directory, _) = exec_path(path);
        if self.batches.values().any(|batch| {
            batch.exec.directory
                && !batch.paths.is_empty()
                && batch.directory.as_deref() != Some(&directory)
        }) {
            self.flush_files()?;
        }
        for batch in self.batches.values_mut() {
            if batch.exec.directory && batch.directory.as_deref() != Some(&directory) {
                self.errors += u64::from(!batch.run(effects, &self.gate, &self.process)?);
            }
        }
        Ok(())
    }
}

pub(super) fn flush_shared(
    shared: &Mutex<BTreeMap<usize, Batch>>,
    effects: &mut impl Effects,
    gate: &Mutex<()>,
    process: &super::ProcessOptions,
) -> io::Result<u64> {
    let mut errors = 0;
    let mut batches = std::mem::take(&mut *lock(shared));
    for batch in batches.values_mut() {
        errors += u64::from(!batch.run(effects, gate, process)?);
    }
    Ok(errors)
}

impl Batch {
    fn new(exec: &Exec, directory: Option<PathBuf>, handle: Option<DirectoryHandle>) -> Self {
        Self {
            exec: exec.clone(),
            directory,
            handle,
            paths: Vec::new(),
            bytes: command_bytes(&exec.args),
        }
    }

    fn full(&self, bytes: usize, limit: Budget) -> bool {
        // Linux counts argv pointers as well as strings against ARG_MAX.
        let pointers = (self.exec.args.len() + self.paths.len() + 2) * std::mem::size_of::<usize>();
        self.bytes + bytes > limit.strings || self.bytes + bytes + pointers > limit.kernel
    }

    fn collect(
        &mut self,
        shared: &Mutex<BTreeMap<usize, Self>>,
        limit: Budget,
        effects: &mut impl Effects,
        gate: &Mutex<()>,
        process: &super::ProcessOptions,
    ) -> io::Result<u64> {
        if self.paths.is_empty() {
            return Ok(0);
        }
        let mut ready = Vec::new();
        {
            let mut batches = lock(shared);
            let batch = batches.entry(self.exec.id).or_insert_with(|| {
                Self::new(&self.exec, self.directory.clone(), self.handle.clone())
            });
            for path in self.paths.drain(..) {
                let bytes = path.as_bytes().len() + 1;
                if batch.full(bytes, limit) {
                    ready.push(std::mem::replace(
                        batch,
                        Self::new(&self.exec, self.directory.clone(), self.handle.clone()),
                    ));
                }
                batch.paths.push(path);
                batch.bytes += bytes;
            }
        }
        self.bytes = command_bytes(&self.exec.args);
        // Workers append to a fresh batch while detached full batches run.
        let mut errors = 0;
        for batch in &mut ready {
            errors += u64::from(!batch.run(effects, gate, process)?);
        }
        Ok(errors)
    }

    fn run(
        &mut self,
        effects: &mut impl Effects,
        gate: &Mutex<()>,
        process: &super::ProcessOptions,
    ) -> io::Result<bool> {
        if self.paths.is_empty() {
            return Ok(true);
        }
        let mut args = self.exec.args.clone();
        args.append(&mut self.paths);
        self.bytes = command_bytes(&self.exec.args);
        spawn_batch(
            &args,
            self.directory.as_deref(),
            self.handle.as_deref(),
            effects,
            gate,
            process,
        )
    }
}

fn command_bytes(args: &[OsString]) -> usize {
    args.iter().map(|arg| arg.as_bytes().len() + 1).sum()
}

#[derive(Clone, Copy)]
struct Budget {
    strings: usize,
    kernel: usize,
}

fn batch_limit(environment: usize) -> Budget {
    // GNU's default observed buffer is 128 KiB. Linux ARG_MAX is a quarter of
    // the stack limit, with a 128 KiB floor; environment strings and safety
    // slack only shrink that default on a constrained process.
    let stack = fs::read_to_string("/proc/self/limits")
        .ok()
        .and_then(|limits| {
            limits.lines().find_map(|line| {
                line.strip_prefix("Max stack size")?
                    .split_whitespace()
                    .next()?
                    .parse::<usize>()
                    .ok()
            })
        })
        .unwrap_or(8 * 1024 * 1024);
    let kernel = (stack / 4)
        .max(128 * 1024)
        .saturating_sub(environment + 2048);
    Budget {
        strings: kernel.min(128 * 1024),
        kernel,
    }
}

pub(super) fn evaluate(
    action: &Action,
    entry: &Entry,
    effects: &mut impl Effects,
    state: &mut State,
) -> Result<bool, EvaluationError> {
    match action {
        Action::Exec(exec) => execute(exec, entry, effects, state).map_err(EvaluationError::Output),
        Action::Delete => {
            if entry.name() == b"." {
                return Ok(true);
            }
            let result = {
                let flags =
                    if entry.kind().map_err(EvaluationError::Metadata)? == FileKind::Directory {
                        rustix::fs::AtFlags::REMOVEDIR
                    } else {
                        rustix::fs::AtFlags::empty()
                    };
                entry
                    .directory_handle()
                    .ok_or_else(|| io::Error::other("missing deletion parent handle"))
                    .and_then(|parent| {
                        rustix::fs::unlinkat(&*parent, OsStr::from_bytes(entry.name()), flags)
                            .map_err(Into::into)
                    })
            };
            match result {
                Ok(()) => {
                    entry.note_deleted();
                    Ok(true)
                }
                Err(error) => {
                    effects.error(&WalkError {
                        path: entry.path().to_owned(),
                        error,
                    });
                    state.errors += 1;
                    Ok(false)
                }
            }
        }
        Action::Output(target, format) => {
            register_file(state, target);
            struct Sink<'a, E> {
                target: &'a Target,
                effects: &'a mut E,
            }
            impl<E: Effects> Write for Sink<'_, E> {
                fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                    self.target
                        .write(bytes, self.effects)
                        .map_err(super::mark_output_failure)?;
                    Ok(bytes.len())
                }
                fn flush(&mut self) -> io::Result<()> {
                    Ok(())
                }
            }
            format
                .render(entry, &mut Sink { target, effects })
                .map_err(|error| {
                    if super::is_output_failure(&error) {
                        EvaluationError::Output(super::unmark_output_failure(error))
                    } else {
                        EvaluationError::Metadata(error)
                    }
                })?;
            Ok(true)
        }
        Action::List(target, now) => {
            register_file(state, target);
            state.buffer.clear();
            super::printf::list(entry, &mut state.buffer, *now)
                .map_err(EvaluationError::Metadata)?;
            target
                .write(&state.buffer, effects)
                .map_err(EvaluationError::Output)?;
            Ok(true)
        }
    }
}

fn register_file(state: &mut State, target: &Target) {
    if let Target::File(_, file) = target
        && !state
            .files
            .iter()
            .any(|existing| Arc::ptr_eq(existing, file))
    {
        state.files.push(file.clone());
    }
}

/// Where an `-exec` runs and the path it names: the entry's own directory
/// and basename under `-execdir`, else the command directory and full path.
struct Site {
    directory: Option<PathBuf>,
    path: OsString,
    handle: Option<DirectoryHandle>,
}

impl Site {
    fn of(exec: &Exec, entry: &Entry) -> io::Result<Self> {
        let (directory, path) = if exec.directory {
            let (directory, path) = exec_path(entry.path());
            (Some(directory), path)
        } else {
            (
                entry.cwd().map(Path::to_owned),
                entry.path().as_os_str().to_owned(),
            )
        };
        let handle = if exec.directory {
            Some(
                entry
                    .directory_handle()
                    .ok_or_else(|| io::Error::other("missing execution directory handle"))?,
            )
        } else {
            entry.command_cwd()
        };
        Ok(Self {
            directory,
            path,
            handle,
        })
    }
}

fn execute(
    exec: &Exec,
    entry: &Entry,
    effects: &mut impl Effects,
    state: &mut State,
) -> io::Result<bool> {
    let site = Site::of(exec, entry)?;
    if exec.batch {
        if exec.directory {
            batch_in_directory(exec, site, effects, state)?;
        } else {
            stage(exec, site, effects, state)?;
        }
        return Ok(true);
    }
    state.flush_files()?;
    if exec.prompt && !effects.confirm(&exec.args[0], entry.path())? {
        return Ok(false);
    }
    let args = exec
        .args
        .iter()
        .map(|arg| substitute(arg, &site.path))
        .collect::<Vec<_>>();
    spawn(
        &args,
        site.directory.as_deref(),
        site.handle.as_deref(),
        exec.prompt,
        effects,
        &state.process,
    )
}

/// Stages an `-exec … {} +` path in this worker's batch, collecting it into
/// the shared batch once it is large enough.
fn stage(exec: &Exec, site: Site, effects: &mut impl Effects, state: &mut State) -> io::Result<()> {
    let limit = *state
        .limit
        .get_or_insert_with(|| batch_limit(state.process.environment_bytes));
    let batch = state
        .staged
        .entry(exec.id)
        .or_insert_with(|| Batch::new(exec, site.directory.clone(), site.handle.clone()));
    batch.bytes += site.path.as_bytes().len() + 1;
    batch.paths.push(site.path);
    // Bound worker staging by count and bytes. A single oversized path
    // is immediately collected; only the shared batch partitions argv.
    if batch.paths.len() >= 32 || batch.bytes - command_bytes(&exec.args) >= 4096 {
        flush_files(&state.files)?;
        state.errors +=
            batch.collect(&state.shared, limit, effects, &state.gate, &state.process)?;
    }
    Ok(())
}

/// Adds an `-execdir … {} +` path to its directory's batch, first running
/// the batch when the directory changes or the path would overfill it.
fn batch_in_directory(
    exec: &Exec,
    site: Site,
    effects: &mut impl Effects,
    state: &mut State,
) -> io::Result<()> {
    let limit = *state
        .limit
        .get_or_insert_with(|| batch_limit(state.process.environment_bytes));
    let batch = state
        .batches
        .entry(exec.id)
        .or_insert_with(|| Batch::new(exec, site.directory.clone(), site.handle.clone()));
    let bytes = site.path.as_bytes().len() + 1;
    if batch.directory != site.directory || batch.full(bytes, limit) {
        flush_files(&state.files)?;
        state.errors += u64::from(!batch.run(effects, &state.gate, &state.process)?);
    }
    batch.directory = site.directory;
    batch.handle = site.handle;
    batch.paths.push(site.path);
    batch.bytes += bytes;
    Ok(())
}

fn substitute(arg: &OsStr, path: &OsStr) -> OsString {
    let mut result = Vec::new();
    let mut bytes = arg.as_bytes();
    while let Some(at) = bytes.windows(2).position(|pair| pair == b"{}") {
        result.extend_from_slice(&bytes[..at]);
        result.extend_from_slice(path.as_bytes());
        bytes = &bytes[at + 2..];
    }
    result.extend_from_slice(bytes);
    OsString::from_vec(result)
}

pub(super) fn exec_path(path: &Path) -> (PathBuf, OsString) {
    let bytes = path.as_os_str().as_bytes();
    let end = bytes
        .iter()
        .rposition(|&b| b != b'/')
        .map_or(0, |at| at + 1);
    if end == 0 {
        return (PathBuf::from("/"), OsString::from("/"));
    }
    let at = bytes[..end].iter().rposition(|&b| b == b'/');
    let (directory, name) = match at {
        Some(at) => (&bytes[..=at], &bytes[at + 1..]),
        None => (b".".as_slice(), bytes),
    };
    (
        PathBuf::from(OsStr::from_bytes(directory)),
        OsString::from_vec(
            [
                b"./".as_slice(),
                &name[..name.len() - (bytes.len() - end)],
                if end < bytes.len() {
                    b"/".as_slice()
                } else {
                    b"".as_slice()
                },
            ]
            .concat(),
        ),
    )
}

fn spawn(
    args: &[OsString],
    directory: Option<&Path>,
    handle: Option<&File>,
    close_stdin: bool,
    effects: &mut impl Effects,
    process: &super::ProcessOptions,
) -> io::Result<bool> {
    effects.flush()?;
    let mut command = if close_stdin {
        // GNU closes fd 0 for interactive actions. A POSIX shell exec
        // trampoline provides that child-only operation without unsafe
        // pre_exec hooks.
        let mut command = Command::new("sh");
        command
            .args(["-c", "exec \"$@\" <&-", "find-ok"])
            .args(args);
        if let Some(handle) = handle {
            command.current_dir(format!("/proc/self/fd/{}", handle.as_raw_fd()));
        } else if let Some(directory) = directory {
            command.current_dir(directory);
        }
        command
    } else {
        prepare(args, directory, handle)
    };
    let mut output = OutputBuffer::default().with_spill_dir(process.temp_dir.clone());
    match effects.command(&mut command, &mut output) {
        Ok(success) => Ok(success),
        Err(error) if super::is_output_failure(&error) => Err(super::unmark_output_failure(error)),
        Err(error) => probe_launch_failure(error, args, handle, effects),
    }
}

/// Builds the directory/handle-relative command common to both single and
/// batched exec, without running it.
fn prepare(args: &[OsString], directory: Option<&Path>, handle: Option<&File>) -> Command {
    let mut command = Command::new(&args[0]);
    command.args(&args[1..]);
    if let Some(handle) = handle {
        // CLOEXEC still allows the child to chdir through its inherited fd
        // before exec. This also works after the directory has been unlinked.
        command.current_dir(format!("/proc/self/fd/{}", handle.as_raw_fd()));
    } else if let Some(directory) = directory {
        command.current_dir(directory);
    }
    command
}

fn probe_launch_failure(
    error: io::Error,
    args: &[OsString],
    handle: Option<&File>,
    effects: &mut impl Effects,
) -> io::Result<bool> {
    if let Some(handle) = handle {
        // GNU stops for an inaccessible batch cwd, but an executable
        // launch failure is only false. Probe only failed commands,
        // through the retained handle so renamed directories work.
        rustix::fs::accessat(
            handle,
            ".",
            rustix::fs::Access::EXEC_OK,
            rustix::fs::AtFlags::EACCESS,
        )?;
    }
    effects.error(&WalkError {
        path: PathBuf::from(&args[0]),
        error,
    });
    Ok(false)
}

/// Runs a batch's command and commits its captured stdout through the same
/// gate an entry's own output commits through (#4): capture happens before
/// the lock is taken, so a slow child cannot hold up other workers, and the
/// write happens atomically against entry commits so no record can split
/// another's.
fn spawn_batch(
    args: &[OsString],
    directory: Option<&Path>,
    handle: Option<&File>,
    effects: &mut impl Effects,
    gate: &Mutex<()>,
    process: &super::ProcessOptions,
) -> io::Result<bool> {
    effects.flush()?;
    let mut command = prepare(args, directory, handle);
    let mut buffer = OutputBuffer::default().with_spill_dir(process.temp_dir.clone());
    match effects.capture(&mut command, &mut buffer) {
        Ok(success) => {
            // Unlike an entry's own record, a batch's already-collected
            // arguments must still flush after `-quit`: GNU runs any
            // pending `+` batch at the end regardless.
            super::output::commit_stdout(effects, &mut buffer, gate)?;
            Ok(success)
        }
        Err(error) if super::is_output_failure(&error) => Err(super::unmark_output_failure(error)),
        Err(error) => probe_launch_failure(error, args, handle, effects),
    }
}

pub(super) fn confirm(program: &OsStr, path: &Path) -> io::Result<bool> {
    static PROMPT: Mutex<()> = Mutex::new(());
    let _prompt = lock(&PROMPT);
    let mut stderr = io::stderr().lock();
    stderr.write_all(b"< ")?;
    stderr.write_all(program.as_bytes())?;
    stderr.write_all(b" ... ")?;
    stderr.write_all(path.as_os_str().as_bytes())?;
    stderr.write_all(b" > ? ")?;
    stderr.flush()?;
    let mut line = Vec::new();
    io::stdin().lock().read_until(b'\n', &mut line)?;
    Ok(matches!(line.first(), Some(b'y' | b'Y')))
}

#[cfg(test)]
pub(super) mod tests;
