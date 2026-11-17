//! Real-binary health diagnostics on private installations. Never inherit the
//! user's index, daemon, policies or log destinations.
#![allow(clippy::unwrap_used)]

#[path = "support/fixture.rs"]
mod fixture;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

struct Fixture(PathBuf);

impl Fixture {
    fn new(name: &str) -> Self {
        let base = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("ferret-health-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        for dir in [
            "tree", "home", "runtime", "config", "data", "state", "cache",
        ] {
            fs::create_dir_all(base.join(dir)).unwrap();
        }
        fs::set_permissions(base.join("runtime"), fs::Permissions::from_mode(0o700)).unwrap();
        Self(base)
    }

    fn command(&self) -> Command {
        self.configured(env!("CARGO_BIN_EXE_ferret"))
    }

    fn configured(&self, binary: &str) -> Command {
        let mut command = Command::new(binary);
        command
            .arg("--index")
            .arg(self.0.join("data/ferret"))
            .env("HOME", self.0.join("home"))
            .env("XDG_CONFIG_HOME", self.0.join("config"))
            .env("XDG_DATA_HOME", self.0.join("data"))
            .env("XDG_STATE_HOME", self.0.join("state"))
            .env("XDG_CACHE_HOME", self.0.join("cache"))
            .env("XDG_RUNTIME_DIR", self.0.join("runtime"))
            .env("TZ", "UTC0")
            .env("FERRET_NO_DAEMON", "1")
            .env_remove("FERRET_INDEX")
            .env_remove("GIT_CONFIG_GLOBAL")
            .stdin(Stdio::null());
        command
    }

