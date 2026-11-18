# Environment variables and debug seams

The host reads its inputs once in `ferret/src/environment.rs`. Libraries keep
one debug seam reader each where passing controls would spread test-only
options through many layers. Find's lazy timezone reader is the exception
below. `environment_inventory_matches_runtime_readers` compares the real
readers with the supported, standard and debug tables and rejects variable
reads outside those readers. Test markers and tooling are separate below.

Five kinds, which differ in who may rely on them:

- **Supported overrides** work in release builds and are part of how ferret is
  run: a user, the packaging or a test may set them.
- **Debug-only injections** compile only under `debug_assertions`. Release
  builds have no hook, so nothing outside the tests may depend on them. They
  exist so integration tests can drive a real production path: a barrier on a
  real checkpoint, a real publication failure, a delayed real thread.
- **Unit-test callbacks** run only in unit-test builds, on the thread that
  installs them, to drive a precise interleaving through a real function.
- **Unit-test subprocess markers** are read by test code only. A test
  re-executes its own test binary with the marker set, and the child runs the
  branch the marker names; nothing else sets them.
- **Tooling** is read by tests, build scripts, benches and scripts, never by
  ferret itself.

Grep note: while any variable whose name starts with `FERRET_TEST_` is set,
`ferret grep` never routes through the daemon. `environment.rs::read`
computes `test_injections` once; `grep.rs::test_injections` consumes it in
every build, so a local injection cannot be bypassed by a resident process.

The tables' "Used by" column names the consumer applying each input's rules;
ordinary reads are centralized in the host snapshot described above.

Find captures cwd in that snapshot. The live cwd reads in `grep.rs`,
`grep/names.rs` and `daemon/client.rs` remain at their use sites. These are OS
process inputs, not variables, and product code never changes its cwd.

## Supported overrides

Durations are milliseconds and sizes are bytes. Unless noted, an unparsable
value is ignored and the default applies.

