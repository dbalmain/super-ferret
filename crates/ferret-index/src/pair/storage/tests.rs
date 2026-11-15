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
    // Every on-disk filter byte is integrity protected, including a chunk
    // spanning two documents. Damage is an error, never a false No.
    let mut bytes = pair.source.bytes;
    bytes[HEAD + 4096] ^= 1;
    let pair = PairFile::open(bytes).unwrap().unwrap();
    assert!(matches!(
        pair.contains(11, 19),
        Err(ReadError::Corrupt(Section::Blocks))
    ));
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