    fn index(&self) {
        fs::write(self.0.join("tree/one.txt"), b"shared token one content").unwrap();
        fs::write(self.0.join("tree/two.txt"), b"shared token two content").unwrap();
        let output = self
            .command()
            .arg("index")
            .arg(self.0.join("tree"))
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    /// Indexes as [`Fixture::index`] does, with phrase pair files on in
    /// the index's settings (D150: they are opt-in).
    fn index_with_pair_files(&self) {
        let index = self.0.join("data/ferret");
        fs::create_dir_all(&index).unwrap();
        fs::write(index.join("settings"), "version = 1\nphrase_filter = on\n").unwrap();
        self.index();
    }

    fn plant_unreadables(&self) {
        let _session = ferret_catalog::WriterSession::open(&self.0.join("data/ferret")).unwrap();
        // Rebuild the content index with a reader that fails every document, as
        // a read that raced a writer does; the catalog keeps both
        // documents live.
        let index = self.0.join("data/ferret");
        let content = index.join("index");
        fs::remove_dir_all(&content).unwrap();
        let catalog = ferret_catalog::Catalog::open(&index).unwrap().unwrap();
        let live = ferret::engine::live_documents(&catalog);
        let view = ferret_index::CatalogView {
            incarnation: catalog.generation().incarnation,
            live: &live,
        };
        let mut writer = ferret_index::IndexWriter::open(&content, &view).unwrap();
        let followed = writer
            .follow(&view, &ferret_index::Budget::unbounded(), &mut |_, _| {
                Err(ferret_index::Fault::Unreadable)
            })
            .unwrap();
        assert_eq!(followed.unreadable, 2);
        drop(writer);
    }

    fn battery(&self) -> PathBuf {
        let power = self.0.join("power");
        fs::create_dir_all(power.join("BAT0")).unwrap();
        fs::write(power.join("BAT0/type"), "Battery\n").unwrap();
        fs::write(power.join("BAT0/status"), "Discharging\n").unwrap();
        power
    }

    fn daemon(&self, build: Option<&str>) -> Daemon {
        self.daemon_with(build, &[])
    }

    fn daemon_with(&self, build: Option<&str>, env: &[(&str, &str)]) -> Daemon {
        let mut command = self.configured(env!("CARGO_BIN_EXE_ferretd"));
        command
            .args(["--idle-ms", "60000"])
            .env_remove("FERRET_NO_DAEMON")
            .env_remove("FERRET_DAEMON_TEST_BUILD")
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        if let Some(build) = build {
            command.env("FERRET_DAEMON_TEST_BUILD", build);
        }
        command.envs(env.iter().copied());
        let child = command.spawn().unwrap();
        let mut daemon = Daemon(child);
        let until = Instant::now() + Duration::from_secs(10);
        while Instant::now() < until {
            assert!(
                daemon.0.try_wait().unwrap().is_none(),
                "fixture daemon exited"
            );
            let output = self.run(&["healthcheck", "--json"]);
            let text = String::from_utf8_lossy(&output.stdout);
            // An absent daemon is healthy too, so readiness is the daemon's
            // own answer, never the exit status alone.
            if text.contains("state ready") && build.is_none_or(|build| text.contains(build)) {
                return daemon;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        panic!(
            "fixture daemon failed to become ready: {}",
            String::from_utf8_lossy(&self.run(&["healthcheck", "--json"]).stdout)
        );
    }

    fn run(&self, args: &[&str]) -> Output {
        self.command().args(args).output().unwrap()
    }
}

struct Daemon(Child);
impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn json_lines(output: &Output) -> String {
    let python = std::env::var_os("FERRET_PYTHON").unwrap_or("python3".into());
    let mut parser = Command::new(python).args(["-c", "import json,sys; rows=[json.loads(s) for s in sys.stdin]; assert rows[-1]['event']=='summary'; assert all(r['v']==1 for r in rows)"])
        .stdin(Stdio::piped()).spawn().unwrap();
    use std::io::Write as _;
    parser
        .stdin
        .take()
        .unwrap()
        .write_all(&output.stdout)
        .unwrap();
    assert!(parser.wait().unwrap().success());
    String::from_utf8(output.stdout.clone()).unwrap()
}

#[test]
fn command_reports_incomplete_installation_and_rejects_repairs() {
    let fixture = Fixture::new("command");
    let output = fixture.run(&["healthcheck", "--json"]);
    assert_eq!(output.status.code(), Some(3));
    let text = json_lines(&output);
    assert!(text.contains("\"exit\":3"));
    assert!(text.contains("no source-byte audit"));
    assert!(!fixture.0.join("runtime/ferret").exists());
    assert!(!fixture.0.join("state/ferret/log.jsonl").exists());
    assert_eq!(
        fixture.run(&["healthcheck", "--fix"]).status.code(),
        Some(2)
    );
    assert_eq!(
        fixture.run(&["healthcheck", "operand"]).status.code(),
        Some(2)
    );
    assert_eq!(fixture.run(&["search", "--full"]).status.code(), Some(2));
    assert_eq!(
        fixture
            .run(&["index", "--rebuild", "directory"])
            .status
            .code(),
        Some(2)
    );
    assert_eq!(
        fixture.run(&["index", "--rebuild", "--json"]).status.code(),
        Some(2)
    );
    assert!(
        String::from_utf8(fixture.run(&["help"]).stdout)
            .unwrap()
            .contains("healthcheck")
    );
}

#[test]
fn fast_checks_healthy_storage_and_absent_daemon_without_mutating_it() {
    let fixture = Fixture::new("healthy");
    fixture.index();
    let log = fixture.0.join("state/ferret/log.jsonl");
    let before = fs::read(&log).unwrap();
    let output = fixture.run(&["healthcheck", "--json"]);
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&output.stdout)
    );
    let text = json_lines(&output);
    assert!(text.contains("\"check\":\"daemon.reachable\",\"severity\":\"info\""));
    assert!(text.contains("all 28 sections"));
    assert_eq!(fs::read(&log).unwrap(), before);
    let _daemon = fixture.daemon(None);
    let output = fixture.run(&["healthcheck", "--json"]);
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&output.stdout)
    );
    json_lines(&output);
}

