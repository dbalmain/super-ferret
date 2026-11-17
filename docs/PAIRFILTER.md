# The phrase pair filter: design

Written 2026-11-14 against main at `1284e8b9`. This is the design for
[IMPROVEMENTS.md](IMPROVEMENTS.md) item 11, which builds what
[D66](DECISIONS.md) decided on 2026-10-11 and nobody built: a Bloom filter per
document over its adjacent-unit pairs, probed before a phrase candidate is read
and verified.

M0 census, M1 in-memory correctness, M2 storage, M3 query-plan
integration and M4's phrase latency measurement are done.

Facts marked **checked** were read from the code at
that commit. Sizes and timings are D66's, measured in the private
`pair-fp-bench` repository, not re-measured here.

## What D66 fixed

- One Bloom filter per document: 8 bits per distinct pair, six probes.
- A pair is two adjacent units; a pair key is 64 bits.
- Pairs only, no triples. Bloom, not binary fuse.
- Measured p90 on 200 real multi-word patterns: 0.9 to 2.5 s falls to 19 to 61
  ms warm with agent transcripts out of the index, for 236 MB beside a 392 MB
  index.

## The one property that matters

**Soundness:** for every document D and phrase P, if the
`Maybe(And(units))` arm's units occur adjacently in D as the verifier accepts
them, every pair of P probes positive in filter(D). Separately, the plan
keeps candidates admitted by the whole-token alternative or an absent filter.
The whole-token arm stays outside the pair gate; absent means Maybe.
A violation is a silently missing result, and no gate notices it unless a test
compares against the unfiltered answer.

Found by `one_run_whole_token`: `HttpRequest` matches `httprequest`.

## Rule 1: the unit stream is the verifier's

**Checked** in `ferret-verify/src/text.rs`: a document's units are, per run, the
run's parts, or the whole run when it has none, in order, ignoring what
separates runs. The matcher compares each unit's lowercase token
(`token.bytes == unit.token`), or the raw bytes for `case:text:`. Tokens are
never capped there.

**Checked** in `ferret-index/src/extract.rs`: indexing tokenizes with
`tokenize_terms`, which leaves out base64-like spans, and caps each term.

So the pair stream must not come from the term extraction. A base64-like span is
found from the document's bytes around a run, so a run the document treats as
part of a blob can equal a query unit that is no blob on its own. If pairs
skipped blob spans, that phrase would lose its pair.

**Rule.** Pair extraction runs `ferret_text::tokenize` over the whole document
and forms units exactly as `text.rs` does. Share the unit-forming code: move it
to `ferret-text` as one function both call, so the two cannot drift. Do not
restate it.

## Rule 2: the key is a function of the unit's token bytes alone

```text
unit_hash(u)  = H(cap(u.token))              u.token is the lowercase token
pair_key(a,b) = mix(unit_hash(a), unit_hash(b))      64 bits
```

- **Cap.** `ferret_text::cap` truncates to `MAX_TOKEN_BYTES` (64). Equal tokens
  have equal caps, so capping keeps soundness and bounds hashing. The query side
  applies the same `cap` to its units before hashing.
- **Case.** A `case:text:` match compares raw bytes. Equal raw units have equal
  lowercase tokens only if lowercasing depends on nothing outside the unit.
  **Checked** in `ferret-text/src/lib.rs:318`: a part is lowercased on its own,
  not sliced from its run, because of Final_Sigma. So the token is a function of
  the unit's bytes, and one folded key serves both `text:` and `case:text:`.
  Keep a test for it (see Tests): this is the assumption most likely to be
  broken by a later tokenizer change.
- **Hash.** Fix `H` and `mix` in `ferret-text` beside the tokenizer and version
  them with a `PAIR_VERSION` constant, as `TERM_VERSION` is. A tokenizer change
  that alters any unit bumps it, and a filter of another version reads as
  absent.
- **Streaming.** D66: hash each unit as it is produced and keep only the
  previous unit's hash. No per-unit allocation.

## Rule 3: absent means Maybe, never No

A probe has three answers: every key present (keep the candidate), some key
missing (drop it), and **no filter for this document** (keep it). The third must
be distinguishable from an empty filter, which belongs to a document with fewer
than two units and correctly drops every phrase.

A document has no filter when:

- its pair file is missing or of another `PAIR_VERSION`;
- it is outside every segment's range (an uncovered document: today these join a
  plan as Maybe through `Pinned::atom`, and must not pass through the filter as
  No);
- its distinct pairs exceed a bound (see Size);
- a merge or a retry could not carry its filter.

## Where the filter applies in a plan

**Checked** in `ferret-query/src/content.rs` (the table in its header):