| Variable                         | Default                                                          | Used by                                            | What it does                                                                                                                                                                                                                                                                            | Covered by                                         |
| -------------------------------- | ---------------------------------------------------------------- | -------------------------------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | -------------------------------------------------- |
| `FERRET_INDEX`                   | `$XDG_DATA_HOME/ferret`                                          | `ferret` `xdg.rs`                                  | The index directory, after `--index` and before XDG. Empty means unset.                                                                                                                                                                                                                 | `tests/cli.rs`, every fixture                      |
| `FERRET_NO_DAEMON`               | unset                                                            | `ferret` `daemon/client.rs`                        | Set to anything (even empty): never connect to or spawn a daemon; answer in-process.                                                                                                                                                                                                    | `tests/cli.rs`, `tests/daemon.rs`, fixtures        |
| `FERRET_DAEMON_BIN`              | `ferretd` beside the running executable                          | `ferret` `daemon/client.rs`                        | The daemon binary a client spawns.                                                                                                                                                                                                                                                      | `tests/daemon.rs`, `tests/watch.rs`                |
| `FERRET_DAEMON_STARTUP_MS`       | 10000                                                            | `ferret` `daemon.rs`, `daemon/client/connect.rs`   | How long a spawned daemon and its client wait for startup.                                                                                                                                                                                                                              | `tests/daemon.rs`, `tests/watch.rs`                |
| `FERRET_DAEMON_IDLE_MS`          | 0 (stay up, D116)                                                | `ferret` `daemon.rs`                               | Idle time after which the daemon exits; 0 never.                                                                                                                                                                                                                                        | `tests/daemon.rs`, fixtures (60000)                |
| `FERRET_STALE_NOTICE`            | on                                                               | `ferret` `daemon/client.rs`                        | `0` silences the "no daemon answered; index is old" stderr notice.                                                                                                                                                                                                                      | `tests/cli.rs`                                     |
| `FERRET_SEARCH_THREADS`          | the index's `search_threads` setting, else available parallelism | `ferret` `engine.rs`, `grep.rs`                    | Query worker threads; a positive integer, which beats the settings file.                                                                                                                                                                                                                | `tests/cli.rs`, `tests/grep.rs`, `engine/tests.rs` |
| `FERRET_GREP_FALLBACK`           | unset                                                            | `ferret` `grep.rs`                                 | A real rg that `ferret grep` runs on the same argv instead of refusing an unsupported command (D118 step 2); not after `-f` drained stdin, a pipe or a device. Each argument the parser took as `--rg` before it stopped is dropped from that argv (D128); the rest reach rg unchanged. | `tests/grep.rs`                                    |
| `FERRET_INDEX_NICE`              | 19                                                               | `ferret` `environment.rs`; `ferret-crawl` `lib.rs` | Nice of daemon index threads, 0–19; 0 leaves them at the caller's. Fixtures set 0.                                                                                                                                                                                                      | `tests/watch.rs`, fixtures                         |
| `FERRET_BACKSTOP_MS`             | 3600000                                                          | `ferret` `daemon/writer/background.rs`             | Interval of the daemon's full backstop crawl.                                                                                                                                                                                                                                           | `tests/watch.rs`                                   |
| `FERRET_POLL_MS`                 | 300000                                                           | `ferret` `daemon/writer/background.rs`             | Interval of the daemon's poll of roots with missing or unreliable watches.                                                                                                                                                                                                              | `tests/watch.rs`                                   |
| `FERRET_WATCH_CAP`               | 7/8 of `max_user_watches`                                        | `ferret` `daemon/writer.rs`                        | Most inotify watches the daemon installs.                                                                                                                                                                                                                                               | `tests/watch.rs`                                   |
| `FERRET_INDEX_WORKERS`           | available parallelism, capped (`default_workers`)                | `ferret` `config.rs`                               | Daemon crawl workers; at least 1.                                                                                                                                                                                                                                                       | `tests/watch.rs`                                   |
| `FERRET_BULK_BYTES_PER_SECOND`   | 33554432                                                         | `ferret` `config.rs`                               | Rate limit on the daemon's bulk work.                                                                                                                                                                                                                                                   | `tests/daemon.rs`                                  |
| `FERRET_FULL_MEMORY_BYTES`       | 3221225472                                                       | `ferret` `config.rs`                               | Available memory a full rewalk needs to be admitted, scaled by catalog size.                                                                                                                                                                                                            | `config.rs` unit test                              |
| `FERRET_CHECKPOINT_MEMORY_BYTES` | 700000000                                                        | `ferret` `config.rs`                               | Available memory a checkpoint needs to be admitted, scaled by catalog size.                                                                                                                                                                                                             | `config.rs` unit test                              |
| `FERRET_CHECKPOINT_DISK_BYTES`   | 700000000                                                        | `ferret` `config.rs`                               | Free disk bulk work needs to be admitted, scaled by catalog size.                                                                                                                                                                                                                       | `config.rs` unit test                              |
| `FERRET_MEMORY_FLOOR_BYTES`      | 67108864                                                         | `ferret` `config.rs`                               | The least memory any bulk admission requires.                                                                                                                                                                                                                                           | `config.rs` unit test, `tests/watch.rs`            |
| `FERRET_ADDITIONAL_MEMORY_BYTES` | 0                                                                | `ferret` `config.rs`                               | Added to every bulk memory requirement.                                                                                                                                                                                                                                                 | `config.rs` unit test                              |
| `FERRET_BATTERY_PAUSE`           | 1                                                                | `ferret` `config.rs`                               | `0` keeps the daemon indexing on battery.                                                                                                                                                                                                                                               | `config.rs` unit test                              |
| `FERRET_SIGNAL_PROC`             | `/proc`                                                          | `ferret` `politeness.rs`                           | Where the daemon reads pressure and load signals.                                                                                                                                                                                                                                       | `tests/daemon.rs`, fixtures                        |
| `FERRET_SIGNAL_POWER`            | `/sys/class/power_supply`                                        | `ferret` `politeness.rs`                           | Where the daemon reads battery state.                                                                                                                                                                                                                                                   | `tests/daemon.rs`, fixtures                        |

Standard variables ferret reads, all in release builds:

