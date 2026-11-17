//! Each zone runs in a fresh process: the real find path snapshots TZ once,
//! without mutating the environment of concurrently running Rust tests.

use std::time::{Duration, UNIX_EPOCH};

use super::*;

mod calendar;

// 2026-11-14T22:05Z failed on main; the preceding observed runs passed at
// roughly 17:30Z and 21:40Z because no fixture stamp exposed the wrong cutoff.
pub(super) const OBSERVED: [u64; 3] = [1_794_693_900, 1_794_677_400, 1_794_692_400];

pub(super) fn oracle_at(now: u64) -> Command {
    let mut command = gnu::command();
    command
        .env(
            "LD_PRELOAD",
            std::env::var_os("FERRET_FIND_CLOCK").expect("Nix supplies the GNU test clock"),
        )
        .env("FERRET_TEST_FIND_NOW", now.to_string());
    command
}

/// D148 B: ferret keeps `now` and elapsed clock units on the supplied instant,
/// including the offset they seed for a following local date. GNU 4.11.0
/// reinterprets that instant's wall clock when it falls in the repeated hour
/// of a backward standard-offset change, shifting its cutoff and its seed.
/// These are the only owned disagreements in the zone differential. Each must
/// still differ, by exactly `gnu_shift`, or the test fails and the row goes.
struct ClockException {
    zone: &'static str,
    now: u64,
    /// The expression inside the matrix's `-type f ( … )` wrapper.
    expression: &'static [&'static str],
    /// Ferret's cutoff: the actual instant less any clock units, or the
    /// local date resolved at the offset that instant seeds.
    cutoff: i64,
    /// Seconds GNU moves that cutoff.
    gnu_shift: i64,
    reason: &'static str,
}

