//! Protocol regressions driven through the real daemon connection.

use super::*;

struct Protocol(Tree);
impl Protocol {
    fn new() -> Self {
        let tree = Tree::new();
        // The original corpus has one file and no nested directory.
        fs::remove_dir_all(tree.base.join("src/nested")).unwrap();
        fs::remove_file(
            tree.base
                .join("src")
                .join(std::ffi::OsString::from_vec(b"bad\xff".to_vec())),
        )
        .unwrap();
        assert!(tree.local(&["index", "src"]).status.success());
        tree.start(&[]);
        Self(tree)
    }
    fn run(&self, input: &[u8]) -> Vec<u8> {
        let (mut peer, _) = self.0.connect();
        let mut output = Vec::new();
        for request in input.split_inclusive(|byte| *byte == b'\n') {
            peer.get_mut().write_all(request).unwrap();
            loop {
                let next = line(&mut peer);
                let done = ["end", "error", "status", "reload"]
                    .iter()
                    .any(|event| field(&next, "event") == Some(event));
                output.extend_from_slice(next.as_bytes());
                if done {
                    break;
                }
            }
        }
        output
    }
}

fn request(id: &str, args: &[&str], cwd: &str) -> Vec<u8> {
    let argv = args
        .iter()
        .map(|arg| format!("\"{}\"", arg.replace('\\', "\\\\").replace('"', "\\\"")))
        .collect::<Vec<_>>()
        .join(",");
    format!("{{\"id\":\"{id}\",\"op\":\"find\",\"cwd\":\"{cwd}\",\"args\":[{argv}]}}\n")
        .into_bytes()
}

fn event_lines(output: &[u8], id: &str) -> Vec<String> {
    String::from_utf8_lossy(output)
        .lines()
        .filter(|line| line.contains(&format!("\"id\":\"{id}\"")))
        .map(str::to_owned)
        .collect()
}

fn field<'a>(line: &'a str, key: &str) -> Option<&'a str> {
    let marker = format!("\"{key}\":\"");
    let tail = line.split_once(&marker)?.1;
    Some(tail.split_once('"')?.0)
}

fn base64(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let a = chunk[0];
        let b = *chunk.get(1).unwrap_or(&0);
        let c = *chunk.get(2).unwrap_or(&0);
        out.push(TABLE[(a >> 2) as usize] as char);
        out.push(TABLE[(((a & 3) << 4) | (b >> 4)) as usize] as char);
        out.push(if chunk.len() > 1 {
            TABLE[(((b & 15) << 2) | (c >> 6)) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[(c & 63) as usize] as char
        } else {
            '='
        });
    }
    out
}

fn decoded_frames(output: &[u8], event: &str) -> Vec<u8> {
    let mut bytes = Vec::new();
    for line in String::from_utf8(output.to_vec()).unwrap().lines() {
        if field(line, "event") != Some(event) {
            continue;
        }
        let encoded = field(line, "bytes_base64").unwrap();
        let alphabet = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        for chunk in encoded.as_bytes().chunks(4) {
            let value = |b| alphabet.iter().position(|byte| *byte == b).unwrap_or(0) as u8;
            let [a, b, c, d] = [
                value(chunk[0]),
                value(chunk[1]),
                value(chunk[2]),
                value(chunk[3]),
            ];
            bytes.push(a << 2 | b >> 4);
            if chunk[2] != b'=' {
                bytes.push(b << 4 | c >> 2);
            }
            if chunk[3] != b'=' {
                bytes.push(c << 6 | d);
            }
        }
    }
    bytes
}

#[test]
fn resident_search_and_find_emit_tagged_blocks_and_recover_after_bad_lines() {
    let tree = Protocol::new();
    let input = b"{\"id\":\"s\",\"op\":\"search\",\"args\":[\"case:main\"]}\nnot-json\n{\"id\":\"f\",\"op\":\"find\",\"args\":[\"src\",\"-name\",\"*.rs\",\"-print0\"]}\n{\"id\":\"z\",\"op\":\"status\",\"args\":[]}\n";
    let input = String::from_utf8(input.to_vec()).unwrap().replace(
        "\"op\":\"find\"",
        &format!("\"cwd\":\"{}\",\"op\":\"find\"", tree.0.base.display()),
    );
    let output = tree.run(input.as_bytes());
    let text = String::from_utf8(output).unwrap();
    assert!(text.contains("\"id\":\"s\",\"event\":\"begin\""));
    assert!(text.contains("\"id\":\"s\",\"event\":\"row\""));
    assert!(text.contains("\"id\":\"s\",\"event\":\"end\",\"exit\":0"));
    assert!(text.contains("\"id\":null,\"event\":\"error\""));
    assert!(text.contains("\"id\":\"f\",\"event\":\"stdout\""));
    assert!(text.contains("\"id\":\"z\",\"event\":\"status\""));
}

