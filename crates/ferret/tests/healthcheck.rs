//! Real-binary health diagnostics on private installations. Never inherit the
//! user's index, daemon, policies or log destinations.
#![allow(clippy::unwrap_used)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

struct Fixture(PathBuf);

impl Fixture {
    fn new(name: &str) -> Self {
        let base =
            std::env::temp_dir().join(format!("ferret-health-{}-{name}", std::process::id()));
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

    fn daemon(&self, build: Option<&str>) -> Daemon {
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
            if build.is_some() && text.contains("other-health-build") || output.status.success() {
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
        Some(1),
        "{}",
        String::from_utf8_lossy(&output.stdout)
    );
    let text = json_lines(&output);
    assert!(text.contains("daemon.reachable"));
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
fn fast_reports_the_corrupt_section_that_local_find_skips() {
    let fixture = Fixture::new("section");
    fixture.index();
    let index = fixture.0.join("data/ferret");
    let catalog = ferret_catalog::Catalog::open(&index).unwrap().unwrap();
    let mut offset = catalog.head_len();
    for (section, len) in catalog.section_sizes() {
        if section == ferret_catalog::Section::Size {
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

#[test]
fn missing_root_warns_and_other_build_is_observed_without_drain() {
    let fixture = Fixture::new("root-build");
    fixture.index();
    fs::rename(fixture.0.join("tree"), fixture.0.join("moved")).unwrap();
    let output = fixture.run(&["healthcheck", "--json"]);
    assert_eq!(
        output.status.code(),
        Some(1),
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
        fixture.run(&["healthcheck"]).status.code() == Some(1)
    });
    assert!(escaped, "no payload byte escaped the fast tier");
    let output = fixture.run(&["healthcheck", "--full", "--json"]);
    assert_eq!(output.status.code(), Some(3));
    let text = json_lines(&output);
    assert!(text.contains("\"check\":\"content.payload\",\"severity\":\"error\""));
    fs::write(&segment, &healthy).unwrap();
    let output = fixture.run(&["healthcheck", "--full", "--json"]);
    assert_eq!(
        output.status.code(),
        Some(1),
        "only the absent daemon warns"
    );
    let text = json_lines(&output);
    assert!(text.contains("\"check\":\"query_log.history\""));
    assert!(text.contains("\"check\":\"policy.scoped\""));
}
