//! The names image against a plain sort of its rows: every row's bytes,
//! every distinct name's rows, and every pattern's matches, over names
//! chosen to sit on the layout's edges.

use std::ops::ControlFlow;

use super::build::{RowNames, write_with};
use super::{Match, NameKey, Names, UNIT};
use crate::NameId;

fn rows(names: &[Vec<u8>]) -> RowNames {
    let mut rows = RowNames::default();
    for name in names {
        assert!(rows.push(name[..].into()));
    }
    rows
}

fn image(names: &[Vec<u8>], threads: usize) -> Vec<u8> {
    write_with(&rows(names), threads).expect("fits")
}

/// Names on the layout's edges, each repeated by row as `copies` says.
fn edge_names() -> Vec<Vec<u8>> {
    // A head longer than a unit, a name of 255 bytes and one longer (the
    // u16 length), and names sharing 254 or more bytes with their head.
    let mut names: Vec<Vec<u8>> = vec![
        vec![b'h'; UNIT + 100],
        [vec![b'h'; UNIT + 100], b"x".to_vec()].concat(),
        vec![b'l'; 255],
        vec![b'l'; 254],
        [vec![b'l'; 300], b"tail".to_vec()].concat(),
        [vec![b'l'; 300], vec![b'm'; 256]].concat(),
    ];
    // Runs long enough to fill units exactly and spill: names of 30 bytes
    // sharing most of their head, then sharing nothing with it but much with
    // the name before.
    for i in 0..400u32 {
        names.push(format!("run-{:026}", i * 7).into_bytes());
    }
    for i in 0..60u32 {
        names.push(format!("q{i:03}-shared-with-the-name-before").into_bytes());
    }
    // 0xff bytes, which also end a block's records, and other high bytes.
    names.push(vec![0xff]);
    names.push(vec![0xff, 0xff, 0xff]);
    names.push(vec![b'z', 0xff, b'a']);
    names.push(vec![0xe2, 0x84, 0xaa, b'.', b'R', b'S']);
    names.push(vec![0xe2, 0x84, 0xaa, b'.', b'r', b's']);
    // Case variants for a folded match, and straddling suffixes: each of
    // these shares its head's bytes up to the last one or two.
    for name in [
        "Makefile",
        "MAKEFILE",
        "makefile",
        "makeFile",
        "Makefile.am",
        "data.tar.gz",
        "data.tar.gzz",
        "data.tar.gzip",
        "a.rs",
        "b.rs",
        "x",
        "xs",
    ] {
        names.push(name.as_bytes().to_vec());
    }
    names
}

/// Rows: every edge name once, some many times, in a scattered order.
fn edge_rows() -> Vec<Vec<u8>> {
    let names = edge_names();
    let mut rows = Vec::new();
    for (i, name) in names.iter().enumerate() {
        for _ in 0..1 + (i % 5 == 0) as usize * (i % 13) {
            rows.push(name.clone());
        }
    }
    // Interleave so that a name's rows are not adjacent.
    let n = rows.len();
    (0..n).map(|i| rows[(i * 7919) % n].clone()).collect()
}

/// The distinct names of `rows`, sorted, each with its rows.
fn oracle(rows: &[Vec<u8>]) -> Vec<(Vec<u8>, Vec<u32>)> {
    let mut map = std::collections::BTreeMap::<Vec<u8>, Vec<u32>>::new();
    for (row, name) in rows.iter().enumerate() {
        map.entry(name.clone()).or_default().push(row as u32);
    }
    map.into_iter().collect()
}

fn all_keys(names: &Names<'_>) -> Vec<(NameKey, Vec<u8>, u32)> {
    let mut keys = Vec::new();
    names.scan(|key, name, rows| {
        keys.push((key, name.to_vec(), rows));
        ControlFlow::Continue(())
    });
    keys
}