#[test]
fn find_frames_match_cli_bytes_for_a_find_compat_style_corpus() {
    let tree = Protocol::new();
    let cases: &[&[&str]] = &[
        &["src", "-print"],
        &["src", "-print0"],
        &["src", "-type", "f", "-print"],
        &["src", "-name", "*.rs", "-print"],
        &["src", "-iname", "MAIN.RS", "-print"],
        &["src", "-maxdepth", "1", "-print"],
        &["src", "-mindepth", "1", "-print"],
        &["src", "-printf", "%p:%s\\n"],
        &["src", "-printf", "%f\\0"],
        &["src", "-type", "d", "-print"],
        &["src", "-false", "-o", "-print0"],
        &["-I", "src", "-name", "main.rs", "-print"],
        &["-I", ".", "-maxdepth", "0", "-print"],
        &["-I", "src/..", "-maxdepth", "0", "-print"],
        &["-I", "./src/", "-maxdepth", "0", "-print"],
    ];
    let cwd = tree.0.base.to_str().unwrap();
    for (index, args) in cases.iter().enumerate() {
        let mut cli = fixture::command(FERRET, &tree.0.base);
        cli.arg("find").args(*args);
        let expected = cli.output().unwrap();
        let output = tree.run(&request(&format!("f{index}"), args, cwd));
        let lines = event_lines(&output, &format!("f{index}"));
        let records = lines
            .iter()
            .filter(|line| line.contains("\"event\":\"stdout\""))
            .filter_map(|line| {
                line.split_once("\"record\":")?
                    .1
                    .split_once(',')?
                    .0
                    .parse::<u64>()
                    .ok()
            })
            .collect::<std::collections::BTreeSet<_>>();
        let frame_count = lines
            .iter()
            .filter(|line| line.contains("\"event\":\"stdout\""))
            .count();
        assert_eq!(
            records.len(),
            frame_count,
            "duplicate record id in {args:?}"
        );
        let encoded = lines
            .iter()
            .filter_map(|line| field(line, "bytes_base64"))
            .collect::<String>();
        assert_eq!(encoded, base64(&expected.stdout), "argv={args:?}");
        let end = lines
            .iter()
            .find(|line| line.contains("\"event\":\"end\""))
            .unwrap();
        assert!(end.contains("\"exit\":0"), "argv={args:?}: {end}");
    }
}

#[test]
fn socket_statuses_limits_protocol_recovery_and_actual_open_count() {
    let tree = Protocol::new();
    let input = b"{\"id\":\"hit\",\"op\":\"search\",\"args\":[\"case:main\"],\"limit\":1}\n{\"id\":\"miss\",\"op\":\"search\",\"args\":[\"case:absent\"]}\n{\"id\":\"usage\",\"op\":\"search\",\"args\":[\"re:[\"]}\n{\"id\":\"stats\",\"op\":\"status\",\"args\":[]}\n";
    let output = tree.run(input);
    let text = String::from_utf8(output).unwrap();
    for (id, status) in [("hit", 0), ("miss", 1), ("usage", 2)] {
        assert!(
            text.contains(&format!(
                "\"id\":\"{id}\",\"event\":\"end\",\"exit\":{status}"
            )),
            "{text}"
        );
    }
    assert!(text.contains("\"engine_opens\":1"), "{text}");
    assert_eq!(text.matches("\"event\":\"row\"").count(), 1);
    let mut malformed = vec![b'x'; 1_048_577];
    malformed.extend_from_slice(b"\n{\"id\":\"after\",\"op\":\"status\",\"args\":[]}\n");
    let output = tree.run(&malformed);
    let text = String::from_utf8(output).unwrap();
    assert!(text.contains("LineTooLong"));
    assert!(text.contains("\"id\":\"after\",\"event\":\"status\""));
    let mut oversized =
        b"{\"id\":\"large-id\",\"op\":\"status\",\"args\":[],\"padding\":\"".to_vec();
    oversized.extend(std::iter::repeat_n(b'x', 1_048_600));
    oversized.extend_from_slice(b"\"}\n");
    let output = tree.run(&oversized);
    assert!(String::from_utf8_lossy(&output).contains("\"id\":\"large-id\",\"event\":\"error\""));
}

#[test]
fn large_find_record_splits_at_64_kib() {
    let tree = Protocol::new();
    let format = "x".repeat(70_000);
    let args = ["-I", "src", "-maxdepth", "0", "-printf", &format];
    let input = request("large", &args, tree.0.base.to_str().unwrap());
    let output = tree.run(&input);
    let lines = event_lines(&output, "large");
    let frames: Vec<_> = lines
        .iter()
        .filter(|line| line.contains("\"event\":\"stdout\""))
        .collect();
    assert_eq!(frames.len(), 2);
    assert!(frames[0].contains("\"part\":0,\"last\":false"));
    assert!(frames[1].contains("\"part\":1,\"last\":true"));
    assert_eq!(
        field(frames[0], "bytes_base64").unwrap().len(),
        4 * (64 * 1024 / 3 + 1)
    );
}

