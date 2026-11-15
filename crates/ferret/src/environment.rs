//! The host's process environment snapshot. All host variable reads live here;
//! callers retain parsing/default rules and pass library inputs in options.

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::sync::OnceLock;

pub(crate) struct Environment {
    pub additional_memory_bytes: Option<OsString>,
    pub backstop_ms: Option<OsString>,
    pub battery_pause: Option<OsString>,
    pub bulk_bytes_per_second: Option<OsString>,
    pub checkpoint_disk_bytes: Option<OsString>,
    pub checkpoint_memory_bytes: Option<OsString>,
    #[cfg(debug_assertions)]
    pub content_test_gate: Option<OsString>,
    pub daemon_bin: Option<OsString>,
    pub daemon_idle_ms: Option<OsString>,
    #[cfg(debug_assertions)]
    pub daemon_load_delay_ms: Option<OsString>,
    pub daemon_startup_ms: Option<OsString>,
    #[cfg(debug_assertions)]
    pub daemon_test_accept_error: Option<OsString>,
    #[cfg(debug_assertions)]
    pub daemon_test_build: Option<OsString>,
    #[cfg(debug_assertions)]
    pub daemon_test_context: Option<OsString>,
    #[cfg(debug_assertions)]
    pub daemon_test_format: Option<OsString>,
    #[cfg(debug_assertions)]
    pub daemon_test_load_gate: Option<OsString>,
    #[cfg(debug_assertions)]
    pub daemon_test_pin_gate: Option<OsString>,
    #[cfg(debug_assertions)]
    pub daemon_test_reader_exit_delay_ms: Option<OsString>,
    #[cfg(debug_assertions)]
    pub daemon_test_stats_reached: Option<OsString>,
    #[cfg(debug_assertions)]
    pub daemon_test_stop_delay_ms: Option<OsString>,
    pub full_memory_bytes: Option<OsString>,
    pub grep_fallback: Option<OsString>,
    pub index: Option<OsString>,
    pub index_nice: Option<OsString>,
    pub index_workers: Option<OsString>,
    pub memory_floor_bytes: Option<OsString>,
    pub no_daemon: Option<OsString>,
    pub poll_ms: Option<OsString>,
    pub search_threads: Option<OsString>,
    pub signal_power: Option<OsString>,
    pub signal_proc: Option<OsString>,
    pub stale_notice: Option<OsString>,
    pub watch_cap: Option<OsString>,
    #[cfg(debug_assertions)]
    pub watch_test_refresh_delay_ms: Option<OsString>,
    #[cfg(debug_assertions)]
    pub watch_test_scopes: Option<OsString>,
    #[cfg(debug_assertions)]
    pub writer_test_command_delay_ms: Option<OsString>,
    pub git_config_global: Option<OsString>,
    pub home: Option<OsString>,
    pub no_color: Option<OsString>,
    pub ripgrep_config_path: Option<OsString>,
    pub term: Option<OsString>,
    pub xdg_cache_home: Option<OsString>,
    pub xdg_config_home: Option<OsString>,
    pub xdg_data_home: Option<OsString>,
    pub xdg_runtime_dir: Option<OsString>,
    pub xdg_state_home: Option<OsString>,
    #[cfg(debug_assertions)]
    pub test_grep_append_path: Option<OsString>,
    #[cfg(debug_assertions)]
    pub test_grep_append_bytes: Option<OsString>,
    pub path: Option<OsString>,
    pub cwd: Option<std::sync::Arc<std::path::PathBuf>>,
    pub temp_dir: std::sync::Arc<std::path::Path>,
    pub environment_bytes: usize,
    #[cfg(debug_assertions)]
    pub crawl_test_gate: Option<OsString>,
    pub test_injections: bool,
    pub desktop_session: bool,
}

pub(crate) fn get() -> &'static Environment {
    static ENVIRONMENT: OnceLock<Environment> = OnceLock::new();
    ENVIRONMENT.get_or_init(read)
}