#[test]
fn every_row_and_name_round_trips() {
    let rows = edge_rows();
    let image = image(&rows, 1);
    let names = Names::open(&image, rows.len() as u32).unwrap();
    let expected = oracle(&rows);
    assert_eq!(names.rows() as usize, rows.len());
    assert_eq!(names.distinct() as usize, expected.len());
    for (row, name) in rows.iter().enumerate() {
        let got = names.name(NameId(row as u32));
        assert_eq!(got, &name[..], "row {row}");
        assert_eq!(got.to_vec(), *name);
        assert_eq!(names.get(names.key(NameId(row as u32))), &name[..]);
    }
    let keys = all_keys(&names);
    assert_eq!(keys.len(), expected.len());
    for ((key, name, count), (want, want_rows)) in keys.iter().zip(&expected) {
        assert_eq!(name, want);
        assert_eq!(*count as usize, want_rows.len());
        assert_eq!(names.count(*key) as usize, want_rows.len());
        let mut got = Vec::new();
        names.rows_of(&[*key], &mut got);
        assert_eq!(got, *want_rows, "{name:?}");
    }
    assert!(keys.windows(2).all(|w| w[0].0 < w[1].0), "keys ascend");
    // The layout's edges were reached: a block of several units, and a
    // block whose records fill it to the byte.
    let blocks = names.blocks();
    assert!((0..blocks).any(|b| names.span(b).1 - names.span(b).0 > UNIT));
    let full = (0..blocks).any(|b| {
        let (at, end) = names.span(b);
        let mut last = at;
        names.records(b, |_, _, record| {
            last = record.end;
            ControlFlow::Continue(())
        });
        last == end
    });
    assert!(full, "no block filled its unit exactly");
}

#[test]
fn rows_of_several_keys_appends_each_in_turn() {
    let rows = edge_rows();
    let image = image(&rows, 1);
    let names = Names::open(&image, rows.len() as u32).unwrap();
    let keys: Vec<_> = all_keys(&names).into_iter().map(|k| k.0).collect();
    let mut got = Vec::new();
    names.rows_of(&keys, &mut got);
    let want: Vec<u32> = oracle(&rows).into_iter().flat_map(|(_, r)| r).collect();
    assert_eq!(got, want);
}

#[test]
fn each_of_some_keys_reads_what_a_scan_does() {
    let rows = edge_rows();
    let image = image(&rows, 1);
    let names = Names::open(&image, rows.len() as u32).unwrap();
    let all = all_keys(&names);
    // Every third key, and the last of each block, so that one block gives
    // several keys and a block's last record is asked for.
    let some: Vec<_> = all
        .iter()
        .enumerate()
        .filter(|&(i, k)| i % 3 == 0 || all.get(i + 1).is_none_or(|n| n.0.0 >> 8 != k.0.0 >> 8))
        .map(|(_, k)| k.clone())
        .collect();
    let keys: Vec<_> = some.iter().map(|k| k.0).collect();
    let mut got = Vec::new();
    names.each_of(&keys, |key, name, count| {
        got.push((key, name.to_vec(), count))
    });
    assert_eq!(got, some);
}

#[test]
fn containing_agrees_with_a_filter_over_every_name() {
    let rows = edge_rows();
    let image = image(&rows, 1);
    let names = Names::open(&image, rows.len() as u32).unwrap();
    let all = all_keys(&names);
    // Each needle a slice of some name, so it may lie in the shared part,
    // the suffix, or across them.
    let mut needles: Vec<Vec<u8>> = vec![b"".to_vec(), b"zz-no-such".to_vec()];
    for (_, name, _) in all.iter().step_by(17) {
        let n = name.len();
        needles.extend(
            [
                &name[..1],
                &name[n / 3..n.min(n / 3 + 4)],
                &name[n - 1..],
                &name[..],
            ]
            .map(<[u8]>::to_vec),
        );
    }
    for needle in needles {
        let mut got = Vec::new();
        names.containing(
            |hay, from| {
                (from..=hay.len().checked_sub(needle.len())?)
                    .find(|&s| hay[s..].starts_with(&needle))
            },
            &mut got,
        );
        let want: Vec<_> = all
            .iter()
            .filter(|(_, name, _)| {
                name.windows(needle.len().max(1))
                    .any(|w| needle.is_empty() || w == &needle[..])
            })
            .map(|k| k.0)
            .collect();
        assert_eq!(got, want, "{:?}", needle.escape_ascii().to_string());
    }
}

