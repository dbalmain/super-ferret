//! Find syntax and execution over interchangeable entry sources. The live
//! source owns traversal; expressions own truth and control effects. Hosts own
//! output and diagnostics, so the engine does not depend on the CLI or index.

mod action;
mod output;
mod parallel;
mod parse;
mod printf;
pub mod schedule;
mod source;
mod test;
mod walk;
mod zone;

use ferret_catalog::{Fields, Tree};
use ferret_glob::Glob;
use ferret_threads::lock;
use std::ffi::OsString;
use std::io;
use std::path::Path;

pub use zone::{ZoneDiagnostic, zone_diagnostic};

pub use output::{OutputBuffer, spill_path};
pub use parse::{ParseError, Plan};
pub use walk::{
    CatalogSource, DirectoryHandle, Entry, EntrySource, FileKind, Listing, LiveWalk, Namespace,
    WalkError, resolve_in,
};

#[derive(Clone, Debug, PartialEq)]
enum Expression {
    And(Box<Self>, Box<Self>),
    Or(Box<Self>, Box<Self>),
    Comma(Box<Self>, Box<Self>),
    Not(Box<Self>),
    Name(Glob),
    Path(Glob),
    Type(Vec<FileKind>),
    Constant(bool),
    Print(bool),
    Prune,
    Quit,
    Action(action::Action),
    Test(test::Test),
}

impl Expression {
    /// Visits every leaf in expression order, independently of its truth value.
    fn visit(&self, visitor: &mut impl FnMut(&Self)) {
        match self {
            Self::And(left, right) | Self::Or(left, right) | Self::Comma(left, right) => {
                left.visit(visitor);
                right.visit(visitor);
            }
            Self::Not(inner) => inner.visit(visitor),
            leaf => visitor(leaf),
        }
    }

    /// The mutable counterpart for preparation, stopping at the first error.
    fn try_visit_mut<E>(
        &mut self,
        visitor: &mut impl FnMut(&mut Self) -> Result<(), E>,
    ) -> Result<(), E> {
        match self {
            Self::And(left, right) | Self::Or(left, right) | Self::Comma(left, right) => {
                left.try_visit_mut(visitor)?;
                right.try_visit_mut(visitor)
            }
            Self::Not(inner) => inner.try_visit_mut(visitor),
            leaf => visitor(leaf),
        }
    }
}

#[derive(Clone, Debug, Default)]
pub(crate) struct Options {
    cwd: Option<std::sync::Arc<std::path::PathBuf>>,
    cwd_handle: Option<std::sync::Arc<std::fs::File>>,
    inherit_cwd: bool,
    pub max_depth: Option<usize>,
    pub min_depth: usize,
    pub depth_first: bool,
    pub xdev: bool,
    pub follow: Follow,
    pub live_checks: bool,
    /// Skip GNU's directory stats before a visit; opening the directory
    /// reports what they would.
    pub lazy_directories: bool,
    pub retain_parent: bool,
    /// Retained parents are charged to a budget, closed past it.
    pub bounded_parents: bool,
    /// Live listings keep their hidden names for
    /// [`walk::Entry::listing`].
    pub hidden_names: bool,
    pub delete: bool,
    guard: Option<CandidateGuard>,
}

impl Options {
    fn at(cwd: std::path::PathBuf) -> Self {
        Self {
            cwd: Some(std::sync::Arc::new(cwd)),
            ..Self::default()
        }
    }

