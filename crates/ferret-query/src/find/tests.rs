//! Real temp trees drive the parser, evaluator and traversal together. The
//! ignored oracle suite is clean-room: only the pinned binary is consulted.

// Helpers build real fixtures; a setup failure should panic with its location.

use std::ffi::{OsStr, OsString};
use std::fs;
use std::io;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::Command;

use super::*;

mod expressions;
mod timezones;

struct Tree(PathBuf);

impl Tree {
    fn new(name: &str) -> Self {
        let path = std::env::temp_dir().join(format!("ferret-find-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(path.join("dir/sub")).unwrap();
        fs::create_dir(path.join("empty")).unwrap();
        for name in [
            "a.c",
            "b.txt",
            ".hidden",
            "ABC",
            "a1",
            "[",
            "dir/file",
            "dir/sub/deep.c",
            "back\\slash",
        ] {
            fs::write(path.join(name), b"").unwrap();
        }
        fs::write(path.join(OsStr::from_bytes(b"nonutf8-\xff")), b"").unwrap();
        symlink("dir", path.join("link")).unwrap();
        symlink("missing", path.join("broken")).unwrap();
        Self(path)
    }

    fn args(&self, expression: &[&str]) -> Vec<OsString> {
        [OsString::from("-I"), self.0.as_os_str().to_owned()]
            .into_iter()
            .chain(expression.iter().map(OsString::from))
            .collect()
    }

    fn run(&self, expression: &[&str]) -> (Outcome, Output) {
        run(&self.args(expression))
    }
}

impl Drop for Tree {
    fn drop(&mut self) {
        let _ = fs::set_permissions(self.0.join("denied"), fs::Permissions::from_mode(0o700));
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[derive(Default)]
struct Output {
    bytes: Vec<u8>,
    errors: Vec<PathBuf>,
}

impl Effects for Output {
    fn print(&mut self, path: &Path, nul: bool) -> io::Result<()> {
        self.bytes.extend_from_slice(path.as_os_str().as_bytes());
        self.bytes.push(if nul { 0 } else { b'\n' });
        Ok(())
    }

    fn write(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.bytes.extend_from_slice(bytes);
        Ok(())
    }

    fn command(
        &mut self,
        command: &mut Command,
        _output: &mut crate::find::OutputBuffer,
    ) -> io::Result<bool> {
        let mut bytes = Vec::new();
        let result = self.capture(command, &mut bytes)?;
        self.write(&bytes)?;
        Ok(result)
    }
    fn capture(&mut self, command: &mut Command, sink: &mut dyn io::Write) -> io::Result<bool> {
        let output = command.output()?;
        sink.write_all(&output.stdout)?;
        if !output.stderr.is_empty() {
            self.errors.push(PathBuf::from("child stderr"));
        }
        Ok(output.status.success())
    }

    fn error(&mut self, error: &WalkError) {
        self.errors.push(error.path.clone());
    }
}

fn run(args: &[OsString]) -> (Outcome, Output) {
    run_at(args, std::time::SystemTime::now())
}

fn run_at(args: &[OsString], started: std::time::SystemTime) -> (Outcome, Output) {
    let plan = Plan::parse_started(args, started, &crate::find::process_options()).unwrap();
    assert!(plan.unsupported().is_none());
    let mut output = Output::default();
    let outcome = plan.run(&mut plan.live_source(), &mut output).unwrap();
    (outcome, output)
}

#[derive(Clone, Default)]
struct ParallelOutput(std::sync::Arc<std::sync::Mutex<Output>>);
impl Effects for ParallelOutput {
    fn print(&mut self, path: &Path, nul: bool) -> io::Result<()> {
        self.0.lock().unwrap().print(path, nul)
    }
    fn write(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.0.lock().unwrap().write(bytes)
    }
    fn error(&mut self, error: &WalkError) {
        self.0.lock().unwrap().error(error);
    }
}

fn run_parallel(args: &[OsString], started: std::time::SystemTime) -> (Outcome, ParallelOutput) {
    let plan = Plan::parse_started(args, started, &crate::find::process_options()).unwrap();
    let output = ParallelOutput::default();
    let outcome = plan
        .run_parallel(plan.live_source(), output.clone(), 16)
        .unwrap();
    (outcome, output)
}

fn records(bytes: &[u8], delimiter: u8) -> Vec<Vec<u8>> {
    let mut records: Vec<_> = bytes
        .split(|&b| b == delimiter)
        .map(<[u8]>::to_vec)
        .collect();
    if records.last().is_some_and(Vec::is_empty) {
        records.pop();
    }
    records.sort();
    records
}

fn paths(tree: &Tree, names: &[&str]) -> Vec<Vec<u8>> {
    let mut result: Vec<_> = names
        .iter()
        .map(|name| {
            if name.is_empty() {
                tree.0.clone()
            } else {
                tree.0.join(name)
            }
            .as_os_str()
            .as_bytes()
            .to_vec()
        })
        .collect();
    result.sort();
    result
}

#[test]
fn implicit_print_wraps_or_but_explicit_print_belongs_to_its_branch() {
    let tree = Tree::new("print");
    let (_, implicit) = tree.run(&["-name", "*.c", "-o", "-name", "*.txt"]);
    assert_eq!(
        records(&implicit.bytes, b'\n'),
        paths(&tree, &["a.c", "b.txt", "dir/sub/deep.c"])
    );
    let (_, explicit) = tree.run(&["-name", "*.c", "-o", "-name", "*.txt", "-print"]);
    assert_eq!(records(&explicit.bytes, b'\n'), paths(&tree, &["b.txt"]));
    let (_, prune) = tree.run(&["-prune"]);
    assert_eq!(records(&prune.bytes, b'\n'), paths(&tree, &[""]));
}

#[test]
fn operators_obey_precedence_short_circuit_and_comma_sequence() {
    let tree = Tree::new("operators");
    let cases: &[(&[&str], &[&str])] = &[
        (
            &["-name", "a.c", "-o", "-name", "b.txt", "-a", "-false"],
            &["a.c"],
        ),
        (
            &[
                "(", "-name", "a.c", "-or", "-name", "b.txt", ")", "-and", "!", "-false",
            ],
            &["a.c", "b.txt"],
        ),
        (&["-true", "-o", "-print"], &[]),
        (&["-false", "-a", "-print"], &[]),
        (&["-maxdepth", "0", "-false", ",", "-print"], &[""]),
        (&["-not", "-true"], &[]),
    ];
    for (expression, expected) in cases {
        let (outcome, output) = tree.run(expression);
        assert_eq!(outcome.errors, 0);
        assert_eq!(
            records(&output.bytes, b'\n'),
            paths(&tree, expected),
            "{expression:?}"
        );
    }
}

#[test]
fn depth_limits_prune_and_quit_drive_the_real_walk() {
    let tree = Tree::new("control");
    let (_, output) = tree.run(&["-maxdepth", "1", "-mindepth", "1", "-type", "d"]);
    assert_eq!(
        records(&output.bytes, b'\n'),
        paths(&tree, &["dir", "empty"])
    );
    let (_, output) = tree.run(&["-name", "dir", "-prune", "-o", "-name", "*.c", "-print"]);
    assert_eq!(records(&output.bytes, b'\n'), paths(&tree, &["a.c"]));
    let (_, output) = tree.run(&["-name", "dir", "-prune"]);
    assert_eq!(records(&output.bytes, b'\n'), paths(&tree, &["dir"]));
    let (_, output) = tree.run(&["-depth", "-print", "-prune"]);
    assert!(
        records(&output.bytes, b'\n').contains(
            &tree
                .0
                .join("dir/sub/deep.c")
                .as_os_str()
                .as_bytes()
                .to_vec()
        )
    );
    assert!(
        output
            .bytes
            .ends_with(&[tree.0.as_os_str().as_bytes(), b"\n"].concat())
    );
    let (_, output) = tree.run(&["-print", "-quit", "-print"]);
    assert_eq!(records(&output.bytes, b'\n'), paths(&tree, &[""]));
    let (_, output) = tree.run(&["-quit"]);
    assert!(output.bytes.is_empty());
}

#[test]
fn live_walk_cancels_within_one_directory_check_interval() {
    // Pin the bug where cancellation could not be observed until readdir had
    // populated the entire directory's child stack.
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    let tree = Tree::new("cancel-walk");
    for index in 0..(walk::CANCELLATION_INTERVAL * 8) {
        fs::write(tree.0.join(format!("entry-{index:04}")), []).unwrap();
    }
    let mut source = LiveWalk::new(vec![tree.0.clone()], Options::default());
    assert_eq!(source.next(true).unwrap().unwrap().path(), tree.0.as_path());

    const CANCEL_AFTER: usize = 1_000;
    let cancel = AtomicBool::new(false);
    let mut checked_entries = 0;
    let checked = std::cell::RefCell::new(&mut checked_entries);
    let cancelled = || {
        let mut checked_entries = checked.borrow_mut();
        **checked_entries += walk::CANCELLATION_INTERVAL;
        if **checked_entries >= CANCEL_AFTER {
            cancel.store(true, Ordering::Relaxed);
        }
        cancel.load(Ordering::Relaxed)
    };
    let next = source.next_with_cancel(true, &mut || Ok(()), &cancelled);

    assert!(cancel.load(Ordering::Relaxed));
    assert!(
        next.is_none(),
        "the walk yielded a child after cancellation"
    );
    assert!(checked_entries >= CANCEL_AFTER);
    assert!(checked_entries < CANCEL_AFTER + walk::CANCELLATION_INTERVAL);

    struct CancelOutput {
        output: Output,
        checks: AtomicUsize,
    }
    impl Effects for CancelOutput {
        fn cancelled(&self) -> bool {
            self.checks.fetch_add(1, Ordering::Relaxed) >= 2
        }
        fn print(&mut self, path: &Path, nul: bool) -> io::Result<()> {
            self.output.print(path, nul)
        }
        fn write(&mut self, bytes: &[u8]) -> io::Result<()> {
            self.output.write(bytes)
        }
        fn error(&mut self, error: &WalkError) {
            self.output.error(error);
        }
        fn command(
            &mut self,
            command: &mut Command,
            _output: &mut crate::find::OutputBuffer,
        ) -> io::Result<bool> {
            self.output.command(command, _output)
        }
    }

    let plan = Plan::parse(
        &[
            "-I".into(),
            tree.0.as_os_str().to_owned(),
            "-print".into(),
            "-exec".into(),
            "true".into(),
            "{}".into(),
            ";".into(),
        ],
        &crate::find::process_options(),
    )
    .unwrap();
    let mut output = CancelOutput {
        output: Output::default(),
        checks: AtomicUsize::new(0),
    };
    let outcome = plan.run(&mut plan.live_source(), &mut output).unwrap();

    assert_eq!(outcome.errors, 0);
    assert_eq!(output.checks.load(Ordering::Relaxed), 3);
    assert_eq!(
        output.output.bytes,
        [tree.0.as_os_str().as_bytes(), b"\n"].concat()
    );
    assert!(output.output.errors.is_empty());
}

#[test]
fn name_and_path_globs_use_find_semantics_including_c_classes() {
    let tree = Tree::new("glob");
    let cases: &[(&[&str], &[&str])] = &[
        (&["-name", "*.c"], &["a.c", "dir/sub/deep.c"]),
        (&["-iname", "abc"], &["ABC"]),
        (&["-name", ".*"], &[".hidden"]),
        (&["-name", "[[:upper:]][[:upper:]][[:upper:]]"], &["ABC"]),
        (&["-iname", "[!a]*", "-name", "ABC"], &[]),
        (&["-name", "[a-z][[:digit:]]"], &["a1"]),
        (&["-name", "[^a]1"], &[]),
        (&["-name", "["], &["["]),
        (&["-name", "\\.*"], &[".hidden"]),
        (&["-name", "back\\\\slash"], &["back\\slash"]),
        (&["-path", "*dir*deep.c"], &["dir/sub/deep.c"]),
        (&["-ipath", "*abc"], &["ABC"]),
        (&["-wholename", "*dir/file"], &["dir/file"]),
        (&["-iwholename", "*DIR/FILE"], &["dir/file"]),
    ];
    for (expression, expected) in cases {
        let (_, output) = tree.run(expression);
        assert_eq!(
            records(&output.bytes, b'\n'),
            paths(&tree, expected),
            "{expression:?}"
        );
    }
    let (_, wildcard) = tree.run(&["-name", "*"]);
    assert!(
        records(&wildcard.bytes, b'\n')
            .contains(&tree.0.join(".hidden").as_os_str().as_bytes().to_vec())
    );
    assert!(
        records(&wildcard.bytes, b'\n').contains(
            &tree
                .0
                .join(OsStr::from_bytes(b"nonutf8-\xff"))
                .as_os_str()
                .as_bytes()
                .to_vec()
        )
    );
}

#[test]
fn type_lists_do_not_follow_links_and_print0_preserves_filename_bytes() {
    let tree = Tree::new("types");
    let (_, output) = tree.run(&["-type", "l"]);
    assert_eq!(
        records(&output.bytes, b'\n'),
        paths(&tree, &["link", "broken"])
    );
    let (_, output) = tree.run(&["-type", "d,l"]);
    assert_eq!(
        records(&output.bytes, b'\n'),
        paths(&tree, &["", "dir", "dir/sub", "empty", "link", "broken"])
    );
    fs::write(tree.0.join("line\nbreak"), b"").unwrap();
    let (_, output) = tree.run(&["-name", "line*", "-print0"]);
    assert_eq!(records(&output.bytes, 0), paths(&tree, &["line\nbreak"]));
}

#[test]
fn start_path_spelling_is_retained_for_children_and_root_names() {
    let tree = Tree::new("spelling");
    for suffix in ["/", "///", "/.", "/dir/.."] {
        let start = OsString::from_vec([tree.0.as_os_str().as_bytes(), suffix.as_bytes()].concat());
        let (_, output) = run(&["-I".into(), start.clone(), "-maxdepth".into(), "1".into()]);
        let expected = [
            start.as_bytes(),
            if suffix.ends_with('/') { b"" } else { b"/" },
            b"a.c\n",
        ]
        .concat();
        assert!(
            output
                .bytes
                .windows(expected.len())
                .any(|window| window == expected),
            "{suffix}"
        );
        assert!(
            output
                .bytes
                .starts_with(&[start.as_bytes(), b"\n"].concat())
        );
    }
    let (_, output) = run(&[
        "-I".into(),
        tree.0.join("link/").into_os_string(),
        "-maxdepth".into(),
        "0".into(),
        "-type".into(),
        "d".into(),
    ]);
    assert!(
        !output.bytes.is_empty(),
        "the kernel follows a trailing-slash root link"
    );
}

#[test]
fn errors_continue_across_starts_and_missing_matches_succeed() {
    let tree = Tree::new("errors");
    let (outcome, output) = run(&[
        "-I".into(),
        tree.0.join("missing").into_os_string(),
        tree.0.clone().into_os_string(),
        "-maxdepth".into(),
        "0".into(),
    ]);
    assert_eq!(outcome.errors, 1);
    assert_eq!(output.errors, [tree.0.join("missing")]);
    assert_eq!(records(&output.bytes, b'\n'), paths(&tree, &[""]));
    let (outcome, output) = tree.run(&["-false"]);
    assert_eq!(outcome.errors, 0);
    assert!(output.bytes.is_empty());
    fs::create_dir(tree.0.join("denied")).unwrap();
    fs::set_permissions(tree.0.join("denied"), fs::Permissions::from_mode(0o000)).unwrap();
    let (outcome, output) = tree.run(&[]);
    assert_eq!(outcome.errors, 1);
    assert_eq!(output.errors, [tree.0.join("denied")]);
    assert!(
        records(&output.bytes, b'\n')
            .contains(&tree.0.join("denied").as_os_str().as_bytes().to_vec())
    );
    let (outcome, _) = tree.run(&["-maxdepth", "1"]);
    assert_eq!(outcome.errors, 0, "a depth limit avoids the denied listing");
}

#[test]
fn a_directory_removed_after_its_visit_faults_without_losing_siblings() {
    let tree = Tree::new("vanish");
    // Printing is captured now; mutate through a real synchronous command
    // after observing the directory, before attempting its descent.
    let plan = Plan::parse(
        &tree.args(&[
            "-exec",
            "sh",
            "-c",
            "case \"$1\" in */dir) rm -rf \"$1\";; esac",
            "sh",
            "{}",
            ";",
            "-print",
        ]),
        &crate::find::process_options(),
    )
    .unwrap();
    let mut output = Output::default();
    let outcome = plan.run(&mut plan.live_source(), &mut output).unwrap();
    assert_eq!(outcome.errors, 1);
    assert_eq!(output.errors, [tree.0.join("dir")]);
    assert!(
        records(&output.bytes, b'\n').contains(&tree.0.join("a.c").as_os_str().as_bytes().to_vec())
    );
}

#[test]
fn directories_removed_by_exec_rm_rf_mid_walk_match_observed_gnu() {
    // Regression guard for the reused path buffer: a listed child whose
    // directory vanished is reported once, post-order still yields the names
    // already listed, and nothing is printed twice. Expectations are GNU
    // 4.11.0's observed output on the same shapes.
    let tree = Tree::new("rmrf");
    let (outcome, output) = tree.run(&["-name", "dir", "-exec", "rm", "-rf", "{}", ";"]);
    assert_eq!(outcome.errors, 1);
    assert_eq!(output.errors, [tree.0.join("dir")]);
    assert!(output.bytes.is_empty());
    assert!(!tree.0.join("dir").exists());

    let tree = Tree::new("rmrf-depth");
    let (outcome, output) = tree.run(&["-depth", "-name", "dir", "-exec", "rm", "-rf", "{}", ";"]);
    assert_eq!(outcome.errors, 0);
    assert!(output.errors.is_empty());
    assert!(!tree.0.join("dir").exists());

    let tree = Tree::new("rmrf-ancestor");
    let dir = tree.0.join("dir");
    let dir = dir.to_str().unwrap();
    let (outcome, output) = tree.run(&[
        "-depth", "-name", "deep.c", "-exec", "rm", "-rf", dir, ";", "-o", "-path", "*/dir*",
        "-print",
    ]);
    assert_eq!(outcome.errors, 0);
    assert!(output.errors.is_empty());
    assert_eq!(
        records(&output.bytes, b'\n'),
        paths(&tree, &["dir", "dir/file", "dir/sub"])
    );
}

#[test]
fn a_chain_past_path_max_spells_every_level_and_the_walk_continues() {
    // Regression guard for the reused path buffer: each level is the
    // exact join of its parent and the overlong directory is reported once.
    // GNU walks past PATH_MAX; the live walk opens and lstats by path, so it
    // stops at the first open that fails with ENAMETOOLONG.
    let tree = Tree::new("pathmax");
    let component = "d".repeat(200);
    fs::create_dir(tree.0.join("chain")).unwrap();
    let status = Command::new("sh")
        .current_dir(tree.0.join("chain"))
        .args([
            "-c",
            &format!("for i in $(seq 25); do mkdir {component} && cd {component} || exit 1; done"),
        ])
        .status()
        .unwrap();
    assert!(status.success());
    let mut level = tree.0.join("chain");
    let mut levels = vec![level.as_os_str().as_bytes().to_vec()];
    for _ in 0..25 {
        level.push(&component);
        levels.push(level.as_os_str().as_bytes().to_vec());
    }

    let (outcome, output) = tree.run(&[]);
    let all = records(&output.bytes, b'\n');
    let printed: Vec<_> = all
        .iter()
        .filter(|record| record.starts_with(&levels[0]))
        .cloned()
        .collect();
    assert!(printed.len() > 10 && printed.len() < levels.len());
    assert_eq!(printed, levels[..printed.len()]);
    assert_eq!(outcome.errors, 1);
    assert_eq!(
        output.errors,
        [PathBuf::from(OsString::from_vec(
            printed[printed.len() - 1].clone()
        ))]
    );
    for name in ["a.c", "dir/sub/deep.c", "empty"] {
        assert!(all.contains(&tree.0.join(name).as_os_str().as_bytes().to_vec()));
    }
}

#[test]
fn metadata_observations_and_failures_are_cached_and_name_tests_are_lazy() {
    let tree = Tree::new("stat");
    let plan = Plan::parse(
        &tree.args(&["-name", "a.c"]),
        &crate::find::process_options(),
    )
    .unwrap();
    let mut source = plan.live_source();
    while let Some(item) = source.next(true) {
        let entry = item.unwrap();
        if entry.path() == tree.0.join("a.c") {
            fs::remove_file(entry.path()).unwrap();
            assert!(
                evaluate(
                    &plan.expression,
                    entry,
                    &mut Output::default(),
                    &mut Control::default()
                )
                .unwrap()
            );
            assert!(
                entry.metadata().is_err(),
                "neither source nor name predicate cached stat"
            );
        }
        if entry.path() == tree.0.join("b.txt") {
            let size = entry.metadata().unwrap().size();
            fs::remove_file(entry.path()).unwrap();
            assert_eq!(entry.metadata().unwrap().size(), size);
        }
    }
    let entry = Entry::new(tree.0.join("missing"), 1, FileKind::File);
    assert!(entry.metadata().is_err());
    fs::write(entry.path(), b"later").unwrap();
    assert!(entry.metadata().is_err());
}

#[test]
fn parser_rejects_a_combinator_chain_deep_enough_to_overflow_the_stack() {
    // #11: evaluate(), visit() and friends recurse once per AST level, and
    // a long implicit-`-a` chain builds one level per joined primary. 50,000
    // `-true`s reliably aborted with a stack overflow before this fix,
    // because nothing stopped the chain from growing past what a recursive
    // evaluation pass can walk. The parser now refuses past a limit far
    // below any observed crash and far above any real command line,
    // turning the abort into an ordinary parse error.
    let mut args: Vec<OsString> = vec!["-I".into(), ".".into()];
    args.extend(std::iter::repeat_n(OsString::from("-true"), 50_000));
    assert!(Plan::parse(&args, &crate::find::process_options()).is_err());

    // A chain well under the limit still parses and evaluates normally.
    let mut args: Vec<OsString> = vec!["-I".into(), ".".into()];
    args.extend(std::iter::repeat_n(OsString::from("-true"), 100));
    args.push("-print".into());
    Plan::parse(&args, &crate::find::process_options()).unwrap();
}

#[test]
fn parser_rejects_bad_syntax_and_retains_every_unsupported_operand() {
    let warning = Plan::parse(
        &["-I", ".", "-perm", "/000"].map(OsString::from),
        &crate::find::process_options(),
    )
    .unwrap();
    assert!(warning.permission_warning());
    let quiet = Plan::parse(
        &["-I", ".", "-perm", "-000"].map(OsString::from),
        &crate::find::process_options(),
    )
    .unwrap();
    assert!(!quiet.permission_warning());
    let invalid: &[&[&str]] = &[
        &["-unknown"],
        &["-name"],
        &["-type", "q"],
        &["-type", "f,"],
        &["-type", "ff"],
        &["-type", "f,f"],
        &["-type", "D"],
        &["-maxdepth", "2147483648"],
        &["-perm", "u+ug"],
        &["-regextype", "help"],
        &["-type", ""],
        &["-perm", "+066"],
        &["-perm", "888"],
        &["-maxdepth", "+1"],
        &["-maxdepth", "-1"],
        &["-maxdepth", "1.0"],
        &["(", ")"],
        &["("],
        &["-true", ")"],
        &["-true", "-o"],
        &["!"],
        &["-a", "-true"],
        &["-name", "x", "path"],
        &["-size", "1T"],
        &["-mtime", "1h"],
        &["-mtime", ""],
        &["-user", "ferret-user-that-does-not-exist"],
        &["-group", "ferret-group-that-does-not-exist"],
        &["-newermt", "not-a-date"],
        &["-exec", "echo", "{}"],
        &["-exec", "echo", "{}", "suffix", "+"],
        &["-exec", "echo", "{}", "{}", "+"],
        &["-O"],
        &["-D"],
        &["-newerXY", "ref"],
        &["-D", ","],
        &["-D", ",,"],
    ];
    for args in invalid {
        assert!(
            Plan::parse(
                &args.iter().map(OsString::from).collect::<Vec<_>>(),
                &crate::find::process_options()
            )
            .is_err(),
            "{args:?}"
        );
    }
    let cases: &[&[&str]] = &[];
    for args in cases {
        let plan = Plan::parse(
            &args.iter().map(OsString::from).collect::<Vec<_>>(),
            &crate::find::process_options(),
        )
        .unwrap();
        assert!(plan.unsupported().is_some(), "{args:?}");
    }
    // GNU skips an empty -D flag without a warning.
    for value in ["exec,", ",stat", "exec,,stat"] {
        let plan = Plan::parse(
            &["-D", value, "."].map(OsString::from),
            &crate::find::process_options(),
        )
        .unwrap();
        assert!(plan.warnings.is_empty(), "{value} {:?}", plan.warnings);
    }
    let plan = Plan::parse(
        &["-L", "-I", "-O3", "-P", "a", "b", "-type", "f"].map(OsString::from),
        &crate::find::process_options(),
    )
    .unwrap();
    assert!(plan.no_ignore());
    assert!(plan.unsupported().is_none());
    assert_eq!(plan.paths, [PathBuf::from("a"), PathBuf::from("b")]);
}

fn timed_corpus() -> (Tree, u64) {
    let tree = Tree::new("oracle");
    let reference = tree.0.join("reference");
    fs::write(&reference, b"ref").unwrap();
    // ctime cannot be assigned. Anchor both clocks just after this fixture's
    // real creation, keeping its immutable ctime/atime rows meaningful too.
    let now = fs::metadata(&reference).unwrap().ctime() as u64 + 1;
    let epoch = std::time::UNIX_EPOCH;
    let seconds = std::time::Duration::from_secs;
    fs::File::open(reference)
        .unwrap()
        .set_times(fs::FileTimes::new().set_modified(epoch + seconds(now - 86400)))
        .unwrap();
    for (name, stamp) in [
        ("clock-zero", now),
        ("clock-twenty-seconds", now - 20),
        ("clock-two-minutes", now - 120),
        ("clock-day-and-half", now - 129610),
        ("clock-noon", now / 86400 * 86400 + 43200),
        ("clock-future", now + 86400),
    ] {
        fs::File::create(tree.0.join(name))
            .unwrap()
            .set_times(
                fs::FileTimes::new()
                    .set_modified(epoch + seconds(stamp))
                    .set_accessed(epoch + seconds(now - 20)),
            )
            .unwrap();
    }
    fs::create_dir(tree.0.join("denied")).unwrap();
    fs::set_permissions(tree.0.join("denied"), fs::Permissions::from_mode(0o000)).unwrap();
    (tree, now)
}

fn time_row(template: &[&str]) -> bool {
    template.iter().any(|arg| {
        arg.starts_with("-newer")
            || matches!(
                *arg,
                "-mtime"
                    | "-atime"
                    | "-ctime"
                    | "-mmin"
                    | "-amin"
                    | "-cmin"
                    | "-anewer"
                    | "-cnewer"
                    | "-used"
            )
    })
}

fn assert_time_row_coverage(template: &[&str], bytes: &[u8]) {
    // These deliberately impossible buckets are negative controls, not
    // positive time coverage: -used rounds a nonnegative age up to at least 1.
    if template == ["-mtime", "18446744073709551616"] || template == ["-used", "0"] {
        assert!(bytes.is_empty(), "negative time control {template:?}");
        return;
    }
    if time_row(template) {
        assert!(
            records(bytes, b'\n').iter().any(|line| {
                fs::symlink_metadata(Path::new(OsStr::from_bytes(line)))
                    .is_ok_and(|stat| stat.is_file())
            }),
            "time row has no regular-file match: {template:?}"
        );
    }
}

#[test]
fn corpus_time_rows_have_regular_file_matches() {
    if timezones::in_zones(&["UTC"]).is_none() {
        return;
    }
    let (tree, now) = timed_corpus();
    let started = std::time::UNIX_EPOCH + std::time::Duration::from_secs(now);
    for template in expressions::EXPRESSIONS {
        if !time_row(template) {
            continue;
        }
        let args: Vec<_> = tree
            .args(template)
            .into_iter()
            .map(|arg| {
                if arg == "@REFERENCE@" {
                    tree.0.join("reference").into_os_string()
                } else {
                    arg
                }
            })
            .collect();
        let (_, output) = run_at(&args, started);
        assert_time_row_coverage(template, &output.bytes);
        let oracle = gnu::output(timezones::oracle_at(now).arg(&tree.0).args(&args[2..]));
        assert_time_row_coverage(template, &oracle.stdout);
        assert_eq!(
            records(&output.bytes, b'\n'),
            records(&oracle.stdout, b'\n'),
            "{template:?}"
        );
    }
}

#[test]
#[ignore = "extended gate; run in release"]
fn differential_against_pinned_gnu() {
    // Preserve the original UTC corpus independently of the host's zone.
    if std::env::var_os("TZ").as_deref() != Some(OsStr::new("UTC")) {
        let status = Command::new(std::env::current_exe().unwrap())
            .args([
                "find::tests::differential_against_pinned_gnu",
                "--exact",
                "--ignored",
                "--nocapture",
            ])
            .env("TZ", "UTC")
            .status()
            .unwrap();
        assert!(status.success());
        return;
    }
    super::action::tests::differential();
    timezones::differential();
    let (tree, now) = timed_corpus();
    let started = std::time::UNIX_EPOCH + std::time::Duration::from_secs(now);
    for template in expressions::EXPRESSIONS {
        let expression = template
            .iter()
            .map(|arg| {
                if *arg == "@REFERENCE@" {
                    tree.0.join("reference").into_os_string()
                } else {
                    OsString::from(arg)
                }
            })
            .collect::<Vec<_>>();
        // Quit can legally defer the denied branch. Keep its differential
        // fixture free of order-dependent errors; error cases still use 000.
        let quitting = template.contains(&"-quit");
        fs::set_permissions(
            tree.0.join("denied"),
            fs::Permissions::from_mode(if quitting { 0o700 } else { 0o000 }),
        )
        .unwrap();
        let gnu = gnu::output(
            timezones::oracle_at(now)
                .arg(&tree.0)
                .args(&expression)
                .env("LC_ALL", "C")
                .env("TZ", "UTC"),
        );
        let args: Vec<_> = [OsString::from("-I"), tree.0.clone().into_os_string()]
            .into_iter()
            .chain(expression.iter().cloned())
            .collect();
        let (outcome, output) = run_parallel(&args, started);
        let output = output.0.lock().unwrap();
        assert_time_row_coverage(template, &gnu.stdout);
        assert_time_row_coverage(template, &output.bytes);
        let delimiter = if expression.iter().any(|arg| arg == "-print0") {
            0
        } else {
            b'\n'
        };
        assert_eq!(
            i32::from(outcome.errors != 0),
            gnu.status.code().unwrap(),
            "status {expression:?}"
        );
        if quitting {
            let all: Vec<_> = expression.iter().filter(|arg| *arg != "-quit").collect();
            let all = gnu::output(timezones::oracle_at(now).arg(&tree.0).args(all));
            let candidates = records(&all.stdout, delimiter);
            for record in records(&output.bytes, delimiter) {
                assert!(candidates.contains(&record));
            }
        } else {
            assert_eq!(
                records(&output.bytes, delimiter),
                records(&gnu.stdout, delimiter),
                "stdout {expression:?}"
            );
        }
        assert_eq!(
            output.errors.is_empty(),
            gnu.stderr.is_empty(),
            "stderr {expression:?}"
        );
    }
}

#[test]
fn c_locale_case_folding_distinguishes_ranges_classes_and_collating_symbols() {
    let tree = Tree::new("classes");
    for name in ["a", "A", "b", "B", "Z", "z", "_", "[[:bogus:]]"] {
        fs::write(tree.0.join(name), b"").unwrap();
    }
    let cases: &[(&[&str], &[&str])] = &[
        (&["-iname", "[[:upper:]]"], &["A", "B", "Z"]),
        (&["-iname", "[[:lower:]]"], &["a", "b", "z"]),
        (&["-iname", "[A-z]"], &["a", "A", "b", "B", "Z", "z"]),
        (&["-iname", "[Z-a]"], &[]),
        (&["-iname", "[[=a=]]"], &["a"]),
        (&["-iname", "[[.a.]]"], &["a"]),
        (&["-iname", "[[.a.]-[.b.]]"], &["a", "A", "b", "B"]),
        (&["-name", "[[.ab.]]"], &[]),
        (&["-name", "[[:bogus:]]"], &[]),
    ];
    for (expression, expected) in cases {
        let (_, output) = tree.run(expression);
        assert_eq!(
            records(&output.bytes, b'\n'),
            paths(&tree, expected),
            "{expression:?}"
        );
    }
}

#[test]
fn unknown_dtype_uses_one_lazy_stat_and_a_failed_stat_keeps_walking() {
    let tree = Tree::new("unknown");
    let plan = Plan::parse(&tree.args(&["-type", "f"]), &crate::find::process_options()).unwrap();
    let mut live = plan.live_source();
    live.force_unknown = true;
    struct Vanishing {
        live: LiveWalk,
        victim: PathBuf,
    }
    impl EntrySource for Vanishing {
        fn next(&mut self, descend: bool) -> Option<Result<&Entry, WalkError>> {
            let item = self.live.next(descend)?;
            if let Ok(entry) = &item
                && entry.path() == self.victim
            {
                fs::remove_file(&self.victim).unwrap();
            }
            Some(item)
        }
    }
    let mut source = Vanishing {
        live,
        victim: tree.0.join("a.c"),
    };
    let mut output = Output::default();
    let outcome = plan.run(&mut source, &mut output).unwrap();
    assert_eq!(outcome.errors, 1);
    assert_eq!(output.errors, [tree.0.join("a.c")]);
    assert!(
        records(&output.bytes, b'\n')
            .contains(&tree.0.join("b.txt").as_os_str().as_bytes().to_vec())
    );

    // With a depth limit and a name-only test, unknown d_type needs no stat.
    let plan = Plan::parse(
        &tree.args(&["-maxdepth", "1", "-name", "b.txt"]),
        &crate::find::process_options(),
    )
    .unwrap();
    let mut live = plan.live_source();
    live.force_unknown = true;
    let mut source = Vanishing {
        live,
        victim: tree.0.join("b.txt"),
    };
    let mut output = Output::default();
    let outcome = plan.run(&mut source, &mut output).unwrap();
    assert_eq!(outcome.errors, 0);
    assert_eq!(records(&output.bytes, b'\n'), paths(&tree, &["b.txt"]));
}

#[test]
fn parser_precedence_and_implicit_action_are_visible_in_the_ast() {
    let args = ["-false", "-o", "!", "-false", "-a", "-true", ",", "-false"].map(OsString::from);
    let plan = Plan::parse(&args, &crate::find::process_options()).unwrap();
    let Expression::And(expression, print) = plan.expression else {
        panic!("implicit print must wrap expression");
    };
    assert_eq!(*print, Expression::Print(false));
    let Expression::Comma(left, right) = *expression else {
        panic!("comma binds weakest");
    };
    assert_eq!(*right, Expression::Constant(false));
    let Expression::Or(left, right) = *left else {
        panic!("OR precedes comma");
    };
    assert_eq!(*left, Expression::Constant(false));
    let Expression::And(left, right) = *right else {
        panic!("AND binds inside OR");
    };
    assert_eq!(
        *left,
        Expression::Not(Box::new(Expression::Constant(false)))
    );
    assert_eq!(*right, Expression::Constant(true));
}

#[test]
fn unsupported_plans_fail_before_the_source_or_effects_are_used() {
    let plan = Plan::parse(
        &["-I", "missing", "-context", "x", "-name", "x"].map(OsString::from),
        &crate::find::process_options(),
    )
    .unwrap();
    struct UnusedSource;
    impl EntrySource for UnusedSource {
        fn catalog(&self) -> Option<&ferret_catalog::Tree> {
            panic!("unsupported plans must not inspect the source");
        }
        fn next(&mut self, _: bool) -> Option<Result<&Entry, WalkError>> {
            panic!("unsupported plans must not fetch entries");
        }
    }
    let mut output = Output::default();
    let error = plan.run(&mut UnusedSource, &mut output).unwrap_err();
    assert_eq!(error.feature, "-context");
    assert!(output.errors.is_empty());
    assert!(output.bytes.is_empty());
}

#[test]
fn xdev_and_mount_evaluate_a_mount_point_without_entering_it() {
    use std::os::unix::fs::MetadataExt;
    let (Ok(parent), Ok(child)) = (fs::metadata("/proc"), fs::metadata("/proc/sys")) else {
        return;
    };
    if parent.dev() == child.dev() {
        return;
    }
    let expression = [
        "-maxdepth",
        "2",
        "-path",
        "/proc",
        "-o",
        "-path",
        "/proc/sys*",
        "-o",
        "-prune",
        "-a",
        "-false",
    ];
    let base: Vec<OsString> = ["-I", "/proc"]
        .into_iter()
        .chain(expression)
        .map(OsString::from)
        .collect();
    let (outcome, output) = run(&base);
    assert_eq!(outcome.errors, 0);
    assert!(
        records(&output.bytes, b'\n')
            .iter()
            .any(|path| path.starts_with(b"/proc/sys/"))
    );
    for flag in ["-xdev", "-mount"] {
        let mut args = base.clone();
        args.push(flag.into());
        let (outcome, output) = run(&args);
        assert_eq!(outcome.errors, 0);
        assert_eq!(
            records(&output.bytes, b'\n'),
            [b"/proc".to_vec(), b"/proc/sys".to_vec()]
        );
    }
}

#[test]
fn prune_stats_a_removed_non_directory_but_not_a_removed_directory() {
    let tree = Tree::new("prune-removed");
    let (outcome, output) = tree.run(&["-name", "a.c", "-exec", "rm", "{}", ";", "-prune"]);
    assert_eq!(outcome.errors, 1);
    assert_eq!(output.errors, [tree.0.join("a.c")]);
    let (outcome, output) = tree.run(&["-name", "dir", "-exec", "rm", "-rf", "{}", ";", "-prune"]);
    assert_eq!(outcome.errors, 0, "{:?}", output.errors);
}

#[test]
fn d_spells_depth_and_a_path_ending_in_slash_warns() {
    let plan = Plan::parse(
        &["-I", ".", "-d", "-path", "./"].map(OsString::from),
        &crate::find::process_options(),
    )
    .unwrap();
    assert!(plan.options.depth_first);
    assert_eq!(plan.warnings.len(), 1);
    let plan = Plan::parse(
        &["-I", ".", "-name", "a/"].map(OsString::from),
        &crate::find::process_options(),
    )
    .unwrap();
    assert!(plan.warnings.is_empty());
}

// Observe actual listing iterations, including work after the
// cancellation flag is set, independently of polling or yielded entries.
fn check_listing_cancellation(opaque: bool) {
    use ferret_catalog::{Content, Kind, Stat, Transaction};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    let tree = Tree::new(if opaque {
        "cancel-opaque-listing"
    } else {
        "cancel-catalog-listing"
    });
    let directory = tree.0.join("listed");
    fs::create_dir(&directory).unwrap();
    let mut transaction = Transaction::begin(&tree.0.join("index"), 1).unwrap();
    let mut batch = transaction.batch();
    let stat = |ino, mode| Stat {
        dev: 1,
        ino,
        mode,
        nlink: 1,
        ..Stat::default()
    };
    let root = batch.root(tree.0.as_os_str().as_bytes(), stat(1, 0o040_755));
    let listed = if opaque {
        batch.ignored(root, b"listed", Kind::Dir);
        None
    } else {
        Some(batch.dir(root, b"listed", stat(2, 0o040_755)))
    };
    const FILES: usize = 2048;
    for i in 0..FILES {
        let name = format!("child-{i:04}");
        fs::write(directory.join(&name), []).unwrap();
        if let Some(parent) = listed {
            batch.file(
                parent,
                name.as_bytes(),
                stat(i as u64 + 3, 0o100_644),
                Content::Unindexed,
            );
        }
    }
    batch.entry_count(root, 1);
    if let Some(listed) = listed {
        batch.entry_count(listed, FILES as u32);
    }
    transaction.add(batch);
    let catalog = transaction.commit().unwrap().into_resident();
    let resolved = catalog.resolve(directory.as_os_str().as_bytes()).unwrap();
    assert_eq!(
        catalog.contents(resolved.target),
        Some(if opaque {
            ferret_catalog::Contents::Ignored
        } else {
            ferret_catalog::Contents::Catalogued
        })
    );
    for cancel in [true, false] {
        let flag = Arc::new(AtomicBool::new(false));
        let seen = Arc::new(AtomicUsize::new(0));
        let after = Arc::new(AtomicUsize::new(0));
        let mut source =
            CatalogSource::paths(catalog.tree(), vec![directory.clone()], tree.0.clone());
        assert_eq!(source.next(true).unwrap().unwrap().path(), directory);
        let (count, cancelled, extra) = (seen.clone(), flag.clone(), after.clone());
        source.walk.on_listed = Some(Arc::new(move || {
            let at = count.fetch_add(1, Ordering::Relaxed) + 1;
            if cancelled.load(Ordering::Relaxed) {
                extra.fetch_add(1, Ordering::Relaxed);
            }
            if cancel && at == 1000 {
                cancelled.store(true, Ordering::Relaxed);
            }
        }));
        let mut batch_at = None;
        let entry = source.next_with_cancel(
            true,
            &mut || {
                batch_at = Some(seen.load(Ordering::Relaxed));
                Ok(())
            },
            &|| flag.load(Ordering::Relaxed),
        );
        let total = seen.load(Ordering::Relaxed);
        let extra = after.load(Ordering::Relaxed);
        if cancel {
            assert!(entry.is_none(), "yielded a partially listed child");
            assert!(flag.load(Ordering::Relaxed));
            assert!(
                extra < 256,
                "opaque={opaque}: {extra} entries listed after cancellation ({total} total)"
            );
            assert!((1000..1256).contains(&total));
            assert!(batch_at.is_none(), "flushed a partial directory batch");
            assert!(source.next(true).is_none());
        } else {
            assert!(entry.unwrap().is_ok());
            assert_eq!(
                batch_at,
                Some(total),
                "batch callback ran before collection finished"
            );
            assert!((FILES..=FILES + 2).contains(&total));
            assert_eq!(extra, 0);
        }
        eprintln!(
            "opaque={opaque} cancel={cancel}: listed={total}, after_cancel={extra}, batch_at={batch_at:?}"
        );
    }
}

#[test]
fn catalog_listing_cancellation_counts_actual_entries() {
    check_listing_cancellation(false);
}

#[test]
fn opaque_listing_cancellation_counts_actual_entries() {
    check_listing_cancellation(true);
}

#[test]
fn newer_spellings_compare_their_own_time_fields() {
    let tree = Tree::new("newer-fields");
    let at = |seconds| std::time::UNIX_EPOCH + std::time::Duration::from_secs(seconds);
    let reference = tree.0.join("reference");
    let late = tree.0.join("late");
    let stale = tree.0.join("stale");
    for (path, accessed, modified) in [
        (&reference, 2_000_000_000, 1_700_000_000),
        (&late, 1_750_000_000, 1_720_000_000),
        (&stale, 1_600_000_000, 1_600_000_000),
    ] {
        fs::write(path, b"").unwrap();
        fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_times(
                fs::FileTimes::new()
                    .set_accessed(at(accessed))
                    .set_modified(at(modified)),
            )
            .unwrap();
    }
    // The reference's times are distinct: mtime, then ctime (now, before
    // 2033), then atime. `late`'s atime and mtime fall between the
    // reference's mtime and ctime, so comparing against the wrong reference
    // field changes a row. `stale`'s fall before them all while its ctime is
    // now, so comparing the wrong field of the file itself does too.
    let reference = reference.to_str().unwrap();
    for (test, value, expected) in [
        ("-newer", reference, "late"),
        ("-anewer", reference, "late reference"),
        ("-cnewer", reference, "late reference stale"),
        ("-newerat", "2030-01-01", "reference"),
        ("-newermt", "2030-01-01", ""),
    ] {
        let (_, output) = tree.run(&[
            "(",
            "-name",
            "reference",
            "-o",
            "-name",
            "late",
            "-o",
            "-name",
            "stale",
            ")",
            test,
            value,
        ]);
        let mut names: Vec<_> = output
            .bytes
            .split(|&b| b == b'\n')
            .filter(|line| !line.is_empty())
            .map(|line| {
                Path::new(OsStr::from_bytes(line))
                    .file_name()
                    .unwrap()
                    .to_owned()
            })
            .collect();
        names.sort();
        let names = names.join(OsStr::new(" "));
        assert_eq!(names, OsStr::new(expected), "{test} {value}");
    }
}

#[test]
fn local_zone_routing_comes_from_date_parsing_and_compiled_output() {
    for (args, expected) in [
        (vec!["-newermt", "2024-01-01 10:00"], true),
        // Clock durations defer their seed; calendar units read the zone to
        // preserve the DST flag across changes to standard offsets.
        (vec!["-newermt", "now"], false),
        (vec!["-newermt", "today"], false),
        (vec!["-newermt", "yesterday"], true),
        (vec!["-newermt", "1 day ago"], true),
        (vec!["-newermt", "1 week ago"], true),
        (vec!["-newermt", "1 month ago"], true),
        (vec!["-newermt", "1 year ago"], true),
        (vec!["-newermt", "1 hour ago"], false),
        (
            vec!["-newermt", "yesterday", ",", "-newermt", "2024-04-07 02:30"],
            true,
        ),
        (vec!["-daystart", "-mtime", "0"], true),
        (vec!["-daystart", "-print"], false),
        (vec!["-mtime", "0", "-daystart"], false),
        (vec!["-daystart", "-used", "1"], false),
        (vec!["-ls"], true),
        (vec!["-printf", "%TZ %AZ %CZ %t"], true),
        (vec!["-newermt", "2024-01-01T10:00Z"], false),
        (vec!["-newermt", "@1704067200"], false),
        (vec!["-mtime", "1"], false),
        (vec!["-printf", "%T@ %Ts %T% %p"], false),
        (vec!["-print"], false),
    ] {
        let plan = Plan::parse(
            &args.iter().map(OsString::from).collect::<Vec<_>>(),
            &crate::find::process_options(),
        )
        .unwrap();
        assert_eq!(plan.needs_local_time(), expected, "{args:?}");
    }
}

/// Library-only hosts capture the same process inputs as the CLI does.
pub(crate) fn process_options() -> super::ProcessOptions {
    super::ProcessOptions {
        path: std::env::var_os("PATH"),
        cwd: std::env::current_dir().ok().map(std::sync::Arc::new),
        environment_bytes: std::env::vars_os()
            .map(|(key, value)| super::environment_entry_bytes(&key, &value))
            .sum(),
        temp_dir: std::sync::Arc::from(std::env::temp_dir()),
    }
}

#[test]
fn environment_entry_charge_counts_bytes_and_pointer_slots() {
    // ARG_MAX charges bytes (including invalid UTF-8), a separator, terminator
    // and pointer per entry. Keep the host and library test hosts on this
    // function.
    for (key, value, strings) in [
        (&b""[..], &b""[..], 2),
        (&b"A"[..], &b"bc"[..], 5),
        (&b"\xff"[..], "é".as_bytes(), 5),
    ] {
        assert_eq!(
            super::environment_entry_bytes(OsStr::from_bytes(key), OsStr::from_bytes(value)),
            strings + std::mem::size_of::<usize>(),
        );
    }
}

#[test]
fn parsed_process_options_control_all_spills_without_an_effects_override() {
    // The old Effects default could silently ignore the parse-time TMPDIR.
    // Exercise entry output, a single exec, and the final shared-batch flush,
    // after the caller's options have gone out of scope, in both evaluators.
    let tree = Tree::new("plan-process-options");
    let literal = "x".repeat(128 << 10);
    let cases: [&[&str]; 3] = [
        &["-printf", &literal],
        &["-exec", "sh", "-c", "printf '%65537s' x", "sh", "{}", ";"],
        &["-exec", "sh", "-c", "printf '%65537s' x", "sh", "{}", "+"],
    ];
    for expression in cases {
        let args = tree.args(&[&["-maxdepth", "0"][..], expression].concat());
        let plan = {
            let mut process = process_options();
            process.temp_dir = std::sync::Arc::from(tree.0.join("missing-spill-directory"));
            Plan::parse(&args, &process).unwrap()
        };
        for parallel in [false, true] {
            let mut output = ParallelOutput::default();
            let outcome = if parallel {
                plan.run_parallel(plan.live_source(), output.clone(), 4)
                    .unwrap()
            } else {
                plan.run(&mut plan.live_source(), &mut output).unwrap()
            };
            assert_eq!(outcome.errors, 1, "parallel={parallel}: {expression:?}");
        }
    }
}