#[rustfmt::skip]
const D148_EXCEPTIONS: [ClockException; 24] = [
    ClockException { zone: "Asia/Almaty", now: 1_709_226_000, expression: &["-newermt", "now"],
        cutoff: 1_709_226_000, gnu_shift: 3600, reason: "D148: +06 to +05 at 2024-02-29T18:00Z; GNU now reads 18:00Z" },
    ClockException { zone: "Asia/Almaty", now: 1_709_226_000, expression: &["-newermt", "today"],
        cutoff: 1_709_226_000, gnu_shift: 3600, reason: "D148: GNU today is its shifted now, one hour late" },
    ClockException { zone: "Asia/Almaty", now: 1_709_226_000, expression: &["-newermt", "1 second ago"],
        cutoff: 1_709_225_999, gnu_shift: 3600, reason: "D148: GNU subtracts clock units from its shifted now" },
    ClockException { zone: "Asia/Almaty", now: 1_709_226_000, expression: &["-newermt", "24 hours ago"],
        cutoff: 1_709_139_600, gnu_shift: 3600, reason: "D148: GNU subtracts clock units from its shifted now" },
    ClockException { zone: "Asia/Almaty", now: 1_709_226_000, expression: &["-newermt", "now", ",", "-newermt", "2024-02-29 23:30"],
        cutoff: 1_709_227_800, gnu_shift: 3600, reason: "D148: the actual instant seeds 23:30 at +06, not GNU's +05" },
    ClockException { zone: "Asia/Almaty", now: 1_709_226_000, expression: &["-newermt", "today", ",", "-newermt", "2024-02-29 23:30"],
        cutoff: 1_709_227_800, gnu_shift: 3600, reason: "D148: the actual instant seeds 23:30 at +06, not GNU's +05" },
    ClockException { zone: "Asia/Almaty", now: 1_709_226_000, expression: &["-newermt", "1 second ago", ",", "-newermt", "2024-02-29 23:30"],
        cutoff: 1_709_227_800, gnu_shift: 3600, reason: "D148: the actual instant seeds 23:30 at +06, not GNU's +05" },
    ClockException { zone: "Asia/Almaty", now: 1_709_226_000, expression: &["-newermt", "24 hours ago", ",", "-newermt", "2024-02-29 23:30"],
        cutoff: 1_709_227_800, gnu_shift: 3600, reason: "D148: the actual instant seeds 23:30 at +06, not GNU's +05" },
    ClockException { zone: "Europe/Moscow", now: 1_414_270_800, expression: &["-newermt", "now"],
        cutoff: 1_414_270_800, gnu_shift: 3600, reason: "D148: +04 to +03 at 2014-10-25T22:00Z; GNU now reads 22:00Z" },
    ClockException { zone: "Europe/Moscow", now: 1_414_270_800, expression: &["-newermt", "today"],
        cutoff: 1_414_270_800, gnu_shift: 3600, reason: "D148: GNU today is its shifted now, one hour late" },
    ClockException { zone: "Europe/Moscow", now: 1_414_270_800, expression: &["-newermt", "1 second ago"],
        cutoff: 1_414_270_799, gnu_shift: 3600, reason: "D148: GNU subtracts clock units from its shifted now" },
    ClockException { zone: "Europe/Moscow", now: 1_414_270_800, expression: &["-newermt", "24 hours ago"],
        cutoff: 1_414_184_400, gnu_shift: 3600, reason: "D148: GNU subtracts clock units from its shifted now" },
    ClockException { zone: "Europe/Moscow", now: 1_414_270_800, expression: &["-newermt", "now", ",", "-newermt", "2014-10-26 01:30"],
        cutoff: 1_414_272_600, gnu_shift: 3600, reason: "D148: the actual instant seeds 01:30 at +04, not GNU's +03" },
    ClockException { zone: "Europe/Moscow", now: 1_414_270_800, expression: &["-newermt", "today", ",", "-newermt", "2014-10-26 01:30"],
        cutoff: 1_414_272_600, gnu_shift: 3600, reason: "D148: the actual instant seeds 01:30 at +04, not GNU's +03" },
    ClockException { zone: "Europe/Moscow", now: 1_414_270_800, expression: &["-newermt", "1 second ago", ",", "-newermt", "2014-10-26 01:30"],
        cutoff: 1_414_272_600, gnu_shift: 3600, reason: "D148: the actual instant seeds 01:30 at +04, not GNU's +03" },
    ClockException { zone: "Europe/Moscow", now: 1_414_270_800, expression: &["-newermt", "24 hours ago", ",", "-newermt", "2014-10-26 01:30"],
        cutoff: 1_414_272_600, gnu_shift: 3600, reason: "D148: the actual instant seeds 01:30 at +04, not GNU's +03" },
    ClockException { zone: "America/Caracas", now: 1_197_183_600, expression: &["-newermt", "now"],
        cutoff: 1_197_183_600, gnu_shift: -1800, reason: "D148: -04 to -0430 at 2007-12-09T07:00Z; GNU now reads 06:30Z" },
    ClockException { zone: "America/Caracas", now: 1_197_183_600, expression: &["-newermt", "today"],
        cutoff: 1_197_183_600, gnu_shift: -1800, reason: "D148: GNU today is its shifted now, 30 minutes early" },
    ClockException { zone: "America/Caracas", now: 1_197_183_600, expression: &["-newermt", "1 second ago"],
        cutoff: 1_197_183_599, gnu_shift: -1800, reason: "D148: GNU subtracts clock units from its shifted now" },
    ClockException { zone: "America/Caracas", now: 1_197_183_600, expression: &["-newermt", "24 hours ago"],
        cutoff: 1_197_097_200, gnu_shift: -1800, reason: "D148: GNU subtracts clock units from its shifted now" },
    ClockException { zone: "America/Caracas", now: 1_197_183_600, expression: &["-newermt", "now", ",", "-newermt", "2007-12-09 02:45"],
        cutoff: 1_197_184_500, gnu_shift: -1800, reason: "D148: the actual instant seeds 02:45 at -0430, not GNU's -04" },
    ClockException { zone: "America/Caracas", now: 1_197_183_600, expression: &["-newermt", "today", ",", "-newermt", "2007-12-09 02:45"],
        cutoff: 1_197_184_500, gnu_shift: -1800, reason: "D148: the actual instant seeds 02:45 at -0430, not GNU's -04" },
    ClockException { zone: "America/Caracas", now: 1_197_183_600, expression: &["-newermt", "1 second ago", ",", "-newermt", "2007-12-09 02:45"],
        cutoff: 1_197_184_500, gnu_shift: -1800, reason: "D148: the actual instant seeds 02:45 at -0430, not GNU's -04" },
    ClockException { zone: "America/Caracas", now: 1_197_183_600, expression: &["-newermt", "24 hours ago", ",", "-newermt", "2007-12-09 02:45"],
        cutoff: 1_197_184_500, gnu_shift: -1800, reason: "D148: the actual instant seeds 02:45 at -0430, not GNU's -04" },
];

