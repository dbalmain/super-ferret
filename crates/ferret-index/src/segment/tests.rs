//! Every test drives the real [`Writer`], [`Inverter`] and [`Segment`]:
//! round trips against the input, a lookup at every block boundary, and
//! mutation fuzz that truncates and flips the written bytes.

use std::collections::BTreeMap;

use super::read::SAMPLE;
use super::*;

/// Seeded xorshift64*, matching the idiom in
/// `crates/ferret-verify/src/tests.rs`.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }

    fn bytes(&mut self, min: usize, max: usize) -> Vec<u8> {
        let len = min + self.below(max - min + 1);
        (0..len).map(|_| self.next() as u8).collect()
    }

    /// `count` distinct documents from `first..=last`, ascending.
    fn docs(&mut self, first: u32, last: u32, count: usize) -> Vec<u32> {
        let span = (last - first) as usize + 1;
        if count * 2 > span {
            let mut all: Vec<u32> = (first..=last).collect();
            while all.len() > count {
                let i = self.below(all.len());
                all.remove(i);
            }
            return all;
        }
        let mut set = std::collections::BTreeSet::new();
        while set.len() < count {
            set.insert(first + self.below(span) as u32);
        }
        set.into_iter().collect()
    }
}

type Terms = BTreeMap<Vec<u8>, Vec<u32>>;

fn write(first: u32, last: u32, terms: &Terms) -> (Vec<u8>, Sizes) {
    let mut writer = Writer::new(first, last).unwrap();
    for (term, docs) in terms {
        writer.push(term, docs).unwrap();
    }
    let mut bytes = Vec::new();
    let sizes = writer.finish(&mut bytes).unwrap();
    assert_eq!(sizes.total(), bytes.len() as u64);
    (bytes, sizes)
}

#[test]
fn unsupported_dictionary_codecs_are_rejected() {
    let (mut bytes, _) = write(0, 0, &Terms::new());
    for codec in [0u32, 2, u32::MAX] {
        bytes[16..20].copy_from_slice(&codec.to_le_bytes());
        assert!(
            matches!(Segment::open(&bytes[..]), Err(ReadError::Codec { dictionary, postings: POSTINGS_CODEC }) if dictionary == codec)
        );
    }
}

fn documents(hit: Hit) -> Vec<u32> {
    match hit {
        Hit::Single(doc) => vec![doc],
        Hit::Postings(postings) => {
            let mut out = Vec::new();
            postings.decode(&mut out);
            assert_eq!(out.len(), postings.len() as usize);
            let mut cursor = postings.cursor();
            let walked: Vec<u32> = std::iter::from_fn(|| cursor.next()).collect();
            assert_eq!(walked, out);
            out
        }
    }
}

