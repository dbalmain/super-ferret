//! Real-binary health diagnostics on private installations. Never inherit the
//! user's index, daemon, policies or log destinations.
#![allow(clippy::unwrap_used)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};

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
        let mut command = Command::new(env!("CARGO_BIN_EXE_ferret"));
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

    fn run(&self, args: &[&str]) -> Output {
        self.command().args(args).output().unwrap()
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