```text
one token, no parts     term(whole)                                 Yes
one run with parts      Or(term(whole) Yes, Maybe(And(term(part)…)))
several runs            Maybe(And(term(unit)…))
holds a base64-like run the trigram screen of its units             Maybe
```

The filter wraps only the `Maybe(And(units))` arm:

```text
one run with parts      Or(term(whole), Filter(Maybe(And(parts)), pairs))
several runs            Filter(Maybe(And(units)), pairs)
```

- **The whole-token arm stays outside.** `text:HttpRequest` holds in a document
  that contains the run `httprequest` with no parts; that document has no
  `(http, request)` pair. Filtering the `Or` would lose it.
- **A phrase answered by trigrams is not filtered** in the first cut. It has no
  term postings to drive, and Rule 1 already makes its pairs present, so adding
  the filter later is sound; it is left out only to keep the first cut small.
- The result stays Maybe. The verifier still decides.

`Cursor::Filter(cursor, probe)` and its Kleene rule already exist
(`ferret-index/src/cursor.rs`), and `Estimate::enumerable` already anticipates
"a per-document filter cannot; it can only be probed". The new pieces are a
`Probe` arm for pairs and a `Source::Pairs`.

**As built in M3.** `Source::Pairs(view)` answers `Atom::Pairs(keys)`, the
keys from `ferret_text::phrase_keys(text.units())`, with
`Candidates::Pairs(PairKeys)`: the view's pair files (shared `Arc`s) and
the keys. It is not enumerable, so `Candidates::cursor` returns an
`Option`. `Probe::Pairs` answers No when the document's filter lacks a
key and Maybe otherwise, an absent filter included; it never says Yes.
`TextAtom::read` reads it only when the units arm exists, and
`TextAtom::cursor` passes it to `phrase_cursor`. A filter within one
chunk is read once per candidate; a larger one reads its probe chunks.

A pair read that fails with I/O (not a failed check, which is absent)
admits its candidate and is held in the probe; the executor takes it
with `Cursor::take_error` when a walk ends and fails the query. So a
caller that never asks loses precision, never results.

## Storage

**A third file per segment pair**, `seg-<first>-<last>-<n>.pair` beside the
same-named `.seg` and `.tri`, in the existing segment container (head,
section table, chunk checksums).

| Section   | Content                                                                                                                                                                         |
| --------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `Offsets` | Per DocId in the pair's range: where its filter starts, plus a marker for "absent". An intpack Elias-Fano sequence (D143: use intpack, do not hand-roll). Resident once loaded. |
| `Filters` | The filters' bytes, concatenated in DocId order, in 4,096-byte checksummed chunks like postings.                                                                                |

The pair file uses dictionary codec 2 of the existing segment container:
`Blocks` carries Filters, `Index` carries Offsets, `Postings` is empty,
and `Sums` covers Filters in 4,096-byte chunks. Offsets holds a presence
bitmap and an intpack Elias-Fano sequence of starts plus a terminal offset.
Adding each offset's ordinal makes empty/absent entries strictly increasing
for intpack; subtract it on lookup. Presence keeps absent distinct from empty.
The compressed offsets and chunk sums stay resident. The segment container
version stays 1; term/trigram readers refuse the pair dictionary codec.

- A filter is `8 × distinct pairs` bits rounded up to whole bytes. Probe
  positions come from the 64-bit key by double hashing: `h1` the low half, `h2`
  the high half forced odd, position `(h1 + i·h2) mod bits` for `i = 0..6`. This
  is what D66 measured (1.00 byte per key); a cache-blocked variant is a
  different filter with a different false-positive rate and would need its own
  measurement.
- The manifest entry gains the pair file's length and digest: manifest
  version 4. A reindex on deploy is acceptable (Dave, 2026-11-14).
- **Why a separate file**, not a section of `.seg`: a merge copies it without
  touching postings; it can be absent, which gives an opt-out setting and makes
  Rule 3 the natural failure mode; and it keeps the option D66 named (a hard
  index-size budget) one deletion away.
- **Opt-in (D150 C).** The writer builds and writes filters only with
  `phrase_filter = on` in the index's settings. Without it, follow, retry
  and merge write no pair file, and a segment without one reads as absent.
  The manifest marks that with a zero `pair_bytes`, so the version stays 4.

## Writing

Soundness is about the indexed bytes: a file changed before the crawl notices
may lose a lucky hit on its new bytes, which is acceptable for a stale index.