/// Reads `bytes` back and checks it holds exactly `terms`: in order through
/// [`Segment::terms`], by [`Segment::lookup`], and through `next_geq`.
fn check(bytes: &[u8], first: u32, last: u32, terms: &Terms, rng: &mut Rng) {
    let segment = Segment::open(bytes).unwrap();
    let info = segment.info();
    assert_eq!((info.first, info.last), (first, last));
    assert_eq!(info.terms, terms.len() as u64);
    assert_eq!(info.pairs, terms.values().map(|d| d.len() as u64).sum());
    assert_eq!(info.tokenizer_version, ferret_text::TERM_VERSION);

    let mut iter = segment.terms();
    let mut expected = terms.iter();
    while let Some((term, entry)) = iter.next_term().unwrap() {
        let (want_term, want_docs) = expected.next().unwrap();
        assert_eq!(term, want_term.as_slice());
        assert_eq!(entry.df as usize, want_docs.len());
        assert_eq!(&documents(segment.read(&entry).unwrap()), want_docs);
        // The stream's read-ahead window reads the same list.
        assert_eq!(&documents(iter.read(&entry).unwrap()), want_docs);
    }
    assert!(expected.next().is_none());

    for (term, docs) in terms {
        let hit = segment.lookup(term).unwrap().unwrap();
        assert_eq!(matches!(hit, Hit::Single(_)), docs.len() == 1);
        if let Hit::Postings(postings) = &hit {
            let mut cursor = postings.cursor();
            let mut target = first.saturating_sub(3);
            loop {
                let want = docs.get(docs.partition_point(|&d| d < target)).copied();
                assert_eq!(cursor.next_geq(target), want, "next_geq({target})");
                let Some(at) = want else { break };
                let Some(next) = at.checked_add(rng.below(40) as u32) else {
                    break;
                };
                target = next;
            }
        }
        assert_eq!(&documents(hit), docs);
        // A term just past this one, absent unless it is the next term.
        let mut after = term.clone();
        after.push(0);
        if !terms.contains_key(&after) {
            assert!(segment.lookup(&after).unwrap().is_none());
        }
    }
    for _ in 0..50 {
        let probe = rng.bytes(0, 12);
        if !terms.contains_key(&probe) {
            assert!(segment.lookup(&probe).unwrap().is_none());
        }
    }
    // A seek, at absent probes and at present terms, yields every later
    // term after at most one block of earlier ones.
    let present = terms.keys().step_by(terms.len() / 20 + 1).cloned();
    for probe in (0..20).map(|_| rng.bytes(0, 12)).chain(present) {
        let mut iter = segment.terms_from(&probe);
        let (mut skipped, mut seen) = (0, Vec::new());
        while let Some((term, _)) = iter.next_term().unwrap() {
            if term < probe.as_slice() {
                assert!(seen.is_empty());
                skipped += 1;
            } else {
                seen.push(term.to_vec());
            }
        }
        assert!(skipped <= BLOCK, "skipped {skipped} before {probe:?}");
        let want: Vec<_> = terms
            .range(probe.clone()..)
            .map(|(t, _)| t.clone())
            .collect();
        assert_eq!(seen, want);
    }
}

/// Random terms in two families, long shared prefixes and none, with
/// documents from `first..=last` at the frequencies the brief names.
fn random_terms(rng: &mut Rng, first: u32, last: u32, count: usize) -> Terms {
    const DFS: [usize; 7] = [1, 2, 127, 128, 129, 130, 256];
    let docs = (last - first) as usize + 1;
    let mut terms = Terms::new();
    terms.insert(b"everywhere".to_vec(), (first..=last).collect());
    while terms.len() < count {
        let term = if rng.below(2) == 0 {
            let mut term = b"a_long_shared_prefix_of_forty_bytes_____".to_vec();
            term.extend(rng.bytes(0, 6));
            term
        } else {
            rng.bytes(1, 64)
        };
        let df = match rng.below(4) {
            0 => DFS[rng.below(DFS.len())],
            1 => 1 + rng.below(8),
            _ => 1,
        };
        let list = rng.docs(first, last, df.min(docs));
        terms.insert(term, list);
    }
    terms
}

// ── round trips ──

#[test]
fn random_segments_round_trip() {
    for seed in 1..=8u64 {
        let mut rng = Rng(0x5e9_0000 ^ seed);
        let first = rng.below(1 << 20) as u32;
        let last = first + 200 + rng.below(800) as u32;
        let count = 1 + rng.below(600);
        let terms = random_terms(&mut rng, first, last, count);
        let (bytes, sizes) = write(first, last, &terms);
        assert_eq!(
            sizes.singletons,
            terms.values().filter(|d| d.len() == 1).count() as u64
        );
        check(&bytes, first, last, &terms, &mut rng);
    }
}

#[test]
fn document_frequencies_around_a_pfor_block_round_trip() {
    let mut rng = Rng(0xdf);
    let (first, last) = (10, 10 + 999);
    let mut terms = Terms::new();
    for df in [1, 2, 127, 128, 129, 130, 1000] {
        terms.insert(format!("df{df:04}").into_bytes(), rng.docs(first, last, df));
    }
    // 130 consecutive documents: a run block then a tail.
    terms.insert(b"run".to_vec(), (first..first + 130).collect());
    let (bytes, _) = write(first, last, &terms);
    // Identical bytes need no second read-back; the in-memory path's round
    // trips are checked above. Open it once to be sure it is a segment.
    assert_eq!(
        Segment::open(bytes.as_slice()).unwrap().info().terms,
        terms.len() as u64
    );
}

#[test]
fn empty_segment_round_trips() {
    let terms = Terms::new();
    let (bytes, sizes) = write(7, 9, &terms);
    assert_eq!(sizes.total(), HEAD as u64);
    check(&bytes, 7, 9, &terms, &mut Rng(1));
}