    fn logical_path<'a>(&self, path: &'a Path) -> std::borrow::Cow<'a, Path> {
        match &self.cwd {
            Some(cwd) => std::borrow::Cow::Owned(cwd.join(path)),
            None => std::borrow::Cow::Borrowed(path),
        }
    }

    fn observed_path<'a>(&self, path: &'a Path) -> std::borrow::Cow<'a, Path> {
        use std::os::fd::AsRawFd;
        match &self.cwd_handle {
            Some(handle) if path.is_relative() => std::borrow::Cow::Owned(
                std::path::PathBuf::from(format!("/proc/self/fd/{}", handle.as_raw_fd()))
                    .join(path),
            ),
            _ => self.logical_path(path),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Follow {
    #[default]
    Physical,
    Roots,
    All,
}

/// Marks an `io::Error` as happening after a child was successfully
/// launched (capture, wait, or writing the captured bytes to their
/// destination), rather than as a failure to launch it. `-exec`'s result is
/// only ever false for a launch failure; anything marked here is a fatal
/// output error instead (#3).
#[derive(Debug)]
struct OutputFailure(io::Error);

impl std::fmt::Display for OutputFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

impl std::error::Error for OutputFailure {}

/// Marks a captured command's output error so a caller's own `command`
/// override is held to the same contract as the default: a failure writing
/// out already-captured bytes is fatal, never a false `-exec` result.
pub fn mark_output_failure(error: io::Error) -> io::Error {
    io::Error::other(OutputFailure(error))
}

pub(super) fn is_output_failure(error: &io::Error) -> bool {
    error
        .get_ref()
        .is_some_and(|inner| inner.downcast_ref::<OutputFailure>().is_some())
}

/// Unwraps a marked error back to its original kind and message, for
/// display; a plain error passes through unchanged.
pub(super) fn unmark_output_failure(error: io::Error) -> io::Error {
    let kind = error.kind();
    match error.into_inner() {
        Some(inner) => match inner.downcast::<OutputFailure>() {
            Ok(marked) => marked.0,
            Err(inner) => io::Error::new(kind, inner),
        },
        None => io::Error::from(kind),
    }
}

/// Fallback spill directory when a host has no temporary-directory override.
pub const DEFAULT_TEMP_DIR: &str = "/tmp";

/// Bytes charged against ARG_MAX for an environment entry, including its
/// separator, terminator and pointer slot. Counts encoded bytes, not
/// characters.
pub fn environment_entry_bytes(key: &std::ffi::OsStr, value: &std::ffi::OsStr) -> usize {
    key.as_encoded_bytes().len() + value.as_encoded_bytes().len() + 2 + std::mem::size_of::<usize>()
}

/// Process inputs captured by the host. An absent PATH skips execdir's PATH
/// check; a host should supply its real PATH, environment size and spill path.
#[derive(Clone, Debug)]
pub struct ProcessOptions {
    /// PATH used to reject relative command lookup with -execdir/-okdir.
    pub path: Option<OsString>,
    /// Current directory used by process-relative parsing.
    pub cwd: Option<std::sync::Arc<std::path::PathBuf>>,
    /// Environment strings, terminators and pointer slots charged to ARG_MAX.
    pub environment_bytes: usize,
    /// Directory for unlinked output spill files.
    pub temp_dir: std::sync::Arc<Path>,
}

impl Default for ProcessOptions {
    fn default() -> Self {
        Self {
            path: None,
            cwd: None,
            environment_bytes: 0,
            temp_dir: std::sync::Arc::from(Path::new(DEFAULT_TEMP_DIR)),
        }
    }
}

/// The host supplies process output. A failed print stops the walk and is
/// reported through `error`, like any other I/O failure.
pub trait Effects {
    /// Checked before taking the next entry. Already started commits finish.
    fn cancelled(&self) -> bool {
        false
    }

    /// Writes the path's exact bytes, followed by a newline or NUL.
    fn print(&mut self, path: &Path, nul: bool) -> io::Result<()>;
    /// Reports an I/O error. Execution continues after traversal errors.
    fn error(&mut self, error: &WalkError);
    /// Writes formatted bytes without adding a record terminator.
    fn write(&mut self, bytes: &[u8]) -> io::Result<()> {
        use std::io::Write;
        std::io::stdout().lock().write_all(bytes)
    }
    /// Flushes host output before a child inherits its descriptors.
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
    /// Writes a complete captured transaction and flushes all host buffering.
    /// Called with the run's commit gate held. Adapters forward this operation
    /// to the destination rather than recapturing it.
    fn output(&mut self, buffer: &mut OutputBuffer) -> io::Result<()> {
        struct Host<'a, E: ?Sized>(&'a mut E);
        impl<E: Effects + ?Sized> std::io::Write for Host<'_, E> {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                self.0.write(bytes)?;
                Ok(bytes.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                self.0.flush()
            }
        }
        buffer.write_to(&mut Host(self))?;
        self.flush()
    }
    /// Executes a prepared command, draining stdout through the host capture
    /// hook.
    fn command(
        &mut self,
        command: &mut std::process::Command,
        output: &mut OutputBuffer,
    ) -> io::Result<bool> {
        let success = self.capture(command, output)?;
        self.output(output).map_err(mark_output_failure)?;
        Ok(success)
    }
    /// Drains a child's stdout into the entry buffer while it runs. Stderr and
    /// stdin retain the host's normal process policy. Only the initial spawn
    /// can be a launch failure; a failure draining, waiting for, or writing
    /// the child's output is fatal and must never read as the command simply
    /// having failed (#3).
    fn capture(
        &mut self,
        command: &mut std::process::Command,
        output: &mut dyn std::io::Write,
    ) -> io::Result<bool> {
        use std::process::Stdio;
        let mut child = command
            .stdin(Stdio::inherit())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()?;
        let copied = match child.stdout.take() {
            Some(mut stdout) => io::copy(&mut stdout, output).map(|_| ()),
            None => Ok(()),
        };
        let status = child.wait().map_err(mark_output_failure)?;
        copied.map_err(mark_output_failure)?;
        Ok(status.success())
    }
    /// Commits this entry and latches cancellation. Hosts normally use the
    /// evaluator's entry adapter rather than overriding this hook.
    fn quit(&mut self) -> io::Result<()> {
        Ok(())
    }
    /// Writes an output-file record through the evaluator's entry adapter.
    fn file(&mut self, file: &action::SharedFile, bytes: &[u8]) -> io::Result<()> {
        use std::io::Write;
        let mut guard = lock(file);
        let writer = guard.as_mut().ok_or_else(|| {
            io::Error::other("output file target was not opened during preparation")
        })?;
        writer.write_all(bytes)
    }
    /// Prompts and reads one answer line. Only initial y/Y is yes in C locale.
    fn confirm(&mut self, program: &std::ffi::OsStr, path: &Path) -> io::Result<bool> {
        action::confirm(program, path)
    }
    /// Reports a parse-time warning without making execution fail.
    fn warning(&mut self, message: &str) {
        self.error(&WalkError {
            path: std::path::PathBuf::new(),
            error: io::Error::other(message.to_owned()),
        });
    }
}

