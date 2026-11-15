//! Aggregate-only D66 census. Reads catalogued document paths without writing
//! them. Build timing includes tokenization, sorting/dedup and Bloom 8, but
//! excludes document I/O. No document identifiers, names or bytes are printed.

use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::time::{Duration, Instant};

use ferret_index::pair::PairFilter;
use ferret_text::{Scratch, pair_keys};

#[derive(Default)]
struct Census {
    scratch: Scratch,
    keys: Vec<u64>,
    counts: Vec<usize>,
    bytes: u64,
    elapsed: Duration,
}

impl Census {
    fn document(&mut self, bytes: &[u8]) {
        let start = Instant::now();
        self.keys.clear();
        pair_keys(bytes, &mut self.scratch, |key| self.keys.push(key));
        let filter = PairFilter::new(&mut self.keys);
        self.elapsed += start.elapsed();
        self.bytes += bytes.len() as u64;
        self.counts.push(filter.len());
        std::hint::black_box(filter);
    }

    fn report(&mut self, index_bytes: u64, unreadable: usize, changed: usize) {
        self.counts.sort_unstable();
        let total: usize = self.counts.iter().sum();
        println!("documents: {}", self.counts.len());
        println!("unreadable: {unreadable}");
        println!("changed_since_catalog: {changed}");
        println!("document_bytes: {}", self.bytes);
        println!("filter_bytes: {total}");
        println!("index_bytes: {index_bytes}");
        if index_bytes > 0 {
            println!(
                "filter_percent_of_index: {:.2}",
                total as f64 * 100.0 / index_bytes as f64
            );
        }
        println!("build_ns: {}", self.elapsed.as_nanos());
        println!(
            "build_ns_per_byte: {:.2}",
            self.elapsed.as_nanos() as f64 / self.bytes.max(1) as f64
        );
        for (label, percent) in [("p50", 50), ("p90", 90), ("p99", 99), ("max", 100)] {
            let at = (self.counts.len() * percent)
                .div_ceil(100)
                .saturating_sub(1);
            println!(
                "distinct_pairs_{label}: {}",
                self.counts.get(at).copied().unwrap_or(0)
            );
        }
    }
}

/// Files in the content-index directory, including manifest and segments.
fn directory_bytes(dir: &Path) -> crate::Result<u64> {
    let mut bytes = 0;
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let metadata = entry.metadata()?;
        if metadata.is_dir() {
            bytes += directory_bytes(&entry.path())?;
        } else {
            bytes += metadata.len();
        }
    }
    Ok(bytes)
}

pub(crate) fn run(dir: &Path, index: &Path) -> crate::Result<()> {
    let catalog = crate::open_catalog(dir)?;
    let docs = crate::census::hashed_documents(&catalog)?;
    let mut census = Census::default();
    let (mut unreadable, mut changed) = (0, 0);
    let mut path = Vec::new();
    for doc in docs {
        path.clear();
        catalog.path(doc.name, &mut path);
        let Ok(bytes) = fs::read(Path::new(std::ffi::OsStr::from_bytes(&path))) else {
            unreadable += 1;
            continue;
        };
        if ferret_catalog::checkpoint_checksum(&bytes) != doc.hash {
            changed += 1;
        }
        census.document(&bytes);
    }
    census.report(directory_bytes(index)?, unreadable, changed);
    Ok(())
}

/// The existing verify-100k corpus, generated without filesystem overhead.
pub(crate) fn synthetic() -> crate::Result<()> {
    let mut census = Census::default();
    for dir in 0..100 {
        for file in 0..1000 {
            census.document(&crate::content_engine::verification_bytes(dir, file));
        }
    }
    census.report(0, 0, 0);
    Ok(())
}