#[test]
fn single_term_segments_round_trip() {
    for docs in [vec![u32::MAX], vec![3, u32::MAX]] {
        let terms = Terms::from([(b"only".to_vec(), docs)]);
        let (bytes, _) = write(3, u32::MAX, &terms);
        check(&bytes, 3, u32::MAX, &terms, &mut Rng(2));
    }
    let terms = Terms::from([(Vec::new(), vec![0])]);
    let (bytes, _) = write(0, 0, &terms);
    check(&bytes, 0, 0, &terms, &mut Rng(3));
}

// ── lookups at block boundaries ──

/// Regression guard for an off-by-one in the block search: with `<` for
/// `<=`, a term that is a block's first term is searched for in the block
/// before it and reported absent.
#[test]
fn lookup_finds_terms_at_every_block_edge() {
    // Past two resident samples of the block index, and a partial last
    // block, so lookups land on both sides of each sample edge.
    let blocks = 2 * SAMPLE + 2;
    let count = blocks * BLOCK + 5;
    let terms: Terms = (0..count)
        .map(|i| (format!("t{i:05}").into_bytes(), vec![i as u32]))
        .collect();
    let last_doc = count as u32;
    let (bytes, _) = write(0, last_doc, &terms);
    let segment = Segment::open(bytes.as_slice()).unwrap();
    let doc = |term: &str| match segment.lookup(term.as_bytes()).unwrap() {
        Some(Hit::Single(doc)) => Some(doc),
        Some(Hit::Postings(_)) => panic!("{term} has one document"),
        None => None,
    };
    for b in 0..=blocks {
        let first = b * BLOCK;
        assert_eq!(
            doc(&format!("t{first:05}")),
            Some(first as u32),
            "first of block {b}"
        );
        if b < blocks {
            let last = first + BLOCK - 1;
            assert_eq!(
                doc(&format!("t{last:05}")),
                Some(last as u32),
                "last of block {b}"
            );
            // Between this block's last term and the next block's first.
            assert_eq!(doc(&format!("t{last:05}~")), None, "after block {b}");
        }
    }
    assert_eq!(doc("t"), None, "before the first term");
    assert_eq!(doc("t00405"), Some(405));
    assert_eq!(doc("t004050"), None, "inside a block, absent");
    assert_eq!(doc(&format!("t{:05}", count - 1)), Some(count as u32 - 1));
    assert_eq!(doc("u"), None, "after the last term");
    check(&bytes, 0, last_doc, &terms, &mut Rng(0xb10c));
}

// ── inverter and writer contract ──

#[test]
fn inverter_matches_a_brute_force_inversion() {
    let mut rng = Rng(0x1_17e7);
    let mut inverter = Inverter::new(usize::MAX);
    let mut expected = Terms::new();
    let vocabulary: Vec<Vec<u8>> = (0..200).map(|_| rng.bytes(1, 10)).collect();
    for doc in 40..140u32 {
        for _ in 0..rng.below(30) {
            let term = &vocabulary[rng.below(vocabulary.len())];
            inverter.add(doc, term).unwrap();
            let docs = expected.entry(term.clone()).or_default();
            if docs.last() != Some(&doc) {
                docs.push(doc);
            }
        }
    }
    assert!(inverter.memory() > 0);
    let writer = inverter.drain_into(40, 139).unwrap();
    assert!(inverter.is_empty());
    assert_eq!(inverter.memory(), 0);
    let mut bytes = Vec::new();
    writer.finish(&mut bytes).unwrap();
    check(&bytes, 40, 139, &expected, &mut rng);
}