#[test]
fn fast_names_each_unreadable_document_and_what_opening_it_says_now() {
    let fixture = Fixture::new("unreadable");
    fixture.index();
    fixture.plant_unreadables();
    let private = fixture.0.join("tree/two.txt");
    fs::set_permissions(&private, fs::Permissions::from_mode(0o000)).unwrap();
    let output = fixture.run(&["healthcheck", "--json"]);
    fs::set_permissions(&private, fs::Permissions::from_mode(0o600)).unwrap();
    assert_eq!(output.status.code(), Some(1));
    let text = json_lines(&output);
    let rows: Vec<_> = text
        .lines()
        .filter(|row| row.contains("\"check\":\"coverage.unreadable\""))
        .collect();
    assert_eq!(rows.len(), 2, "{text}");
    let row = |name: &str| *rows.iter().find(|row| row.contains(name)).unwrap();
    assert!(row("one.txt").contains("it opens now"), "{text}");
    assert!(
        row("two.txt").contains("opening it now fails: Permission denied"),
        "{text}"
    );
    // Carry the same content hashes through a real full pass. Search
    // can verify uncovered documents too, so also require the marker to go.
    let output = fixture.run(&["index"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let search = fixture.run(&["search", "text:shared"]);
    assert!(search.status.success());
    let paths = String::from_utf8(search.stdout).unwrap();
    assert!(
        paths.contains("one.txt") && paths.contains("two.txt"),
        "{paths}"
    );
    let health = fixture.run(&["healthcheck", "--json"]);
    assert!(!json_lines(&health).contains("coverage.unreadable"));
}

#[test]
fn fast_reports_the_corrupt_section_that_local_find_skips() {
    let fixture = Fixture::new("section");
    fixture.index();
    let index = fixture.0.join("data/ferret");
    let catalog = ferret_catalog::Catalog::open(&index).unwrap().unwrap();
    let mut offset = catalog.head_len();
    for (section, len) in catalog.section_sizes() {
        if section.is_size() {
            break;
        }
        offset += len;
    }
    let path = ferret_catalog::Catalog::snapshot_path(&index)
        .unwrap()
        .unwrap();
    let mut bytes = fs::read(&path).unwrap();
    bytes[offset as usize] ^= 1;
    fs::write(path, bytes).unwrap();
    let find = fixture
        .command()
        .args(["find", "-name", "one.txt"])
        .current_dir(fixture.0.join("tree"))
        .output()
        .unwrap();
    assert!(find.status.success());
    let output = fixture.run(&["healthcheck", "--json"]);
    assert_eq!(output.status.code(), Some(3));
    let text = json_lines(&output);
    assert!(text.contains("catalog.size"));
}

/// An unusable `phrase_filter` value is a settings warning that names the
/// key and says the phrase filter is off until it is corrected.
#[test]
fn an_invalid_phrase_filter_is_a_settings_warning() {
    let fixture = Fixture::new("bad-phrase-filter");
    fixture.index();
    let settings = fixture.0.join("data/ferret/settings");
    let text = fs::read_to_string(&settings).unwrap();
    fs::write(
        &settings,
        text.replace("# phrase_filter = on", "phrase_filter = yes"),
    )
    .unwrap();
    let text = json_lines(&fixture.run(&["healthcheck", "--json"]));
    let finding = text
        .lines()
        .find(|line| line.contains("\"check\":\"config.settings\""))
        .unwrap_or_else(|| panic!("{text}"));
    assert!(finding.contains("\"severity\":\"warning\""), "{finding}");
    assert!(
        finding.contains("phrase_filter must be `on` or `off`, not `yes`"),
        "{finding}"
    );
    assert!(finding.contains("phrase pair files off"), "{finding}");
}

/// Without phrase pair files (D150's default), a `.pair` file named for a
/// selected segment is not selected: the inventory counts it as a
/// candidate, as the writer's cleanup would remove it.
#[test]
fn a_pair_file_beside_a_segment_without_one_is_unselected() {
    let fixture = Fixture::new("stray-pair");
    fixture.index();
    let content = fixture.0.join("data/ferret/index");
    let segment = fs::read_dir(&content)
        .unwrap()
        .map(|e| e.unwrap().path())
        .find(|p| p.extension().is_some_and(|e| e == "seg"))
        .unwrap();
    let text = json_lines(&fixture.run(&["healthcheck", "--json"]));
    assert_eq!(
        text.matches("\"0 temporary/unselected").count(),
        2,
        "{text}"
    );
    fs::write(segment.with_extension("pair"), b"stray").unwrap();
    let text = json_lines(&fixture.run(&["healthcheck", "--json"]));
    assert_eq!(
        text.matches("\"1 temporary/unselected").count(),
        1,
        "{text}"
    );
}

/// A pair file that fails its checks is a warning naming the count and what
/// clears it; a selected pair file is never an unselected candidate.
#[test]
fn fast_reports_a_degraded_phrase_filter_and_counts_pair_files_as_selected() {
    let fixture = Fixture::new("pairs");
    fixture.index_with_pair_files();
    let output = fixture.run(&["healthcheck", "--json"]);
    assert_eq!(output.status.code(), Some(0));
    let text = json_lines(&output);
    assert!(text.contains("\"check\":\"content.pairs\",\"severity\":\"info\""));
    // One inventory row each for the data and content directories.
    assert_eq!(
        text.matches("\"0 temporary/unselected").count(),
        2,
        "{text}"
    );
    let content = fixture.0.join("data/ferret/index");
    let pairs: Vec<_> = fs::read_dir(&content)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|e| e == "pair"))
        .collect();
    assert_eq!(pairs.len(), 1);
    // The last byte is in the checksummed sums section that open verifies.
    let mut bytes = fs::read(&pairs[0]).unwrap();
    *bytes.last_mut().unwrap() ^= 1;
    fs::write(&pairs[0], bytes).unwrap();
    let output = fixture.run(&["healthcheck", "--json"]);
    assert_eq!(output.status.code(), Some(1));
    let text = json_lines(&output);
    assert!(
        text.contains(
            "\"check\":\"content.pairs\",\"severity\":\"warning\",\"outcome\":\"observed\""
        ),
        "{text}"
    );
    assert!(text.contains("1 degraded phrase filter files"));
    assert!(text.contains("ferret index --rebuild clears them"));
    let status = fixture.run(&["status", "--json"]);
    assert!(
        String::from_utf8(status.stdout)
            .unwrap()
            .contains("\"degraded_pair_files\":1")
    );
}

