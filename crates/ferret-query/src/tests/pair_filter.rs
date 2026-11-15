//! M1: real verifier arm versus real pair extraction and Bloom admission.
//! The generator uses the shared stream for raw unit spans, never its own
//! splitting or folding rule. Planner/storage integration remains M2/M3.

use ferret_index::pair::PairFilter;
use ferret_index::{Certainty, Cursor, DocSet, Probe};
use ferret_text::{Scratch, has_base64_run, phrase_keys, terms_and_pair_keys, units};
use ferret_verify::{Text, TextMatcher};

#[derive(Clone, Copy)]
enum Case {
    LongLeft,
    LongRight,
    UnicodeCap,
    SigmaText,
    SigmaSensitive,
    DottedKelvin,
    KelvinCross,
    SigmaCross,
    DottedCrossRejected,
    Blob,
    Whole,
    Parts,
    Zero,
    One,
    Single,
    Repeated,
    Generated,
}

const CASES: &[(Case, &str)] = &[
    (Case::LongLeft, "long_left"),
    (Case::LongRight, "long_right"),
    (Case::UnicodeCap, "unicode_cap"),
    (Case::SigmaText, "sigma_text"),
    (Case::SigmaSensitive, "sigma_case"),
    (Case::DottedKelvin, "dotted_kelvin"),
    (Case::KelvinCross, "kelvin_cross"),
    (Case::SigmaCross, "sigma_cross"),
    (Case::DottedCrossRejected, "dotted_cross_rejected"),
    (Case::Blob, "inside_blob"),
    (Case::Whole, "one_run_whole_token"),
    (Case::Parts, "one_run_parts"),
    (Case::Zero, "zero_units"),
    (Case::One, "one_unit"),
    (Case::Single, "single_unit_phrase"),
    (Case::Repeated, "repeated_unit"),
    (Case::Generated, "generated_units"),
];

struct Sample {
    doc: Vec<u8>,
    phrase: Vec<u8>,
    case: bool,
    adjacent: bool,
    matched: bool,
}

/// Builds a phrase from the tokenizer's raw spans, retaining the verifier's
/// independent per-unit fold even at contextual Unicode boundaries.
fn phrase_from(doc: &[u8], seed: usize, width: usize) -> Vec<u8> {
    let mut spans = Vec::new();
    units(doc, &mut Scratch::default(), |unit| spans.push(unit.run));
    let width = width.min(spans.len());
    let start = seed % (spans.len() - width + 1);
    let mut phrase = Vec::new();
    for span in &spans[start..start + width] {
        if !phrase.is_empty() {
            phrase.push(b' ');
        }
        phrase.extend_from_slice(&doc[span.clone()]);
    }
    phrase
}

fn generate(case: Case, seed: usize) -> Sample {
    let mut sample = Sample {
        doc: Vec::new(),
        phrase: Vec::new(),
        case: seed.is_multiple_of(2),
        adjacent: true,
        matched: true,
    };
    let (doc, phrase) = match case {
        Case::LongLeft => {
            let phrase = format!("{} beta", "a".repeat(65 + seed % 137));
            (phrase.clone(), phrase)
        }
        Case::LongRight => {
            let phrase = format!("alpha {}", "b".repeat(65 + seed % 137));
            (phrase.clone(), phrase)
        }
        Case::UnicodeCap => {
            let long = format!("{}é{}", "a".repeat(63), "𐐨".repeat(1 + seed % 17));
            let phrase = if (seed / 2).is_multiple_of(2) {
                format!("{long} beta")
            } else {
                format!("alpha {long}")
            };
            (phrase.clone(), phrase)
        }
        Case::SigmaText | Case::SigmaSensitive => {
            sample.case = matches!(case, Case::SigmaSensitive);
            ("ΑΣΒc tail".into(), "ΑΣ Βc".into())
        }
        Case::KelvinCross | Case::SigmaCross => {
            sample.case = false;
            if matches!(case, Case::KelvinCross) {
                ("KValue".into(), "k value".into())
            } else {
                ("ΑΣΒc".into(), "ας βc".into())
            }
        }
        Case::DottedCrossRejected => {
            sample.case = false;
            sample.adjacent = false;
            sample.matched = false;
            ("İThing".into(), "i\u{307} thing".into())
        }
        Case::DottedKelvin => ("İThing KValue".into(), "İ Thing K Value".into()),
        Case::Blob => {
            sample.doc = b"mkD3tyWnSx9aQpR7tYv2".to_vec();
            assert!(has_base64_run(&sample.doc), "inside_blob precondition");
            sample.phrase = phrase_from(&sample.doc, seed, 2);
            assert!(!has_base64_run(&sample.phrase), "inside_blob query");
            return sample;
        }
        Case::Whole => {
            sample.case = false;
            sample.adjacent = false;
            ("httprequest".into(), "HttpRequest".into())
        }
        Case::Parts => {
            sample.case = false;
            ("http request".into(), "HttpRequest".into())
        }
        Case::Zero | Case::One => {
            sample.adjacent = false;
            sample.matched = false;
            (
                if matches!(case, Case::Zero) { "!" } else { "a" }.into(),
                "a a".into(),
            )
        }
        Case::Single => ("a".into(), "a".into()),
        Case::Repeated => ("a ".repeat(3 + seed % 19), "a a a".into()),
        Case::Generated => {
            const WORDS: &[&str] = &[
                "TitleCase",
                "snake_case",
                "under__score",
                "ΑΣΒc",
                "KValue",
                "İThing",
                "abc99",
                "𐐨λ",
                "___",
                "123",
                "foo",
                "bar",
            ];
            const GAPS: &[&[u8]] = &[b" ", b",", b"\n", b"\xff\x80", b"\0", b" / "];
            let mut random = seed as u64 + 1;
            for _ in 0..24 {
                random = random.wrapping_mul(6364136223846793005).wrapping_add(1);
                sample
                    .doc
                    .extend_from_slice(WORDS[(random >> 32) as usize % WORDS.len()].as_bytes());
                sample
                    .doc
                    .extend_from_slice(GAPS[random as usize % GAPS.len()]);
            }
            sample.phrase = phrase_from(&sample.doc, seed, 1 + seed % 7);
            return sample;
        }
    };
    sample.doc = doc.into_bytes();
    sample.phrase = phrase.into_bytes();
    sample
}

