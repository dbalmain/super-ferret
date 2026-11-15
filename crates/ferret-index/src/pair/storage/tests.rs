//! Boundary and integrity checks on the same writer and positional reader
//! used by follow/merge, with synthetic keys to force chunk boundaries.

use std::cell::Cell;
use std::fs;

use super::*;

struct Counted {
    bytes: Vec<u8>,
    read: Cell<usize>,
}
impl ReadAt for Counted {
    fn size(&self) -> io::Result<u64> {
        Ok(self.bytes.len() as u64)
    }
    fn read_exact_at(&self, buf: &mut [u8], offset: u64) -> io::Result<()> {
        self.read.set(self.read.get() + buf.len());
        self.bytes.read_exact_at(buf, offset)
    }
}

fn encoded(filters: &[Option<PairFilter>]) -> Vec<u8> {
    let path = std::env::temp_dir().join(format!("ferret-pair-container-{}", std::process::id()));
    let file = crate::regular::replace(&path).unwrap();
    let sizes = write(
        &file,
        (10, 10 + filters.len() as u32 - 1),
        |doc| Ok(filters[(doc - 10) as usize].clone()),
        &|_| Ok(()),
    )
    .unwrap();
    assert_eq!(file.metadata().unwrap().len(), sizes.total());
    let bytes = fs::read(&path).unwrap();
    fs::remove_file(path).unwrap();
    bytes
}

#[test]
fn small_crossing_and_large_filters_probe_checked_chunks_and_round_trip() {
    let small = PairFilter::new(&mut (0..4095).collect());
    let crossing = PairFilter::new(&mut vec![19, 23]);
    let large = PairFilter::new(&mut (0..50_000).collect());
    let filters = [
        Some(small),
        Some(crossing),
        None,
        Some(expected_empty()),
        Some(large),
    ];
    let bytes = encoded(&filters);
    let pair = PairFile::open(Counted {
        bytes,
        read: Cell::new(0),
    })
    .unwrap()
    .unwrap();
    for (i, filter) in filters.iter().enumerate() {
        assert_eq!(&pair.filter(10 + i as u32).unwrap(), filter);
    }
    for doc in [10, 11, 14] {
        for key in [0, 19, 23, 49_999, u64::MAX] {
            pair.source.read.set(0);
            assert_eq!(
                pair.contains(doc, key).unwrap(),
                filters[(doc - 10) as usize]
                    .as_ref()
                    .map(|p| p.contains(key))
            );
            assert!(pair.source.read.get() <= 6 * CHUNK);
        }
    }
    assert_eq!(pair.contains(12, 19).unwrap(), None);
    assert_eq!(pair.contains(13, 19).unwrap(), Some(false));
    // Several keys at once: the same answer as each alone, and a large
    // filter reads each probe chunk once however many keys land in it
    // (50,000 bytes is 13 chunks; 64 keys probe 384 bits).
    let many: Vec<u64> = (0..64).collect();
    for (doc, filter) in (10..).zip(&filters) {
        for keys in [&many[..], &[19, 23, u64::MAX], &[]] {
            let alone = filter.as_ref().map(|f| keys.iter().all(|&k| f.contains(k)));
            assert_eq!(pair.admits(doc, keys).unwrap(), alone, "{doc} {keys:?}");
        }
    }
    pair.source.read.set(0);
    assert_eq!(pair.admits(14, &many).unwrap(), Some(true));
    assert!(
        pair.source.read.get() <= 13 * CHUNK,
        "{}",
        pair.source.read.get()
    );
    // Every on-disk filter byte is integrity protected, including a chunk
    // spanning two documents. Damage is detected, never a false No, and
    // the public reads make the damaged document absent.
    let mut bytes = pair.source.bytes;
    bytes[HEAD + 4096] ^= 1;
    let pair = PairFile::open(bytes).unwrap().unwrap();
    assert!(matches!(
        pair.checked_contains(11, 19),
        Err(ReadError::Corrupt(Section::Blocks))
    ));
    assert_eq!(pair.contains(11, 19).unwrap(), None);
    assert_eq!(pair.filter(11).unwrap(), None);
    assert_eq!(pair.filter(10).unwrap(), filters[0]);
}

fn expected_empty() -> PairFilter {
    PairFilter::new(&mut Vec::new())
}

