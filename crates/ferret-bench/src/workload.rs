//! Shared workload sampling and postings helpers for content benchmarks.

use std::collections::HashMap;
use std::fs::File;

use ferret_index::segment::{Hit, Segment};
use ferret_index::{Certainty, Cursor, DocSet, postings};
use ferret_verify::{Grep, GrepFlags, Trigrams};

use crate::content_query::Rng;

/// Calls `visit(term, doc)` for every posting in `segments`.
fn postings_of(segments: &[Segment<File>], mut visit: impl FnMut(&[u8], u32)) -> crate::Result<()> {
    let mut docs = Vec::new();
    for segment in segments {
        let mut terms = segment.terms();
        while let Some((term, entry)) = terms.next_term()? {
            match segment.read(&entry)? {
                Hit::Single(doc) => visit(term, doc),
                Hit::Postings(list) => {
                    docs.clear();
                    list.decode(&mut docs);
                    for &doc in &docs {
                        visit(term, doc);
                    }
                }
            }
        }
    }
    Ok(())
}

/// Postings per document: each document's distinct-key count.
pub(crate) fn key_counts(segments: &[Segment<File>], bound: u32) -> crate::Result<Vec<u64>> {
    let mut counts = vec![0u64; bound as usize];
    postings_of(segments, |_, doc| counts[doc as usize] += 1)?;
    Ok(counts)
}

/// Reads the postings for each requested key.
pub(crate) fn read_terms(
    segments: &[Segment<File>],
    keys: impl IntoIterator<Item = Vec<u8>>,
) -> crate::Result<HashMap<Vec<u8>, postings::Term>> {
    keys.into_iter()
        .map(|key| {
            let term = postings::Term::read(segments, &key, &|| false)?;
            Ok((key, term))
        })
        .collect()
}

/// A trigram query's cursor tree over lists `terms` already holds.
pub(crate) fn trigram_cursor<'a>(
    query: &Trigrams,
    terms: &'a HashMap<Vec<u8>, postings::Term>,
    live: &'a DocSet,
) -> crate::Result<Cursor<'a>> {
    Ok(match query {
        Trigrams::All => Cursor::bits(live, Certainty::Maybe),
        Trigrams::None => Cursor::Empty,
        Trigrams::Key(key) => term_cursor(&terms[key.as_slice()]),
        Trigrams::And(parts) => Cursor::and(
            parts
                .iter()
                .map(|part| trigram_cursor(part, terms, live))
                .collect::<crate::Result<_>>()?,
        ),
        Trigrams::Or(parts) => Cursor::or(
            parts
                .iter()
                .map(|part| trigram_cursor(part, terms, live))
                .collect::<crate::Result<_>>()?,
            live.bound(),
            &|| false,
        )?,
    })
}

pub(crate) fn term_cursor(term: &postings::Term) -> Cursor<'_> {
    if term.docs() == 0 {
        Cursor::Empty
    } else {
        Cursor::Postings(Box::new(term.cursor()))
    }
}

/// Every document `cursor` yields.
pub(crate) fn drain(mut cursor: Cursor<'_>) -> Vec<u32> {
    let mut docs = Vec::new();
    let mut target = 0;
    while let Some((doc, _)) = cursor.next_geq(target) {
        docs.push(doc);
        let Some(next) = doc.checked_add(1) else {
            break;
        };
        target = next;
    }
    docs
}

/// Seeded reservoir sampling of terms.
struct Reservoir {
    capacity: usize,
    seen: u64,
    items: Vec<Vec<u8>>,
}

impl Reservoir {
    fn new(capacity: usize) -> Self {
        Self {
            capacity,
            seen: 0,
            items: Vec::new(),
        }
    }

    fn offer(&mut self, rng: &mut Rng, item: &[u8]) {
        self.seen += 1;
        if self.items.len() < self.capacity {
            self.items.push(item.to_vec());
        } else {
            let at = rng.below(self.seen) as usize;
            if at < self.capacity {
                self.items[at] = item.to_vec();
            }
        }
    }
}

/// A lowercase ASCII word, so it needs no regex escaping.
fn plain(term: &[u8]) -> bool {
    term.first().is_some_and(u8::is_ascii_lowercase)
        && term
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
}

/// Terms drawn from the term dictionary, seeded, by df class.
pub(crate) struct TermClasses {
    pub(crate) common: Vec<Vec<u8>>,
    /// Regex seeds: df ≤ 10, plain, 5–30 bytes.
    literal: Vec<Vec<u8>>,
    /// Plain, at least 10 bytes: an identifier's two ends.
    identifier: Vec<Vec<u8>>,
    /// Mid df, plain, at least 4 bytes: alternatives and code-class words.
    word: Vec<Vec<u8>>,
}