| Variable                                                                       | Used by                                                                                 | Use                                                                                       |
| ------------------------------------------------------------------------------ | --------------------------------------------------------------------------------------- | ----------------------------------------------------------------------------------------- |
| `HOME`, `XDG_DATA_HOME`, `XDG_STATE_HOME`, `XDG_CACHE_HOME`, `XDG_CONFIG_HOME` | `ferret` `xdg.rs`, `grep/live.rs`                                                       | Index, query log, cache and config locations; git's global excludes for `--live` grep.    |
| `XDG_RUNTIME_DIR`                                                              | `ferret` `daemon/endpoint.rs`                                                           | The daemon socket directory; must be absolute, or there is no daemon.                     |
| `GIT_CONFIG_GLOBAL`                                                            | `ferret` `grep/live.rs`                                                                 | First place `--live` grep looks for `core.excludesFile`.                                  |
| `NO_COLOR`, `TERM`                                                             | `ferret` `grep/presentation.rs`                                                         | `--color=auto`: no colour when `NO_COLOR` is set or `TERM=dumb`.                          |
| `RIPGREP_CONFIG_PATH`                                                          | `ferret` `grep.rs`                                                                      | Non-empty is refused: ferret grep reads no rg config file, so it asks for explicit flags. |
| `PATH`                                                                         | `ferret-query` `find/parse.rs`                                                          | `-execdir`/`-okdir` refuse a relative `PATH` entry, as GNU find does.                     |
| `DISPLAY`, `WAYLAND_DISPLAY`                                                   | `ferret` `politeness.rs`                                                                | Desktop session presence.                                                                 |
| `XDG_SESSION_TYPE`                                                             | `ferret` `politeness.rs`                                                                | Desktop session presence.                                                                 |
| `TMPDIR`                                                                       | `ferret` `environment.rs`, `grep.rs`, `grep/remote.rs`; `ferret-query` `find/output.rs` | Spill directory; `/tmp` when unset.                                                       |
| `TZ`, `TZDIR`                                                                  | `ferret-query` `find/zone.rs`                                                           | Local zone; see below.                                                                    |

`TZ` and `TZDIR` are supported standard inputs, read by
`ferret-query/src/find/zone.rs` on the first local-time operation. Unset `TZ`
uses `/etc/localtime`; an empty value uses UTC. Names, colon-prefixed paths, and
POSIX rule strings select a zone. `TZDIR` overrides the database directory;
otherwise find discovers `/usr/share/zoneinfo`, `/etc/zoneinfo`, then
`/usr/lib/zoneinfo`. A missing or malformed zone uses zero offset. The process
caches the result. Find's extended GNU differential covers these inputs,
including unset/empty `TZ`, missing `TZDIR`, malformed files and POSIX rules.

These reads deliberately remain in the library: the GNU differential launches
library-only child processes with each zone's environment, without the CLI
host. Moving them into the host would change that contract and the lazy
first-local-time snapshot. All other library process inputs are supplied by
the host through crawl options and find's `ProcessOptions`, retained by plans.

## Debug-only injections

All are `#[cfg(debug_assertions)]` at the read site; release builds compile the
hook out. A gate is a directory or file the test creates and removes; the
production code parks on it at a real checkpoint.

