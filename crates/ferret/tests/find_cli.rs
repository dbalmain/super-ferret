//! Find CLI boundaries, parallel entry sources and filesystem safety.
#![allow(clippy::unwrap_used)] // Fixture and subprocess failures identify setup.

#[path = "../../../tests/support/gnu_find.rs"]
mod gnu;
mod support {
    pub mod fixture;
}

use std::fs;
use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};

const FERRET: &str = env!("CARGO_BIN_EXE_ferret");

// ── child commands and inherited streams ──

struct CommandTree(PathBuf);
impl CommandTree {
    fn new(name: &str) -> Self {
        let path = support::fixture::reserve(&format!("ferret-cli-m2a-{name}"));
        fs::create_dir_all(path.join("d")).unwrap();
        Self(path)
    }
    fn command(&self, args: &[&str]) -> Command {
        let mut command = support::fixture::command(FERRET, &self.0);
        command.arg("find").args(args);
        command
    }
    fn run(&self, args: &[&str]) -> Output {
        self.command(args).output().unwrap()
    }
}
impl Drop for CommandTree {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn process_stdout_is_interleaved_with_flushed_find_output() {
    let tree = CommandTree::new("flush");
    let output = tree.run(&[
        "-I",
        "d",
        "-maxdepth",
        "0",
        "-printf",
        "before",
        "-exec",
        "printf",
        "child",
        ";",
        "-printf",
        "after",
    ]);
    assert_eq!(output.status.code(), Some(0));
    assert_eq!(output.stdout, b"beforechildafter");
    assert!(output.stderr.is_empty());
    let output = tree.run(&[
        "-I",
        "d",
        "-maxdepth",
        "0",
        "-exec",
        "sh",
        "-c",
        "echo child >&2",
        ";",
    ]);
    assert_eq!(output.status.code(), Some(0));
    assert!(output.stdout.is_empty());
    assert_eq!(output.stderr, b"child\n");
}

#[test]
fn a_child_runs_after_every_earlier_record_even_past_the_stdout_buffer() {
    // Regression guard for the 64 KiB stdout buffer: output is flushed
    // before its child, even when other workers interleave whole records and
    // the walk's output far exceeds the buffer.
    let tree = CommandTree::new("alternate");
    let name = "n".repeat(200);
    for index in 0..1000 {
        fs::write(tree.0.join("d").join(format!("{name}{index}")), b"").unwrap();
    }
    let output = tree.run(&[
        "-I", "d", "-type", "f", "-print", "-exec", "echo", "child", "{}", ";",
    ]);
    assert_eq!(output.status.code(), Some(0));
    let lines: Vec<_> = output.stdout.split(|&b| b == b'\n').collect();
    assert_eq!(lines.len(), 2001);
    let mut printed = std::collections::HashSet::new();
    let mut children = 0;
    for line in &lines[..2000] {
        if let Some(path) = line.strip_prefix(b"child ") {
            assert!(printed.contains(path), "child ran before its own record");
            children += 1;
        } else {
            assert!(line.starts_with(b"d/n"));
            assert!(printed.insert(*line));
        }
    }
    assert_eq!(printed.len(), 1000);
    assert_eq!(children, 1000);
}

#[test]
fn ok_and_okdir_read_one_c_locale_answer_line() {
    let tree = CommandTree::new("ok");
    for primary in ["-ok", "-okdir"] {
        for (answer, accepted) in [
            ("Yup\n", true),
            ("yes please\n", true),
            (" yes\n", false),
            ("n\n", false),
            ("", false),
        ] {
            let mut child = tree
                .command(&["-I", "d", "-maxdepth", "0", primary, "echo", "{}", ";"])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap();
            child
                .stdin
                .take()
                .unwrap()
                .write_all(answer.as_bytes())
                .unwrap();
            let output = child.wait_with_output().unwrap();
            assert_eq!(output.status.code(), Some(0));
            assert_eq!(
                output.stdout,
                if accepted {
                    if primary == "-okdir" {
                        b"./d\n".as_slice()
                    } else {
                        b"d\n".as_slice()
                    }
                } else {
                    b"".as_slice()
                }
            );
            assert_eq!(output.stderr, b"< echo ... d > ? ");
        }
    }
}

#[test]
fn execdir_rejects_relative_path_even_in_an_unevaluated_branch() {
    let tree = CommandTree::new("path");
    for path in [".:/usr/bin", "/usr/bin:", "bin:/usr/bin", ""] {
        let output = tree
            .command(&["-I", "d", "-false", "-execdir", "echo", "{}", ";"])
            .env("PATH", path)
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(1));
        assert!(output.stdout.is_empty());
        assert!(!output.stderr.is_empty());
    }
}

#[test]
fn informational_options_exit_zero_on_stdout_without_an_index_or_start() {
    let tree = CommandTree::new("help");
    for primary in ["-help", "--help", "-version", "--version"] {
        let output = tree.run(&["missing", primary, "-unknown"]);
        assert_eq!(output.status.code(), Some(0));
        assert!(!output.stdout.is_empty());
        assert!(output.stderr.is_empty());
    }
    let output = tree.run(&["-D", "help"]);
    assert_eq!(output.status.code(), Some(0));
    assert!(!output.stdout.is_empty());
    assert!(output.stderr.is_empty());
}

#[test]
fn execdir_root_spelling_and_delete_dot_match_observed_gnu_rules() {
    let tree = CommandTree::new("roots");
    for (start, expected) in [
        (".", "./.\n"),
        ("..", "./..\n"),
        ("d/", "./d/\n"),
        ("d///", "./d/\n"),
        ("d/.", "./.\n"),
        ("/", "/\n"),
        ("///", "/\n"),
    ] {
        let output = tree.run(&["-I", start, "-maxdepth", "0", "-execdir", "echo", "{}", ";"]);
        assert_eq!(output.status.code(), Some(0));
        assert_eq!(output.stdout, expected.as_bytes());
        assert!(output.stderr.is_empty());
    }
    let output = tree.run(&["-I", ".", "-delete"]);
    assert_eq!(output.status.code(), Some(0));
    assert!(tree.0.exists());
    assert!(!tree.0.join("d").exists());
}

#[test]
#[ignore = "extended gate; run in release"]
fn exec_batch_sizes_against_pinned_gnu() {
    let tree = CommandTree::new("batches");
    for i in 0..1300 {
        fs::write(
            tree.0.join("d").join(format!("{i:05}{}", "x".repeat(225))),
            b"",
        )
        .unwrap();
    }
    let expression = [
        "d",
        "-type",
        "f",
        "-exec",
        "python3",
        "-c",
        "import sys; print(len(sys.argv)-1,sum(len(s)+1 for s in sys.argv[1:]))",
        "{}",
        "+",
    ];
    for stack in ["8192", "512", "256"] {
        for pad in [0, 50000] {
            let execute = |binary: &str, prefix: &[&str]| {
                let mut command = Command::new("sh");
                command
                    .args([
                        "-c",
                        "ulimit -s \"$1\"; shift; exec \"$@\"",
                        "batch",
                        stack,
                        binary,
                    ])
                    .args(prefix)
                    .args(expression)
                    .current_dir(&tree.0)
                    .env("LC_ALL", "C")
                    .env("TZ", "UTC")
                    .env("PAD", "x".repeat(pad));
                command.output().unwrap()
            };
            let expected = execute(gnu::binary().to_str().unwrap(), &[]);
            let actual = execute(FERRET, &["find", "-I"]);
            assert_eq!(
                actual.status.code(),
                Some(0),
                "stack {stack}, pad {pad}: {:?}",
                actual.stderr
            );
            // Shared batches keep GNU's 128 KiB string budget. Constrained
            // stacks also reserve Linux's argv-pointer space. Argument order is
            // free.
            let totals = |bytes: &[u8]| {
                std::str::from_utf8(bytes).unwrap().lines().fold(
                    (0usize, 0usize),
                    |(count, size), line| {
                        let fields: Vec<usize> = line
                            .split_whitespace()
                            .map(|field| field.parse().unwrap())
                            .collect();
                        assert_eq!(fields.len(), 2);
                        assert!(fields[1] <= 128 * 1024);
                        (count + fields[0], size + fields[1])
                    },
                )
            };
            assert_eq!(
                totals(&actual.stdout),
                (1300, 1300 * 233),
                "stack {stack}, pad {pad}"
            );
            assert!(actual.stderr.is_empty());
            if expected.status.success() {
                assert_eq!(totals(&actual.stdout), totals(&expected.stdout));
            } else {
                // GNU's larger batch can exceed the kernel's argument limit
                // at a low stack limit; reserving pointer space avoids E2BIG.
                assert!(!expected.stderr.is_empty());
            }
        }
    }
}