/// Samples `per_class` of each class from a single-segment term index.
pub(crate) fn term_classes(terms: &Segment<File>, per_class: usize) -> crate::Result<TermClasses> {
    let mut rng = Rng(0x5eed_0b01);
    // Preserve the random draws used by the recorded experiment workloads.
    let (mut rare, mut mid, mut narrow) = (
        Reservoir::new(per_class),
        Reservoir::new(per_class),
        Reservoir::new(per_class),
    );
    let mut literal = Reservoir::new(per_class);
    let mut identifier = Reservoir::new(per_class);
    let mut word = Reservoir::new(per_class * 4);
    let mut top: Vec<(u32, Vec<u8>)> = Vec::new();
    let mut cursor = terms.terms();
    while let Some((term, entry)) = cursor.next_term()? {
        let df = entry.df;
        if !plain(term) {
            continue;
        }
        if df <= 100 {
            rare.offer(&mut rng, term);
            narrow.offer(&mut rng, term);
        }
        if (1_000..=100_000).contains(&df) {
            mid.offer(&mut rng, term);
            if term.len() >= 4 {
                word.offer(&mut rng, term);
            }
        }
        if df <= 10 && (5..=30).contains(&term.len()) {
            literal.offer(&mut rng, term);
        }
        if term.len() >= 10 && term.len() <= 40 {
            identifier.offer(&mut rng, term);
        }
        if top.len() < per_class || df > top[top.len() - 1].0 {
            top.push((df, term.to_vec()));
            top.sort_unstable_by_key(|&(df, _)| std::cmp::Reverse(df));
            top.truncate(per_class);
        }
    }
    Ok(TermClasses {
        common: top.into_iter().map(|(_, term)| term).collect(),
        literal: literal.items,
        identifier: identifier.items,
        word: word.items,
    })
}

/// The most frequent trigram keys that are three lowercase letters.
fn common_keys(trigrams: &[Segment<File>], count: usize) -> crate::Result<Vec<[u8; 3]>> {
    let mut df: HashMap<[u8; 3], u64> = HashMap::new();
    for segment in trigrams {
        let mut cursor = segment.terms();
        while let Some((key, entry)) = cursor.next_term()? {
            if let Ok(key) = <[u8; 3]>::try_from(key)
                && key.iter().all(u8::is_ascii_lowercase)
            {
                *df.entry(key).or_default() += u64::from(entry.df);
            }
        }
    }
    let mut keys: Vec<_> = df.into_iter().collect();
    keys.sort_unstable_by_key(|&(key, df)| (std::cmp::Reverse(df), key));
    Ok(keys.into_iter().take(count).map(|(key, _)| key).collect())
}

/// M5's regex classes (S3.md § Bench plan), seeded from the index's own
/// dictionaries, compiled by M3's derivation. `refused` is left out: it
/// derives `All`, so neither layout narrows it and there is nothing to
/// screen.
pub(crate) fn regex_classes(
    classes: &TermClasses,
    trigrams: &[Segment<File>],
    per_class: usize,
) -> crate::Result<Vec<(&'static str, Vec<Grep>)>> {
    let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).into_owned();
    let mut rng = Rng(0x5eed_0b02);
    let words = &classes.word;
    let pick = |rng: &mut Rng| text(&words[rng.below(words.len() as u64) as usize]);
    let literal: Vec<String> = classes.literal.iter().map(|t| text(t)).collect();
    let identifier: Vec<String> = classes
        .identifier
        .iter()
        .map(|t| {
            let (head, tail) = (&t[..4], &t[t.len() - 4..]);
            format!(r"{}\w+{}", text(head), text(tail))
        })
        .collect();
    let (mut alternation, mut code) = (Vec::new(), Vec::new());
    if !words.is_empty() {
        for _ in 0..per_class {
            alternation.push(format!(
                "({}|{}|{})",
                pick(&mut rng),
                pick(&mut rng),
                pick(&mut rng)
            ));
            code.push(format!("[A-Z_]+{}", pick(&mut rng)));
        }
    }
    let broad: Vec<String> = common_keys(trigrams, per_class)?
        .iter()
        .map(|key| format!(r"{}\d+", text(key)))
        .collect();
    let flags = GrepFlags::default();
    let mut out = Vec::new();
    for (class, patterns) in [
        ("rare literal", literal),
        ("identifier pattern", identifier),
        ("alternation", alternation),
        ("broad", broad),
        ("code class", code),
    ] {
        let compiled = patterns
            .iter()
            .map(|pattern| flags.compile(pattern))
            .collect::<Result<Vec<_>, _>>()?;
        if !compiled.is_empty() {
            out.push((class, compiled));
        }
    }
    Ok(out)
}
