//! Standard-offset changes and skipped dates distinguish calendar arithmetic
//! with a retained DST flag from elapsed durations and automatic DST selection.

use super::*;
use crate::find::zone::calendar::{civil_date, days_from_civil};

pub(super) const ZONES: [&str; 5] = [
    "America/Asuncion",
    "Asia/Almaty",
    "Pacific/Apia",
    "Europe/Moscow",
    "America/Caracas",
];
pub(super) const EXPRESSIONS: [&str; 26] = [
    "1 day ago",
    "2 days ago",
    "3 days ago",
    "4 days ago",
    "7 days ago",
    "30 days ago",
    "365 days ago",
    "800 days ago",
    "1000 days ago",
    "2000 days ago",
    "1 week ago",
    "7 weeks ago",
    "52 weeks ago",
    "114 weeks ago",
    "143 weeks ago",
    "1 month ago",
    "7 months ago",
    "12 months ago",
    "27 months ago",
    "33 months ago",
    "1 year ago",
    "2 years ago",
    "3 years ago",
    "6 years ago",
    "-800 days",
    "now-1000 days",
];

pub(super) fn instants(zone: &str) -> Option<Vec<u64>> {
    let starts: &[u64] = match zone {
        "America/Asuncion" => &[1728086400, 1728864000], // 2024-10-05, 2024-10-14
        "Asia/Almaty" => &[1709164800],                  // 2024-02-29
        "Pacific/Apia" => &[1325116800],                 // 2011-12-29
        "Europe/Moscow" => &[1301097600, 1414195200],    // 2011-03-26, 2014-10-25
        "America/Caracas" => &[1197072000, 1461974400],  // 2007-12-08, 2016-04-30
        _ => return None,
    };
    Some(
        OBSERVED
            .into_iter()
            .chain([1711886400, 1709208000]) // Month-end and leap-day normalisation.
            .chain(
                starts
                    .iter()
                    .flat_map(|start| (0..=48).map(move |hour| start + hour * 3600)),
            )
            .collect(),
    )
}

pub(super) fn stamps(now: u64) -> Vec<u64> {
    let (year, month, day) = civil_date((now / 86400) as i64);
    EXPRESSIONS
        .into_iter()
        .flat_map(|value| {
            let value = value
                .strip_prefix("now-")
                .or_else(|| value.strip_prefix('-'))
                .unwrap_or(value);
            let mut parts = value.split_whitespace();
            let count: i64 = parts.next().unwrap().parse().unwrap();
            let unit = parts.next().unwrap().trim_end_matches('s');
            // These are fixture locations around the *elapsed/UTC*
            // alternatives, not expected answers. GNU alone decides
            // which files should match.
            let nominal = match unit {
                "day" => now as i64 - count * 86400,
                "week" => now as i64 - count * 7 * 86400,
                "month" | "year" => {
                    let months = year * 12 + i64::from(month)
                        - 1
                        - count * if unit == "year" { 12 } else { 1 };
                    days_from_civil(months.div_euclid(12), months.rem_euclid(12) as u32 + 1, day)
                        * 86400
                        + (now % 86400) as i64
                }
                _ => unreachable!(),
            };
            [
                -86401, -86400, -86399, -7201, -3601, -1, 0, 1, 3601, 7201, 86399, 86400, 86401,
            ]
            .into_iter()
            .map(move |delta| u64::try_from(nominal + delta).unwrap())
        })
        .chain(
            [1709227800, 1709231400, 1711247400, 1711251000]
                .into_iter()
                .flat_map(|stamp| [stamp - 1, stamp, stamp + 1]),
        )
        .collect()
}

#[test]
fn calendar_units_seed_their_resolved_standard_offset() {
    let Some(zone) = in_zones(&["Asia/Almaty", "America/Asuncion"]) else {
        return;
    };
    let (date, clock, calendar, values) = if zone == "Asia/Almaty" {
        (
            "2024-02-29 23:30",
            1709231400,
            1709227800,
            ["1000 days ago", "33 months ago", "3 years ago"],
        )
    } else {
        (
            "2024-03-23 23:30",
            1711247400,
            1711251000,
            ["800 days ago", "27 months ago", "3 years ago"],
        )
    };
    let tree = Tree::new("calendar-seeds");
    let started = UNIX_EPOCH + Duration::from_secs(OBSERVED[0]);
    // GNU's next overlap follows the offset used in the calendar conversion,
    // which can differ from the reference's standard offset after politics.
    for (value, cutoff) in [("now", clock), ("24 hours ago", clock)]
        .into_iter()
        .chain(values.map(|value| (value, calendar)))
    {
        let cutoff = UNIX_EPOCH + Duration::from_secs(cutoff);
        for (name, stamp) in [
            ("edge-equal", cutoff),
            ("edge-after", cutoff + Duration::from_nanos(1)),
        ] {
            fs::File::create(tree.0.join(name))
                .unwrap()
                .set_times(fs::FileTimes::new().set_modified(stamp))
                .unwrap();
        }
        let (outcome, output) = run_at(
            &tree.args(&[
                "-type", "f", "-name", "edge-*", "(", "-newermt", value, ",", "-newermt", date, ")",
            ]),
            started,
        );
        assert_eq!(outcome.errors, 0);
        assert_eq!(
            records(&output.bytes, b'\n'),
            paths(&tree, &["edge-after"]),
            "{zone} {value}"
        );
    }
}