/// A recognized feature that this evaluator does not implement yet.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Unsupported {
    /// The primary or leading option that cannot execute.
    pub feature: OsString,
}

impl std::fmt::Display for Unsupported {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "unsupported find feature {}",
            self.feature.to_string_lossy()
        )
    }
}

impl std::error::Error for Unsupported {}

/// Execution outcome; zero errors is success even when nothing matched.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Outcome {
    /// Traversal, metadata and output errors reported to the host.
    pub errors: u64,
}

#[derive(Debug)]
enum EvaluationError {
    Metadata(io::Error),
    Output(io::Error),
}

#[derive(Default)]
struct Control {
    cancelled: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    prune: bool,
    quit: bool,
    actions: action::State,
}

impl Plan {
    /// Parses a GNU find argument list for the current process, including `-I`.
    /// Relative lookups capture its cwd; ordinary exec inherits its cwd.
    pub fn parse(args: &[OsString], process: &ProcessOptions) -> Result<Self, ParseError> {
        Self::parse_started(args, std::time::SystemTime::now(), process)
    }

    /// Parses in the current process with a time captured by its query host.
    /// Keeps ordinary exec's inherited cwd, including for local effects.
    pub fn parse_started(
        args: &[OsString],
        started: std::time::SystemTime,
        process: &ProcessOptions,
    ) -> Result<Self, ParseError> {
        Self::parse_context(args, process.cwd.clone(), started, true, process)
    }