| Variable                                                        | Used by                                | Injection                                                                                                                                                    | Covered by                                                               |
| --------------------------------------------------------------- | -------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------ | ------------------------------------------------------------------------ |
| `FERRET_CATALOG_TEST_FAIL`                                      | `ferret-catalog` `publication.rs`      | Fails the publication point it names (`ManifestRename`, say) on every visit, in any process.                                                                 | `tests/cli.rs`, `tests/daemon.rs`, `ferret-crawl` `tests/partial.rs`     |
| `FERRET_INDEX_TEST_FAIL`                                        | `ferret-index` `store.rs`              | Fails the named merge/publication point, preserving crash debris for recovery. Includes the pair file's `TrigramSynced`, `FilterSynced` and `FilterRenamed`. | `ferret/src/engine/tests/dormant.rs`                                     |
| `FERRET_LOCK_DIAG`                                              | `ferret-catalog` `lock.rs`             | A file to append, on a refused catalog lock, the `/proc/locks` holders and every process with it open.                                                       | fixtures set it; `tests/daemon.rs`, `tests/watch.rs` print it on failure |
| `FERRET_CONTENT_TEST_GATE`                                      | `ferret` `daemon/writer/content.rs`    | Parks content indexing at a named phase's cancellation checkpoint.                                                                                           | `tests/daemon.rs`, `tests/watch.rs`                                      |
| `FERRET_CRAWL_TEST_GATE`                                        | `ferret-crawl` `index/hasher.rs`       | Parks each crawl worker after its priority decision, recording its thread id.                                                                                | `tests/watch.rs`                                                         |
| `FERRET_DAEMON_TEST_LOAD_GATE`                                  | `ferret` `daemon/writer.rs`            | Holds the daemon in `loading` while the gate exists.                                                                                                         | `tests/daemon.rs`                                                        |
| `FERRET_DAEMON_LOAD_DELAY_MS`                                   | `ferret` `daemon/writer.rs`            | Sleeps before the daemon loads its engine.                                                                                                                   | `tests/daemon.rs`                                                        |
| `FERRET_DAEMON_TEST_PIN_GATE`                                   | `ferret` `daemon.rs`                   | Parks the first pin selection that claims the gate's `hold` file.                                                                                            | `tests/daemon.rs`                                                        |
| `FERRET_DAEMON_TEST_STATS_REACHED`                              | `ferret` `daemon/requests.rs`          | A file written when a stats request reaches its budget read.                                                                                                 | `tests/daemon.rs`                                                        |
| `FERRET_DAEMON_TEST_ACCEPT_ERROR`                               | `ferret` `daemon.rs`                   | A file holding an errno name; the accept loop injects that error once and removes the file.                                                                  | `tests/daemon.rs`                                                        |
| `FERRET_DAEMON_TEST_BUILD`                                      | `ferret` `daemon.rs`                   | Replaces the build id the daemon advertises.                                                                                                                 | `tests/daemon.rs`, `tests/healthcheck.rs`                                |
| `FERRET_DAEMON_TEST_CONTEXT`                                    | `ferret` `daemon.rs`                   | Replaces the security context the daemon advertises.                                                                                                         | `tests/daemon.rs`                                                        |
| `FERRET_DAEMON_TEST_FORMAT`                                     | `ferret` `daemon.rs`                   | Replaces the catalog format the daemon advertises.                                                                                                           | `tests/daemon.rs`                                                        |
| `FERRET_DAEMON_TEST_READER_EXIT_DELAY_MS`                       | `ferret` `daemon/requests.rs`          | Widens the window before a connection's reader shuts the socket.                                                                                             | `tests/daemon.rs`                                                        |
| `FERRET_DAEMON_TEST_STOP_DELAY_MS`                              | `ferret` `daemon/writer.rs`            | Holds the writer's stop window open (D110).                                                                                                                  | `tests/daemon.rs`                                                        |
| `FERRET_WRITER_TEST_COMMAND_DELAY_MS`                           | `ferret` `daemon/writer/commands.rs`   | Sleeps on the writer before a queued command's crawl.                                                                                                        | `tests/daemon.rs`, `tests/watch.rs`                                      |
| `FERRET_WATCH_TEST_REFRESH_DELAY_MS`                            | `ferret` `daemon/writer/background.rs` | Sleeps at the start of a watch refresh.                                                                                                                      | `tests/watch.rs`                                                         |
| `FERRET_WATCH_TEST_SCOPES`                                      | `ferret` `daemon/writer.rs`            | Caps the watch scope table (default 100000).                                                                                                                 | `tests/watch.rs`                                                         |
| `FERRET_TEST_REFUSE_THREADS`                                    | `ferret-threads` `lib.rs`              | `NAME=K`: the first K threads named NAME start, later ones are refused, as under `RLIMIT_NPROC`. Debug builds only; it is the process-default `Hooks`.                                                             | `tests/cli.rs`, `tests/daemon.rs`, `tests/grep.rs`                       |
| `FERRET_TEST_GREP_APPEND_PATH`, `FERRET_TEST_GREP_APPEND_BYTES` | `ferret` `grep.rs`                     | Appends the bytes to the path after grep's first read, so a file grows mid-search.                                                                           | `tests/grep.rs`                                                          |

## Unit-test callbacks

