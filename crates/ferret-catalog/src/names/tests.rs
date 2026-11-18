//! The names image against a plain sort of its rows: every row's bytes,
//! every distinct name's rows, and every substring's matches, over names
//! chosen to sit on the layout's edges.

use std::ops::ControlFlow;

use super::build::{RowNames, write_with};
use super::{HEADER, NameKey, Names, Packed, UNIT};
use crate::NameId;
use crate::format::u64_at;

fn rows(names: &[Vec<u8>]) -> RowNames {
    let mut rows = RowNames::default();
    for name in names {
        assert!(rows.push(name[..].into()));
    }
    rows
}

fn image(names: &[Vec<u8>], threads: usize) -> Vec<u8> {
    write_with(rows(names), threads).expect("fits")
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
    names.scan(None, |key, name, rows| {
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
    assert_eq!(names.rows as usize, rows.len());
    assert_eq!(names.distinct as usize, expected.len());
    assert_eq!(names.verify(), Ok(()));
    for (row, name) in rows.iter().enumerate() {
        let got = names.name(NameId(row as u32));
        assert_eq!(got, &name[..], "row {row}");
        assert_eq!(got.to_vec(), *name);
    }
    let keys = all_keys(&names);
    for (row, name) in rows.iter().enumerate() {
        let key = names.key(NameId(row as u32));
        let at = keys.partition_point(|k| k.0 < key);
        assert_eq!(keys[at].1, *name, "row {row}'s key");
    }
    assert_eq!(keys.len(), expected.len());
    for ((key, name, count), (want, want_rows)) in keys.iter().zip(&expected) {
        assert_eq!(name, want);
        assert_eq!(*count as usize, want_rows.len());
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
fn a_scan_of_some_keys_reads_what_a_full_scan_does() {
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
    names.scan(Some(&keys), |key, name, count| {
        got.push((key, name.to_vec(), count));
        ControlFlow::Continue(())
    });
    assert_eq!(got, some);
    // A break stops it.
    let mut first = Vec::new();
    names.scan(Some(&keys), |key, _, _| {
        first.push(key);
        ControlFlow::Break(())
    });
    assert_eq!(first, keys[..1]);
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

/// Names of the longest length a row holds, `u16::MAX` bytes, so a block's
/// head spans many units, with a short name between their two rows.
#[test]
fn names_of_the_longest_length_round_trip() {
    let long = vec![b'h'; usize::from(u16::MAX)];
    let rows = vec![long.clone(), b"i".to_vec(), long.clone()];
    let image = image(&rows, 1);
    let names = Names::open(&image, rows.len() as u32).unwrap();
    assert_eq!(names.verify(), Ok(()));
    for (row, name) in rows.iter().enumerate() {
        assert_eq!(names.name(NameId(row as u32)), &name[..], "row {row}");
    }
    let key = names.key(NameId(0));
    assert_eq!(names.key(NameId(2)), key);
    // The long name alone fills 128 units, so its block spans more.
    let (at, end) = names.span(key.block());
    assert!(end - at > 128 * UNIT, "{} units", (end - at) / UNIT);
    let mut got = Vec::new();
    names.rows_of(&[key], &mut got);
    assert_eq!(got, [0, 2]);
}

/// A needle longer than a test search chunk is found whole: names join a
/// block at a time, never split, so the chunk is no limit on a match.
#[test]
fn a_needle_longer_than_a_chunk_finds_its_name() {
    let needle = vec![b'a'; super::search::CHUNK + 1];
    let rows = vec![needle.clone(), b"b".to_vec()];
    let image = image(&rows, 1);
    let names = Names::open(&image, rows.len() as u32).unwrap();
    let mut got = Vec::new();
    names.containing(
        |hay, from| {
            (from..=hay.len().checked_sub(needle.len())?).find(|&s| hay[s..].starts_with(&needle))
        },
        &mut got,
    );
    assert_eq!(got, [names.key(NameId(0))]);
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
        let hooks = ferret_threads::Hooks::refusing("ferret-catalog", fail_from);
        let _hooks = std::sync::Arc::new(hooks).set();
        assert!(one == image(&rows, 8), "from {fail_from}");
    }
    // More threads than rows leaves parts and chunks empty.
    let few = &rows[..3];
    assert!(image(few, 1) == image(few, 16));
}

/// The image of `names` with the keys of rows `a` and `b` swapped: each
/// key is still a record start, but no longer the record of the name whose
/// postings hold its row.
fn swap_keys(names: &[Vec<u8>], a: usize, b: usize) -> Vec<u8> {
    let mut bytes = image(names, 1);
    let len = |i: usize| crate::format::u64_at(&bytes, 16 + 8 * i) as usize;
    let at = super::HEADER + (0..5).map(len).sum::<usize>();
    let (from, to) = (at, at + len(5));
    let mut keys: Vec<u64> = {
        let names = Names::open(&bytes, names.len() as u32).expect("written");
        (0..names.rows as usize)
            .map(|row| names.keys.get(row))
            .collect()
    };
    keys.swap(a, b);
    let mut part = Vec::new();
    super::Packed::write(keys.into_iter(), &mut part);
    bytes[from..to].copy_from_slice(&part);
    bytes
}

#[test]
fn verify_finds_a_row_posted_under_a_name_its_key_is_not() {
    let names: Vec<Vec<u8>> = ["foo.rs", "bar", "foo.rs", "baz"]
        .map(|name| name.as_bytes().to_vec())
        .into();
    // Rows 0 and 1 hold different names; rows 0 and 2 the same one, so
    // swapping their keys changes nothing.
    for (a, b, holds) in [(0, 1, false), (0, 2, true), (1, 3, false)] {
        let bytes = swap_keys(&names, a, b);
        let table = Names::open(&bytes, names.len() as u32).expect("the frame is intact");
        let want = match holds {
            true => Ok(()),
            false => Err(crate::DecodeError::Corrupt("names")),
        };
        assert_eq!(table.verify(), want, "rows {a} and {b} swapped");
    }
}

#[test]
fn an_empty_image_opens_with_no_names() {
    let image = image(&[], 1);
    let names = Names::open(&image, 0).unwrap();
    assert_eq!((names.rows, names.distinct), (0, 0));
    assert!(all_keys(&names).is_empty());
    let mut out = Vec::new();
    // An empty needle matches anywhere, even in no bytes.
    names.containing(|_, from| Some(from), &mut out);
    assert!(out.is_empty());
    assert!(Names::open(&image, 1).is_err());
}

/// Reads everything an opened image lends; none may panic or loop, though
/// a malformed one may give wrong bytes.
fn read_all(names: &Names<'_>) {
    for row in 0..names.rows {
        names.name(NameId(row)).to_vec();
        names.key(NameId(row));
    }
    let keys: Vec<_> = all_keys(names).into_iter().map(|k| k.0).collect();
    names.scan(Some(&keys), |_, _, _| ControlFlow::Continue(()));
    let mut rows = Vec::new();
    names.rows_of(&keys, &mut rows);
    let mut out = Vec::new();
    names.containing(
        |hay, from| {
            hay[from..]
                .iter()
                .position(|&b| b == b'.')
                .map(|i| from + i)
        },
        &mut out,
    );
    let _ = names.verify();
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
    // The posting stream, its offsets and payload, is intpack's to frame;
    // see the module doc.
    let names = Names::open(&image, rows.len() as u32).unwrap();
    let stream = image.len() - names.payload.len() - (16 + names.offsets.data.len());
    for at in (0..stream).step_by(3) {
        for flip in [0x01, 0xff] {
            let mut bad = image.clone();
            bad[at] ^= flip;
            if let Ok(names) = Names::open(&bad, rows.len() as u32) {
                read_all(&names);
                // A change inside a name that keeps the order is a different
                // valid image; a change to the header never.
                assert!(
                    at >= super::HEADER || names.verify().is_err(),
                    "header byte {at} accepted"
                );
            }
        }
    }
}

#[test]
fn verify_reports_a_changed_posting_byte_without_panicking() {
    let rows = edge_rows();
    let image = image(&rows, 1);
    let names = Names::open(&image, rows.len() as u32).unwrap();
    let payload = image.len() - names.payload.len();
    let mut refused = 0;
    for at in payload..image.len() {
        for flip in [0x01, 0x80, 0xff] {
            let mut bad = image.clone();
            bad[at] ^= flip;
            if let Ok(names) = Names::open(&bad, rows.len() as u32) {
                // Only verify: the readers may still panic on such a block
                // (module doc), which is what verify is for.
                refused += usize::from(names.verify().is_err());
            }
        }
    }
    assert!(refused > 0, "no posting change was refused");
}

/// `image`, of one block, with its counts part replaced by `counts`, the
/// block's `counts@` end moved to match, and the header's lengths too.
fn with_counts(image: &[u8], counts: &[u8]) -> Vec<u8> {
    let lens: Vec<usize> = (0..8).map(|i| u64_at(image, 16 + 8 * i) as usize).collect();
    let mut parts = Vec::new();
    let mut at = HEADER;
    for &len in &lens {
        parts.push(image[at..at + len].to_vec());
        at += len;
    }
    assert_eq!(Packed::open(&parts[3]).unwrap().len, 2, "one block");
    parts[3].clear();
    Packed::write([0, counts.len() as u64].into_iter(), &mut parts[3]);
    parts[4] = counts.to_vec();
    let mut out = image[..HEADER].to_vec();
    for (i, part) in parts.iter().enumerate() {
        out[16 + 8 * i..24 + 8 * i].copy_from_slice(&(part.len() as u64).to_le_bytes());
        out.extend_from_slice(part);
    }
    out
}

/// Rows `a`, `a`, `b`: one block, counts `[2, 1]`.
fn two_names() -> Vec<u8> {
    let image = image(&[b"a".to_vec(), b"a".to_vec(), b"b".to_vec()], 1);
    assert_eq!(with_counts(&image, &[2, 1]), image);
    image
}

#[test]
fn verify_refuses_counts_that_end_inside_a_varint() {
    let image = two_names();
    assert_eq!(Names::open(&image, 3).unwrap().verify(), Ok(()));
    // Control: a whole extra count is refused (one count too many).
    let extra = with_counts(&image, &[2, 1, 0x01]);
    assert!(Names::open(&extra, 3).unwrap().verify().is_err(), "control");
    // A count cut off mid-varint.
    let cut = with_counts(&image, &[2, 1, 0x80]);
    let names = Names::open(&cut, 3).expect("the frame is intact");
    assert!(
        names.verify().is_err(),
        "a truncated varint in counts was accepted"
    );
}

/// The count 2 written in ten bytes, the last `last`: bit 63 and above.
fn ten_byte_two(last: u8) -> Vec<u8> {
    [&[0x82][..], &[0x80; 8], &[last]].concat()
}

#[test]
fn a_varint_tenth_byte_holds_only_bit_63() {
    let read = |bytes: &[u8]| super::take_varint(bytes, &mut 0);
    let mut max = Vec::new();
    super::put_varint(&mut max, u64::MAX);
    assert_eq!(max.len(), 10);
    assert_eq!(read(&max), Some(u64::MAX));
    assert_eq!(read(&ten_byte_two(0)), Some(2), "padded, still 64 bits");
    assert_eq!(read(&ten_byte_two(1)), Some(2 | 1 << 63));
    // 2^64 + 2, which a shift past bit 63 truncated to 2.
    assert_eq!(read(&ten_byte_two(2)), None);
    assert_eq!(read(&ten_byte_two(0x81)), None);
}

#[test]
fn verify_refuses_a_count_past_64_bits() {
    let image = two_names();
    // Control: `a`'s 2 in ten bytes is still 2, and verifies.
    let padded = with_counts(&image, &[ten_byte_two(0), vec![1]].concat());
    assert_eq!(Names::open(&padded, 3).unwrap().verify(), Ok(()), "control");
    // 2^64 + 2: read as 2 it agreed with the postings and keys.
    let over = with_counts(&image, &[ten_byte_two(2), vec![1]].concat());
    assert!(Names::open(&over, 3).unwrap().verify().is_err());
}

#[test]
fn a_count_past_u32_ends_the_counts() {
    // 2^32 for `a`. Verify refuses it as more than the rows either way;
    // with `u32::MAX` rows a clamp to `u32::MAX` would have passed that.
    let image = two_names();
    let over = with_counts(&image, &[0x80, 0x80, 0x80, 0x80, 0x10, 1]);
    let names = Names::open(&over, 3).unwrap();
    let mut counts = Vec::new();
    assert!(!names.block_counts(0, &mut counts), "read {counts:?}");
    assert_eq!(counts, []);
}

/// Rows over every layout edge the writer has: the edge names, a block
/// filled exactly by a head and a record sharing 254 bytes with it, one
/// filled by a lone head, heads whose suffixes are 255 and 65,535 bytes,
/// repeated names, blocks whose counts are only 1 and 2, and enough distinct
/// names for several sort parts and record chunks, in a scattered order.
fn fixture_rows() -> Vec<Vec<u8>> {
    let mut names = edge_rows();
    let head = [vec![1], vec![b'a'; 299]].concat();
    names.push([head.clone(), vec![b'b'; 160]].concat());
    names.push(head);
    names.push([vec![2], vec![b'c'; 507]].concat());
    names.push([vec![3], vec![b'd'; 254]].concat());
    names.push([vec![4], vec![b'e'; 65_534]].concat());
    // Blocks whose names have one row or two, never more.
    for i in 0..200u32 {
        for _ in 0..1 + usize::from(i % 10 == 0) {
            names.push(format!("pair-{i:04}").into_bytes());
        }
    }
    for i in 0..6_000u32 {
        names.push(format!("file-{:05}.{}", (i * 7919) % 20_000, i % 7).into_bytes());
        if i % 4 == 0 {
            names.push(format!("mod-{}.rs", i % 50).into_bytes());
        }
    }
    let n = names.len();
    (0..n).map(|i| names[(i * 4099) % n].clone()).collect()
}

#[test]
fn the_writer_writes_the_bytes_d149_shipped() {
    // Hashes of images written by D149's writer (6a8a064b): a change here is
    // a format change, which the reader must also take.
    assert_eq!(blake3::hash(&image(&[], 1)).to_hex().as_str(), EMPTY);
    let rows = fixture_rows();
    // The fixture sits on the edges it names: the first blocks' records.
    let one = image(&rows, 1);
    let record = |at: usize| one[HEADER + at..HEADER + at + 4].to_vec();
    let long = |len: u16| [vec![0, 255], len.to_le_bytes().to_vec()].concat();
    assert_eq!(record(0), long(300));
    assert_eq!(record(304)[..2], [254, 206]);
    assert_eq!(record(UNIT), long(508));
    assert_eq!(record(2 * UNIT), long(255));
    assert_eq!(record(3 * UNIT), long(65_535));
    for threads in [1, 3, 8] {
        let image = image(&rows, threads);
        assert_eq!(
            (image.len(), blake3::hash(&image).to_hex().as_str()),
            (FIXTURE_LEN, FIXTURE),
            "{threads} threads"
        );
    }
}

const EMPTY: &str = "8b9f293580634ed92d87cf46a99dc66ee8d9a3ac6152f0b2c33294567198bf64";
const FIXTURE_LEN: usize = 154_828;
const FIXTURE: &str = "ffda7597ed4da53835a3fd014937bbf5784dafc8bde7f1f9899d88918703c71e";