/// The drain orders terms by their bytes where an eight-byte prefix ties or
/// misleads: a term that is another's prefix, zero bytes against the
/// padding, and boxed keys beside inline ones sharing their first eight.
#[test]
fn inverter_drains_in_byte_order_past_the_prefix() {
    let long = |tail: &[u8]| [b"abcdefgh".as_slice(), &[b'-'; 16], tail].concat();
    let mut terms: Vec<Vec<u8>> = vec![
        b"ab".to_vec(),
        b"ab\0".to_vec(),
        b"ab\0c".to_vec(),
        b"abc".to_vec(),
        b"\0".to_vec(),
        b"\xff".to_vec(),
        b"abcdefgh".to_vec(),
        b"abcdefgh\0".to_vec(),
        b"abcdefghz".to_vec(),
        long(b"a"),
        long(b""),
        long(b"\xff"),
        b"abcdefgg\xff".to_vec(),
    ];
    let mut inverter = Inverter::new(usize::MAX);
    for term in &terms {
        inverter.add(1, term).unwrap();
    }
    let mut drained = Vec::new();
    inverter
        .drain_into_with(1, 1, |term, _, _| drained.push(term.to_vec()))
        .unwrap();
    terms.sort();
    assert_eq!(drained, terms);
}

/// A drain large enough to sort in parts, with partitions of every size
/// from empty to most of the terms, comes out in byte order, also when the
/// system refuses the sorting threads (D152).
#[test]
fn inverter_drains_a_large_skewed_drain_in_byte_order() {
    let mut seed = 0x9e37_79b9_7f4a_7c15u64;
    let mut random = || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    };
    let mut terms = std::collections::BTreeSet::new();
    while terms.len() < 3 * super::invert::PARTS_FROM {
        let bits = random();
        // Mostly one first byte, as natural vocabularies skew.
        let first = if bits % 3 == 0 {
            (bits >> 8) as u8
        } else {
            b's'
        };
        let len = 1 + (bits >> 16) as usize % 30;
        let term: Vec<u8> = std::iter::once(first)
            .chain((1..len).map(|_| random() as u8))
            .collect();
        terms.insert(term);
    }
    for refused in [false, true] {
        let hooks = if refused {
            ferret_threads::Hooks::refusing("ferret-index", 0)
        } else {
            ferret_threads::Hooks::default()
        };
        let hooks = hooks.with_cores(8);
        let _hooks = std::sync::Arc::new(hooks).set();
        let mut inverter = Inverter::new(usize::MAX);
        for term in &terms {
            inverter.add(1, term).unwrap();
        }
        let mut drained = Vec::new();
        let ((), shortfall) = ferret_threads::noting(|| {
            inverter
                .drain_into_with(1, 1, |term, _, _| drained.push(term.to_vec()))
                .unwrap();
        });
        assert!(drained.iter().eq(terms.iter()), "{refused}");
        assert_eq!(shortfall.is_some(), refused, "{refused}");
    }
}

#[test]
fn inverter_reports_full_at_its_bound_and_refuses_falling_documents() {
    let mut inverter = Inverter::new(200);
    inverter.add(5, b"x").unwrap();
    assert!(!inverter.is_full());
    for i in 0..10u8 {
        inverter.add(5, &[b'a', i]).unwrap();
    }
    assert!(inverter.is_full());
    assert_eq!(inverter.add(4, b"x"), Err(WriteError::DocOrder));
    assert_eq!(
        inverter.drain_into(6, 9).err(),
        Some(WriteError::DocRange(5))
    );
}