#[test]
fn calendar_units_preserve_dst_across_standard_offset_changes() {
    let Some(zone) = in_zones(&[
        "UTC",
        "America/Asuncion",
        "Asia/Almaty",
        "Pacific/Apia",
        "Europe/Moscow",
        "America/Caracas",
    ]) else {
        return;
    };
    // GNU 4.11.0 cutoffs, bisected with a status-checked oracle at fixed
    // clocks. Elapsed-day mutation fails Asuncion/Almaty and accepts Apia's
    // skipped day.
    let cases = [
        (
            "America/Asuncion",
            1728993600,
            "3 days ago",
            Some(1728738000),
        ),
        (
            "America/Asuncion",
            1729047599,
            "3 days ago",
            Some(1728791999),
        ),
        (
            "America/Asuncion",
            1729047600,
            "3 days ago",
            Some(1728788400),
        ),
        (
            "America/Asuncion",
            1794693900,
            "800 days ago",
            Some(1725577500),
        ),
        (
            "America/Asuncion",
            1794693900,
            "114 weeks ago",
            Some(1725750300),
        ),
        (
            "America/Asuncion",
            1794693900,
            "27 months ago",
            Some(1723676700),
        ),
        (
            "America/Asuncion",
            1794693900,
            "3 years ago",
            Some(1700003100),
        ),
        ("Asia/Almaty", 1794693900, "1000 days ago", Some(1708290300)),
        ("Asia/Almaty", 1794693900, "143 weeks ago", Some(1708203900)),
        ("Asia/Almaty", 1794693900, "33 months ago", Some(1707944700)),
        ("Asia/Almaty", 1794693900, "3 years ago", Some(1699995900)),
        ("Pacific/Apia", 1325282400, "yesterday", None),
        ("Pacific/Apia", 1325282400, "1 week ago", Some(1324764000)),
        ("Pacific/Apia", 1325282400, "1 month ago", Some(1322776800)),
        ("Pacific/Apia", 1325282400, "1 year ago", Some(1293832800)),
        ("Pacific/Apia", 1325282400, "24 hours ago", Some(1325196000)),
        ("Europe/Moscow", 1302868800, "30 days ago", Some(1300280400)),
        ("Europe/Moscow", 1302868800, "3 weeks ago", Some(1301058000)),
        ("Europe/Moscow", 1302868800, "1 month ago", Some(1300194000)),
        ("Europe/Moscow", 1302868800, "1 year ago", Some(1271336400)),
        ("Europe/Moscow", 1416052800, "30 days ago", Some(1413457200)),
        ("Europe/Moscow", 1416052800, "4 weeks ago", Some(1413630000)),
        ("Europe/Moscow", 1416052800, "1 month ago", Some(1413370800)),
        ("Europe/Moscow", 1416052800, "1 year ago", Some(1384513200)),
        (
            "America/Caracas",
            1197288000,
            "2 days ago",
            Some(1197113400),
        ),
        (
            "America/Caracas",
            1197288000,
            "1 week ago",
            Some(1196681400),
        ),
        (
            "America/Caracas",
            1197288000,
            "1 month ago",
            Some(1194694200),
        ),
        (
            "America/Caracas",
            1197288000,
            "1 year ago",
            Some(1165750200),
        ),
        ("America/Caracas", 1462104000, "1 day ago", Some(1462019400)),
        (
            "America/Caracas",
            1462104000,
            "1 week ago",
            Some(1461501000),
        ),
        (
            "America/Caracas",
            1462104000,
            "1 month ago",
            Some(1459513800),
        ),
        (
            "America/Caracas",
            1462104000,
            "1 year ago",
            Some(1430483400),
        ),
        ("UTC", 1711886400, "1 month ago", Some(1709380800)),
        ("UTC", 1709208000, "1 year ago", Some(1677672000)),
    ];
    let tree = Tree::new("calendar-offsets");
    for (case_zone, now, value, cutoff) in cases {
        if zone != case_zone {
            continue;
        }
        let fraction = Duration::from_nanos(123_456_789);
        let started = UNIX_EPOCH + Duration::from_secs(now) + fraction;
        let args = tree.args(&["-type", "f", "-name", "edge-*", "-newermt", value]);
        let Some(cutoff) = cutoff else {
            assert!(
                Plan::parse_started(&args, started, &crate::find::process_options()).is_err(),
                "{zone} {now} {value}"
            );
            continue;
        };
        let cutoff = UNIX_EPOCH + Duration::from_secs(cutoff) + fraction;
        for (name, stamp) in [
            ("edge-before", cutoff - Duration::from_nanos(1)),
            ("edge-equal", cutoff),
            ("edge-after", cutoff + Duration::from_nanos(1)),
        ] {
            fs::File::create(tree.0.join(name))
                .unwrap()
                .set_times(fs::FileTimes::new().set_modified(stamp))
                .unwrap();
        }
        let (outcome, output) = run_at(&args, started);
        assert_eq!(outcome.errors, 0);
        assert_eq!(
            records(&output.bytes, b'\n'),
            paths(&tree, &["edge-after"]),
            "{zone} {now} {value}"
        );
    }
}