    /// Parses against an explicit absolute cwd and a captured query start time.
    /// Captures an open cwd capability for relative lookup and actions while
    /// retaining operand spelling. It remains valid if that directory moves.
    /// Help and unsupported expressions need no cwd descriptor.
    pub fn parse_at(
        args: &[OsString],
        cwd: &Path,
        started: std::time::SystemTime,
        process: &ProcessOptions,
    ) -> Result<Self, ParseError> {
        if !cwd.is_absolute() {
            return Err(ParseError::Feature("query cwd must be absolute".into()));
        }
        Self::parse_context(
            args,
            Some(std::sync::Arc::new(cwd.to_owned())),
            started,
            false,
            process,
        )
    }

    fn parse_context(
        args: &[OsString],
        cwd: Option<std::sync::Arc<std::path::PathBuf>>,
        started: std::time::SystemTime,
        inherit_cwd: bool,
        process: &ProcessOptions,
    ) -> Result<Self, ParseError> {
        let mut plan = parse::parse(args, cwd, started, process)?;
        if let Some(cwd) = &plan.options.cwd
            && !plan.is_information()
            && plan.unsupported().is_none()
        {
            plan.options.inherit_cwd = inherit_cwd;
            let path = if plan.options.inherit_cwd {
                Path::new(".")
            } else {
                cwd.as_path()
            };
            let handle = rustix::fs::open(
                path,
                rustix::fs::OFlags::PATH
                    | rustix::fs::OFlags::DIRECTORY
                    | rustix::fs::OFlags::CLOEXEC,
                rustix::fs::Mode::empty(),
            )
            .map_err(|error| ParseError::Feature(format!("cannot open query cwd: {error}")))?;
            plan.options.cwd_handle = Some(std::sync::Arc::new(std::fs::File::from(handle)));
        }
        plan.options.live_checks = has_actions(&plan.expression);
        plan.expression.visit(&mut |leaf| {
            plan.options.retain_parent |= matches!(leaf,
                Expression::Action(action::Action::Delete)
                | Expression::Action(action::Action::Exec(action::Exec { directory: true, .. }))
                | Expression::Test(test::Test::Link(_) | test::Test::Xtype(_))
            ) || matches!(leaf, Expression::Action(action::Action::Output(_, format)) if format.needs_directory());
        });
        Ok(plan)
    }

    /// Whether this command prints help, version or debug-option help.
    pub fn is_information(&self) -> bool {
        self.message.is_some()
    }

    /// Whether `-I` / `--no-ignore` selected the live, GNU-compatible mode.
    pub fn no_ignore(&self) -> bool {
        self.no_ignore
    }

    /// Whether parsing observed GNU's warning-producing `-perm /000` form.
    pub fn permission_warning(&self) -> bool {
        self.permission_warning
    }

    /// The first feature that parses but is not evaluated in this milestone.
    /// Check this before opening any source or producing output.
    pub fn unsupported(&self) -> Option<&std::ffi::OsStr> {
        self.unsupported.as_deref()
    }

    /// Whether evaluation can run a command or write/delete outside stdout.
    pub fn has_side_effects(&self) -> bool {
        has_actions(&self.expression)
    }

    /// Whether this plan depends on the executing process's local zone.
    /// Hosts must keep it in the client unless a remote request carries a zone.
    pub fn needs_local_time(&self) -> bool {
        let mut needed = self.local_time;
        self.expression.visit(&mut |leaf| {
            needed |= match leaf {
                // -daystart alone is positional state; only a time test that
                // captured it reads the zone.
                Expression::Test(test::Test::Time { daystart: true, .. }) => true,
                Expression::Action(action::Action::List(..)) => true,
                Expression::Action(action::Action::Output(_, format)) => format.needs_local_time(),
                _ => false,
            };
        });
        needed
    }