/// Each D148 zone's sampled overlap date, seeded by the clock expressions
/// below so the matrix covers the offset a clock argument hands on.
const D148_OVERLAPS: [(&str, &str); 3] = [
    ("Asia/Almaty", "2024-02-29 23:30"),
    ("Europe/Moscow", "2014-10-26 01:30"),
    ("America/Caracas", "2007-12-09 02:45"),
];
const D148_CLOCKS: [&str; 4] = ["now", "today", "1 second ago", "24 hours ago"];

/// The zone differential's comparison count: one per zone mode, sampled
/// instant and expression. A drop means part of the matrix stopped running.
const COMPARISONS: usize = 203_863;

/// What one zone process compared, reported to the parent on stdout.
const TALLY: &str = "ferret-tz-tally";

fn instants() -> impl Iterator<Item = u64> {
    OBSERVED.into_iter().chain(
        // Two complete days at each 2024 New York/Sydney DST change, plus the
        // synthetic 2026 midnight transition. All endpoints are UTC midnight.
        [
            1_709_942_400,
            1_712_361_600,
            1_728_086_400,
            1_730_505_600,
            1_794_528_000,
        ]
        .into_iter()
        .flat_map(|start| (0..=48).map(move |hour| start + hour * 3600)),
    )
}

pub(super) fn differential() {
    let bad_file = std::env::temp_dir().join(format!("ferret-bad-zone-{}", std::process::id()));
    fs::write(&bad_file, b"not TZif").unwrap();
    let bad_zone = format!(":{}", bad_file.display());
    // The interposer must freeze find itself without changing -exec children.
    let child = gnu::output(oracle_at(0).arg(&bad_file).args([
        "-exec",
        "sh",
        "-c",
        r#"test -z "${LD_PRELOAD+x}" && test "$(date +%s)" -gt 1"#,
        ";",
        "-print",
    ]));
    assert!(child.status.success() && child.stderr.is_empty());
    assert!(!child.stdout.is_empty(), "oracle clock leaked into -exec");
    let mut failed_zones = Vec::new();
    let (mut total, mut excepted) = (0, 0);
    for zone in [
        "America/Asuncion",
        "Asia/Almaty",
        "Pacific/Apia",
        "Europe/Moscow",
        "America/Caracas",
        "UTC",
        "Australia/Sydney",
        "America/New_York",
        "Asia/Kolkata",
        "Australia/Adelaide",
        "EST5EDT,M3.2.0/2,M11.1.0/2",
        ":Australia/Sydney",
        ":/etc/localtime",
        "Missing/Zone",
        "!!!",
        "ABC",
        "",
        "XXX5YYY",
        "AAA0BBB,0/0,J365/25",
        "AAA0BBB,J60/1,J300/2",
        "AAA0BBB,M3.5.0/-2,M10.5.0/26",
        "AAA0BBB,317/0,318/0",
        &bad_zone,
        "unset",
        "missing-directory",
        "discovery",
    ] {
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args([
                "find::tests::timezones::zone_process",
                "--exact",
                "--nocapture",
            ])
            .env("FERRET_TEST_FIND_ZONE", zone)
            .env("TZ", zone)
            .env("TZDIR", super::super::zone::directory());
        match zone {
            "unset" => {
                command.env_remove("TZ");
            }
            "discovery" => {
                command.env("TZ", "Australia/Sydney").env_remove("TZDIR");
            }
            "missing-directory" => {
                command
                    .env("TZ", "Australia/Sydney")
                    .env("TZDIR", bad_file.join("missing"));
            }
            _ => {}
        }
        let output = command.output().unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        if !output.status.success() {
            print!("{stdout}");
            eprint!("{}", String::from_utf8_lossy(&output.stderr));
            failed_zones.push(zone.to_owned());
            continue;
        }
        let tally = stdout
            .lines()
            .find_map(|line| line.strip_prefix(TALLY))
            .unwrap_or_else(|| panic!("{zone} reported no tally"));
        let [zone_total, zone_excepted] = [0, 1].map(|field| {
            tally
                .split_whitespace()
                .nth(field)
                .unwrap()
                .parse::<usize>()
                .unwrap()
        });
        total += zone_total;
        excepted += zone_excepted;
    }
    fs::remove_file(bad_file).unwrap();
    assert!(failed_zones.is_empty(), "differing zones: {failed_zones:?}");
    println!(
        "zone differential: {} agree, {excepted} D148 exceptions, {total} comparisons",
        total - excepted
    );
    assert_eq!(excepted, D148_EXCEPTIONS.len());
    assert_eq!(total, COMPARISONS);
}