/// `matching` against a filter over the sorted names.
fn check_match(names: &Names<'_>, pattern: Match<'_>, keep: impl Fn(&[u8]) -> bool) -> usize {
    let mut got = Vec::new();
    names.matching(pattern, &mut got);
    let want: Vec<NameKey> = all_keys(names)
        .into_iter()
        .filter(|(_, name, _)| keep(name))
        .map(|k| k.0)
        .collect();
    assert_eq!(got, want, "{pattern:?}");
    got.len()
}

#[test]
fn matching_agrees_with_a_filter_over_every_name() {
    let rows = edge_rows();
    let image = image(&rows, 1);
    let names = Names::open(&image, rows.len() as u32).unwrap();
    let mut patterns: Vec<Vec<u8>> = edge_names();
    patterns.extend(
        [
            "",
            "gz",
            "gzz",
            "zz",
            "zip",
            ".rs",
            "s",
            "rs",
            "x",
            "makefile",
            "MAKEFILE.AM",
            "run-",
            "q0",
            "-shared-with-the-name-before",
            "tail",
            "not-there",
        ]
        .iter()
        .map(|p| p.as_bytes().to_vec()),
    );
    // Longer than every name.
    patterns.push(vec![b'l'; 2000]);
    patterns.push(vec![0xff, 0xff]);
    patterns.push(vec![0xaa, b'.', b'r', b's']);
    for p in &patterns {
        check_match(&names, Match::Literal(p), |n| n == &p[..]);
        check_match(&names, Match::FoldedLiteral(p), |n| {
            n.eq_ignore_ascii_case(p)
        });
        check_match(&names, Match::Prefix(p), |n| n.starts_with(p));
        check_match(&names, Match::Suffix(p), |n| n.ends_with(p));
    }
    // A whole name is one match; its case variants are four.
    assert_eq!(
        check_match(&names, Match::Literal(b"data.tar.gz"), |n| n
            == b"data.tar.gz"),
        1
    );
    assert_eq!(
        check_match(&names, Match::FoldedLiteral(b"MAKEFILE"), |n| n
            .eq_ignore_ascii_case(b"makefile")),
        4
    );
    // Folding leaves non-ASCII bytes alone.
    assert_eq!(
        check_match(
            &names,
            Match::FoldedLiteral(&[0xe2, 0x84, 0xaa, b'.', b'r', b's']),
            |n| n.eq_ignore_ascii_case(&[0xe2, 0x84, 0xaa, b'.', b'r', b's'])
        ),
        2
    );
}

/// Disabling the straddle (reading a short suffix alone) loses these: each
/// stored suffix is shorter than the pattern, which reaches into the head.
#[test]
fn a_suffix_reaching_into_the_head_matches() {
    let rows: Vec<Vec<u8>> = ["data.tar.gz", "data.tar.gzz", "notes.txt", "notes.txtt"]
        .iter()
        .map(|n| n.as_bytes().to_vec())
        .collect();
    let image = image(&rows, 1);
    let names = Names::open(&image, rows.len() as u32).unwrap();
    for (suffix, want) in [
        (&b"gzz"[..], vec![&b"data.tar.gzz"[..]]),
        (b".gzz", vec![b"data.tar.gzz"]),
        (b"txtt", vec![b"notes.txtt"]),
        (b"data.tar.gzz", vec![b"data.tar.gzz"]),
    ] {
        let mut keys = Vec::new();
        names.matching(Match::Suffix(suffix), &mut keys);
        let got: Vec<Vec<u8>> = keys.iter().map(|&k| names.get(k).to_vec()).collect();
        assert_eq!(got, want.iter().map(|w| w.to_vec()).collect::<Vec<_>>());
    }
}