    /// Whether the expression includes an interactive command action.
    /// Hosts must validate prompt input before preparing any file or action.
    pub fn requires_interactive(&self) -> bool {
        let mut interactive = false;
        self.expression.visit(&mut |leaf| {
            interactive |= matches!(
                leaf,
                Expression::Action(action::Action::Exec(action::Exec { prompt: true, .. }))
            );
        });
        interactive
    }

    /// Whether evaluation spawns a child process (`-exec`, `-execdir`, `-ok`
    /// or `-okdir`). Only these actions inspect the host's child stdin;
    /// `-delete` and the file-writing actions spawn nothing and need no
    /// stdin policy.
    pub fn runs_commands(&self) -> bool {
        let mut runs = false;
        self.expression.visit(&mut |leaf| {
            runs |= matches!(leaf, Expression::Action(action::Action::Exec(_)));
        });
        runs
    }

    /// Evaluates this plan over a source configured for its traversal options.
    /// Unsupported features fail before the source is fetched. The source
    /// receives the previous entry's descent decision; `-quit` stops fetching
    /// entries immediately, including across multiple starting paths.
    pub fn run(
        &self,
        source: &mut impl EntrySource,
        effects: &mut impl Effects,
    ) -> Result<Outcome, Unsupported> {
        parallel::run(self, source, effects)
    }

    fn prepare(
        &self,
        source: &impl EntrySource,
        effects: &mut impl Effects,
        outcome: &mut Outcome,
    ) -> Result<Option<Expression>, Unsupported> {
        if let Some(feature) = &self.unsupported {
            return Err(Unsupported {
                feature: feature.clone(),
            });
        }
        for warning in &self.warnings {
            effects.warning(warning);
        }
        if let Some(message) = &self.message {
            if let Err(error) = effects.write(message.as_bytes()) {
                effects.error(&WalkError {
                    path: ".".into(),
                    error,
                });
                outcome.errors += 1;
            }
            return Ok(None);
        }
        let mut expression = self.expression.clone();
        if let Err(error) = prepare_expression(&mut expression, source.catalog(), &self.options) {
            effects.error(&WalkError {
                path: ".".into(),
                error,
            });
            outcome.errors += 1;
            return Ok(None);
        }
        Ok(Some(expression))
    }
}

// Only guards that reject before any effects may remove candidates. This is
// independent of traversal order; directories still carry descendant work.
#[derive(Clone, Debug)]
enum CandidateGuard {
    Kind(u8),
    Name(Glob),
    Or(Box<Self>, Box<Self>),
}

impl CandidateGuard {
    fn matches(&self, kind: FileKind, name: &[u8]) -> bool {
        match self {
            Self::Kind(mask) => mask & (1 << kind as u8) != 0,
            Self::Name(pattern) => pattern.matches(name),
            Self::Or(left, right) => left.matches(kind, name) || right.matches(kind, name),
        }
    }
}

/// A `-name`, `-path` or `-lname` pattern: `fnmatch` with flags zero, or
/// ASCII case folding for the `-i` forms.
fn glob(pattern: &[u8], fold: bool) -> Glob {
    // GNU reads a malformed bracket as a literal `[` and an unknown class as
    // matching nothing, so the find dialect has no compile errors.
    #[allow(clippy::expect_used)]
    Glob::new(pattern, ferret_glob::Dialect::Find { fold }).expect("find globs always compile")
}

fn leading_guard(expression: &Expression) -> Option<CandidateGuard> {
    match expression {
        Expression::Type(kinds) => Some(CandidateGuard::Kind(
            kinds.iter().fold(0, |mask, kind| mask | 1 << *kind as u8),
        )),
        Expression::Name(pattern) => Some(CandidateGuard::Name(pattern.clone())),
        Expression::And(left, _) => leading_guard(left),
        Expression::Or(left, right) => Some(CandidateGuard::Or(
            Box::new(leading_guard(left)?),
            Box::new(leading_guard(right)?),
        )),
        Expression::Not(inner) => match leading_guard(inner)? {
            CandidateGuard::Kind(mask) if matches!(&**inner, Expression::Type(_)) => {
                Some(CandidateGuard::Kind(0x7f ^ mask))
            }
            _ => None,
        },
        _ => None,
    }
}