/// A spilling writer, spilled after every push, writes the very bytes the
/// in-memory writer does, with sections past the spill threshold so whole
/// chunks leave memory, a partial chunk stays behind, and postings travel
/// through the scratch file.
#[test]
fn a_spilling_writer_writes_the_same_bytes() {
    let mut rng = Rng(0x0005_9111);
    let (first, last) = (1_000, 10_001_000);
    let mut terms = Terms::new();
    while terms.len() < 60_000 {
        let df = if rng.below(4) == 0 {
            2 + rng.below(6)
        } else {
            1
        };
        terms.insert(rng.bytes(4, 40), rng.docs(first, last, df));
    }
    for i in 0..60u32 {
        // Strided with jitter: wide gaps, so the lists are long in bytes.
        let list = (0..20_000)
            .map(|d| first + d * 499 + rng.below(400) as u32)
            .collect();
        terms.insert(format!("zz-long-{i:02}").into_bytes(), list);
    }
    let (memory, sizes) = write(first, last, &terms);
    assert!(
        sizes.blocks > super::write::SPILL as u64 && sizes.postings > super::write::SPILL as u64
    );

    let dir = std::env::temp_dir().join(format!("ferret-index-spill-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let open = |name: &str| {
        std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(dir.join(name))
            .unwrap()
    };
    let (out, scratch) = (open("out"), open("postings"));
    let paced = std::cell::Cell::new(0);
    let pace = |n: usize| {
        paced.set(paced.get() + n);
        Ok(())
    };
    let mut writer = Writer::spilling(first, last, out.try_clone().unwrap(), scratch).unwrap();
    for (term, docs) in &terms {
        writer.push(term, docs).unwrap();
        writer.spill(&pace).unwrap();
    }
    let spilled = writer.finish_spilled(&pace).unwrap();
    let bytes = std::fs::read(dir.join("out")).unwrap();
    std::fs::remove_dir_all(&dir).unwrap();

    assert_eq!(spilled, sizes);
    assert!(
        bytes == memory,
        "spilled segment differs from the in-memory one"
    );
    // Every byte but the head is paced once, and spilled postings once more
    // on their way to scratch.
    let once = sizes.total() - sizes.head;
    assert!(paced.get() as u64 > once && paced.get() as u64 <= once + 2 * sizes.postings);
    // Identical bytes need no second read-back; the in-memory path's round
    // trips are checked above. Open it once to be sure it is a segment.
    assert_eq!(
        Segment::open(bytes.as_slice()).unwrap().info().terms,
        terms.len() as u64
    );
}

#[test]
fn writer_rejects_input_that_breaks_its_contract() {
    assert_eq!(
        Writer::new(5, 4).err(),
        Some(WriteError::Range { first: 5, last: 4 })
    );
    let mut writer = Writer::new(10, 20).unwrap();
    writer.push(b"b", &[10]).unwrap();
    assert_eq!(writer.push(b"b", &[11]), Err(WriteError::TermOrder));
    assert_eq!(writer.push(b"a", &[11]), Err(WriteError::TermOrder));
    assert_eq!(writer.push(b"c", &[]), Err(WriteError::NoDocuments));
    assert_eq!(writer.push(b"c", &[12, 12]), Err(WriteError::DocOrder));
    assert_eq!(writer.push(b"c", &[9, 12]), Err(WriteError::DocRange(9)));
    assert_eq!(writer.push(b"c", &[12, 21]), Err(WriteError::DocRange(21)));
    writer.push(b"c", &[12, 20]).unwrap();
    let mut bytes = Vec::new();
    writer.finish(&mut bytes).unwrap();
    let terms = Terms::from([(b"b".to_vec(), vec![10]), (b"c".to_vec(), vec![12, 20])]);
    check(&bytes, 10, 20, &terms, &mut Rng(4));
}

// ── mutation fuzz ──

/// Opens `bytes` and reads everything: every term, every list, every
/// lookup. A clean segment returns `Ok`; a damaged one must return the
/// error, never panic.
fn exercise(bytes: &[u8]) -> Result<(), ReadError> {
    let segment = Segment::open(bytes)?;
    let mut terms = Vec::new();
    let mut iter = segment.terms();
    while let Some((term, entry)) = iter.next_term()? {
        terms.push(term.to_vec());
        documents(segment.read(&entry)?);
        documents(iter.read(&entry)?);
    }
    for term in &terms {
        segment.lookup(term)?;
    }
    Ok(())
}

/// A segment with several chunks in both blocks and postings, and its
/// boundaries: head fields, then each section's end.
fn fuzz_segment() -> (Vec<u8>, Vec<usize>) {
    let mut rng = Rng(0xf022);
    let terms = random_terms(&mut rng, 100, 3099, 900);
    let (bytes, sizes) = write(100, 3099, &terms);
    assert!(sizes.blocks > 2 * CHUNK as u64 && sizes.postings > 2 * CHUNK as u64);
    let mut edges = vec![0, 8, 12, FIELDS, HEAD - 16, HEAD];
    let mut at = HEAD as u64;
    for len in [sizes.blocks, sizes.postings, sizes.index, sizes.sums] {
        at += len;
        edges.push(at as usize);
    }
    (bytes, edges)
}

fn mutation_fuzz(iterations: u64) {
    let (bytes, edges) = fuzz_segment();
    exercise(&bytes).unwrap();
    for &edge in &edges[..edges.len() - 1] {
        for cut in [edge.saturating_sub(1), edge, edge + 1] {
            assert!(exercise(&bytes[..cut]).is_err(), "truncated at {cut}");
        }
    }
    let mut longer = bytes.clone();
    longer.push(0);
    assert!(exercise(&longer).is_err(), "extended by a byte");

    let mut rng = Rng(0x0dba_11ca_fef0_0d42);
    // The head, then each section.
    let sections: Vec<(usize, usize)> = edges[4..].windows(2).map(|w| (w[0], w[1])).collect();
    for i in 0..iterations {
        let cut = rng.below(bytes.len());
        assert!(exercise(&bytes[..cut]).is_err(), "truncated at {cut}");

        let (start, end) = sections[i as usize % sections.len()];
        let mut flipped = bytes.clone();
        for _ in 0..1 + rng.below(3) {
            let at = start + rng.below(end - start);
            flipped[at] ^= 1 << rng.below(8);
        }
        if flipped != bytes {
            assert!(exercise(&flipped).is_err(), "flip in {start}..{end}");
        }
    }
}

#[test]
fn mutation_fuzz_never_panics() {
    mutation_fuzz(300);
}

/// Longer mutation fuzz run, for ad hoc use:
/// `FERRET_SEGMENT_FUZZ_ITERS=20000 cargo test -p ferret-index -- --ignored
/// mutation_fuzz_long`.
#[test]
#[ignore = "extended gate; run in release"]
fn mutation_fuzz_long() {
    let iterations = std::env::var("FERRET_SEGMENT_FUZZ_ITERS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(20_000);
    mutation_fuzz(iterations);
}

// ── diagnostic sweep ──

/// Recomputes every checksum of a codec 1 segment after a test edits it, so
/// only [`Segment::verify`]'s decoding checks can find the edit.
fn reseal(bytes: &mut [u8]) {
    let entry = |i: usize| FIELDS + i * TABLE_ENTRY;
    let extent = |bytes: &[u8], i: usize| {
        let at = entry(i);
        (u64_at(bytes, at) as usize, u64_at(bytes, at + 8) as usize)
    };
    let (sums_at, _) = extent(bytes, 3);
    let mut sums = Vec::new();
    for i in 0..2 {
        let (offset, len) = extent(bytes, i);
        let own: Vec<u8> = bytes[offset..offset + len]
            .chunks(CHUNK)
            .flat_map(checksum)
            .collect();
        bytes[entry(i) + 16..entry(i) + 32].copy_from_slice(&checksum(&own));
        sums.extend(own);
    }
    bytes[sums_at..sums_at + sums.len()].copy_from_slice(&sums);
    bytes[entry(3) + 16..entry(3) + 32].copy_from_slice(&checksum(&sums));
    let digest = checksum(&bytes[..HEAD - 16]);
    bytes[HEAD - 16..HEAD].copy_from_slice(&digest);
}

#[test]
fn verify_sweeps_a_healthy_segment() {
    let (bytes, _) = fuzz_segment();
    let segment = Segment::open(&bytes[..]).unwrap();
    assert!(segment.verify().unwrap() > 2 * CHUNK as u64);
}

/// A dictionary df larger than its list holds sends intpack's decoder past
/// the list's bytes; under valid checksums only the sweep can say so, and
/// it must say so as an error rather than a panic.
#[test]
fn verify_reports_a_list_its_dictionary_miscounts() {
    let terms = Terms::from([(b"a".to_vec(), vec![100, 101])]);
    let (mut bytes, _) = write(100, 3099, &terms);
    // Block 0's entry 0 carries no term bytes: its first byte is vbyte df.
    assert_eq!(bytes[HEAD], 2);
    bytes[HEAD] = 127;
    reseal(&mut bytes);
    let segment = Segment::open(&bytes[..]).unwrap();
    assert!(matches!(
        segment.verify(),
        Err(ReadError::Corrupt(Section::Postings))
    ));
}

/// Relative ids beyond the segment's span must fail before the rebase: here
/// every id wraps past `u32::MAX` to below `first`, ascending and under
/// `last`, which the old after-rebase check (ascending, `<= last`) passed.
#[test]
fn verify_reports_relative_ids_that_wrap_into_range() {
    let terms = Terms::from([(b"a".to_vec(), vec![3_500_000_000, 3_600_000_000])]);
    let (mut bytes, _) = write(0, 3_600_000_000, &terms);
    let (first, last) = (1_000_000_000u32, 1_000_000_010u32);
    let rebased = [3_500_000_000u32, 3_600_000_000].map(|doc| doc.wrapping_add(first));
    assert!(rebased[0] < rebased[1] && rebased[1] < first);
    bytes[24..28].copy_from_slice(&first.to_le_bytes());
    bytes[28..32].copy_from_slice(&last.to_le_bytes());
    reseal(&mut bytes);
    let segment = Segment::open(&bytes[..]).unwrap();
    assert!(matches!(
        segment.verify(),
        Err(ReadError::Corrupt(Section::Postings))
    ));
}

/// A list of three pfor blocks and a tail, alone in its segment, with the
/// byte offset of its skip table: entry `b` is block `b`'s last relative id
/// then its payload offset, both u32.
fn skip_table_segment() -> (Vec<u8>, usize) {
    let docs: Vec<u32> = (0..400).map(|i| 100 + i * 5 + i % 3).collect();
    let terms = Terms::from([(b"a".to_vec(), docs)]);
    let (bytes, _) = write(100, 3099, &terms);
    let at = u64_at(&bytes, FIELDS + TABLE_ENTRY) as usize;
    (bytes, at)
}

/// Queries seek through the skip table, which the sequential decode never
/// reads: a damaged offset or last value under valid checksums must still
/// fail the sweep.
#[test]
fn verify_reports_a_damaged_skip_table() {
    let (healthy, table) = skip_table_segment();
    Segment::open(&healthy[..]).unwrap().verify().unwrap();
    let word = |at: usize| u32::from_le_bytes(healthy[at..at + 4].try_into().unwrap());
    // Block 0's offset, block 1's offset one byte late, block 0's last id
    // one low (block 1's delta base).
    let edits = [
        (table + 4, u32::MAX),
        (table + 12, word(table + 12) + 1),
        (table, word(table) - 1),
    ];
    for (at, value) in edits {
        let mut bytes = healthy.clone();
        bytes[at..at + 4].copy_from_slice(&value.to_le_bytes());
        reseal(&mut bytes);
        let segment = Segment::open(&bytes[..]).unwrap();
        assert!(
            matches!(segment.verify(), Err(ReadError::Corrupt(Section::Postings))),
            "skip-table edit at {at} passed"
        );
    }
}

/// A last value one too high on a list with no tail: no later block takes
/// it as a delta base and every stored id still seeks, but a query seeking
/// one past the list lands in a block without its target and panics.
#[test]
fn verify_reports_an_overlarge_final_last_value() {
    let terms = Terms::from([(b"a".to_vec(), (0..128).collect())]);
    let (mut bytes, _) = write(0, 300, &terms);
    Segment::open(&bytes[..]).unwrap().verify().unwrap();
    let table = u64_at(&bytes, FIELDS + TABLE_ENTRY) as usize;
    assert_eq!(bytes[table..table + 4], 127u32.to_le_bytes());
    bytes[table..table + 4].copy_from_slice(&128u32.to_le_bytes());
    reseal(&mut bytes);
    let segment = Segment::open(&bytes[..]).unwrap();
    assert!(matches!(
        segment.verify(),
        Err(ReadError::Corrupt(Section::Postings))
    ));
}

/// Every one- and two-byte term hashes apart, spread over the low bits a
/// table indexes by and the high seven it tags slots with: a hash that
/// dropped a short term's tail, or mixed weakly, would still invert
/// correctly, only slowly.
#[test]
fn term_hashes_spread_over_short_terms() {
    let terms = (0..=255u8)
        .map(|a| vec![a])
        .chain((0..=u16::MAX).map(|ab| ab.to_le_bytes().to_vec()));
    let hashes: Vec<u64> = terms.map(|term| super::term_hash(&term)).collect();
    let distinct = |bits: fn(u64) -> u64| {
        let mut values: Vec<u64> = hashes.iter().map(|&hash| bits(hash)).collect();
        values.sort_unstable();
        values.dedup();
        values.len()
    };
    assert_eq!(distinct(|hash| hash), hashes.len());
    // 65,792 random values fill about 41,600 of 65,536 buckets.
    assert!(distinct(|hash| hash & 0xffff) > 40_000);
    assert_eq!(distinct(|hash| hash >> 57), 128);
}