fn read() -> Environment {
    use std::os::unix::ffi::OsStrExt;
    let mut values = BTreeMap::new();
    let mut environment_bytes = 0;
    for (key, value) in std::env::vars_os() {
        environment_bytes += ferret_query::find::environment_entry_bytes(&key, &value);
        // getenv selects the first occurrence; ARG_MAX charges every one.
        values.entry(key).or_insert(value);
    }
    let temp_dir = values.remove(std::ffi::OsStr::new("TMPDIR")).map_or_else(
        || std::path::PathBuf::from(ferret_query::find::DEFAULT_TEMP_DIR),
        std::path::PathBuf::from,
    );
    let test_injections = values
        .keys()
        .any(|key| key.as_bytes().starts_with(b"FERRET_TEST_"));
    let desktop_session = ["DISPLAY", "WAYLAND_DISPLAY", "XDG_SESSION_TYPE"]
        .iter()
        .any(|name| values.contains_key(std::ffi::OsStr::new(name)));
    Environment {
        additional_memory_bytes: values
            .remove(std::ffi::OsStr::new("FERRET_ADDITIONAL_MEMORY_BYTES")),
        backstop_ms: values.remove(std::ffi::OsStr::new("FERRET_BACKSTOP_MS")),
        battery_pause: values.remove(std::ffi::OsStr::new("FERRET_BATTERY_PAUSE")),
        bulk_bytes_per_second: values.remove(std::ffi::OsStr::new("FERRET_BULK_BYTES_PER_SECOND")),
        checkpoint_disk_bytes: values.remove(std::ffi::OsStr::new("FERRET_CHECKPOINT_DISK_BYTES")),
        checkpoint_memory_bytes: values
            .remove(std::ffi::OsStr::new("FERRET_CHECKPOINT_MEMORY_BYTES")),
        #[cfg(debug_assertions)]
        content_test_gate: values.remove(std::ffi::OsStr::new("FERRET_CONTENT_TEST_GATE")),
        daemon_bin: values.remove(std::ffi::OsStr::new("FERRET_DAEMON_BIN")),
        daemon_idle_ms: values.remove(std::ffi::OsStr::new("FERRET_DAEMON_IDLE_MS")),
        #[cfg(debug_assertions)]
        daemon_load_delay_ms: values.remove(std::ffi::OsStr::new("FERRET_DAEMON_LOAD_DELAY_MS")),
        daemon_startup_ms: values.remove(std::ffi::OsStr::new("FERRET_DAEMON_STARTUP_MS")),
        #[cfg(debug_assertions)]
        daemon_test_accept_error: values
            .remove(std::ffi::OsStr::new("FERRET_DAEMON_TEST_ACCEPT_ERROR")),
        #[cfg(debug_assertions)]
        daemon_test_build: values.remove(std::ffi::OsStr::new("FERRET_DAEMON_TEST_BUILD")),
        #[cfg(debug_assertions)]
        daemon_test_context: values.remove(std::ffi::OsStr::new("FERRET_DAEMON_TEST_CONTEXT")),
        #[cfg(debug_assertions)]
        daemon_test_format: values.remove(std::ffi::OsStr::new("FERRET_DAEMON_TEST_FORMAT")),
        #[cfg(debug_assertions)]
        daemon_test_load_gate: values.remove(std::ffi::OsStr::new("FERRET_DAEMON_TEST_LOAD_GATE")),
        #[cfg(debug_assertions)]
        daemon_test_pin_gate: values.remove(std::ffi::OsStr::new("FERRET_DAEMON_TEST_PIN_GATE")),
        #[cfg(debug_assertions)]
        daemon_test_reader_exit_delay_ms: values.remove(std::ffi::OsStr::new(
            "FERRET_DAEMON_TEST_READER_EXIT_DELAY_MS",
        )),
        #[cfg(debug_assertions)]
        daemon_test_stats_reached: values
            .remove(std::ffi::OsStr::new("FERRET_DAEMON_TEST_STATS_REACHED")),
        #[cfg(debug_assertions)]
        daemon_test_stop_delay_ms: values
            .remove(std::ffi::OsStr::new("FERRET_DAEMON_TEST_STOP_DELAY_MS")),
        full_memory_bytes: values.remove(std::ffi::OsStr::new("FERRET_FULL_MEMORY_BYTES")),
        grep_fallback: values.remove(std::ffi::OsStr::new("FERRET_GREP_FALLBACK")),
        index: values.remove(std::ffi::OsStr::new("FERRET_INDEX")),
        index_nice: values.remove(std::ffi::OsStr::new("FERRET_INDEX_NICE")),
        index_workers: values.remove(std::ffi::OsStr::new("FERRET_INDEX_WORKERS")),
        memory_floor_bytes: values.remove(std::ffi::OsStr::new("FERRET_MEMORY_FLOOR_BYTES")),
        no_daemon: values.remove(std::ffi::OsStr::new("FERRET_NO_DAEMON")),
        poll_ms: values.remove(std::ffi::OsStr::new("FERRET_POLL_MS")),
        search_threads: values.remove(std::ffi::OsStr::new("FERRET_SEARCH_THREADS")),
        signal_power: values.remove(std::ffi::OsStr::new("FERRET_SIGNAL_POWER")),
        signal_proc: values.remove(std::ffi::OsStr::new("FERRET_SIGNAL_PROC")),
        stale_notice: values.remove(std::ffi::OsStr::new("FERRET_STALE_NOTICE")),
        watch_cap: values.remove(std::ffi::OsStr::new("FERRET_WATCH_CAP")),
        #[cfg(debug_assertions)]
        watch_test_refresh_delay_ms: values
            .remove(std::ffi::OsStr::new("FERRET_WATCH_TEST_REFRESH_DELAY_MS")),
        #[cfg(debug_assertions)]
        watch_test_scopes: values.remove(std::ffi::OsStr::new("FERRET_WATCH_TEST_SCOPES")),
        #[cfg(debug_assertions)]
        writer_test_command_delay_ms: values
            .remove(std::ffi::OsStr::new("FERRET_WRITER_TEST_COMMAND_DELAY_MS")),
        git_config_global: values.remove(std::ffi::OsStr::new("GIT_CONFIG_GLOBAL")),
        home: values.remove(std::ffi::OsStr::new("HOME")),
        no_color: values.remove(std::ffi::OsStr::new("NO_COLOR")),
        ripgrep_config_path: values.remove(std::ffi::OsStr::new("RIPGREP_CONFIG_PATH")),
        term: values.remove(std::ffi::OsStr::new("TERM")),
        xdg_cache_home: values.remove(std::ffi::OsStr::new("XDG_CACHE_HOME")),
        xdg_config_home: values.remove(std::ffi::OsStr::new("XDG_CONFIG_HOME")),
        xdg_data_home: values.remove(std::ffi::OsStr::new("XDG_DATA_HOME")),
        xdg_runtime_dir: values.remove(std::ffi::OsStr::new("XDG_RUNTIME_DIR")),
        xdg_state_home: values.remove(std::ffi::OsStr::new("XDG_STATE_HOME")),
        #[cfg(debug_assertions)]
        test_grep_append_path: values.remove(std::ffi::OsStr::new("FERRET_TEST_GREP_APPEND_PATH")),
        #[cfg(debug_assertions)]
        test_grep_append_bytes: values
            .remove(std::ffi::OsStr::new("FERRET_TEST_GREP_APPEND_BYTES")),
        cwd: std::env::current_dir().ok().map(std::sync::Arc::new),
        path: values.remove(std::ffi::OsStr::new("PATH")),
        temp_dir: std::sync::Arc::from(temp_dir),
        environment_bytes,
        #[cfg(debug_assertions)]
        crawl_test_gate: values.remove(std::ffi::OsStr::new("FERRET_CRAWL_TEST_GATE")),
        test_injections,
        desktop_session,
    }
}