#[test]
fn missing_root_fails_and_other_build_is_observed_without_drain() {
    let fixture = Fixture::new("root-build");
    fixture.index();
    fs::rename(fixture.0.join("tree"), fixture.0.join("moved")).unwrap();
    let output = fixture.run(&["healthcheck", "--json"]);
    assert_eq!(
        output.status.code(),
        Some(3),
        "{}",
        String::from_utf8_lossy(&output.stdout)
    );
    assert!(json_lines(&output).contains("roots.access"));
    fs::rename(fixture.0.join("moved"), fixture.0.join("tree")).unwrap();
    let mut daemon = fixture.daemon(Some("other-health-build"));
    let output = fixture.run(&["healthcheck", "--json"]);
    assert_eq!(output.status.code(), Some(1));
    assert!(json_lines(&output).contains("other-health-build"));
    assert!(
        daemon.0.try_wait().unwrap().is_none(),
        "healthcheck drained the daemon"
    );
}

#[test]
fn zone_fifo_cannot_block_health_or_find_and_reports_fallback() {
    let fixture = Fixture::new("zone-fifo");
    fixture.index();
    let fifo = fixture.0.join("zone");
    assert!(
        Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap()
            .success()
    );
    let mut command = Command::new("timeout");
    command.args(["5s", env!("CARGO_BIN_EXE_ferret")]);
    // Copy the same private environment; only the executable wrapper differs.
    let configured = fixture.command();
    command.args(configured.get_args());
    for (key, value) in configured.get_envs() {
        if let Some(value) = value {
            command.env(key, value);
        } else {
            command.env_remove(key);
        }
    }
    let output = command
        .args(["healthcheck", "--json"])
        .env("TZ", &fifo)
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert!(json_lines(&output).contains("zone is not a regular file"));
    let output = fixture
        .command()
        .args(["find", "-printf", "%TY\n"])
        .current_dir(fixture.0.join("tree"))
        .env("TZ", &fifo)
        .output()
        .unwrap();
    assert!(output.status.success());
}

#[test]
fn full_finds_payload_damage_the_fast_tier_leaves_to_it() {
    let fixture = Fixture::new("payload");
    fixture.index();
    let dir = fixture.0.join("data/ferret/index");
    let segment = fs::read_dir(&dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| path.extension().is_some_and(|e| e == "seg"))
        .unwrap();
    let healthy = fs::read(&segment).unwrap();
    // The fast tier checks the head, block index and sums; a byte in the
    // chunked payload between them is only read by --full. Find one by
    // flipping candidates until the fast tier stays clean, then require full
    // to fail on it: a fast tier that read payload, or a full tier that did
    // not, both fail this test.
    // The segment is left holding the first flip the fast tier passed.
    let escaped = (0..healthy.len()).any(|at| {
        let mut bytes = healthy.clone();
        bytes[at] ^= 0xff;
        fs::write(&segment, &bytes).unwrap();
        fixture.run(&["healthcheck"]).status.code() == Some(0)
    });
    assert!(escaped, "no payload byte escaped the fast tier");
    let output = fixture.run(&["healthcheck", "--full", "--json"]);
    assert_eq!(output.status.code(), Some(3));
    let text = json_lines(&output);
    assert!(text.contains("\"check\":\"content.payload\",\"severity\":\"error\""));
    fs::write(&segment, &healthy).unwrap();
    let output = fixture.run(&["healthcheck", "--full", "--json"]);
    assert_eq!(output.status.code(), Some(0), "an absent daemon is healthy");
    let text = json_lines(&output);
    assert!(text.contains("\"check\":\"query_log.history\""));
    assert!(text.contains("\"check\":\"policy.scoped\""));
    assert!(text.contains("\"check\":\"catalog.names\",\"severity\":\"info\""));
}