fn has_actions(expression: &Expression) -> bool {
    let mut found = false;
    expression.visit(&mut |leaf| found |= effectful(leaf));
    found
}

fn effectful(leaf: &Expression) -> bool {
    matches!(
        leaf,
        Expression::Action(
            action::Action::Exec(_)
                | action::Action::Delete
                | action::Action::Output(action::Target::File(..), _)
                | action::Action::List(action::Target::File(..), _)
        )
    )
}

/// Actions can change later starts; quit must precede a later missing start.
fn sequential_starts(expression: &Expression) -> bool {
    let mut sequential = false;
    expression.visit(&mut |leaf| sequential |= effectful(leaf) || matches!(leaf, Expression::Quit));
    sequential
}

/// One ordered pass over the expression, left to right, that does the two
/// things parsing could not: observe `-newer`-style references against the
/// live catalog, and open (truncating) each `-fprint`/`-fprintf` output
/// file. Both must happen in the expression's written order - `-newer ref
/// -fprint ref` must read `ref`'s mtime before `-fprint ref` truncates it,
/// and `-fprint ref -newer ref` must truncate first (#6) - so one function
/// does both rather than two passes racing on order.
fn prepare_expression(
    expression: &mut Expression,
    catalog: Option<&ferret_catalog::Tree>,
    options: &Options,
) -> io::Result<()> {
    expression.try_visit_mut(&mut |leaf| match leaf {
        Expression::Test(test) => test.resolve_reference(catalog, options),
        Expression::Action(action::Action::Output(target, _) | action::Action::List(target, _)) => {
            target.open(options)
        }
        _ => Ok(()),
    })
}

fn evaluate(
    expression: &Expression,
    entry: &Entry,
    effects: &mut impl Effects,
    control: &mut Control,
) -> Result<bool, EvaluationError> {
    use std::os::unix::ffi::OsStrExt;
    if control.quit
        || control
            .cancelled
            .as_ref()
            .is_some_and(|quit| quit.load(std::sync::atomic::Ordering::Acquire))
    {
        return Ok(false);
    }
    Ok(match expression {
        Expression::And(left, right) => {
            evaluate(left, entry, effects, control)? && evaluate(right, entry, effects, control)?
        }
        Expression::Or(left, right) => {
            evaluate(left, entry, effects, control)? || evaluate(right, entry, effects, control)?
        }
        Expression::Comma(left, right) => {
            evaluate(left, entry, effects, control)?;
            evaluate(right, entry, effects, control)?
        }
        Expression::Not(inner) => !evaluate(inner, entry, effects, control)?,
        Expression::Name(pattern) => pattern.matches(entry.name()),
        Expression::Path(pattern) => pattern.matches(entry.path().as_os_str().as_bytes()),
        Expression::Type(kinds) => {
            kinds.contains(&entry.kind().map_err(EvaluationError::Metadata)?)
        }
        Expression::Constant(value) => *value,
        Expression::Print(nul) => {
            effects
                .print(entry.path(), *nul)
                .map_err(EvaluationError::Output)?;
            true
        }
        Expression::Prune => {
            // GNU needs the stat of anything but a directory here: a file an
            // earlier -exec removed makes `-prune` report it and exit 1.
            if entry.catalog().is_none() && !matches!(entry.kind(), Ok(FileKind::Directory)) {
                entry.metadata().map_err(EvaluationError::Metadata)?;
            }
            control.prune = true;
            true
        }
        Expression::Action(action) => {
            action::evaluate(action, entry, effects, &mut control.actions)?
        }
        Expression::Quit => {
            control.quit = true;
            effects.quit().map_err(EvaluationError::Output)?;
            true
        }
        Expression::Test(test) => test.evaluate(entry).map_err(EvaluationError::Metadata)?,
    })
}

#[cfg(test)]
mod tests;

#[cfg(test)]
#[path = "../../../../tests/support/gnu_find.rs"]
mod gnu;

#[cfg(test)]
pub(crate) use tests::process_options;
