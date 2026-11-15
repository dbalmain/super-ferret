//! M1: real verifier arm versus real pair extraction and Bloom admission.
//! The generator uses the shared stream for raw unit spans, never its own
//! splitting or folding rule. Planner/storage integration remains M2/M3.

use ferret_index::pair::PairFilter;
use ferret_text::{Scratch, has_base64_run, pair_key, pair_keys, units};
use ferret_verify::{Text, TextMatcher};

#[derive(Clone, Copy)]
enum Case {
    LongLeft,
    LongRight,
    UnicodeCap,
    SigmaText,
    SigmaSensitive,
    DottedKelvin,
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
            let phrase = if seed.is_multiple_of(2) {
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

fn filter(doc: &[u8]) -> PairFilter {
    let mut keys = Vec::new();
    pair_keys(doc, &mut Scratch::default(), |key| keys.push(key));
    PairFilter::new(&mut keys)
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
            let filter = filter(&sample.doc);
            let query: Vec<_> = text.units().collect();
            let keys = query.windows(2).map(|pair| pair_key(pair[0], pair[1]));
            if adjacent {
                assert!(
                    PairFilter::admits(false, Some(&filter), keys),
                    "{name} seed={seed}: adjacent-unit pair rejected"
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
    let filter = filter(doc);
    assert!(filter.is_empty());
    // A poison iterator proves the whole-token arm never consults pairs.
    let unconsulted = std::iter::from_fn(|| panic!("one_run_whole_token: pair arm consulted"));
    assert!(PairFilter::admits(whole, Some(&filter), unconsulted));
}

#[test]
fn absent_filter() {
    let text = Text::new(b"alpha beta", false).unwrap();
    let doc = b"alpha beta";
    assert!(TextMatcher::new().find(&text, doc).is_some());
    let key = pair_key(b"alpha", b"beta");
    assert!(PairFilter::admits(false, None, [key]), "absent_filter");
    let empty = filter(b"");
    assert!(!PairFilter::admits(false, Some(&empty), [key]));
}