- **Follow.** `extract.rs` workers already hold the whole document (**checked**:
  `read(doc, &mut self.bytes)`). Each computes the pair keys, sorts and dedups
  them, builds the filter, and hands the bytes to the writer with the terms.
  Terms and pair keys come from one tokenize pass
  (`ferret_text::terms_and_pair_keys`): the term stream drops blob tokens,
  the pair stream takes every unit (`Token::is_unit`).
  Count the key vector in `Extracted::bytes` so the `HELD` bound still holds.
  The writer appends in DocId order, so the file is the same bytes with any
  number of readers, as segments are today.
- **Merge.** Concatenate the inputs' filter bytes and rebuild `Offsets`. No
  document is re-read. The filter of a document follows its postings: where the
  merge keeps a dead document's postings (`merge::restore` with `live = None`,
  and D60 A′ dormant ids), it keeps the filter; where it drops the postings, it
  drops the filter. Stated as an invariant: **a document that can be a postings
  candidate has its filter or reads as absent.**
- **Retry (D142).** `store/retry.rs` writes a replacement pair holding the
  recovered document's postings. It writes that document's filter into the
  replacement's pair file in the same publication.
- **Rebuild.** `ferret index --rebuild` already rebuilds content from nothing;
  it gains the pair file with no extra code path.
- **Crash safety.** The pair file is a third output of the same temporary, sync,
  rename and manifest publication sequence. The fault points in
  `FERRET_INDEX_TEST_FAIL` gain it.

## Reading

For a candidate DocId: find its segment by range, read its `Offsets` entry, then
read the filter. Reads include the whole checksummed chunks they touch,
including a small filter crossing a chunk boundary. Larger filters read
the chunks containing their probe bits, stopping at the first missing bit.
A word-only positional read cannot verify the chunk checksum; this corrects
the original reading proposal. No `unsafe` and no memory map, as elsewhere.

**A bad pair file degrades to absent** (review of M2, option B). A file
that fails any check at open (head, section checksum, offsets length) or
does not match its manifest entry (length, head digest, range) is absent
for its whole segment. A chunk that fails its checksum, or offsets that
decode outside the payload, make that document absent at query time and in
merge and retry output. I/O errors still fail. The view counts degraded
files (`View::degraded_pairs`): `ferret healthcheck` reports them as a
`content.pairs` warning (`--full` adds chunks that fail their checksums),
and `ferret status` as `index.degraded_pair_files`; a merge that retires
the segment clears one. Why: an absent filter only admits a candidate
(Rule 3), so the cost is precision, while refusing would rebuild the whole
content index at open and block merge and retry of the run on every attempt.
The cost: a pair file that does not match its manifest no longer signals a
mixed or tampered directory.

D66 measured probing at under 0.6 ms a query with filters in memory. Here each
candidate costs one or more positional reads, so the number to watch is
candidates per phrase query. Measure it before optimising.

## Size

D66's 236 MB was measured on a unit stream I have not compared with Rule 1's.
Blob-heavy documents may add many distinct pairs.

- **M0 measures this first** (below), before any storage code.
- M2 bounds a document at 262,144 distinct pairs: twice M0's observed
  maximum of 129,953, rounded up. Larger documents have absent filters.
- Intpack's Elias-Fano values are u32. A segment's filter payload plus
  range length and terminal offset must fit its universe; later filters
  become absent when adding them would overflow. This is another safe
  absence case; merge never truncates a present filter.

### M0 census (2026-11-15)

Against a copy of the live state (36,208,099 bytes, much smaller than D66's
392 MB index), 13,598 documents held 239,462,675 bytes. None were unreadable
or changed since the catalog snapshot. Bloom 8 needs 11,849,344 bytes,
37.04% of the 31,991,836-byte content index: below the 60% comparison.
Build cost, including tokenization, key sorting/dedup and Bloom construction,
excluding document I/O: 9.95 ns/byte. Distinct pairs per document:
p50 305, p90 1,608, p99 9,319, maximum 129,953.

The census population equals the catalog live DocIds used by the content
index: binary, over-cap and faulted inodes have no `Catalog::doc`. On the
copy, all 13,598 census DocIds are covered live content documents (zero set
difference). Physical segments additionally count 545 retained dead/dormant
entries; these are outside the live-filter forecast. Historical filter
retention overhead must be measured once M2 stores filters. No census rerun
was needed for the equal live populations.

The shared `verify-100k` generator produced 100,000 documents and 2,679,000
bytes: 500,000 filter bytes, five distinct pairs per document, 12.38 ns/byte.
These are census measurements, not phrase-query latency measurements.

### M2 storage measurement (2026-11-16)