#[test]
fn zone_process() {
    let Ok(zone) = std::env::var("FERRET_TEST_FIND_ZONE") else {
        return;
    };
    if zone == "extreme" {
        let tree = Tree::new("extreme-date");
        let args = tree.args(&["-newermt", "292277026596-01-01"]);
        let (outcome, output) = run(&args);
        assert_eq!(outcome.errors, 0);
        assert!(output.bytes.is_empty());
        // This date's wall-clock seconds are already outside i64; reject it.
        assert!(
            Plan::parse(
                &tree.args(&["-newermt", "292277026597-01-01"]),
                &crate::find::process_options()
            )
            .is_err()
        );
        return;
    }
    assert!(!super::super::zone::loaded());
    let mut tally = Tally::default();
    for now in calendar::instants(&zone).unwrap_or_else(|| instants().collect()) {
        compare_at(&zone, now, &mut tally);
    }
    assert!(
        tally.differences.is_empty(),
        "{}",
        tally.differences.join("\n")
    );
    for (row, seen) in D148_EXCEPTIONS.iter().zip(tally.seen) {
        let expected = usize::from(row.zone == zone);
        assert_eq!(
            seen, expected,
            "{}: {zone} compared it {seen} times",
            row.reason
        );
    }
    println!("{TALLY} {} {}", tally.total, tally.excepted);
}

#[derive(Default)]
struct Tally {
    total: usize,
    excepted: usize,
    seen: [usize; D148_EXCEPTIONS.len()],
    differences: Vec<String>,
}