#[test]
fn a_build_is_the_same_bytes_on_any_number_of_threads() {
    // Enough rows for the split to cut several parts, names sharing their
    // first eight bytes so that one part holds them all.
    let mut rows = Vec::new();
    for i in 0..40_000u32 {
        rows.push(format!("node_modules_{:03}", (i * 7) % 150).into_bytes());
        rows.push(format!("{}", i * 13).into_bytes());
        if i % 3 == 0 {
            rows.push(vec![0xe2, 0x84, 0xaa, (i % 200) as u8 + 1]);
        }
    }
    let one = image(&rows, 1);
    for threads in [2, 3, 5, 8, 16, 255] {
        assert!(one == image(&rows, threads), "{threads} threads");
    }
    let names = Names::open(&one, rows.len() as u32).unwrap();
    for (row, name) in rows.iter().enumerate().step_by(97) {
        assert_eq!(names.name(NameId(row as u32)), &name[..]);
    }
    // Helpers that cannot start leave their work to the threads that did.
    for fail_from in [0, 1, 3] {
        let seams = crate::fan_out::seam::Seams {
            fail_from: Some(fail_from),
            ..Default::default()
        };
        let _seams = seams.set();
        assert!(one == image(&rows, 8), "from {fail_from}");
    }
    // More threads than rows leaves parts and chunks empty.
    let few = &rows[..3];
    assert!(image(few, 1) == image(few, 16));
}

#[test]
fn an_empty_image_opens_with_no_names() {
    let image = image(&[], 1);
    let names = Names::open(&image, 0).unwrap();
    assert_eq!((names.rows(), names.distinct()), (0, 0));
    assert!(all_keys(&names).is_empty());
    let mut out = Vec::new();
    names.matching(Match::Suffix(b"x"), &mut out);
    assert!(out.is_empty());
    assert!(Names::open(&image, 1).is_err());
}

/// Reads every structure a checked image lends; none may panic.
fn read_all(names: &Names<'_>) {
    for row in 0..names.rows() {
        names.name(NameId(row)).to_vec();
        names.key(NameId(row));
    }
    let keys = all_keys(names);
    for (key, _, _) in &keys {
        names.count(*key);
    }
    let mut out = Vec::new();
    for pattern in [
        Match::Literal(b"a.rs"),
        Match::FoldedLiteral(b"makefile"),
        Match::Prefix(b"run-"),
        Match::Suffix(b"gzz"),
    ] {
        names.matching(pattern, &mut out);
    }
}

#[test]
fn a_truncated_image_is_refused() {
    let rows = edge_rows();
    let image = image(&rows, 1);
    for len in 0..image.len() {
        assert!(
            Names::open(&image[..len], rows.len() as u32).is_err(),
            "{len} of {}",
            image.len()
        );
    }
}

#[test]
fn a_changed_byte_is_refused_or_reads_safely() {
    let rows = edge_rows();
    let image = image(&rows, 1);
    // The posting payload is intpack's to frame; see the module doc.
    let payload = image.len()
        - Names::open(&image, rows.len() as u32)
            .unwrap()
            .payload
            .len();
    for at in (0..payload).step_by(3) {
        for flip in [0x01, 0xff] {
            let mut bad = image.clone();
            bad[at] ^= flip;
            if let Ok(names) = Names::open(&bad, rows.len() as u32) {
                // A change inside a name that keeps the order is a different
                // valid image; a change to the header never.
                assert!(at >= super::HEADER, "header byte {at} accepted");
                read_all(&names);
            }
        }
    }
}