#[test]
fn interactive_commands_have_closed_stdin_after_the_answer() {
    let tree = CommandTree::new("closed-stdin");
    let mut child = tree
        .command(&[
            "-I",
            "d",
            "-maxdepth",
            "0",
            "-ok",
            "cat",
            ";",
            "-o",
            "-print",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"y\nremaining\n")
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(0));
    assert_eq!(output.stdout, b"d\n");
    assert!(String::from_utf8_lossy(&output.stderr).contains("Bad file descriptor"));
}

mod regex_cases {
    include!("support/regex_cases.rs");
}

#[test]
#[ignore = "extended gate; run in release"]
fn regex_dialects_against_pinned_gnu() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;
    let tree = CommandTree::new("regex-m3a");
    for name in regex_cases::NAMES {
        fs::write(tree.0.join(name), b"").unwrap();
    }
    fs::create_dir_all(tree.0.join("same/same")).unwrap();
    for name in [b"\xff".as_slice(), b"\xff\xff", b"\xc0\xe0"] {
        fs::write(tree.0.join(OsStr::from_bytes(name)), b"").unwrap();
    }
    let records = |bytes: &[u8]| {
        let mut records = bytes
            .split(|byte| *byte == 0)
            .map(<[u8]>::to_vec)
            .collect::<Vec<_>>();
        records.sort();
        records
    };
    let cases = regex_cases::cases();
    for (dialect, pattern, fold) in &cases {
        let args = [
            ".",
            "-regextype",
            dialect,
            if *fold { "-iregex" } else { "-regex" },
            pattern,
            "-print0",
        ];
        let expected = gnu::output(
            gnu::command()
                .args(args)
                .current_dir(&tree.0)
                .env("LC_ALL", "C"),
        );
        let actual = tree.command(&["-I"]).args(args).output().unwrap();
        assert_eq!(
            actual.status.code(),
            expected.status.code(),
            "status {dialect} {pattern:?}: {:?}",
            String::from_utf8_lossy(&actual.stderr)
        );
        assert_eq!(
            records(&actual.stdout),
            records(&expected.stdout),
            "stdout {dialect} {pattern:?}"
        );
        assert_eq!(
            actual.stderr.is_empty(),
            expected.stderr.is_empty(),
            "stderr {dialect} {pattern:?}"
        );
    }
    eprintln!(
        "milestone 3a CLI regex differential: {} expressions",
        cases.len()
    );
}

#[test]
fn backreference_budget_failure_reports_an_error_and_the_walk_continues() {
    let tree = CommandTree::new("regex-budget");
    let long_name = "a".repeat(32);
    fs::write(tree.0.join(&long_name), b"").unwrap();
    fs::write(tree.0.join("after"), b"").unwrap();
    let output = tree.run(&[
        "-I",
        ".",
        "-regextype",
        "posix-extended",
        "-regex",
        r".*/(a|aa)*\1b",
        ",",
        "-print0",
    ]);
    assert_eq!(output.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&output.stderr).contains("matching budget"));
    let records = output.stdout.split(|byte| *byte == 0).collect::<Vec<_>>();
    assert!(records.contains(&b"./after".as_slice()));
    // An evaluation error aborts this entry's expression, then the walk
    // continues.
    assert!(!records.contains(&format!("./{long_name}").as_bytes()));
}

#[test]
fn concurrent_print_printf_files_and_child_output_are_whole_records() {
    let tree = CommandTree::new("whole-records");
    for index in 0..64 {
        fs::write(tree.0.join("d").join(format!("f{index}")), b"").unwrap();
    }
    let format = format!("%p|{}|%p\n", "x".repeat(20000));
    for primary in ["-printf", "-fprintf"] {
        let mut args = vec!["-I", "d", "-type", "f", primary];
        if primary == "-fprintf" {
            args.push("records");
        }
        args.push(&format);
        let output = tree.run(&args);
        assert_eq!(output.status.code(), Some(0), "{:?}", output.stderr);
        let bytes = if primary == "-fprintf" {
            fs::read(tree.0.join("records")).unwrap()
        } else {
            output.stdout
        };
        let records: Vec<_> = bytes
            .split(|&b| b == b'\n')
            .filter(|line| !line.is_empty())
            .collect();
        assert_eq!(records.len(), 64);
        for record in records {
            let fields: Vec<_> = record.split(|&b| b == b'|').collect();
            assert_eq!(fields.len(), 3);
            assert_eq!(fields[0], fields[2]);
            assert_eq!(fields[1], vec![b'x'; 20000]);
        }
    }
    let output = tree.run(&[
        "-I",
        "d",
        "-type",
        "f",
        "-exec",
        "sh",
        "-c",
        "printf '%s:' \"$1\"; sleep 0.001; printf '%s\\n' \"$1\"",
        "sh",
        "{}",
        ";",
    ]);
    assert_eq!(output.status.code(), Some(0), "{:?}", output.stderr);
    let records: Vec<_> = output
        .stdout
        .split(|&b| b == b'\n')
        .filter(|line| !line.is_empty())
        .collect();
    assert_eq!(records.len(), 64);
    for record in records {
        let fields: Vec<_> = record.split(|&b| b == b':').collect();
        assert_eq!(fields.len(), 2);
        assert_eq!(fields[0], fields[1]);
    }
}

#[test]
fn concurrent_ok_and_okdir_prompts_are_serialized() {
    let tree = CommandTree::new("serial-prompts");
    for index in 0..64 {
        fs::write(tree.0.join("d").join(format!("f{index}")), b"").unwrap();
    }
    for primary in ["-ok", "-okdir"] {
        let mut child = tree
            .command(&[
                "-I", "d", "-type", "f", primary, "true", "{}", ";", "-print",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all("yes\n".repeat(64).as_bytes())
            .unwrap();
        let output = child.wait_with_output().unwrap();
        assert_eq!(output.status.code(), Some(0));
        let prompts = std::str::from_utf8(&output.stderr).unwrap();
        let prompts: Vec<_> = prompts.split(" > ? ").collect();
        assert_eq!(prompts.len(), 65);
        assert_eq!(prompts[64], "");
        for prompt in &prompts[..64] {
            assert!(prompt.starts_with("< true ... d/f"));
            assert_eq!(prompt.matches('<').count(), 1);
        }
        assert_eq!(
            output
                .stdout
                .split(|&b| b == b'\n')
                .filter(|line| !line.is_empty())
                .count(),
            64
        );
    }
}

#[test]
fn catalog_empty_accounts_for_concurrent_deletion_and_ignored_children() {
    for ignored in [false, true] {
        let tree = CommandTree::new(if ignored {
            "delete-ignored"
        } else {
            "delete-all"
        });
        for branch in 0..32 {
            let path = tree.0.join("d").join(format!("b{branch}/one/two/three"));
            fs::create_dir_all(&path).unwrap();
            fs::write(path.join("file"), b"x").unwrap();
            if ignored {
                fs::create_dir(path.join(".git")).unwrap();
                fs::write(path.join(".git/keep"), b"x").unwrap();
            }
        }
        let index = tree.0.join("index");
        let output = support::fixture::command(FERRET, &tree.0)
            .args(["--index"])
            .arg(&index)
            .arg("index")
            .arg(tree.0.join("d"))
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(0), "{:?}", output.stderr);
        let output = tree
            .command(&[
                "d", "-depth", "(", "-type", "f", "-o", "-type", "d", "-empty", ")", "-delete",
            ])
            .env("FERRET_INDEX", &index)
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(0), "{:?}", output.stderr);
        assert_eq!(tree.0.join("d").exists(), ignored);
        if ignored {
            for branch in 0..32 {
                let path = tree.0.join("d").join(format!("b{branch}/one/two/three"));
                assert!(!path.join("file").exists());
                assert!(path.join(".git/keep").exists());
            }
        }
    }
}