/// A damaged pair-file chunk is read only by --full, which counts it into
/// the same `content.pairs` warning; the fast tier checks resident sections.
#[test]
fn full_counts_a_damaged_pair_chunk_the_fast_tier_leaves_to_it() {
    let fixture = Fixture::new("pair-payload");
    fixture.index_with_pair_files();
    let dir = fixture.0.join("data/ferret/index");
    let pair = fs::read_dir(&dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| path.extension().is_some_and(|e| e == "pair"))
        .unwrap();
    let healthy = fs::read(&pair).unwrap();
    // As for segment payload: the file is left holding the first flip the
    // fast tier passed, which must lie in a chunk only --full reads.
    let escaped = (0..healthy.len()).any(|at| {
        let mut bytes = healthy.clone();
        bytes[at] ^= 0xff;
        fs::write(&pair, &bytes).unwrap();
        fixture.run(&["healthcheck"]).status.code() == Some(0)
    });
    assert!(escaped, "no pair byte escaped the fast tier");
    let output = fixture.run(&["healthcheck", "--full", "--json"]);
    assert_eq!(output.status.code(), Some(1));
    let text = json_lines(&output);
    assert!(
        text.contains(
            "\"check\":\"content.pairs\",\"severity\":\"warning\",\"outcome\":\"observed\""
        ),
        "{text}"
    );
    assert!(
        text.contains("0 degraded phrase filter files, 1 damaged chunks"),
        "{text}"
    );
    assert_eq!(text.matches("\"check\":\"content.pairs\"").count(), 1);
    fs::write(&pair, &healthy).unwrap();
    let output = fixture.run(&["healthcheck", "--full", "--json"]);
    assert_eq!(output.status.code(), Some(0));
    let text = json_lines(&output);
    assert!(
        text.contains("0 degraded phrase filter files, 0 damaged chunks"),
        "{text}"
    );
}

/// The `policy.scoped` and `query_log.history` rows of a full run.
fn full_rows(fixture: &Fixture) -> Vec<String> {
    let output = fixture.run(&["healthcheck", "--full", "--json"]);
    json_lines(&output)
        .lines()
        .filter(|row| row.contains("policy.scoped") || row.contains("query_log.history"))
        .map(str::to_owned)
        .collect()
}

#[test]
fn full_history_counts_each_kind_of_line_without_printing_it() {
    let fixture = Fixture::new("history");
    fixture.index();
    let log = fixture.0.join("state/ferret/log.jsonl");
    let mut bytes = fs::read(&log).unwrap();
    let indexed = bytes.iter().filter(|&&b| b == b'\n').count();
    bytes.extend_from_slice(b"{\"v\":1,\"cmd\":\"search\",\"at_ms\":5,\"query\":\"secret\"}\n");
    bytes.extend_from_slice(b"not json secret\n");
    bytes.extend_from_slice(b"{\"v\":1}\n");
    bytes.extend_from_slice(b"{\"v\":9,\"cmd\":\"search\"}\n");
    // Valid JSON over the parser's limit is counted apart, not as malformed.
    bytes.extend_from_slice(b"{\"v\":1,\"cmd\":\"search\",\"at_ms\":5,\"q\":\"");
    bytes.resize(bytes.len() + (2 << 20), b'x');
    bytes.extend_from_slice(b"\"}\n{\"v\":1,\"cm");
    fs::write(&log, &bytes).unwrap();
    let rows = full_rows(&fixture);
    let history = rows
        .iter()
        .find(|row| row.contains("query_log.history"))
        .unwrap();
    let lines = indexed + 5;
    assert!(
        history.contains(&format!(
            "{lines} complete lines in {} bytes: 2 malformed or missing the v1 envelope, \
             1 of another version, 1 over 1048576 bytes left unparsed; a 10-byte \
             trailing fragment",
            bytes.len()
        )),
        "{history}"
    );
    assert!(history.contains("\"severity\":\"warning\""));
    assert!(!rows.iter().any(|row| row.contains("secret")));
}