impl Environment {
    pub fn index_options(&self) -> ferret_crawl::IndexOptions {
        ferret_crawl::IndexOptions {
            nice: self.nice(),
            #[cfg(debug_assertions)]
            worker_gate: self
                .crawl_test_gate
                .as_deref()
                .map(std::path::PathBuf::from),
            ..ferret_crawl::IndexOptions::default()
        }
    }

    pub fn find_process(&self) -> ferret_query::find::ProcessOptions {
        ferret_query::find::ProcessOptions {
            path: self.path.clone(),
            cwd: self.cwd.clone(),
            environment_bytes: self.environment_bytes,
            temp_dir: self.temp_dir.clone(),
        }
    }

    pub fn nice(&self) -> i32 {
        self.index_nice
            .as_ref()
            .and_then(|value| value.to_str())
            .and_then(|value| value.parse().ok())
            .filter(|nice| (0..=19).contains(nice))
            .unwrap_or(19)
    }

    pub fn xdg(&self, name: &str) -> Option<OsString> {
        match name {
            "HOME" => self.home.clone(),
            "XDG_CONFIG_HOME" => self.xdg_config_home.clone(),
            "XDG_DATA_HOME" => self.xdg_data_home.clone(),
            "XDG_STATE_HOME" => self.xdg_state_home.clone(),
            "XDG_CACHE_HOME" => self.xdg_cache_home.clone(),
            _ => None,
        }
    }
}

pub(crate) fn text(value: Option<&OsStr>) -> Result<&str, std::env::VarError> {
    let value = value.ok_or(std::env::VarError::NotPresent)?;
    value
        .to_str()
        .ok_or_else(|| std::env::VarError::NotUnicode(value.to_os_string()))
}