`ferret-bench pair-storage` rebuilt the copied catalog into a fresh
directory with one reader, as the paced daemon follows. 13,694 documents
(242,706,342 bytes; 3 changed since the catalog were skipped) stored
12,569,588 pair-file bytes: 12,078,183 filter payload, none over the
bound, plus 491,405 bytes (4.1%) of heads, offsets and chunk sums. That
is 38.7% of this copy's 32,466,665-byte content index and 720,244 bytes
above M0's forecast; 232,088 of those are corpus growth since M0 (the
same-day census forecasts 12,081,432 filter bytes).

Follow took 6.69 s against 4.17 s for main without pairs (+60%, one run
each). The 2.52 s difference is 10.4 ns a byte, about M0's build cost, so
extraction dominates, not the third write. Filter bytes also count toward
the follow buffer: the same corpus published 7 segments instead of 6.

After review, follow tokenizes once for terms and pairs. Re-measured the
same way (13,684 documents, 241,910,345 bytes): 5.50 s against 4.13 s,
+1.37 s or +33% (5.65 ns a byte), down from +2.52 s or +60%. The rest is
pair hashing, sort/dedup and the Bloom build; the review measured
sort/dedup at about 2.2 ns a byte.

Retained entries cannot be sized from history, so a replay purged 545
live filters (M0's retained-entry count; the lowest DocIds): the pair
files shrank by 556,728 bytes, payload plus 7,638 bytes of chunk sums,
4.4% of the stored total. At the mean filter size, 545 entries would be
about 481 KB.

### M4 phrase latency (2026-11-16)

`ferret-bench pair-query <catalog-dir> <fresh-work-dir>` against a
copy of the live state (37,089,286 bytes, against D66's 392 MB merged
index). It follows the copied catalog into a fresh index with pairs
(13,724 documents of 243,999,207 bytes; about 40.7 MB of index),
merges it to one segment, then
copies that index without its `.pair` file. Both arms open the same
segment; the plain one reads every filter as absent (Rule 3).

The workload is 200 phrases from `pick_phrases`: two adjacent units
of a sampled live document, D66 workload A's seed and generator.
D66's workload C, 200 phrases mined from agent transcripts, is not on
disk. Every query is content-driven. Each runs in both arms, the order
alternating, on one verifying thread (`Readers::One`):

- **index evicted**: every file of the arm's index dropped with
  `posix_fadvise` `DONTNEED`, documents warm (not guaranteed for the
  arm that runs first, which may meet cold documents; this column's
  ratio is the least reliable of the three);
- **all evicted**: also every document the plain arm reads, found by a
  discovery pass that reads nothing (read-only opens, no root, no
  `drop_caches`);
- **warm**: the median of three runs after those.

Rows were identical in both arms for every query. Second of two runs;
the first agreed within a few per cent on every p90 except plain
index-evicted (667 ms against 720 ms).

| p90, ms (median)    |        Plain |   With pairs |
| ------------------- | -----------: | -----------: |
| warm                |  156 (62.2)  |  40.3 (5.5)  |
| index evicted       |  720 (141)   |  86.6 (21.0) |
| all evicted         |  937 (237)   |   206 (33.0) |

| Per query, median / p90 / sum | Plain              | With pairs        |
| ----------------------------- | ------------------ | ----------------- |
| documents (candidates)        | 448 / 2,519 / 189,691 | 49 / 573 / 47,139 |
| verified (documents read)     | 448 / 2,519 / 189,691 | 49 / 573 / 47,139 |
| MiB read                      | 35.1 / 98.6 / 8,613 | 2.8 / 24.8 / 2,030 |

The probe dropped 142,552 of 189,691 candidates (75%), per query median
327 and p90 2,214. No query admitted more documents than its plain arm.

**Index bytes.** The pair file is 12,812,168 bytes against 27,920,390
for the rest of the merged index: +45.9%. D66 forecast +60% on
msa2's `$HOME`. The M2 figure (38.7%) was against a seven-segment
index with its own sizes.

**Counters.** `ContentReport` has no probed or dropped field: adding
one breaks the `ContentReport` literal in `crates/ferret/src/search.rs`,
which only Dave edits. The arms give both instead: plain documents are
the probe's candidates, and their difference from the filtered arm's
is what it dropped. Exact for a content-driven plan, as all 200 are.

## Tests

The adjacent-unit property is tested in `ferret-query`, with a generator and
a table of named cases:

```text
for every document D and phrase P:
    TextMatcher(P).find_units(D) is a match
        ⇒ every adjacent pair of P probes positive in filter(D)
```

The hidden `find_units` test seam runs the real verifier's walk and equality
with only the independent whole-token alternative disabled. Both verifier and
pair builder use `Token::is_unit` from `ferret-text`; tests never restate
splitting or fold.
The generated cases also drive ordinary `TextMatcher::find`.

The separate admission property is:

```text
whole-token alternative admits ⇒ keep, without consulting the pair arm
filter absent                 ⇒ keep
```

`content::phrase_cursor` composes the actual planner's whole-token and unit
arms. `TextAtom::cursor` calls it with the pair probe (M3). The whole-token
alternative remains outside the filter.
`PairFilter::allows` implements absent-filter admission. The tests exercise
this planner composition and the real filter; storage histories are tested
in M2; filtered-query histories in M3 (below).

The generator's named cases are `long_left`, `long_right`, `unicode_cap`,
`sigma_text`, `sigma_case`, `dotted_kelvin`, `kelvin_cross`, `sigma_cross`,
`dotted_cross_rejected`, `inside_blob`,
`one_run_whole_token`, `one_run_parts`, `zero_units`, `one_unit`,
`single_unit_phrase`, `repeated_unit` and `generated_units`. They cover a
unit longer than 64 bytes on either side, a UTF-8 cap boundary, final `Σ` in
a part before its run's end in both case modes, `İ` and Kelvin, units inside
a document blob but outside a query blob, both single-run alternatives,
zero/one document units, and `a a a`. Generated unit spans come directly
from the shared stream, with punctuation, invalid UTF-8, NUL and whitespace
between runs. Cases assert their expected matcher result, including deliberate
negative cases (`zero_units`, `one_unit`, `dotted_cross_rejected` and the unit
arm of `one_run_whole_token`). Single-unit phrases have no pairs. There are
8,704 checks, not 8,704 distinct samples: several named cases are fixed inputs.
Positive multi-unit cases check exact key membership before Bloom probes;
every inserted document key is also checked against the Bloom filter.

`one_run_whole_token` separately asserts that the whole-token alternative
admits `HttpRequest` against `httprequest`, while the unit matcher rejects
it. The actual planner composition preserves the whole-token hit while its
pair probe says No. `absent_filter` distinguishes an absent filter from a
present empty filter. Query keys use product `ferret_text::phrase_keys`, the
path M3 must reuse with the verifier's lowercase units.

The version fixture pins `TOKENIZER_VERSION`, `TERM_VERSION` and
`PAIR_VERSION` together. A token-version move requires reconsidering the unit
stream and bumping `PAIR_VERSION` if it changed, then updating the fixture.

Then, end to end: for a generated corpus and phrase set, the filtered query
returns exactly the rows the unfiltered query does, with merges, a D142 retry, a
dormant revival and a missing pair file each in the history of at least one
case.

As built (`ferret-query/src/tests/pair_plan.rs`): every case drives
`Query::run_content` over an index built by follow. The unfiltered plan
is the same directory with its pair files removed, which the product
reads as absent, so the comparison needs no seam; both are also checked
against the verifier over every live document. Each history has changed
content, a dormant revival, a D142 retry, a merge and uncovered
documents; variants remove one segment's pair file or fill one with
garbage. Named tests, the first proving the probe is consulted:

- `a_phrase_whose_words_are_never_adjacent_is_dropped_before_verification`
- `a_whole_token_hit_survives_a_pair_filter_without_its_parts_pair`
- `a_pair_read_error_fails_the_query`

One mutation check per rule: break the cap on one side, skip blob spans, filter
the whole-token arm, treat absent as No. Each must fail a named case.

## Milestones

| Step | Work                                                                                                                                        | Stops if                                                                  |
| ---- | ------------------------------------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------- |
| M0   | A `ferret-bench` census over the real index: distinct pairs per document from Rule 1's stream, total bytes at 8 bits a pair, build ns/byte. | Total is far above D66's 60% of the index: back to Dave with the numbers. |
| M1   | Shared unit stream in `ferret-text`, `pair_key`, in-memory filter, the property test and its mutations. No storage.                         | The property cannot be made to hold.                                      |
| M2   | The pair file: write on follow, read, merge, retry, crash points. Manifest version 4.                                                       |                                                                           |
| M3   | `Source::Pairs`, the `Probe` arm, the two plan shapes, end-to-end differential tests.                                                       |                                                                           |
| M4   | D66's workload against the real index: p90 warm and evicted, before and after; candidates probed and dropped; index bytes. Extended gate.   | p90 does not improve: report, do not tune blind.                          |

M1 is the step to give the most review: it decides correctness, and it is about
300 lines.

## Open points for Dave

D150 is answered C (2026-11-17): the pair file is opt-in, through
`phrase_filter = on` in the index's settings file, and its use is
measured. M2 was built as option A, always on; DECISIONS.md D150's "Acted
on" note says what switching the setting each way does.