#[test]
fn full_policy_reports_a_directory_that_no_longer_opens() {
    let fixture = Fixture::new("unopened");
    let sub = fixture.0.join("tree/sub/deeper");
    fs::create_dir_all(&sub).unwrap();
    fixture.index();
    let sub = fixture.0.join("tree/sub");
    fs::set_permissions(&sub, fs::Permissions::from_mode(0o000)).unwrap();
    let rows = full_rows(&fixture);
    let exit = fixture.run(&["healthcheck", "--full"]).status.code();
    fs::set_permissions(&sub, fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(exit, Some(3), "an incomplete required check is an error");
    let unopened = rows
        .iter()
        .find(|row| row.contains("\"outcome\":\"unopened\""))
        .unwrap_or_else(|| panic!("{rows:?}"));
    assert!(unopened.contains("\"severity\":\"error\""), "{unopened}");
    assert!(unopened.contains("and 1 catalogued directories below it"));
    assert!(
        rows.iter()
            .any(|row| row.contains("1 directories did not open, hiding 1 below them")),
        "{rows:?}"
    );
}

#[test]
fn full_policy_reads_grep_inputs_behind_a_symlinked_git() {
    let fixture = Fixture::new("grep-git");
    let gitdir = fixture.0.join("gitdir");
    fs::create_dir_all(gitdir.join("info")).unwrap();
    fs::create_dir_all(fixture.0.join("tree/repo")).unwrap();
    std::os::unix::fs::symlink(&gitdir, fixture.0.join("tree/repo/.git")).unwrap();
    fixture.index();
    let clean = full_rows(&fixture);
    assert!(
        clean.iter().any(|row| row.contains("0 faults")),
        "{clean:?}"
    );
    // Over the ignore-input cap: only grep follows the symlink to read it.
    fs::write(gitdir.join("info/exclude"), vec![b'#'; (1 << 20) + 1]).unwrap();
    let rows = full_rows(&fixture);
    assert!(
        rows.iter()
            .any(|row| row.contains("\"outcome\":\"failed\"") && row.contains("exclude")),
        "{rows:?}"
    );
}

// Rebuilding must use the existing catalog, preserving roots/settings
// and deriving all postings again, both locally and through its writer owner.
#[test]
fn rebuild_preserves_searches_and_covers_unreadables_locally_and_in_the_daemon() {
    for daemon in [false, true] {
        let fixture = Fixture::new(if daemon {
            "rebuild-daemon"
        } else {
            "rebuild-local"
        });
        fixture.index();
        let queries = ["text:shared", "text:one", "text:two"];
        let before: Vec<_> = queries
            .iter()
            .map(|query| {
                let output = fixture.run(&["search", query]);
                assert!(output.status.success(), "{output:?}");
                output.stdout
            })
            .collect();
        let roots = fixture.run(&["roots", "list"]).stdout;
        let index = fixture.0.join("data/ferret");
        let settings = fs::read(index.join("settings")).unwrap();
        let catalog = ferret_catalog::Catalog::open(&index).unwrap().unwrap();
        let incarnation = catalog.generation().incarnation;
        let next_doc = catalog.next_doc();
        fixture.plant_unreadables();
        assert!(
            json_lines(&fixture.run(&["healthcheck", "--json"])).contains("coverage.unreadable")
        );
        // Pause background refresh while keeping the explicit command lane
        // runnable, so the daemon cannot repair the fault before rebuild.
        let power = fixture.battery();
        // Content-only rebuild must not discover a new catalog document.
        fs::write(fixture.0.join("tree/new.txt"), "uncatalogued").unwrap();
        let _daemon = daemon.then(|| {
            fixture.daemon_with(None, &[("FERRET_SIGNAL_POWER", power.to_str().unwrap())])
        });
        if daemon {
            assert!(
                json_lines(&fixture.run(&["healthcheck", "--json"]))
                    .contains("coverage.unreadable")
            );
        }
        let mut command = fixture.command();
        command.args(["index", "--rebuild"]);
        if daemon {
            command.env_remove("FERRET_NO_DAEMON");
        }
        let output = command.output().unwrap();
        assert!(output.status.success(), "{output:?}");
        assert_eq!(output.stdout, b"content index rebuilt\n");
        for (query, expected) in queries.iter().zip(&before) {
            let mut command = fixture.command();
            command.args(["search", query]);
            if daemon {
                command.env_remove("FERRET_NO_DAEMON");
            }
            let output = command.output().unwrap();
            assert!(output.status.success(), "{output:?}");
            assert_eq!(&output.stdout, expected);
        }
        let manifest = ferret_index::Manifest::read(&index.join("index"))
            .unwrap()
            .unwrap();
        assert!(manifest.unreadable.is_empty());
        assert_eq!(manifest.frontier, next_doc.0);
        assert!(
            !json_lines(&fixture.run(&["healthcheck", "--json"])).contains("coverage.unreadable")
        );
        assert_eq!(fixture.run(&["roots", "list"]).stdout, roots);
        assert_eq!(fs::read(index.join("settings")).unwrap(), settings);
        let after = ferret_catalog::Catalog::open(&index).unwrap().unwrap();
        assert_eq!(after.generation().incarnation, incarnation);
        assert_eq!(after.next_doc(), next_doc);
    }
}

#[test]
fn a_daemon_full_index_and_backstop_retry_unchanged_unreadables() {
    for backstop in [false, true] {
        let fixture = Fixture::new(if backstop {
            "retry-backstop"
        } else {
            "retry-command"
        });
        fixture.index();
        fixture.plant_unreadables();
        let power = fixture.battery();
        let _daemon = if backstop {
            fixture.daemon(None)
        } else {
            fixture.daemon_with(None, &[("FERRET_SIGNAL_POWER", power.to_str().unwrap())])
        };
        if !backstop {
            assert!(
                json_lines(&fixture.run(&["healthcheck", "--json"]))
                    .contains("coverage.unreadable")
            );
            let output = fixture
                .command()
                .arg("index")
                .env_remove("FERRET_NO_DAEMON")
                .output()
                .unwrap();
            assert!(output.status.success(), "{output:?}");
        }
        let until = Instant::now() + Duration::from_secs(10);
        loop {
            let manifest = ferret_index::Manifest::read(&fixture.0.join("data/ferret/index"))
                .unwrap()
                .unwrap();
            if manifest.unreadable.is_empty() {
                break;
            }
            assert!(
                Instant::now() < until,
                "full pass did not retry: {manifest:?}"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        // The manifest rename precedes resident-view adoption. A startup
        // backstop has no command reply to establish that adoption boundary.
        let output = loop {
            let output = fixture
                .command()
                .args(["search", "text:shared"])
                .env_remove("FERRET_NO_DAEMON")
                .output()
                .unwrap();
            if output.status.success() {
                break output;
            }
            assert!(
                Instant::now() < until,
                "resident retry did not finish; backstop={backstop}: {output:?}"
            );
            std::thread::sleep(Duration::from_millis(20));
        };
        let paths = String::from_utf8(output.stdout).unwrap();
        assert!(
            paths.contains("one.txt") && paths.contains("two.txt"),
            "{paths}"
        );
        assert!(
            !json_lines(&fixture.run(&["healthcheck", "--json"])).contains("coverage.unreadable")
        );
    }
}

#[test]
#[cfg(debug_assertions)]
fn daemon_queries_keep_old_postings_while_rebuild_has_empty_disk_coverage() {
    let fixture = Fixture::new("rebuild-query");
    for doc in 0..20 {
        fs::write(
            fixture.0.join(format!("tree/{doc}.txt")),
            format!("shared marker{doc}"),
        )
        .unwrap();
    }
    fixture.index();
    let before = fixture.run(&["search", "text:shared"]);
    assert!(before.status.success(), "{before:?}");
    let expected = before.stdout;
    let gate = fixture.0.join("gate");
    fs::create_dir(&gate).unwrap();
    fs::write(gate.join("explicit"), b"hold").unwrap();
    let _daemon = fixture.daemon_with(
        None,
        &[("FERRET_CONTENT_TEST_GATE", gate.to_str().unwrap())],
    );
    let child = fixture
        .command()
        .args(["index", "--rebuild"])
        .env_remove("FERRET_NO_DAEMON")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut rebuild = Daemon(child);
    let until = Instant::now() + Duration::from_secs(10);
    while !gate.join("explicit.reached").exists() {
        assert!(
            rebuild.0.try_wait().unwrap().is_none(),
            "rebuild ended before checkpoint"
        );
        assert!(Instant::now() < until, "rebuild did not reach checkpoint");
        std::thread::sleep(Duration::from_millis(10));
    }
    let manifest = ferret_index::Manifest::read(&fixture.0.join("data/ferret/index"))
        .unwrap()
        .unwrap();
    assert_eq!(manifest.frontier, 0);
    let output = fixture
        .command()
        .args(["search", "text:shared"])
        .env_remove("FERRET_NO_DAEMON")
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(output.stdout, expected);
    fs::remove_file(gate.join("explicit")).unwrap();
    assert!(rebuild.0.wait().unwrap().success());
    let output = fixture
        .command()
        .args(["search", "text:shared"])
        .env_remove("FERRET_NO_DAEMON")
        .output()
        .unwrap();
    assert_eq!(output.stdout, expected);
}

#[test]
fn local_rebuild_starts_the_resident_unless_disabled() {
    let fixture = Fixture::new("rebuild-spawn");
    fixture.index();
    let launcher = fixture.0.join("daemon-launcher");
    fs::write(
        &launcher,
        "#!/bin/sh\nprintf '%s\\n' \"$@\" > \"$0.args\"\n",
    )
    .unwrap();
    fs::set_permissions(&launcher, fs::Permissions::from_mode(0o700)).unwrap();
    let output = fixture
        .command()
        .args(["index", "--rebuild"])
        .env_remove("FERRET_NO_DAEMON")
        .env("FERRET_DAEMON_BIN", &launcher)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let args = launcher.with_file_name("daemon-launcher.args");
    let expected = format!("--index\n{}\n", fixture.0.join("data/ferret").display());
    let until = Instant::now() + Duration::from_secs(10);
    while fs::read_to_string(&args).ok().as_deref() != Some(expected.as_str()) {
        assert!(
            Instant::now() < until,
            "local rebuild did not start the resident with its index"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    fs::remove_file(&args).unwrap();
    let output = fixture
        .command()
        .args(["index", "--rebuild"])
        .env("FERRET_DAEMON_BIN", &launcher)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert!(!args.exists(), "FERRET_NO_DAEMON must suppress startup");
}

#[test]
#[cfg(debug_assertions)]
fn interrupted_daemon_rebuild_names_the_resuming_command() {
    use std::io::{BufRead, Read, Write};

    let fixture = Fixture::new("rebuild-interrupted");
    for doc in 0..20 {
        fs::write(
            fixture.0.join(format!("tree/{doc}.txt")),
            format!("shared marker{doc}"),
        )
        .unwrap();
    }
    fixture.index();
    let gate = fixture.0.join("gate");
    fs::create_dir(&gate).unwrap();
    fs::write(gate.join("explicit"), b"hold").unwrap();
    let mut daemon = fixture.daemon_with(
        None,
        &[("FERRET_CONTENT_TEST_GATE", gate.to_str().unwrap())],
    );
    let child = fixture
        .command()
        .args(["index", "--rebuild"])
        .env_remove("FERRET_NO_DAEMON")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut rebuild = Daemon(child);
    let until = Instant::now() + Duration::from_secs(10);
    while !gate.join("explicit.reached").exists() {
        assert!(rebuild.0.try_wait().unwrap().is_none());
        assert!(Instant::now() < until, "rebuild did not reach checkpoint");
        std::thread::sleep(Duration::from_millis(10));
    }
    let socket = fs::read_dir(fixture.0.join("runtime/ferret"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| path.extension().is_some_and(|ext| ext == "sock"))
        .unwrap();
    let mut socket = std::io::BufReader::new(fixture::connect_socket(socket).unwrap());
    socket
        .get_ref()
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    socket.read_line(&mut String::new()).unwrap();
    socket.get_mut().write_all(b"{\"op\":\"drain\"}\n").unwrap();
    assert_eq!(rebuild.0.wait().unwrap().code(), Some(3));
    let mut stderr = String::new();
    rebuild
        .0
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut stderr)
        .unwrap();
    assert!(
        stderr.contains("interrupted (daemon stopping); run ferret index again"),
        "{stderr}"
    );
    while daemon.0.try_wait().unwrap().is_none() {
        assert!(Instant::now() < until, "daemon did not drain");
        std::thread::sleep(Duration::from_millis(10));
    }
    // The suggested plain full pass resumes the partial frontier successfully.
    assert!(fixture.run(&["index"]).status.success());
    assert!(fixture.run(&["search", "text:shared"]).status.success());
}