#[test]
fn leap_second_zones_fail_explicitly_instead_of_printing_uncorrected_times() {
    let tree = CommandTree::new("leap-zone");
    let path = tree.0.join("d/clock");
    fs::write(&path, b"").unwrap();
    let tz = ":/etc/zoneinfo/right/UTC";
    for (seconds, expected) in [
        (1704067200, "2023-12-31 23:59:33.0000000000"),
        (1483228826, "2016-12-31 23:59:60.0000000000"),
    ] {
        fs::File::open(&path)
            .unwrap()
            .set_times(
                fs::FileTimes::new()
                    .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(seconds)),
            )
            .unwrap();
        let oracle = gnu::output(
            gnu::command()
                .env("TZ", tz)
                .arg(&path)
                .args(["-printf", "%TF %TT"]),
        );
        assert!(oracle.status.success());
        assert_eq!(oracle.stdout, expected.as_bytes());
        for expression in [
            vec!["-printf", "%TF %TT"],
            vec!["-ls"],
            vec!["-newermt", "2024-01-01"],
            vec!["-daystart", "-mtime", "0"],
        ] {
            let args: Vec<_> = ["-I", "d/clock"].into_iter().chain(expression).collect();
            let output = tree.command(&args).env("TZ", tz).output().unwrap();
            assert_eq!(output.status.code(), Some(1));
            assert!(output.stdout.is_empty());
            assert!(
                String::from_utf8_lossy(&output.stderr).contains("leap-second TZif"),
                "{output:?}"
            );
        }
        // Zone-independent epoch output still needs no zone file.
        let output = tree
            .command(&["-I", "d/clock", "-printf", "%T@"])
            .env("TZ", tz)
            .output()
            .unwrap();
        assert!(output.status.success());
        assert_eq!(output.stdout, format!("{seconds}.0000000000").as_bytes());
    }
}

// ── parallel CLI entry sources ──