#[test]
fn offsets_and_checksums_corruption_is_rejected_on_open() {
    // A separate name prevents these two tests racing over a scratch file.
    let path = std::env::temp_dir().join(format!("ferret-pair-corrupt-{}", std::process::id()));
    let file = crate::regular::replace(&path).unwrap();
    write(
        &file,
        (0, 0),
        |_| Ok(Some(PairFilter::new(&mut vec![1, 2]))),
        &|_| Ok(()),
    )
    .unwrap();
    let bytes = fs::read(&path).unwrap();
    fs::remove_file(path).unwrap();
    for at in [HEAD + 2, bytes.len() - 1, HEAD - 1] {
        let mut damaged = bytes.clone();
        damaged[at] ^= 1;
        assert!(PairFile::open(damaged).is_err());
    }
}

#[test]
fn an_out_of_universe_range_is_refused_before_allocating() {
    let path = std::env::temp_dir().join(format!("ferret-pair-universe-{}", std::process::id()));
    let file = crate::regular::replace(&path).unwrap();
    assert!(matches!(
        write(&file, (0, u32::MAX), |_| Ok(None), &|_| Ok(())),
        Err(ReadError::Layout)
    ));
    assert_eq!(file.metadata().unwrap().len(), 0);
    fs::remove_file(path).unwrap();
}

/// Offsets that pass every checksum but decode past the payload (only a
/// writer bug or a re-signed file can make them) are a layout error. This
/// state panicked with a subtraction overflow before reads were checked.
#[test]
fn offsets_past_the_payload_are_a_layout_error_not_a_panic() {
    let universe = 1_000_000;
    let mut offsets = vec![1u8];
    elias_fano::encode(universe, &[500_000, 500_010], &mut offsets);
    let payload = vec![0xa5u8; 10];
    let mut bytes = vec![0; HEAD];
    bytes.extend_from_slice(&payload);
    let pair = PairFile {
        source: bytes,
        first: 0,
        last: 0,
        digest: [0; 16],
        offsets,
        sums: checksum(&payload).to_vec(),
        filters: (HEAD as u64, payload.len() as u64),
        universe,
        degraded: AtomicBool::new(false),
    };
    assert!(matches!(pair.checked_filter(0), Err(ReadError::Layout)));
    assert!(matches!(
        pair.checked_contains(0, 7),
        Err(ReadError::Layout)
    ));
    assert!(!pair.degraded());
    assert_eq!(pair.filter(0).unwrap(), None);
    assert!(pair.degraded());
    assert_eq!(pair.contains(0, 7).unwrap(), None);
}

/// Fails every read once `failing` is set, after open has read the
/// resident sections.
struct Failing {
    bytes: Vec<u8>,
    failing: Cell<bool>,
}
impl ReadAt for Failing {
    fn size(&self) -> io::Result<u64> {
        Ok(self.bytes.len() as u64)
    }
    fn read_exact_at(&self, buf: &mut [u8], offset: u64) -> io::Result<()> {
        if self.failing.get() {
            return Err(io::Error::other("injected read failure"));
        }
        self.bytes.read_exact_at(buf, offset)
    }
}

/// An I/O error is not a failed check: a filter read that meets one fails
/// its caller (a merge or retry stops and is retried) rather than reading
/// as absent, which would publish the documents without filters for good.
#[test]
fn an_io_error_on_a_filter_read_fails_and_does_not_degrade() {
    let filter = PairFilter::new(&mut (0..100).collect());
    let pair = PairFile::open(Failing {
        bytes: encoded(&[Some(filter)]),
        failing: Cell::new(false),
    })
    .unwrap()
    .unwrap();
    pair.source.failing.set(true);
    assert!(matches!(pair.filter(10), Err(ReadError::Io(_))));
    assert!(matches!(pair.contains(10, 7), Err(ReadError::Io(_))));
    assert!(!pair.degraded());
}

/// The open-time length check must agree with intpack's encoder, which it
/// restates; a drift in either refuses every valid file.
#[test]
fn ef_len_matches_the_encoder() {
    for (universe, n) in [
        (2, 2),
        (100, 3),
        (5_000, 17),
        (1 << 20, 2_000),
        (u32::MAX, 70_000),
    ] {
        let values: Vec<u32> = (0..n as u32).map(|i| i * (universe / n as u32)).collect();
        let mut out = Vec::new();
        elias_fano::encode(universe, &values, &mut out);
        assert_eq!(
            ef_len(universe, n, out[0]),
            Some(out.len()),
            "{universe} {n}"
        );
        assert_eq!(ef_len(universe, n, out[0] + 1), None);
    }
}