#[test]
fn non_utf8_search_and_find_operands_are_decoded_from_base64() {
    use std::os::unix::ffi::OsStringExt;
    let tree = Protocol::new();
    let bad = std::ffi::OsString::from_vec(b"bad\xff".to_vec());
    fs::create_dir(tree.0.base.join(&bad)).unwrap();
    let request = format!(
        "{{\"id\":\"bytes\",\"op\":\"find\",\"cwd\":\"{}\",\"args\":[\"-I\",{{\"base64\":\"{}\"}},\"-maxdepth\",\"0\",\"-print0\"]}}\n",
        tree.0.base.display(),
        "YmFk/w=="
    );
    let output = tree.run(request.as_bytes());
    let text = String::from_utf8(output).unwrap();
    assert!(text.contains("\"bytes_base64\":\"YmFk/wA=\""), "{text}");
    let output =
        tree.run(b"{\"id\":\"atom\",\"op\":\"search\",\"args\":[{\"base64\":\"/w==\"}]}\n");
    let text = String::from_utf8(output).unwrap();
    assert!(
        text.contains("\"id\":\"atom\",\"event\":\"end\",\"exit\":1"),
        "{text}"
    );
}

#[test]
fn protocol_grep_refuses_the_cli_refused_colour_multiline_omission() {
    let tree = Protocol::new();
    let args = ["-U", "-M", "3", "--color=always", "main", "src"];
    let cli = fixture::command(FERRET, &tree.0.base)
        .env("FERRET_INDEX", tree.0.base.join("index"))
        .arg("grep")
        .args(args)
        .output()
        .unwrap();
    assert_eq!(cli.status.code(), Some(2), "{cli:?}");
    assert!(cli.stdout.is_empty(), "{cli:?}");
    let argv = args
        .iter()
        .map(|arg| format!("{arg:?}"))
        .collect::<Vec<_>>()
        .join(",");
    let line = format!(
        r#"{{"id":"g","op":"grep","args":[{argv}],"cwd":"{}","grep":{{"color":true,"heading":false,"numbers":false,"tty":false,"threads":1,"pattern_files":[],"temp_dir":"/tmp"}}}}"#,
        tree.0.base.display()
    );
    let output = tree.run(format!("{line}\n").as_bytes());
    let text = String::from_utf8(output.clone()).unwrap();
    assert!(
        text.contains("\"id\":\"g\",\"event\":\"end\",\"exit\":2"),
        "{text}"
    );
    assert_eq!(decoded_frames(&output, "stdout"), b"", "{text}");
    assert_eq!(decoded_frames(&output, "stderr"), cli.stderr, "{text}");
}

fn assert_json_lines(tree: &Tree, bytes: &[u8]) {
    let mut child = fixture::command("python3", &tree.base)
        .args([
            "-c",
            "import json,sys; [json.loads(line) for line in sys.stdin.buffer]",
        ])
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(bytes).unwrap();
    assert!(child.wait().unwrap().success());
}

// Refusal must precede both exec and output-file preparation (review round 1).
#[test]
fn every_host_refusal_precedes_commands_and_output_file_preparation() {
    for (options, expected_error, prompt) in [
        (r#""child_stdin":"null""#, "LocalEffectsRequired", "-exec"),
        (
            r#""capabilities":["local-effects"],"child_stdin":"null""#,
            "LocalEffectsRequired",
            "-ok",
        ),
        (
            r#""capabilities":["local-effects"],"child_stdin":"null""#,
            "LocalEffectsRequired",
            "-okdir",
        ),
        (
            r#""capabilities":["local-effects","interactive"],"child_stdin":"null""#,
            "LocalEffectsRequired",
            "-ok",
        ),
        (
            r#""capabilities":["local-effects","interactive"],"child_stdin":"null""#,
            "LocalEffectsRequired",
            "-okdir",
        ),
        (
            r#""capabilities":["local-effects"],"child_stdin":"inherit""#,
            "ChildStdinOnProtocol",
            "-exec",
        ),
        (
            r#""capabilities":["local-effects"]"#,
            "LocalEffectsRequired",
            "-exec",
        ),
    ] {
        let tree = Protocol::new();
        fs::write(tree.0.base.join("result"), b"do not truncate").unwrap();
        // The unconditional exec and fprint precede the interactive action;
        // validating only when confirm is reached would already mutate.
        let mut input = request(
            "refuse",
            &[
                "src",
                "-exec",
                "touch",
                "MARKER",
                ";",
                "-fprint",
                "result",
                prompt,
                "touch",
                "PROMPT_MARKER",
                ";",
            ],
            tree.0.base.to_str().unwrap(),
        );
        input.truncate(input.len() - 2);
        input.extend_from_slice(format!(",{options}}}\n").as_bytes());
        let output = tree.run(&input);
        assert_json_lines(&tree.0, &output);
        assert!(!tree.0.base.join("MARKER").exists());
        assert!(!tree.0.base.join("src/PROMPT_MARKER").exists());
        assert!(!tree.0.base.join("PROMPT_MARKER").exists());
        assert_eq!(
            fs::read(tree.0.base.join("result")).unwrap(),
            b"do not truncate"
        );
        let lines = event_lines(&output, "refuse");
        assert_eq!(lines.len(), 2, "{options}: {lines:?}");
        assert!(
            lines[1].contains(&format!("\"error\":\"{expected_error}\"")),
            "{options}: {lines:?}"
        );
        assert!(lines[1].contains("\"exit\":1"));
    }
}