fn compare_at(zone: &str, now: u64, tally: &mut Tally) {
    let differences = &mut tally.differences;
    let tree = Tree::new("timezones");
    let started = UNIX_EPOCH + Duration::from_secs(now);
    let run = |args: &[OsString]| run_at(args, started);
    let mut stamps = vec![
        0,
        1704067200,
        1710052200,
        1710055800,
        1730611800,
        1730615400,
        1712417400,
        1712421000,
        1728142200,
        1728145800,
        4102444800,
        4118083200,
        now - 86400,
        now - 2 * 86400,
        now / 86400 * 86400 - 3601,
        now / 86400 * 86400 - 3599,
        now / 86400 * 86400 - 86400 - 3601,
        now / 86400 * 86400 - 86400 - 3599,
        now / 86400 * 86400 - 1,
        now / 86400 * 86400 + 1,
        now - 86400 - 1,
        now - 86400 + 1,
        now - 2 * 86400 - 1,
        now - 2 * 86400 + 1,
        now - 1,
        now,
        now + 1,
        now - 15_552_000 - 1,
        now - 15_552_000,
        now - 15_552_000 + 1,
        now + 3599,
        now + 3600,
        now + 3601,
    ];
    if calendar::ZONES.contains(&zone) {
        stamps.extend(calendar::stamps(now));
    }
    for (index, stamp) in stamps.into_iter().enumerate() {
        let path = tree.0.join(format!("stamp-{index}"));
        fs::write(&path, b"").unwrap();
        fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_times(fs::FileTimes::new().set_modified(UNIX_EPOCH + Duration::from_secs(stamp)))
            .unwrap();
    }
    if zone == "discovery" && !Path::new("/usr/share/zoneinfo/Australia/Sydney").exists() {
        // On NixOS the oracle's compiled directory is missing. Preserve that
        // observation separately from the local-zone comparisons below.
        let oracle = gnu::output(
            gnu::command()
                .env("TZ", "Australia/Sydney")
                .env_remove("TZDIR")
                .arg(tree.0.join("stamp-1"))
                .args(["-printf", "%TZ %Tz"]),
        );
        assert!(oracle.status.success());
        assert_eq!(oracle.stdout, b"Australia +0000");
    }
    // Neither an ordinary plan nor an epoch-only directive may open a
    // zone file. Explicit ISO offsets bypass local-zone selection too.
    // ZONE is an immutable process snapshot. Only the first instant starts
    // unloaded; repeating this assertion after loading cannot observe reads.
    // The first pass exercises every zone-independent expression before any
    // local conversion, and later passes check the snapshot stays loaded.
    let already_loaded = super::super::zone::loaded();
    for expression in [
        vec!["-name", "*.txt"],
        vec!["-mtime", "1"],
        vec!["-printf", "%T@ %Ts"],
        vec!["-newermt", "now"],
        vec!["-newermt", "today"],
        vec!["-newermt", "2024-01-01T10:00Z"],
        vec!["-newermt", "2024-01-01T10:00+05:30"],
    ] {
        let (outcome, _) = run(&tree.args(&expression));
        assert_eq!(outcome.errors, 0);
        assert_eq!(
            super::super::zone::loaded(),
            already_loaded,
            "{expression:?}"
        );
    }
    let mut expressions = vec![
        vec!["-printf", "%p %T@ %Tc %TZ %Tk %Tz %t %AT %AZ %CT %CZ\n"],
        vec!["-ls"],
        vec!["-daystart", "-mtime", "0"],
        vec!["-daystart", "-mtime", "1"],
        vec!["-daystart", "-mtime", "2"],
        vec!["-newermt", "2024-03-10 02:30"],
        vec!["-newermt", "2024-11-03 01:30"],
        vec![
            "-newermt",
            "2024-01-01",
            ",",
            "-newermt",
            "2024-11-03 01:30",
        ],
        vec![
            "-newermt",
            "2024-07-01",
            ",",
            "-newermt",
            "2024-11-03 01:30",
        ],
        vec![
            "-newermt",
            "2024-01-01",
            ",",
            "-newermt",
            "2024-04-07 02:30",
        ],
        vec![
            "-newermt",
            "2024-07-01",
            ",",
            "-newermt",
            "2024-04-07 02:30",
        ],
        vec!["-newermt", "2024-10-06 02:30"],
        vec!["-newermt", "2024-04-07 02:30"],
        vec!["-newermt", "2024-01-01 10:00"],
        vec!["-newermt", "yesterday"],
        vec!["-newermt", "1 day ago"],
        vec!["-newermt", "2 days ago"],
        vec!["-newermt", "now"],
        vec!["-newermt", "today"],
        vec!["-newermt", "24 hours ago"],
        vec!["-newermt", "-1 day"],
        vec!["-newermt", "now-1 days"],
        vec!["-newermt", "now", ",", "-newermt", "2024-11-03 01:30"],
        vec!["-newermt", "today", ",", "-newermt", "2024-04-07 02:30"],
        vec![
            "-newermt",
            "24 hours ago",
            ",",
            "-newermt",
            "2024-11-03 01:30",
        ],
        vec![
            "-newermt",
            "2024-01-01T00:00Z",
            ",",
            "-newermt",
            "2024-04-07 02:30",
        ],
        vec![
            "-newermt",
            "2024-01-01T00:00+05:30",
            ",",
            "-newermt",
            "2024-11-03 01:30",
        ],
        vec![
            "-newermt",
            "2024-07-01T00:00+05:30",
            ",",
            "-newermt",
            "2024-11-03 01:30",
        ],
        vec!["-newermt", "yesterday", ",", "-newermt", "2024-11-03 01:30"],
        vec!["-newermt", "yesterday", ",", "-newermt", "2024-04-07 02:30"],
        vec!["-newermt", "2100-01-01 10:00"],
        vec!["-newermt", "2024-01-01T10:00Z"],
        vec!["-newermt", "2024-01-01T10:00+05:30"],
        vec!["-newermt", "2024-01-01T10:00"],
    ];
    if calendar::ZONES.contains(&zone) {
        expressions.extend(calendar::EXPRESSIONS.map(|value| vec!["-newermt", value]));
        let seeds = match zone {
            "Asia/Almaty" => Some((
                ["1000 days ago", "33 months ago", "3 years ago"],
                "2024-02-29 23:30",
            )),
            "America/Asuncion" => Some((
                ["800 days ago", "27 months ago", "3 years ago"],
                "2024-03-23 23:30",
            )),
            _ => None,
        };
        if let Some((values, date)) = seeds {
            expressions.extend(values.map(|value| vec!["-newermt", value, ",", "-newermt", date]));
        }
    }
    if let Some((_, date)) = D148_OVERLAPS.iter().find(|(name, _)| *name == zone) {
        expressions.push(vec!["-newermt", "1 second ago"]);
        expressions.extend(D148_CLOCKS.map(|value| vec!["-newermt", value, ",", "-newermt", date]));
    }
    for expression in expressions {
        let expression: Vec<_> = ["-type", "f", "("]
            .into_iter()
            .chain(expression)
            .chain([")"])
            .collect();
        let mut oracle = oracle_at(now);
        if let Some(tz) = std::env::var_os("TZ") {
            oracle.env("TZ", tz);
        } else {
            oracle.env_remove("TZ");
        }
        if zone == "discovery" {
            // Compare the same database: ferret discovers /etc/zoneinfo;
            // GNU needs TZDIR explicitly on this NixOS host.
            oracle.env("TZDIR", super::super::zone::directory());
        }
        let gnu = gnu::output(oracle.arg(&tree.0).args(&expression));
        let args = tree.args(&expression);
        let plan = Plan::parse_started(&args, started, &crate::find::process_options());
        let case = format!("{zone} now={now} {expression:?}");
        tally.total += 1;
        let exception = D148_EXCEPTIONS.iter().position(|row| {
            row.zone == zone
                && row.now == now
                && expression[3..expression.len() - 1] == *row.expression
        });
        if !gnu.status.success() {
            if plan.is_ok() {
                differences.push(format!("gap accepted: {case}"));
            }
            continue;
        }
        let Ok(plan) = plan else {
            differences.push(format!("date rejected: {case}"));
            continue;
        };
        let mut output = Output::default();
        let outcome = plan.run(&mut plan.live_source(), &mut output).unwrap();
        assert_eq!(outcome.errors, 0, "{case}");
        let differs = records(&output.bytes, b'\n') != records(&gnu.stdout, b'\n');
        let Some(index) = exception else {
            if differs {
                differences.push(format!("selection differs: {case}"));
            }
            continue;
        };
        let exception = &D148_EXCEPTIONS[index];
        tally.seen[index] += 1;
        tally.excepted += 1;
        if !differs {
            differences.push(format!("D148 exception now agrees: {case}"));
            continue;
        }
        // Ferret selects GNU's own answer for the actual instant; GNU's
        // answer is that instant moved by the documented shift.
        let instant = exception.cutoff;
        let gnu_at = |stamp: i64| {
            let at = gnu::output(oracle_at(now).env("TZ", zone).arg(&tree.0).args([
                "-type",
                "f",
                "-newermt",
                &format!("@{stamp}"),
            ]));
            assert!(at.status.success(), "{case}");
            at.stdout
        };
        if records(&output.bytes, b'\n') != records(&gnu_at(instant), b'\n') {
            differences.push(format!("{}: ferret cutoff moved: {case}", exception.reason));
        }
        if records(&gnu.stdout, b'\n') != records(&gnu_at(instant + exception.gnu_shift), b'\n') {
            differences.push(format!("{}: GNU shift changed: {case}", exception.reason));
        }
    }
}