| Seam | Owning test module | Injection |
| ---- | ------------------ | --------- |
| `engine::DOC_NAMES_BUILDS` | `ferret/src/grep/tests.rs` | Thread-local counter incremented before a cold `doc_names` build; the real grep execution must leave it at zero on cold and cross-epoch pins. It sees only builds on the calling thread, so the test runs one search thread. Unit-test builds only. |
| `CONTENT_OPEN_HOOK` | `ferret/src/engine/tests.rs` | Thread-local, one-shot callback in `Engine::open_with_content`, after pinning immutable index descriptors and before reading the catalog; drives the D60 purge and benign-write races without sleeps. Compiled only for unit tests. |
| `CATALOG_LOAD_HOOK` | `ferret/src/engine/tests.rs` | Thread-local, one-shot callback in `Engine::open_query`, after the catalog manifest/descriptors are pinned and before section loading and name builds; tests that benign writes during a full catalog load retain indexed execution. Compiled only for unit tests. |
| `ferret_threads::Hooks` | the unit tests of `ferret-query`, `ferret-catalog`, `ferret-crawl`, `ferret-index` | Refuses the starts of one thread name after a count (`Hooks::refusing(name, k)`), overrides `cores()` (`with_cores`), and counts starts asked for (`asked`), on the installing thread and every thread started through `ferret-threads` from it; tests of D152 drive the real walk, follow, merge and sort through it, under `noting`. Compiled in every build, because other crates' unit tests install it; unset, a start reads one thread-local. |
| `NameIndex::uncount` | `ferret-query/src/tests/overlay.rs` | Takes one more row off a checkpoint name's effective count, standing in for a signed counts section shorter than the overlay's suppressions, which this crate cannot sign; the real `select` must then report the name table corrupt. Compiled only for unit tests. |
| `paired::OPEN_HOOK` | `ferret-bench/src/paired.rs` | Thread-local one-shot callback between the shared diagnostic opener's index and catalog reads, driving a real D60 death/merge. Compiled only for unit tests. |

## Unit-test subprocess markers

Read only by test code, unit or integration, each by the test that sets it in a
child copy of its own binary.

| Variable                                          | Owning test module                        |
| ------------------------------------------------- | ----------------------------------------- |
| `FERRET_D60_MERGE_CHILD`, `FERRET_D60_LIVE_AT_PIN` | `ferret/src/engine/tests/dormant.rs` |
| `FERRET_TEST_COMPLETION_CHILD`                    | `ferret-query/src/completion.rs`          |
| `FERRET_TEST_CONTROLLER_CASE`                     | `ferret/src/config.rs`                    |
| `FERRET_TEST_LATE_SPILL`                          | `ferret/src/grep/groups.rs`               |
| `FERRET_TEST_STREAM_PANIC`                        | `ferret/src/grep/groups.rs`               |
| `FERRET_TEST_CAPTURE_LOW_DESCRIPTORS`             | `ferret/src/grep/groups/tests/capture.rs` |
| `FERRET_TEST_BIND_NAMESPACE`                      | `ferret/tests/watch.rs`                   |
| `FERRET_CATALOG_SPECIAL_CHILD`                    | `ferret-catalog/tests/special_files.rs`   |
| `FERRET_INDEX_SPECIAL_CHILD`                      | `ferret-index/src/store/tests.rs`         |
| `FERRET_CRAWL_TEST_IN_NAMESPACE`                  | `ferret-crawl/src/tests/lifecycle.rs`     |
| `FERRET_FD_BOUND_ROOT`                            | `ferret-crawl/src/tests/parallel.rs`      |
| `FERRET_FD_PRESSURE`, `FERRET_FD_PRESSURE_BASE`   | `ferret-crawl/src/tests/content.rs`       |
| `FERRET_FIFO_CHILD`, `FERRET_FIFO_ROOT`           | `ferret-crawl/src/tests/mod.rs`           |
| `FERRET_UNDURABLE_CHILD`, `FERRET_UNDURABLE_BASE` | `ferret-crawl/src/tests/partial.rs`       |
| `FERRET_TEST_FIND_ZONE` | `ferret-query/src/find/tests/timezones.rs` |

`FERRET_TEST_FIND_ZONE` is a unit-test subprocess marker owned by
`ferret-query/src/find/tests/timezones.rs`. The extended GNU differential runs
one fresh test process per zone so tests never mutate a shared environment or
reuse another zone's process-wide cache. Ordinary calendar-date regressions
use the same marker to isolate their zone snapshots.