fn filter(doc: &[u8]) -> (PairFilter, Vec<u64>) {
    let mut keys = Vec::new();
    // Follow's own fused pass, which also feeds the term index.
    terms_and_pair_keys(doc, &mut Scratch::default(), |_| {}, |key| keys.push(key));
    keys.sort_unstable();
    keys.dedup();
    let exact = keys.clone();
    let filter = PairFilter::new(&mut keys);
    (filter, exact)
}

#[test]
fn generated_adjacent_units() {
    let mut matcher = TextMatcher::new();
    for &(case, name) in CASES {
        for seed in 0..512 {
            let sample = generate(case, seed);
            let text = match Text::new(&sample.phrase, sample.case) {
                Some(text) => text,
                None => panic!("{name} seed={seed}: generator made no query units"),
            };
            assert_eq!(
                matcher.find(&text, &sample.doc).is_some(),
                sample.matched,
                "{name} seed={seed}: full matcher"
            );
            let adjacent = matcher.find_units(&text, &sample.doc).is_some();
            assert_eq!(
                adjacent, sample.adjacent,
                "{name} seed={seed}: unit matcher"
            );
            let (filter, exact) = filter(&sample.doc);
            for &key in &exact {
                assert!(
                    filter.contains(key),
                    "{name} seed={seed}: inserted key rejected"
                );
            }
            if adjacent {
                let keys: Vec<_> = phrase_keys(text.units()).collect();
                for &key in &keys {
                    assert!(
                        exact.binary_search(&key).is_ok(),
                        "{name} seed={seed}: exact adjacent-unit pair missing"
                    );
                }
                assert!(
                    PairFilter::allows(Some(&filter), keys),
                    "{name} seed={seed}: Bloom adjacent-unit pair rejected"
                );
            }
        }
    }
}

#[test]
fn one_run_whole_token() {
    let text = Text::new(b"HttpRequest", false).unwrap();
    let doc = b"httprequest";
    let mut matcher = TextMatcher::new();
    let whole = matcher.find(&text, doc).is_some();
    assert!(whole);
    assert!(matcher.find_units(&text, doc).is_none());
    let (filter, _) = filter(doc);
    assert!(filter.is_empty());
    assert!(!PairFilter::allows(
        Some(&filter),
        phrase_keys(text.units())
    ));
    let docs = DocSet::new(1, [0]);
    // The real planner composition keeps the whole-token hit even when
    // its pair probe says No; pair_plan.rs drives the real Probe::Pairs.
    let mut cursor = crate::content::phrase_cursor(
        Some(Cursor::bits(&docs, Certainty::Yes)),
        Some(Cursor::Empty),
        Some(Probe::Cursor(Cursor::Empty)),
        1,
        &|| false,
    )
    .unwrap();
    assert_eq!(cursor.next_geq(0), Some((0, Certainty::Yes)));
}

#[test]
fn absent_filter() {
    let text = Text::new(b"alpha beta", false).unwrap();
    let doc = b"alpha beta";
    assert!(TextMatcher::new().find(&text, doc).is_some());
    assert!(
        PairFilter::allows(None, phrase_keys(text.units())),
        "absent_filter"
    );
    let (empty, _) = filter(b"");
    assert!(!PairFilter::allows(Some(&empty), phrase_keys(text.units())));
}