struct ParallelTree(PathBuf);
impl ParallelTree {
    fn new(name: &str) -> Self {
        let tree = Self(support::fixture::reserve(&format!("ferret-m5c-{name}")));
        for branch in 0..32 {
            let directory = tree.0.join(format!("root/b{branch}"));
            fs::create_dir_all(&directory).unwrap();
            for file in 0..4 {
                fs::write(
                    directory.join(format!("f{file}")),
                    format!("contents:root/b{branch}/f{file}\nend\n"),
                )
                .unwrap();
            }
        }
        tree.index();
        tree
    }
    fn index(&self) {
        let output = support::fixture::command(FERRET, &self.0)
            .args(["index", "root"])
            .output()
            .unwrap();
        assert!(output.status.success(), "{:?}", output);
    }
    fn run(&self, live: bool, args: &[&str]) -> Output {
        let mut command = support::fixture::command(FERRET, &self.0);
        command.arg("find");
        if live {
            command.arg("-I");
        }
        let output = command.args(args).output().unwrap();
        assert!(output.status.success(), "{:?}", output);
        assert!(output.stderr.is_empty(), "{:?}", output);
        output
    }
}
impl Drop for ParallelTree {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn exec_plus_uses_one_total_below_the_argument_limit() {
    // Worker-local batches produce partial totals or omit totals altogether.
    let tree = ParallelTree::new("wc");
    for live in [false, true] {
        let output = tree.run(
            live,
            &["root", "-type", "f", "-exec", "wc", "-l", "{}", "+"],
        );
        let text = String::from_utf8(output.stdout).unwrap();
        let totals: Vec<_> = text
            .lines()
            .filter(|line| line.ends_with(" total"))
            .collect();
        assert_eq!(totals.len(), 1, "{text}");
        assert_eq!(totals[0].split_whitespace().next(), Some("256"));
        assert_eq!(text.lines().count(), 129);
    }
}

#[test]
fn every_print_header_stays_next_to_its_own_child_contents() {
    // Repeated real commands force races between print and child completion.
    let tree = ParallelTree::new("cat");
    for live in [false, true] {
        for _ in 0..16 {
            let output = tree.run(
                live,
                &["root", "-type", "f", "-print", "-exec", "cat", "{}", ";"],
            );
            let text = String::from_utf8(output.stdout).unwrap();
            let lines: Vec<_> = text.lines().collect();
            assert_eq!(lines.len(), 128 * 3);
            let mut seen = std::collections::HashSet::new();
            for entry in lines.chunks_exact(3) {
                assert!(seen.insert(entry[0]));
                assert_eq!(entry[1], format!("contents:{}", entry[0]));
                assert_eq!(entry[2], "end");
            }
        }
    }
}

#[test]
fn quit_commits_exactly_one_matching_entry() {
    // Quit after donation must discard other workers' pending print records.
    let tree = ParallelTree::new("quit");
    for live in [false, true] {
        for _ in 0..64 {
            let output = tree.run(live, &["root", "-type", "f", "-print", "-quit"]);
            let text = String::from_utf8(output.stdout).unwrap();
            let lines: Vec<_> = text.lines().collect();
            assert_eq!(lines.len(), 1, "{text}");
            assert!(tree.0.join(lines[0]).is_file());
        }
    }
}

#[test]
fn overlapping_starts_delete_with_gnus_status_and_empty_stderr() {
    // A ROOT walk must finish before SUB observes names already removed by it.
    for live in [false, true] {
        let tree = ParallelTree::new(if live { "delete-live" } else { "delete-index" });
        let args = ["root", "root/b0", "-type", "f", "-delete"];
        let expected = gnu::output(gnu::command().args(args).current_dir(&tree.0));
        for branch in 0..32 {
            for file in 0..4 {
                fs::write(tree.0.join(format!("root/b{branch}/f{file}")), b"x").unwrap();
            }
        }
        tree.index();
        let actual = tree.run(live, &args);
        assert_eq!(actual.status.code(), expected.status.code());
        assert!(expected.stderr.is_empty(), "{:?}", expected);
        assert_eq!(actual.stdout, expected.stdout);
        assert!(
            fs::read_dir(tree.0.join("root/b0"))
                .unwrap()
                .next()
                .is_none()
        );
    }
}

#[test]
fn quit_in_an_early_start_never_reports_a_later_missing_start() {
    // GNU quits inside `root` and never reaches `missing`. A concurrent second
    // start would report ENOENT and exit 1 before the quit.
    let tree = ParallelTree::new("quit-starts");
    let args = ["root", "missing", "-type", "f", "-print", "-quit"];
    let expected = gnu::output(gnu::command().args(args).current_dir(&tree.0));
    assert!(expected.status.success(), "{:?}", expected);
    assert!(expected.stderr.is_empty(), "{:?}", expected);
    for live in [false, true] {
        for _ in 0..16 {
            let output = tree.run(live, &args);
            assert_eq!(output.stdout.iter().filter(|&&b| b == b'\n').count(), 1);
        }
    }
}

#[test]
fn large_child_output_spills_and_keeps_the_entry_together() {
    let tree = ParallelTree::new("spill");
    let body = vec![b'x'; 256 * 1024];
    for branch in 0..32 {
        fs::write(tree.0.join(format!("root/b{branch}/f0")), &body).unwrap();
    }
    tree.index();
    for live in [false, true] {
        let output = tree.run(
            live,
            &[
                "root",
                "-name",
                "f0",
                "-printf",
                "header:%p\n",
                "-exec",
                "cat",
                "{}",
                ";",
                "-printf",
                "\nend:%p\n",
            ],
        );
        let mut bytes = output.stdout.as_slice();
        let mut seen = std::collections::HashSet::new();
        for _ in 0..32 {
            let at = bytes.iter().position(|&b| b == b'\n').unwrap();
            let path = bytes[..at].strip_prefix(b"header:").unwrap();
            assert!(seen.insert(path.to_vec()));
            bytes = &bytes[at + 1..];
            assert!(bytes[..body.len()] == body, "child body was interrupted");
            bytes = &bytes[body.len()..];
            let end = [b"\nend:".as_slice(), path, b"\n"].concat();
            assert!(bytes.starts_with(&end));
            bytes = &bytes[end.len()..];
        }
        assert!(bytes.is_empty());
    }
}

#[test]
fn quit_discards_later_output_and_finishes_started_commands() {
    // Running children must finish their external effects even when another
    // entry wins quit. Their captured stdout is discarded with their entry.
    for live in [false, true] {
        let tree = ParallelTree::new(if live {
            "quit-child-live"
        } else {
            "quit-child-index"
        });
        let output = tree.run(live, &["root", "-maxdepth", "2", "-name", "f0", "-print", "-exec", "sh", "-c",
            "touch \"$1.started\"; sleep 0.05; touch \"$1.finished\"; printf 'contents:%s\\n' \"$1\"", "sh", "{}", ";", "-quit"]);
        let text = String::from_utf8(output.stdout).unwrap();
        let lines: Vec<_> = text.lines().collect();
        assert_eq!(lines.len(), 2, "{text}");
        assert_eq!(lines[1], format!("contents:{}", lines[0]));
        let mut started = 0;
        for branch in 0..32 {
            let path = tree.0.join(format!("root/b{branch}/f0.started"));
            if path.exists() {
                started += 1;
                assert!(tree.0.join(format!("root/b{branch}/f0.finished")).exists());
            }
        }
        assert!(started > 0);
    }
}

#[test]
fn quit_keeps_file_output_for_the_same_winning_entry() {
    let tree = ParallelTree::new("quit-files");
    for live in [false, true] {
        for _ in 0..16 {
            let output = tree.run(
                live,
                &[
                    "root", "-type", "f", "-print", "-fprintf", "records", "%p\n", "-quit",
                ],
            );
            assert_eq!(fs::read(tree.0.join("records")).unwrap(), output.stdout);
            assert_eq!(output.stdout.iter().filter(|&&b| b == b'\n').count(), 1);
        }
    }
}

#[test]
fn read_only_overlapping_and_repeated_starts_keep_gnus_duplicates() {
    let tree = ParallelTree::new("duplicates");
    let args = ["root", "root/b0", "root/b0", "-type", "f", "-print"];
    let expected = gnu::output(gnu::command().args(args).current_dir(&tree.0));
    assert!(expected.status.success());
    let mut expected: Vec<_> = expected.stdout.split(|&b| b == b'\n').collect();
    expected.sort();
    for live in [false, true] {
        for _ in 0..8 {
            let output = tree.run(live, &args);
            let mut actual: Vec<_> = output.stdout.split(|&b| b == b'\n').collect();
            actual.sort();
            assert_eq!(actual, expected);
        }
    }
}

#[test]
fn staged_arguments_fill_shared_batches_and_flush_the_final_remainder() {
    let tree = ParallelTree::new("large-batch");
    for branch in 0..32 {
        for file in 0..32 {
            fs::write(
                tree.0
                    .join(format!("root/b{branch}/large{file:02}{}", "x".repeat(210))),
                b"x\n",
            )
            .unwrap();
        }
    }
    tree.index();
    let args = [
        "root",
        "-name",
        "large*",
        "-exec",
        "sh",
        "-c",
        "printf 'batch\n'; printf '%s\n' \"$@\"",
        "sh",
        "{}",
        "+",
    ];
    let expected = gnu::output(gnu::command().args(args).current_dir(&tree.0));
    assert!(expected.status.success(), "{expected:?}");
    let expected = String::from_utf8(expected.stdout).unwrap();
    let expected_batches = expected.lines().filter(|&line| line == "batch").count();
    assert_eq!(expected_batches, 2);
    let mut expected_paths: Vec<_> = expected.lines().filter(|&line| line != "batch").collect();
    expected_paths.sort();
    for live in [false, true] {
        let output = tree.run(live, &args);
        let text = String::from_utf8(output.stdout).unwrap();
        assert_eq!(
            text.lines().filter(|&line| line == "batch").count(),
            expected_batches
        );
        let mut actual_paths: Vec<_> = text.lines().filter(|&line| line != "batch").collect();
        actual_paths.sort();
        assert_eq!(actual_paths, expected_paths);
    }
}

// ── filesystem safety and CLI regressions ──

struct SafetyTree(PathBuf);
impl SafetyTree {
    fn new(name: &str) -> Self {
        let path = support::fixture::reserve(&format!("ferret-review-{name}"));
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }
    fn command(&self, oracle: bool) -> Command {
        let oracle_command = gnu::command();
        let mut command = support::fixture::bounded_command(
            if oracle {
                oracle_command.get_program()
            } else {
                std::ffi::OsStr::new(FERRET)
            },
            &self.0,
        );
        if !oracle {
            command.args(["find", "-I"]);
        }
        command
    }
    fn index(&self, paths: &[&str]) {
        let output = support::fixture::bounded_command(FERRET, &self.0)
            .arg("index")
            .args(paths)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
    }
    fn catalog(&self, args: &[&str]) -> Output {
        let output = support::fixture::bounded_command(FERRET, &self.0)
            .arg("find")
            .args(args)
            .output()
            .unwrap();
        assert_ne!(output.status.code(), Some(124), "timed out: {output:?}");
        output
    }
    fn run(&self, oracle: bool, args: &[&str]) -> Output {
        let output = gnu::output(self.command(oracle).args(args));
        assert_ne!(output.status.code(), Some(124), "timed out: {output:?}");
        output
    }
}
impl Drop for SafetyTree {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn delete_uses_the_observed_parent_after_an_ancestor_is_replaced() {
    // #1: pathname unlink deleted outside/victim after this synchronous exec.
    for explicit in [false, true] {
        for oracle in [true, false] {
            // GNU also redirects deletion for an explicit file start. The
            // retained-parent safety contract is deliberately stronger.
            if explicit && oracle {
                continue;
            }
            let tree = SafetyTree::new(&format!("delete-{explicit}-{oracle}"));
            for directory in ["tree", "outside"] {
                fs::create_dir(tree.0.join(directory)).unwrap();
                fs::write(tree.0.join(directory).join("victim"), b"x").unwrap();
            }
            let output = tree.run(
                oracle,
                &[
                    if explicit { "tree/victim" } else { "tree" },
                    "-name",
                    "victim",
                    "-exec",
                    "sh",
                    "-c",
                    "mv tree tree.old; ln -s outside tree",
                    ";",
                    "-delete",
                ],
            );
            assert!(output.status.success(), "{output:?}");
            assert!(output.stderr.is_empty(), "{output:?}");
            assert!(
                tree.0.join("outside/victim").exists(),
                "explicit={explicit}, oracle={oracle}"
            );
            assert!(!tree.0.join("tree.old/victim").exists());
        }
    }
}

#[test]
fn physical_descent_refuses_a_start_replaced_by_a_symlink() {
    // Physical descent must not follow a start replaced by a symlink.
    for oracle in [true, false] {
        let tree = SafetyTree::new(&format!("physical-{oracle}"));
        fs::create_dir(tree.0.join("tree")).unwrap();
        fs::create_dir(tree.0.join("outside")).unwrap();
        fs::write(tree.0.join("outside/victim"), b"x").unwrap();
        let output = tree.run(
            oracle,
            &[
                "tree",
                "-exec",
                "sh",
                "-c",
                "if [ \"$1\" = tree ]; then mv tree tree.old; ln -s outside tree; fi",
                "sh",
                "{}",
                ";",
                "-print",
            ],
        );
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        assert_eq!(output.stdout, b"tree\n");
        assert!(!output.stderr.is_empty());
    }
}

#[test]
fn physical_start_with_a_trailing_slash_still_follows_the_link() {
    // #2: no-follow descent must preserve the operand's explicit slash.
    let tree = SafetyTree::new("trailing-slash");
    fs::create_dir(tree.0.join("outside")).unwrap();
    fs::write(tree.0.join("outside/victim"), b"x").unwrap();
    std::os::unix::fs::symlink("outside", tree.0.join("link")).unwrap();
    for args in [
        vec!["link/", "-print"],
        vec!["-H", "link", "-print"],
        vec!["-L", "link", "-print"],
    ] {
        let expected = tree.run(true, &args);
        let actual = tree.run(false, &args);
        assert_eq!(actual.status.code(), expected.status.code());
        assert_eq!(actual.stdout, expected.stdout);
        assert!(actual.stderr.is_empty(), "{actual:?}");
        assert_eq!(actual.stdout.iter().filter(|&&b| b == b'\n').count(), 2);
    }
}

#[test]
fn catalog_delete_retains_the_parent_for_explicit_directory_starts() {
    // #1 also applies to directory unlinkat and the catalog start path.
    for explicit in [false, true] {
        let tree = SafetyTree::new(&format!("catalog-delete-{explicit}"));
        for directory in ["tree/victim", "outside/victim"] {
            fs::create_dir_all(tree.0.join(directory)).unwrap();
        }
        tree.index(&["tree"]);
        let output = tree.catalog(&[
            if explicit { "tree/victim" } else { "tree" },
            "-name",
            "victim",
            "-exec",
            "sh",
            "-c",
            "mv tree tree.old; ln -s outside tree",
            ";",
            "-delete",
        ]);
        assert!(output.status.success(), "{output:?}");
        assert!(tree.0.join("outside/victim").exists());
        assert!(!tree.0.join("tree.old/victim").exists());
    }
}

#[test]
fn failed_child_capture_is_an_output_error_and_reaps_the_child() {
    // A spill creation failure is an output error, not a child launch error.
    let tree = SafetyTree::new("capture-error");
    let output = tree
        .command(false)
        .env("TMPDIR", tree.0.join("nonexistent"))
        .args([
            "/dev/null",
            "-maxdepth",
            "0",
            "-exec",
            "head",
            "-c",
            "131072",
            "/dev/zero",
            ";",
        ])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.stdout.is_empty(),
        "failed capture emitted {} bytes",
        output.stdout.len()
    );
    assert!(error.contains("create output spill"), "{error}");
    assert!(error.contains("nonexistent/ferret-output-"), "{error}");
    assert!(!error.contains("find: head:"), "{error}");
}

#[test]
fn catalog_resolution_stops_at_an_opaque_boundary_for_dotdot() {
    // The catalog resolver must not collapse `..` lexically after crossing
    // an opaque directory: a symlink may lead to a different inode.
    // `tree/ignored/link` is a symlink into `outside/sub/deep`, kept out of
    // the index by `.ferretignore`; `../../visible` must resolve against
    // the symlink's real target (two levels up is `outside`), not against
    // the lexical `tree/ignored` prefix (two levels up from which is the
    // tree root).
    let tree = SafetyTree::new("opaque-dotdot");
    fs::create_dir_all(tree.0.join("tree/ignored")).unwrap();
    fs::create_dir_all(tree.0.join("outside/sub/deep")).unwrap();
    fs::write(tree.0.join("tree/visible"), b"xxx").unwrap();
    fs::write(tree.0.join("outside/visible"), b"123456789").unwrap();
    std::os::unix::fs::symlink(
        tree.0.join("outside/sub/deep"),
        tree.0.join("tree/ignored/link"),
    )
    .unwrap();
    fs::write(tree.0.join("tree/.ferretignore"), b"ignored/\n").unwrap();
    tree.index(&["."]);

    let args = ["tree/ignored/link/../../visible", "-printf", "%s\n"];
    let expected = tree.run(true, &args);
    assert!(expected.status.success(), "{expected:?}");
    assert_eq!(expected.stdout, b"9\n", "GNU oracle: {expected:?}");

    let actual = tree.catalog(&args);
    assert!(actual.status.success(), "{actual:?}");
    assert_eq!(actual.stdout, expected.stdout, "catalog mode: {actual:?}");
}

#[test]
fn followed_dangling_reference_uses_the_link_itself() {
    // #8: `-L dangling -samefile dangling` must compare the link's own
    // identity, the same fallback live traversal already uses for a
    // dangling link it is asked to follow, rather than failing as though
    // the reference were outside the catalog or stale.
    let tree = SafetyTree::new("dangling-samefile");
    std::os::unix::fs::symlink("missing", tree.0.join("dangling")).unwrap();
    tree.index(&["."]);

    let args = ["-L", "dangling", "-samefile", "dangling", "-print"];
    let expected = tree.run(true, &args);
    assert!(expected.status.success(), "{expected:?}");
    assert_eq!(expected.stdout, b"dangling\n", "GNU oracle: {expected:?}");

    let actual = tree.catalog(&args);
    assert!(actual.status.success(), "{actual:?}");
    assert!(actual.stderr.is_empty(), "{actual:?}");
    assert_eq!(actual.stdout, expected.stdout, "catalog mode: {actual:?}");
}

#[test]
fn deleting_an_explicit_start_counts_against_its_catalog_parent() {
    // #7: an explicit start operand's `Entry` retained `parent: None`, so
    // deleting it never incremented its catalog parent's removed-children
    // count - the same walk's own later `-empty` check on that parent
    // therefore disagreed with the deletion it had just performed.
    // `parent/child` is empty; deleting it as an explicit start should make
    // `parent` empty too, in the same `find` invocation.
    let tree = SafetyTree::new("explicit-start-empty-accounting");
    fs::create_dir_all(tree.0.join("parent/child")).unwrap();
    tree.index(&["."]);

    let args = ["parent/child", "parent", "-empty", "-delete"];
    let expected = tree.run(true, &args);
    assert!(expected.status.success(), "{expected:?}");
    assert!(
        !tree.0.join("parent/child").exists(),
        "GNU oracle: {expected:?}"
    );
    assert!(!tree.0.join("parent").exists(), "GNU oracle: {expected:?}");

    let tree = SafetyTree::new("explicit-start-empty-accounting-ferret");
    fs::create_dir_all(tree.0.join("parent/child")).unwrap();
    tree.index(&["."]);

    let actual = tree.catalog(&args);
    assert!(actual.status.success(), "{actual:?}");
    assert!(
        !tree.0.join("parent/child").exists(),
        "catalog mode: {actual:?}"
    );
    assert!(
        !tree.0.join("parent").exists(),
        "catalog mode must also remove the now-empty parent: {actual:?}"
    );
}

#[test]
fn live_descent_does_not_hold_one_fd_per_ancestor() {
    // #10: a live (non-catalog) directory listing kept its open fd in the
    // traversal's `Level` for the whole subtree beneath it - not just for
    // the listing itself - so a pure query's fd use grew with *depth*
    // rather than staying bounded by its own level. Under a 100-level
    // chain and RLIMIT_NOFILE=64, that aborted with EMFILE partway down,
    // before reaching `leaf`. A plain query (no -delete/-execdir) never
    // asks a child for its parent's fd, so the listing handle can close
    // once its own getdents pass finishes, the same way catalog mode
    // already never opens one at all for a pure query.
    let tree = SafetyTree::new("fd-per-ancestor");
    let mut dir = tree.0.join("chain");
    fs::create_dir(&dir).unwrap();
    for _ in 0..100 {
        dir.push("x");
        fs::create_dir(&dir).unwrap();
    }
    fs::write(dir.join("leaf"), b"").unwrap();

    let output = support::fixture::command("sh", &tree.0)
        .arg("-c")
        .arg(r#"ulimit -n 64 && exec "$0" find -I chain -name leaf"#)
        .arg(FERRET)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert!(
        String::from_utf8_lossy(&output.stdout)
            .trim_end()
            .ends_with("leaf"),
        "{output:?}"
    );
}

#[test]
fn reference_observation_and_output_truncation_run_in_expression_order() {
    // `-fprint`/`-fprintf` open their target in expression order, so an
    // earlier reference test sees its mtime before truncation. `reference` and
    // `-fprint reference` name the same file; whether `-newer reference`'s
    // observation sees its original mtime (1000s) or the fresh mtime
    // truncation gives it depends only on expression order.
    // `reference` starts far in the past; `candidate` is a few seconds
    // old - newer than the original `reference`, but older than "now",
    // which is what `reference` becomes the instant `-fprint` truncates
    // it. That is exactly what should flip `-newer reference`'s answer
    // depending on which runs first.
    let old = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000_000);
    let new = std::time::SystemTime::now() - std::time::Duration::from_secs(5);
    let seed = |tree: &SafetyTree| {
        fs::write(tree.0.join("reference"), b"ref").unwrap();
        fs::write(tree.0.join("candidate"), b"cand").unwrap();
        fs::File::open(tree.0.join("reference"))
            .unwrap()
            .set_times(fs::FileTimes::new().set_modified(old))
            .unwrap();
        fs::File::open(tree.0.join("candidate"))
            .unwrap()
            .set_times(fs::FileTimes::new().set_modified(new))
            .unwrap();
    };

    for (at, args) in [
        vec!["candidate", "-newer", "reference", "-fprint", "reference"],
        vec!["candidate", "-fprint", "reference", "-newer", "reference"],
    ]
    .into_iter()
    .enumerate()
    {
        let gnu_tree = SafetyTree::new(&format!("reference-output-order-gnu-{at}"));
        seed(&gnu_tree);
        let expected = gnu_tree.run(true, &args);
        assert!(expected.status.success(), "{expected:?}");

        let ferret_tree = SafetyTree::new(&format!("reference-output-order-ferret-{at}"));
        seed(&ferret_tree);
        let actual = ferret_tree.run(false, &args);
        assert!(actual.status.success(), "{actual:?}");
        assert_eq!(actual.stdout, expected.stdout, "args={args:?}: {actual:?}");
        assert_eq!(
            fs::read(ferret_tree.0.join("reference")).unwrap(),
            fs::read(gnu_tree.0.join("reference")).unwrap(),
            "args={args:?}: ferret's reference content must match GNU's"
        );
    }
}

#[test]
fn mixed_short_and_spilled_link_records_commit_whole_through_the_cli() {
    // R2 #4: single output actions bypassed transactions; the CLI also kept
    // a spilled record's tail in a worker buffer after releasing its gate.
    use std::os::unix::fs::symlink;
    let tree = SafetyTree::new("mixed-records");
    fs::create_dir(tree.0.join("tree")).unwrap();
    for directory in 0..16 {
        let parent = tree.0.join(format!("tree/d{directory:02}"));
        fs::create_dir(&parent).unwrap();
        for link in 0..24 {
            symlink(
                if link % 2 == 0 {
                    "L".repeat(2000)
                } else {
                    "S".into()
                },
                parent.join(format!("l{link:02}")),
            )
            .unwrap();
        }
    }
    let format = format!("{}\\n", "%l".repeat(100));
    for file in [false, true] {
        let args = if file {
            vec!["tree", "-type", "l", "-fprintf", "out", &format]
        } else {
            vec!["tree", "-type", "l", "-printf", &format]
        };
        let output = tree.run(false, &args);
        assert!(output.status.success(), "{output:?}");
        let bytes = if file {
            fs::read(tree.0.join("out")).unwrap()
        } else {
            output.stdout
        };
        assert_eq!(bytes.iter().filter(|&&b| b == b'\n').count(), 384);
        let mut counts = [0, 0];
        for record in bytes.split(|&b| b == b'\n').filter(|r| !r.is_empty()) {
            if record.len() == 200_000 && record.iter().all(|&b| b == b'L') {
                counts[0] += 1;
            } else if record.len() == 100 && record.iter().all(|&b| b == b'S') {
                counts[1] += 1;
            } else {
                panic!("file={file}: corrupt record, length {}", record.len());
            }
        }
        assert_eq!(counts, [192, 192]);
    }
}

#[test]
fn rendering_spill_failure_discards_output_and_stops_before_the_next_start() {
    // R2 #9: a sink failure was classified as metadata and tried both starts.
    let tree = SafetyTree::new("render-spill-error");
    for path in ["a", "b"] {
        fs::write(tree.0.join(path), b"").unwrap();
    }
    let output = tree
        .command(false)
        .env("TMPDIR", tree.0.join("nonexistent"))
        .args(["a", "b", "-fprintf", "out", "%100000p"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert!(fs::read(tree.0.join("out")).unwrap().is_empty());
    let error = String::from_utf8_lossy(&output.stderr);
    assert_eq!(error.lines().count(), 1, "{error}");
    assert!(error.contains("create output spill"), "{error}");
    assert!(error.contains("nonexistent/ferret-output-"), "{error}");
    // A prior completed record may still be staged in the same destination.
    // Roll back only the failing entry, retaining that earlier record.
    let output = tree
        .command(false)
        .env("TMPDIR", tree.0.join("nonexistent"))
        .args([
            "a", "b", "(", "-name", "a", "-fprintf", "out", "%p\\n", ")", "-o", "(", "-name", "b",
            "-fprintf", "out", "%100000p", ")",
        ])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert_eq!(fs::read(tree.0.join("out")).unwrap(), b"a\n");
}

#[test]
fn explicit_delete_needs_search_and_write_but_no_parent_read_permission() {
    // R2 #1: RDONLY parent retention made a searchable 0333 parent fail.
    use std::os::unix::fs::PermissionsExt;
    for (oracle, catalog) in [(true, false), (false, false), (false, true)] {
        let tree = SafetyTree::new(&format!("delete-permission-{oracle}-{catalog}"));
        fs::create_dir(tree.0.join("parent")).unwrap();
        fs::write(tree.0.join("parent/victim"), b"").unwrap();
        if catalog {
            tree.index(&["parent"]);
        }
        fs::set_permissions(tree.0.join("parent"), fs::Permissions::from_mode(0o333)).unwrap();
        let output = if catalog {
            tree.catalog(&["parent/victim", "-delete"])
        } else {
            tree.run(oracle, &["parent/victim", "-delete"])
        };
        fs::set_permissions(tree.0.join("parent"), fs::Permissions::from_mode(0o700)).unwrap();
        assert!(output.status.success(), "{output:?}");
        assert!(!tree.0.join("parent/victim").exists());
    }
}

#[test]
fn file_output_does_not_retain_one_directory_descriptor_per_ancestor() {
    // R2 #10: file output needs freshness checks, but no ancestor capability.
    let tree = SafetyTree::new("file-output-fds");
    let mut path = tree.0.join("chain");
    fs::create_dir(&path).unwrap();
    for _ in 0..100 {
        path.push("d");
        fs::create_dir(&path).unwrap();
    }
    fs::write(path.join("leaf"), b"").unwrap();
    tree.index(&["chain"]);
    for mode in ["live", "catalog"] {
        let output = support::fixture::bounded_command("sh", &tree.0)
            .args(["-c", "ulimit -n 64; if test \"$2\" = live; then exec \"$1\" find -I chain -name leaf -fprint out; else exec \"$1\" find chain -name leaf -fprint out; fi", "sh", FERRET, mode])
            .output().unwrap();
        assert!(output.status.success(), "{mode}: {output:?}");
        assert!(fs::read(tree.0.join("out")).unwrap().ends_with(b"/leaf\n"));
    }
}

#[test]
fn explicit_execdir_and_link_reads_use_the_observed_parent() {
    // R2 pattern: replacing an explicit start's parent must not redirect
    // execdir's cwd or live %l/%Y reads. Mutation completes in the first exec.
    use std::os::unix::fs::symlink;
    for (catalog, execdir) in [(false, false), (false, true), (true, false), (true, true)] {
        let tree = SafetyTree::new(&format!("observed-link-parent-{catalog}-{execdir}"));
        for parent in ["tree", "outside"] {
            fs::create_dir(tree.0.join(parent)).unwrap();
        }
        fs::write(tree.0.join("tree/target"), b"").unwrap();
        fs::create_dir(tree.0.join("outside/target")).unwrap();
        fs::write(tree.0.join("original"), b"").unwrap();
        symlink("../original", tree.0.join("tree/link")).unwrap();
        symlink("other", tree.0.join("outside/link")).unwrap();
        let script = "mv tree tree.old; ln -s outside tree";
        if catalog {
            tree.index(&["tree"]);
        }
        let mut args = vec!["tree/link", "-exec", "sh", "-c", script, ";"];
        if execdir {
            args.extend(["-execdir", "sh", "-c", "test -f target", ";"]);
        }
        args.extend(["-printf", "%l %Y\\n"]);
        let output = if catalog {
            tree.catalog(&args)
        } else {
            tree.run(false, &args)
        };
        assert!(output.status.success(), "{output:?}");
        assert_eq!(output.stdout, b"../original f\n", "{output:?}");
    }
}

#[test]
fn reference_and_start_resolution_share_following_and_dangling_policy() {
    // R2 #8: live dangling references, catalog access-time references and
    // followed links outside index coverage must use traversal's fallback.
    use std::os::unix::fs::symlink;
    let tree = SafetyTree::new("reference-policy");
    fs::create_dir(tree.0.join("tree")).unwrap();
    fs::write(tree.0.join("outside"), b"").unwrap();
    symlink("missing", tree.0.join("tree/dangling")).unwrap();
    symlink("../outside", tree.0.join("tree/link")).unwrap();
    tree.index(&["tree"]);
    for args in [
        vec![
            "-L",
            "tree/dangling",
            "-samefile",
            "tree/dangling",
            "-print",
        ],
        vec!["-L", "tree/dangling", "-neweraa", "tree/dangling", "-print"],
        vec!["-L", "tree/link", "-samefile", "tree/link", "-print"],
    ] {
        let expected = tree.run(true, &args);
        for actual in [tree.run(false, &args), tree.catalog(&args)] {
            assert_eq!(
                actual.status.code(),
                expected.status.code(),
                "{args:?}: {actual:?}"
            );
            assert_eq!(actual.stdout, expected.stdout, "{args:?}: {actual:?}");
            assert!(actual.stderr.is_empty(), "{args:?}: {actual:?}");
        }
    }
}

#[test]
fn a_missing_component_inside_a_catalog_root_cannot_be_cancelled_by_dotdot() {
    // R2 #5: unresolved prefixes were treated as outside-root prefixes.
    use std::os::unix::fs::symlink;
    let tree = SafetyTree::new("missing-component");
    fs::create_dir(tree.0.join("tree")).unwrap();
    symlink("target", tree.0.join("tree/link")).unwrap();
    tree.index(&["tree"]);
    for args in [
        vec!["tree/missing/../link", "-printf", "%l\\n"],
        vec!["tree/link", "-samefile", "tree/missing/../link", "-print"],
    ] {
        let expected = tree.run(true, &args);
        let actual = tree.catalog(&args);
        assert_eq!(
            actual.status.code(),
            expected.status.code(),
            "{args:?}: {actual:?}"
        );
        assert_eq!(actual.stdout, expected.stdout, "{args:?}: {actual:?}");
    }
}

#[test]
fn deletion_counts_resolve_symlink_parents_and_exclude_dot_noops() {
    // R2 #7: symlinked parent identity was missed; deleting '.' counted a
    // removed name even though it intentionally performs no unlink.
    use std::os::unix::fs::symlink;
    for dot in [false, true] {
        let tree = SafetyTree::new(&format!("deletion-counts-{dot}"));
        fs::create_dir_all(tree.0.join("parent/child")).unwrap();
        symlink("parent", tree.0.join("alias")).unwrap();
        tree.index(&["."]);
        let args = if dot {
            vec![
                "parent/child/.",
                "parent",
                "-maxdepth",
                "0",
                "-empty",
                "-delete",
            ]
        } else {
            vec!["alias/child", "parent", "-empty", "-delete"]
        };
        let output = tree.catalog(&args);
        assert!(output.status.success(), "{output:?}");
        assert_eq!(tree.0.join("parent").exists(), dot, "{output:?}");
    }
}

#[test]
fn externally_removed_catalog_directory_still_reports_enoent() {
    // R2 removed-directory exception: only this walk's -delete may suppress
    // a cataloged directory, even if it vanished before membership checks.
    let tree = SafetyTree::new("external-directory-removal");
    fs::create_dir_all(tree.0.join("tree/child")).unwrap();
    tree.index(&["tree"]);
    let output = tree.catalog(&[
        "tree",
        "-exec",
        "sh",
        "-c",
        "if test \"$1\" = tree; then rmdir tree/child; fi",
        "sh",
        "{}",
        ";",
        "-print",
    ]);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("tree/child"),
        "{output:?}"
    );
}

#[test]
fn cli_bounds_parenthesis_and_negation_nesting_before_descent() {
    // R2 #11: parentheses bypassed the AST operator limit and aborted.
    let tree = SafetyTree::new("parser-nesting");
    for token in ["(", "-not"] {
        let mut boundary = vec!["/dev/null"];
        boundary.extend(std::iter::repeat_n(token, 128));
        boundary.push("-true");
        if token == "(" {
            boundary.extend(std::iter::repeat_n(")", 128));
        }
        let output = tree.run(false, &boundary);
        assert!(output.status.success(), "128 nested {token}: {output:?}");
        let mut args = vec!["/dev/null"; 1];
        args.extend(std::iter::repeat_n(token, 20_000));
        args.push("-true");
        if token == "(" {
            args.extend(std::iter::repeat_n(")", 20_000));
        }
        let output = tree.run(false, &args);
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        assert!(
            String::from_utf8_lossy(&output.stderr).contains("nesting"),
            "{output:?}"
        );
    }
}

#[test]
fn live_empty_and_access_tests_use_an_already_retained_parent() {
    // R2 pattern section: these adjacent live lookups also redirected after
    // replacement, even though execdir had retained the observed parent.
    use std::os::unix::fs::PermissionsExt;
    for empty in [true, false] {
        let tree = SafetyTree::new(&format!("observed-live-test-{empty}"));
        for parent in ["tree", "outside"] {
            fs::create_dir(tree.0.join(parent)).unwrap();
        }
        if empty {
            fs::create_dir(tree.0.join("tree/victim")).unwrap();
            fs::create_dir(tree.0.join("outside/victim")).unwrap();
            fs::write(tree.0.join("outside/victim/child"), b"").unwrap();
        } else {
            fs::write(tree.0.join("tree/victim"), b"").unwrap();
            fs::write(tree.0.join("outside/victim"), b"").unwrap();
            fs::set_permissions(
                tree.0.join("tree/victim"),
                fs::Permissions::from_mode(0o000),
            )
            .unwrap();
        }
        let output = tree.run(
            false,
            &[
                "tree/victim",
                "-maxdepth",
                "0",
                "-exec",
                "sh",
                "-c",
                "mv tree tree.old; ln -s outside tree",
                ";",
                "-execdir",
                "true",
                ";",
                if empty { "-empty" } else { "-readable" },
                "-print",
            ],
        );
        assert!(output.status.success(), "{output:?}");
        assert_eq!(
            output.stdout,
            if empty {
                b"tree/victim\n".as_slice()
            } else {
                b""
            },
            "{output:?}"
        );
    }
}

#[test]
fn deleting_an_explicit_ignored_start_counts_against_its_stored_parent() {
    // R2 resolver/accounting pattern: an opaque start resolves live, but its
    // parent still has a stored raw count including that ignored child.
    let tree = SafetyTree::new("ignored-start-deletion-count");
    fs::create_dir_all(tree.0.join("tree/parent/child")).unwrap();
    fs::write(tree.0.join("tree/.ferretignore"), b"parent/child\n").unwrap();
    tree.index(&["tree"]);
    let output = tree.catalog(&["tree/parent/child", "tree/parent", "-empty", "-delete"]);
    assert!(output.status.success(), "{output:?}");
    assert!(!tree.0.join("tree/parent").exists(), "{output:?}");
}

#[test]
fn an_observed_lookup_keeps_the_operands_trailing_slash() {
    // R3 #1: `with_observed_path` rebuilt the operand from `name()`, which
    // drops a trailing slash, so a non-directory named with one looked up
    // as if the slash were absent instead of failing with ENOTDIR.
    let tree = SafetyTree::new("trailing-slash-operand");
    fs::write(tree.0.join("victim"), b"").unwrap();
    for oracle in [true, false] {
        let output = tree.run(oracle, &["victim/", "-delete"]);
        assert_eq!(output.status.code(), Some(1), "{output:?}");
    }
    assert!(tree.0.join("victim").exists());

    for oracle in [true, false] {
        let output = tree.run(oracle, &["victim/", "-printf", "%p %y %l\n"]);
        assert_eq!(output.status.code(), Some(1), "{output:?}");
    }

    std::os::unix::fs::symlink("nowhere", tree.0.join("dangling")).unwrap();
    for oracle in [true, false] {
        let output = tree.run(oracle, &["dangling/", "-print"]);
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        assert_eq!(output.stdout, b"".as_slice(), "{output:?}");
    }
}

#[test]
fn a_start_at_the_symlink_limit_resolves_as_gnu_does() {
    // Live lookups once went through /proc/self/fd/N/name, and the procfs
    // hop used up one of Linux's 40 symlink expansions, so a chain of 40
    // links failed with ELOOP where GNU resolves it.
    let tree = SafetyTree::new("symlink-limit-start");
    fs::create_dir(tree.0.join("target")).unwrap();
    let mut next = "target".to_owned();
    for n in (1..=40).rev() {
        std::os::unix::fs::symlink(&next, tree.0.join(format!("l{n}"))).unwrap();
        next = format!("l{n}");
    }
    let args = [
        "-L",
        "l1",
        "-maxdepth",
        "0",
        "-printf",
        "%y\n",
        "-empty",
        "-print",
    ];
    let gnu = tree.run(true, &args);
    assert_eq!(gnu.stdout, b"d\nl1\n".as_slice(), "{gnu:?}");
    let ferret = tree.run(false, &args);
    assert_eq!(ferret.status.code(), gnu.status.code(), "{ferret:?}");
    assert_eq!(ferret.stdout, gnu.stdout, "{ferret:?}");
}

#[test]
fn empty_lists_a_directory_it_may_read_but_not_search() {
    // Astra round 2: listing through `Dir::read_from` reopened `.` beneath
    // the directory, which needs search permission, so a mode-0400 empty
    // directory failed with EACCES where GNU matches it.
    use std::os::unix::fs::PermissionsExt;
    let tree = SafetyTree::new("empty-unsearchable");
    let empty = tree.0.join("empty");
    fs::create_dir(&empty).unwrap();
    fs::set_permissions(&empty, fs::Permissions::from_mode(0o400)).unwrap();
    let args = ["empty", "-maxdepth", "0", "-empty", "-print"];
    let gnu = tree.run(true, &args);
    let ferret = tree.run(false, &args);
    fs::set_permissions(&empty, fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(gnu.stdout, b"empty\n".as_slice(), "{gnu:?}");
    assert_eq!(ferret.status.code(), gnu.status.code(), "{ferret:?}");
    assert_eq!(ferret.stdout, gnu.stdout, "{ferret:?}");
}

#[test]
fn printf_names_the_filesystem_from_the_mount_table() {
    // A live %F once named statfs's magic number, so devtmpfs read as
    // tmpfs and vfat as UNKNOWN; GNU names the mount holding the device.
    let tree = SafetyTree::new("printf-filesystem");
    let args = ["/", "/dev", "/proc", "-maxdepth", "0", "-printf", "%F\n"];
    let gnu = tree.run(true, &args);
    let ferret = tree.run(false, &args);
    assert_eq!(ferret.status.code(), gnu.status.code(), "{ferret:?}");
    assert_eq!(ferret.stdout, gnu.stdout, "{ferret:?}");
}

#[test]
fn a_first_child_directory_observation_survives_an_ancestor_rename() {
    // R3 #3: the first child-directory stat taken while listing a directory
    // used the entry's pathname (`cached_metadata(entry.path(), follow)`)
    // instead of the handle just opened for that listing, so an `-exec`
    // that renamed an ancestor during the walk made that first observation
    // fail even though the handle-relative descent kept working.
    let tree = SafetyTree::new("first-child-observation-survives-rename");
    fs::create_dir_all(tree.0.join("tree/sub/child")).unwrap();
    fs::write(tree.0.join("tree/sub/child/leaf"), b"").unwrap();

    let output = tree.run(
        false,
        &[
            "tree",
            "(",
            "-name",
            "sub",
            "-exec",
            "sh",
            "-c",
            "mv tree saved",
            ";",
            ")",
            ",",
            "-execdir",
            "true",
            ";",
            ",",
            "-printf",
            "%p %s\n",
        ],
    );
    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .map(|line| line.split(' ').next().unwrap())
            .collect::<Vec<_>>(),
        ["tree", "tree/sub", "tree/sub/child", "tree/sub/child/leaf"],
        "{output:?}"
    );
}

#[test]
fn a_dotdot_that_leaves_and_reenters_coverage_still_resolves() {
    // R3 #2: the resolver's `inside` flag meant "has ever entered coverage",
    // so stepping outside the indexed root via `..` and back in looked like
    // a missing child inside coverage. A missing child must still fail.
    let tree = SafetyTree::new("dotdot-leave-and-reenter");
    fs::create_dir(tree.0.join("root")).unwrap();
    fs::write(tree.0.join("root/file"), b"").unwrap();
    tree.index(&["root"]);

    let output = tree.catalog(&["root/../root/file", "-print"]);
    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        output.stdout,
        b"root/../root/file\n".as_slice(),
        "{output:?}"
    );

    // Round 2's fix must hold: a missing component inside coverage still
    // errors even though it is followed by a `..`.
    let output = tree.catalog(&["root/missing/../file", "-print"]);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert_eq!(output.stdout, b"".as_slice(), "{output:?}");
}

// ── output write errors name the target that failed ──

const FULL: &str = "No space left on device (os error 28)";

#[test]
fn a_stdout_write_error_says_writing_stdout_once() {
    // The start is `d`, not `.`: the label is the target, never an entry or
    // a placeholder. Without a newline the failed bytes stay in stdout's
    // buffer, where the final flush must not retry and report them again.
    let tree = CommandTree::new("stdout-full");
    fs::write(tree.0.join("d/a"), b"").unwrap();
    for args in [&["-print"][..], &["-printf", "x"]] {
        let output = tree
            .command(&[&["-I", "d"][..], args].concat())
            .stdout(fs::File::create("/dev/full").unwrap())
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(1), "{args:?}: {output:?}");
        assert_eq!(
            String::from_utf8_lossy(&output.stderr),
            format!("ferret: find: writing stdout: {FULL}\n"),
            "{args:?}"
        );
    }
}

