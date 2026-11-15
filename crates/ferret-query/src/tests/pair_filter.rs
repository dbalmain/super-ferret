//! M1 stop-rule evidence: the design's unconditional implication fails even
//! though its proposed plan correctly keeps the whole-token arm unfiltered.

use ferret_index::pair::PairFilter;
use ferret_text::{Scratch, pair_key, pair_keys};
use ferret_verify::{Text, TextMatcher};

#[test]
fn one_run_whole_token_disproves_unconditional_pair_property() {
    // HttpRequest also accepts a whole token with no identifier parts.
    // This case must not be removed from the eventual property generator.
    let text = Text::new(b"HttpRequest", false).unwrap();
    let doc = b"httprequest";
    assert_eq!(TextMatcher::new().find(&text, doc), Some(0..doc.len()));

    let mut keys = Vec::new();
    pair_keys(doc, &mut Scratch::default(), |key| keys.push(key));
    let filter = PairFilter::new(&mut keys);
    assert!(filter.is_empty());

    let units: Vec<_> = text.units().collect();
    assert_eq!(units, [b"http".as_slice(), b"request"]);
    let query_pairs: Vec<_> = units
        .windows(2)
        .map(|pair| pair_key(pair[0], pair[1]))
        .collect();
    assert!(!PairFilter::allows(Some(&filter), query_pairs));
}