pub(super) fn in_zones(zones: &[&str]) -> Option<String> {
    if let Ok(zone) = std::env::var("FERRET_TEST_FIND_ZONE") {
        return Some(zone);
    }
    let test = std::thread::current().name().unwrap().to_owned();
    for zone in zones {
        let output = Command::new(std::env::current_exe().unwrap())
            .args([&test, "--exact", "--nocapture"])
            .env("FERRET_TEST_FIND_ZONE", zone)
            .env("TZ", zone)
            .env("TZDIR", super::super::zone::directory())
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{zone}\n{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
    None
}

#[test]
fn calendar_days_retain_reference_dst_across_seasonal_changes() {
    let Some(zone) = in_zones(&[
        "UTC",
        "Australia/Sydney",
        "America/New_York",
        "AAA0BBB,317/0,318/0",
    ]) else {
        return;
    };
    let tree = Tree::new("relative-days");
    // Seasonal-only changes make calendar subtraction with retained DST
    // equal elapsed days. The political-offset cases live in calendar.rs.
    for now in instants() {
        let started = UNIX_EPOCH + Duration::from_secs(now) + Duration::from_nanos(123_456_789);
        for (value, days) in [
            ("yesterday", 1),
            ("1 day ago", 1),
            ("-1 day", 1),
            ("now-1 days", 1),
            ("2 days ago", 2),
        ] {
            let cutoff = started - Duration::from_secs(days * 86400);
            for (name, stamp) in [
                ("edge-before", cutoff - Duration::from_nanos(1)),
                ("edge-equal", cutoff),
                ("edge-after", cutoff + Duration::from_nanos(1)),
            ] {
                let path = tree.0.join(name);
                let file = fs::File::create(path).unwrap();
                file.set_times(fs::FileTimes::new().set_modified(stamp))
                    .unwrap();
            }
            let (outcome, output) = run_at(
                &tree.args(&["-type", "f", "-name", "edge-*", "-newermt", value]),
                started,
            );
            assert_eq!(outcome.errors, 0);
            assert_eq!(
                records(&output.bytes, b'\n'),
                paths(&tree, &["edge-after"]),
                "{zone} now={now} {value}"
            );
        }
    }
}

#[test]
fn date_arguments_seed_later_dst_overlap() {
    let Some(zone) = in_zones(&["Australia/Sydney", "America/New_York"]) else {
        return;
    };
    let (date, january, july, cases) = if zone == "Australia/Sydney" {
        (
            "2024-04-07 02:30",
            1_712_417_400,
            1_712_421_000,
            [
                (1_712_408_400, 1_712_417_400),
                (1_712_426_400, 1_712_421_000),
            ],
        )
    } else {
        (
            "2024-11-03 01:30",
            1_730_615_400,
            1_730_611_800,
            [
                (1_730_606_400, 1_730_611_800),
                (1_730_624_400, 1_730_615_400),
            ],
        )
    };
    let tree = Tree::new("date-offset-guess");
    // Relative dates retain the reference seed even when their result lies
    // across DST. Explicit ISO offsets also seed GNU's next local conversion.
    for (now, expected) in cases {
        let started = UNIX_EPOCH + Duration::from_secs(now);
        for (value, cutoff) in [
            ("now", expected),
            ("today", expected),
            ("yesterday", expected),
            ("2 days ago", expected),
            ("24 hours ago", expected),
            ("2024-01-01T00:00Z", january),
            ("2024-01-01T00:00+05:30", january),
            ("2024-07-01T00:00+05:30", july),
        ] {
            for (name, seconds) in [("edge-equal", cutoff), ("edge-after", cutoff + 1)] {
                fs::File::create(tree.0.join(name))
                    .unwrap()
                    .set_times(
                        fs::FileTimes::new()
                            .set_modified(UNIX_EPOCH + Duration::from_secs(seconds)),
                    )
                    .unwrap();
            }
            let (outcome, output) = run_at(
                &tree.args(&[
                    "-type", "f", "-name", "edge-*", "(", "-newermt", value, ",", "-newermt", date,
                    ")",
                ]),
                started,
            );
            assert_eq!(outcome.errors, 0);
            assert_eq!(
                records(&output.bytes, b'\n'),
                paths(&tree, &["edge-after"]),
                "{zone} now={now} {value}"
            );
        }
    }
}

#[test]
fn listing_uses_captured_time_and_gnu_age_boundaries() {
    if in_zones(&["UTC"]).is_none() {
        return;
    }
    let tree = Tree::new("listing-clock");
    let now = OBSERVED[0];
    let started = UNIX_EPOCH + Duration::from_secs(now);
    // GNU's recent window includes exactly 180 days ago and one hour ahead.
    // Sampling only years-old files hid the former 182.6-day approximation.
    for (stamp, date) in [
        (now - 15_552_001, "May 18  2026"),
        (now - 15_552_000, "May 18 22:05"),
        (now + 3600, "Nov 14 23:05"),
        (now + 3601, "Nov 14  2026"),
    ] {
        let path = tree.0.join("edge");
        fs::File::create(path)
            .unwrap()
            .set_times(fs::FileTimes::new().set_modified(UNIX_EPOCH + Duration::from_secs(stamp)))
            .unwrap();
        let (outcome, output) = run_at(&tree.args(&["-name", "edge", "-ls"]), started);
        assert_eq!(outcome.errors, 0);
        let text = String::from_utf8(output.bytes).unwrap();
        assert!(text.contains(date), "stamp={stamp}: {text}");
        let target = tree.0.join("listing");
        let (outcome, _) = run_at(
            &tree.args(&["-name", "edge", "-fls", target.to_str().unwrap()]),
            started,
        );
        assert_eq!(outcome.errors, 0);
        assert_eq!(fs::read_to_string(target).unwrap(), text);
    }
}

#[test]
fn extreme_date_arguments_do_not_overflow() {
    let output = Command::new(std::env::current_exe().unwrap())
        .args([
            "find::tests::timezones::zone_process",
            "--exact",
            "--nocapture",
        ])
        .env("FERRET_TEST_FIND_ZONE", "extreme")
        .env("TZ", "EST5EDT,M3.2.0,M11.1.0")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}