## Explicit reference time

| Seam                        | Reference time used for              |
| --------------------------- | ------------------------------------ |
| `find::Plan::parse_started` | Dates, ages, daystart, and listings. |
| `find::Plan::parse_at`      | The same, with an explicit cwd.      |

Both APIs live in `ferret-query/src/find/mod.rs`. The query host supplies a
`SystemTime`; the zone differential supplies fixed instants. The main UTC
corpus uses fresh fixture ctime plus one second, because ctime cannot be set.
Ferret needs no clock environment override.

The GNU clock is test tooling:

| Variable               | Meaning                              |
| ---------------------- | ------------------------------------ |
| `FERRET_FIND_CLOCK`    | Nix-built GNU clock interposer path. |
| `FERRET_TEST_FIND_NOW` | Nonnegative, whole Unix seconds.     |

`ferret-query/src/find/tests/timezones.rs` sets the clock variables and
preloads `tests/support/find_clock.c` only into GNU. Missing tooling fails
the test. It freezes realtime (`clock_gettime`, `gettimeofday`, `time`),
preserving monotonic clocks and filesystem timestamps. Its constructor clears
`LD_PRELOAD` after mapping, so GNU's `-exec` children use their real clocks.

## Tooling

| Variable                                                                               | Read by                                                     | Use                                                                                                                                                         |
| -------------------------------------------------------------------------------------- | ----------------------------------------------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `FERRET_GNU_FIND`                                                                      | `tests/support/gnu_find.rs`                                 | The pinned GNU findutils oracle; the dev shell sets it, and tests fail without it.                                                                          |
| `FERRET_RG`                                                                            | `ferret/tests/grep.rs`, `daemon.rs`, `shadow.rs`            | The pinned rg for grep differential tests; set by the dev shell.                                                                                            |
| `FERRET_PYTHON`                                                                        | `ferret/tests/grep.rs`, `daemon.rs`, `grep/groups.rs` tests | Drives real-pty tests with `os.openpty`; set by the dev shell.                                                                                              |
| `FERRET_PROTOCOL_FUZZ_ITERS`                                                           | `ferret/src/protocol.rs` (ignored test)                     | Iterations of the extended protocol fuzz; 200,000 by default.                                                                                                              |
| `FERRET_SEGMENT_FUZZ_ITERS`                                                            | `ferret-index/src/segment/tests.rs`                         | Iterations of the extended segment fuzz; 20,000 by default.                                                                                                                        |
| `FERRET_WATCH_BURST_ROUNDS`                                                            | `ferret/tests/watch.rs` (ignored test)                      | Rounds of the extended watch-burst test; 100 by default.                                                                                             |
| `FERRET_FAULT_BENCH`                                                                   | `ferret-crawl/src/tests/index.rs` (ignored)                 | Catalog directory for the private fault-pass measurement; excluded from the extended gate.                                                                                                            |
| `FERRET_BUILD`                                                                         | `ferret/build.rs` → `env!` in `daemon.rs`                   | Compile time: the build id a daemon advertises (debug builds can replace it above).                                                                         |
| `FERRET_VERIFY_RUSTC`, `RUSTC`                                                         | `ferret-verify/build.rs` → `toolchain.rs`                   | Compile time: the rustc the toolchain ledger (D11) was measured with.                                                                                       |
| `FERRET_REAL_RG`, `FERRET_BIN`, `FERRET_SHADOW_DIR`, `FERRET_SHADOW_STDIN`             | `contrib/agents/rg`, `contrib/agents/ferret-shadow`, `contrib/agents/ferret-shadow-report` | The shadow-comparison wrapper: the real rg, the ferret binary, the log directory, and whether stdin was readable. The flake's packaging sets the first two. |
| `FERRET_ANSWER`, `FERRET_SHADOW`, `FERRET_SHADOW_EVERY`                                | `contrib/agents/rg`                                         | Who answers an agent's rg call (`rg`, the default, or `ferret`, D118 step 2); `0` compares nothing; compare one call in N (1 when rg answers, 10 when ferret does). |