#[test]
fn every_failing_output_target_reports_once() {
    // A failed stdout must not hide the file that failed with it.
    let tree = CommandTree::new("both-full");
    fs::write(tree.0.join("d/a"), b"").unwrap();
    let output = tree
        .command(&["-I", "d", "-print", "-fprint", "/dev/full"])
        .stdout(fs::File::create("/dev/full").unwrap())
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        format!("ferret: find: writing stdout: {FULL}\nferret: find: /dev/full: {FULL}\n"),
    );
}

#[test]
fn an_output_file_write_error_names_that_file_once() {
    let tree = CommandTree::new("fprint-full");
    fs::write(tree.0.join("d/a"), b"").unwrap();
    for (primary, extra) in [
        ("-fprint", None),
        ("-fprintf", Some("%p\n")),
        ("-fls", None),
    ] {
        let mut args = vec!["-I", "d", primary, "/dev/full"];
        args.extend(extra);
        let output = tree.run(&args);
        assert_eq!(output.status.code(), Some(1), "{primary}: {output:?}");
        assert!(output.stdout.is_empty(), "{primary}: {output:?}");
        assert_eq!(
            String::from_utf8_lossy(&output.stderr),
            format!("ferret: find: /dev/full: {FULL}\n"),
            "{primary}"
        );
    }
}
