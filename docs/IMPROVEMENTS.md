# Ten improvements, ranked: a smaller codebase with no new dependencies

Written 2026-11-14 against main at `76c9a6fc`, for a later implementer (Opus).
The goal Dave set: make the codebase smaller without pulling in external
dependencies, and where it helps, move our own reusable parts into their own
repositories the way `intpack` already is.

## Ground rules Dave gave (2026-11-14, in chat)

- Dave is the only user. **No migration is owed**: on-disk formats may change,
  legacy readers may go, and a reindex on deploy is acceptable.
- Concluded experiment code in `ferret-bench`: **tag the commit, delete from
  main**, keep the written record (the D65C precedent).
- Test code is in scope: **table-drive it**.
- Feature cuts may be proposed, each as its own decision.
- `find`, `grep`, the gitignore matcher and the GNU regex dialects **stay in
  this repository**. They exist so ferret can replace the tools they match.
  Extraction candidates are index structures: the content (trigram and term)
  index, and codecs.

## Where the lines are

Measured at `76c9a6fc` with `wc -l` over tracked `.rs` files; "tests" is every
`tests` module or directory plus everything after a file's first `#[cfg(test)]`.

| Crate            | Product | Tests  |
| ---------------- | ------- | ------ |
| `ferret`         | 18,500  | 36,300 |
| `ferret-query`   | 17,100  | 12,200 |
| `ferret-catalog` | 13,400  | 8,900  |
| `ferret-bench`   | 13,400  | 3,200  |
| `ferret-crawl`   | 9,500   | 11,400 |
| `ferret-index`   | 6,600   | 6,800  |
| `ferret-policy`  | 3,200   | 3,900  |
| `ferret-verify`  | 3,100   | 3,500  |
| `ferret-text`    | 600     | 600    |

About 175,000 lines of Rust: roughly 72,000 product, 13,000 bench and 90,000
tests. Another 64,000 tracked lines are not Rust, nearly all under `docs/`.

## The list

Savings marked **measured** are file sizes read off the tree. Savings marked
**estimate** are my judgement and should be re-measured by whoever does the
work. Do the items in this order unless a decision reorders them: 1 to 3 are
deletions that make every later item smaller.

| #   | Item                                               | Lines removed from this repo | Risk   | Needs Dave |
| --- | -------------------------------------------------- | ---------------------------- | ------ | ---------- |
| 1   | Tag and delete concluded bench experiments         | 9,000 (measured)             | low    | no         |
| 2   | Delete the unused fingerprint term codec           | 1,000 to 1,400 (estimate)    | low    | no         |
| 3   | Delete legacy catalog formats                      | 450 plus tests (estimate)    | low    | no         |
| 4   | Table-drive the tests                              | 10,000 to 20,000 (estimate)  | medium | no         |
| 5   | Deferred: content index stays here (D143)          | 0                            |        | answered   |
| 6   | Port `packed` improvements into intpack; no change here| 0                            | low    | answered   |
| 7   | One glob engine instead of four                    | 400 to 700 (estimate)        | medium | no         |
| 8   | One worker-pool primitive instead of six           | 600 to 1,000 (estimate)      | high   | no         |
| 9   | Delete the batch host and example binaries         | 3,600 (measured)             | low    | answered A |
| 10  | Archive closed docs to a companion repository      | 30,000 non-Rust (estimate)   | low    | answered A |
| 11  | Build the D66 phrase pair filter (adds code)       | adds about 1,500             | high   | no         |
| 12  | Regex engine: measure before deciding              | 0 now                        |        | D146       |

### 1. Tag and delete concluded bench experiments

**Why.** `ferret-bench` holds the code of experiments whose answers are recorded
and closed. D68 B built neither per-document filter; D76 chose "build neither"
for rare-literal screens; SPARSE.md, SCREENS.md and FMINDEX.md are the records.
Only eight commits touched the crate in the last month. Every format change
still has to keep this code compiling.

**What goes** (9,041 lines, measured):

- `src/sparse/` (the whole directory, 5,855 lines) and its commands `sparse`,
  `sparse-latency`, `screens`, `pure-scan`, `regex-volume`'s use of it if any.
- `src/screen.rs` (`filter-screen`), `src/rank_fp.rs` (`rank-fp`),
  `src/saturation.rs`, `src/fuse.rs`, `src/blob_screen.rs`.

**What stays.** `content_engine.rs` (`verify-100k` and `steady-content-follow`
are named by the extended gate in CLAUDE.md), `content_query.rs`,
`index_build.rs`, `segment_build.rs`, `name_index.rs`, `churn.rs`, and the
catalog commands in `main.rs`. Check each remaining command against `docs/`
before deleting more: a command a living doc tells the reader to run stays.

**Steps.**

1. Tag the parent commit `bench-experiments-2026-11` (local tag; Dave pushes).
2. Delete the files, their `mod` lines, their arms in `main.rs`'s dispatch and
   usage text, and any helper left with no caller (`cargo clippy` will name
   them).
3. In SPARSE.md, SCREENS.md and any doc that names a deleted command, add one
   line under the title: "The code this page describes is at tag
   `bench-experiments-2026-11`, not on main." Splice it in; do not reflow.
4. Drop `memchr` from `ferret-bench/Cargo.toml` if nothing left uses it, and
   update the DESIGN.md crate block if it changes.

**Proof.** Gates green. The test count drops by exactly the deleted crate's
tests; record before and after.

### 2. Delete the unused fingerprint term codec

**Why.** `ferret-index` carries two dictionary codecs. Codec 2
(`FINGERPRINT_CODEC`, D65 H) is documented in
`crates/ferret-index/src/segment/mod.rs:116` as "opt-in until D65 is answered".
D65 is answered: "codec 1 stays the only term codec" (Dave, 2026-10-12). No
product path writes codec 2: `IndexWriter::open` and `open_with` pass
`DICTIONARY_CODEC`, and `open_with_codec` is called only by tests and
`ferret-bench` (`index_build.rs`, `rank_fp.rs`). This is also the nearest thing
to a "bloom filter" on main; no Bloom or fuse filter exists in a product crate.

**What goes.** `segment/fingerprint.rs` (213), `segment/h_tests.rs` (463),
`SECTIONS_H` and the codec branch in `segment/mod.rs`, the `Singles` path in
`segment/write.rs`, the fingerprint run lookup and record stream in
`segment/read.rs` and `read/streams.rs`, `open_with_codec` and the `codec`
parameter threaded through `store.rs`, `store/files.rs`, `merging.rs`,
`retry.rs`, `invert.rs`; the two codec 2 tests in
`crates/ferret/tests/content.rs` (near lines 1252 and 1351); the bench arm that
builds codec 2.

**Steps.** Delete from the reader inward: remove the constant, then follow
compiler errors. A segment head naming any dictionary codec but 1 becomes the
existing "unsupported codec" error. Tag before deleting, as in item 1, and note
the tag in D65C.md and S3.md where codec 2 is described.

**Proof.** Gates green; the extended gate (index slice). If a stored index on a
host was ever built with codec 2 it will now refuse to open, which is
acceptable: run `ferret index --rebuild`.

### 3. Delete legacy catalog formats

**Why.** The catalog is at format version 6 and still carries an explicit v3
importer and a "legacy heap" names API that materialises a second copy of the
name heap on demand. No migration is owed.

**What goes.**

- `crates/ferret-catalog/src/migrate.rs` (179) and `Transaction::import_v3`
  (`transaction.rs:394`), its caller at `crates/ferret/src/cli.rs:277`, and the
  three tests in `src/tests/epoch.rs` that call it.
- `Legacy`, `legacy()`, `legacy_heap`, `legacy_start`, `legacy_at` in
  `resident_names.rs`, with their three callers in `read/names.rs` (lines 17,
  71, 86). Each caller is a fallback beside a current path; keep the current
  path. If a public function exists only to serve the fallback, delete it and
  fix its callers.
- `ferret-bench`'s `open-once … legacy-full` set.

**Steps.** Before deleting the heap API, list what calls the public functions in
`read/names.rs` that reach it. If product code still needs a contiguous heap
(the name scanner may), say so and stop: that is a design finding, not a
deletion.

**Proof.** Gates green; extended gate. An old `catalog` file in an index
directory now gets the ordinary "no index here" or format error. Check the
message tells the user to run `ferret index`.

### 4. Table-drive the tests

**Why.** Tests are 90,000 of 175,000 lines. The largest files are sequences of
near-identical functions, each building a fixture, running one command and
comparing output.

**Targets, in order** (lines measured):

| File                                         | Lines | Tests |
| -------------------------------------------- | ----- | ----- |
| `crates/ferret/tests/grep.rs`                | 7,235 | 161   |
| `crates/ferret/tests/daemon.rs`              | 4,296 | 81    |
| `crates/ferret/tests/cli.rs`                 | 2,827 | 63    |
| `crates/ferret-index/src/store/tests.rs`     | 2,683 |       |
| `crates/ferret/tests/watch.rs`               | 2,365 | 54    |
| `crates/ferret-crawl/src/tests/` (directory) | 9,243 |       |
| `crates/ferret-catalog/src/tests/decode.rs`  | 1,527 |       |
| `crates/ferret-verify/src/trigram/tests.rs`  | 1,501 |       |
| `crates/ferret/src/grep/groups/tests.rs`     | 1,408 |       |

Also merge the three milestone-named find files (`find_m2a.rs`, `find_m5c.rs`,
`find_review.rs`, 1,400 lines together) into one file named for what it tests,
and move the fixture code each integration file repeats (spawning `ferretd`,
waiting for "state ready", scratch roots, isolated XDG directories) into
`tests/support/fixture.rs`. `daemon.rs` has 126 functions for 81 tests and
`grep.rs` 170 for 161; start there.

**Method.** `grep.rs` already has the right shape for part of itself: the
`Differs` table included from `support/rg_differs.rs`. Extend that pattern. A
case is a row: arguments, stdin, tree, expected status and bytes, and a `why`.
One `#[test]` per table, and the failure message names the row.

**Rules, because this is where coverage is lost quietly.**

- Before touching a file, record its case count: every assertion-bearing
  scenario, not just `#[test]` count. After, the table rows must equal it. Put
  both numbers in the commit message.
- A conversion commit changes no assertion. If a test looks wrong, leave it as a
  function and report it.
- Run one mutation per converted file: break the product behaviour a row pins,
  see that row fail by name, restore with `git checkout` on a committed tree.
  Restore before the next gate.
- Tests that need a real pty, a signal, or timing stay as functions.
- The whole-suite count will fall because many functions become one. Record the
  mapping (functions before, tables and rows after) in the done-note so the next
  reader of "2,221 passed" is not alarmed.

**Proof.** Gates green, row counts equal, one named mutation per file.

### 5. Move the content index to its own repository (decision D143)

**Why.** This is the reusable part Dave named. `ferret-index` already describes
itself as knowing "doc ids and byte strings, never documents' files, paths or
inodes, so it stays reusable outside desktop search"
(`crates/ferret-index/src/lib.rs:5`). Its only dependencies are `ferret-text`
(std only), `intpack` and `blake3`. The product reaches it through about twenty
public items (`View`, `Reader`, `IndexWriter`, `CatalogView`, `DocSet`,
`Pinned`, `Budget`, `Certainty`, and the candidate seam). Together the two
crates are 7,200 product lines and 7,400 test lines before item 2, about 14,000
after it.

**The cost.** `ferret-index` took 75 commits in the last month (D60, D135,
D142). intpack took two rev bumps in the same period. Extracted today, every
index change is a commit there, a rev bump here, and two sets of gates.

**Shape if D143 says extract.**

1. Do items 2 and 6 first, so dead code and the codec parameter do not travel.
2. `ferret-text` goes with it: the index needs `trigram_key`, tokenising and the
   three version constants, and nothing else in the workspace owns a token.
   `ferret-verify` and `ferret-query` then depend on the text crate from the new
   repository.
3. Rename `CatalogView` to something host-neutral (it is an incarnation number
   and a live set); the name is the only catalog knowledge in the crate.
4. The regex-to-trigram derivation (`ferret-verify/src/trigram/`, 930 lines)
   stays here in the first cut: it depends on `regex-syntax` and on verify's
   matcher. Note it in the new repository's README as the planned second move.
5. Pin by rev in `[workspace.dependencies]`, as intpack is. Update the DESIGN.md
   crate block and `layering.rs` in the same commit.
6. The new repository needs the gates, the nix dev shell, the toolchain ledger
   if any compiler-steering item moves, and its own extended test for store
   publication crashes.

### 6. Move the catalog's bit-packed columns into intpack (decision D143)

**Why.** `crates/ferret-catalog/src/packed.rs` and `packed/blocked.rs` (851
lines with tests, measured) implement fixed-width bit-packed columns with random
access and a frame of reference per block. That is integer packing with no
catalog knowledge, and intpack already has a bit-granular reader and writer
(`src/bits.rs`) and block bit-packing (`src/bitpack/`).

**Steps.** First read intpack's `bits` and `bitpack` modules and say whether
`packed` duplicates them or is a third thing (random access by row, padding for
an unaligned 8-byte load). If it is a third thing it still belongs in intpack as
`columns` or similar; if it duplicates, the catalog should call what exists.
Either way the on-disk bytes should not change; if they must, bump the catalog
format and say so. The catalog's unaligned-load code is the kind of item the
toolchain ledger covers; move the ledger rows with it.

**Proof.** Catalog decode tests unchanged and green; `ferret-bench open` timings
within noise of the baseline (one run before, one after, same machine, nothing
else running).

### 7. One glob engine instead of four

**Why.** Four modules each compile and match glob patterns:

| Module                                        | Lines | Dialect                                  |
| --------------------------------------------- | ----- | ---------------------------------------- |
| `ferret-policy/src/gitignore/pattern/glob.rs` | 503   | gitignore component globs, `**`          |
| `ferret-policy/src/grep.rs`                   | 702   | rg `-g` overrides, `{a,b}` alternation   |
| `ferret-query/src/find/glob.rs`               | 313   | `fnmatch` flags zero, stars span slashes |
| `ferret-query/src/pattern.rs`                 | 219   | search globs lowered to a regex string   |

The dialects differ on purpose (what `*` spans, classes, escapes, alternation),
so the unification is one tokeniser and one matcher parameterised by a small
dialect struct, not one behaviour. The matcher belongs in `ferret-policy` or
`ferret-text` (both std only); the crate graph decides: `ferret-query` does not
depend on `ferret-policy` today, so adding that edge needs the DESIGN.md line
changed in the same commit, or the shared engine goes in `ferret-text`, which
both can already reach through existing edges only if policy gains a
`ferret-text` edge. Raise the edge choice with Dave before writing code.

**Rules.** Each dialect's differential tests (git, rg, GNU find) are the
contract and must pass unchanged. `pattern.rs` also extracts a guaranteed
literal for the name scan; keep that. If a dialect cannot be expressed without
special cases that outweigh the shared code, leave it out and say which.

### 8. One worker-pool primitive instead of six

**Why.** Six modules each build their own workers, queue and wake-up protocol on
`Mutex` and `Condvar`:

| Module                              | Lines | Shape                                    |
| ----------------------------------- | ----- | ---------------------------------------- |
| `ferret-query/src/completion.rs`    | 771   | grep groups, emitted in completion order |
| `ferret-query/src/find/schedule.rs` | 420   | depth-first walk, workers lend subtrees  |
| `ferret-index/src/extract.rs`       | 380   | extraction workers feeding the writer    |
| `ferret/src/grep/names/parallel.rs` | 309   | names-only live listing                  |
| `ferret-query/src/verify/ring.rs`   | 282   | ordered results through a bounded ring   |
| `ferret-crawl/src/walk/schedule.rs` | 151   | directory jobs, LIFO with hand-off       |

plus `ferret-catalog/src/fan_out.rs` (142) and `ferret-query/src/threads.rs`
(99) for starting threads.

**This is the riskiest item and the one most likely to be wrong.** Each
scheduler was tuned against a measurement (D92, D105 to D108, D130) and they sit
in four crates with no common dependency. The honest first step is a written
comparison, not code: for each, the queue discipline, the ordering guarantee,
the backpressure rule and the shutdown path. Two outcomes are acceptable: a
shared primitive (thread start with refusal handling, a bounded hand-off queue,
cancellation) that at least three of them use, or a finding that they are
different enough to stay. Do not merge two schedulers whose latency numbers were
bought separately without re-running those benchmarks.

### 9. Feature cuts (decision D144)

Candidates, each measured:

- **The batch host**, `crates/ferret/src/batch.rs` (577) with `tests/batch.rs`
  (853): a sequential JSON-lines host over one resident engine, built in S1b
  before the daemon existed. The daemon now serves the same protocol over a
  socket.
- **Example binaries**, 2,214 lines across `ferret-catalog/examples`,
  `ferret-crawl/examples` and `ferret/examples`: early drivers (`recrawl.rs`
  alone is 818). Milestone docs reference them; the product and gates do not.

### 10. Archive closed docs and raw measurements (decision D145)

The tree tracks 64,000 non-Rust lines. About 15,000 are two result JSON files
under `docs/measurements/`, 11,000 are research HTML, 5,800 are the closed
milestone docs (S1B, S1PLUS, S2, S3), and DECISIONS.md is 8,430 lines of which
only the open briefs are live. This costs nothing at build time but every agent
that greps `docs/` pays for it.

## Updates after Dave's answers (2026-11-14)

These override the item text above where they differ.

- **Item 5 is deferred** (D143). The index stays in this repository. Do
  items 2 and 3 anyway. Revisit when the log service has a design.
- **Item 6 stands, with a rule** (D143, Dave): general integer packing
  lives in intpack and is used from here; only what is specific to ferret
  stays in the catalog. So split `packed`: the fixed-width column with
  random access and the per-block frame of reference move to intpack and
  the catalog calls them; anything that knows catalog sections or the none
  sentinel stays. The same rule applies to any other hand-rolled packing
  found here: use intpack's, or move it there.
- **Item 9 is answered A** (D144): delete `batch.rs`, `tests/batch.rs`,
  the `batch` arm in `cli.rs`, and every `examples/` directory. `find_json`
  and `protocol` stay: the daemon uses them. Remove batch from DESIGN.md,
  the help text and the agent skill under `contrib/claude/skills`.
- **Item 10 is answered A** (D145): a companion repository, not a branch.
  Move `docs/research/`, `docs/measurements/**/results.json`, and the closed
  milestone and experiment pages (S1B, S1PLUS, S2, S3, D65C, SPARSE,
  SCREENS, FMINDEX, SCAN, TOKENS). DESIGN, ROADMAP, DECISIONS, ENV, FIND,
  GREP and GOALS stay. Before moving a page, grep the Rust sources for
  citations of it (`docs/S2.md §` appears in module comments) and rewrite
  each to the companion repository's URL. Dave creates the repository;
  never push.

### 11. Build the D66 phrase pair filter

**The design is [PAIRFILTER.md](PAIRFILTER.md)** and supersedes the
notes below where they differ. Build it milestone by milestone from there.

**Why.** D66 was answered on 2026-10-11: a per-document Bloom filter of
adjacent-unit pairs, 8 bits per distinct pair, six probes. It was measured
in the private `pair-fp-bench` repository and never built here: no crate
contains a Bloom filter, and a phrase query still verifies every document
in the terms' intersection. The measured p90 on real multi-word patterns
falls from 0.9 to 2.5 s to 19 to 61 ms warm, for 236 MB on a 392 MB index.

**This item adds code** (my estimate: 1,500 lines with tests). It is on the
list because it is the largest decided, unbuilt latency win.

**What D66 fixed already.** Units are the tokenizer's identifier parts,
case-folded and capped. Pair keys are 64-bit, from a streaming fold that
keeps only the previous unit's hash. Pairs only, no triples. Bloom 8, not
binary fuse. Agent transcripts are outside the content index.

**What the design must settle before code**, each of which can make the
filter unsound (a miss, not a slowdown) if it is wrong:

- **The unit and fold must be the verifier's.** A phrase the matcher in
  `ferret-verify/src/text.rs` accepts must have every one of its pairs in
  the filter. Capped tokens, non-ASCII units and a pair spanning a chunk
  boundary in extraction are the cases to prove. Version the pair key like
  `TERM_VERSION`.
- **Where it lives.** A new section per segment pair, addressed by DocId,
  under the existing section checksums. This is a segment format bump;
  reindex on deploy is acceptable.
- **Merge, retry and rebuild.** A merge copies filters without re-reading
  documents. D142's retry rewrites an owning segment and must write the
  recovered document's filter. A document with no filter (unreadable, or
  over a size bound) must read as "maybe", never "no".
- **Dormant revival (D60 A′).** A revived id's postings come back without
  a read; its filter must too.
- **Memory.** The measurement held filters in memory. Decide mapped or
  read per query, and measure the evicted case.

**Proof.** A differential test: for a generated corpus and phrase set, the
filtered result equals the unfiltered one. The extended gate. Then the
D66 workload against the real index: p90 before and after, warm and
evicted, and index bytes.

### 12. Regex engine: measure before deciding (D146)

Answered and measured (DECISIONS.md D146, 2026-11-14): keep `regex`.
Nothing to build.

## From reading the catalog (2026-11-14)

Read: `lib`, `format`, `read` and its submodules, `build`, `compact`,
`resident_names`, and the call sites in `ferret-crawl` and `ferret`.
**Not read:** `log`, `overlay`, `session`, `batch`, `transaction` beyond
their headers. The overall shape (checkpoint, change log, overlay, two
writers) is deliberate and I found nothing to cut wholesale.

### 13. One representation of names

**What is there.** Names exist in two forms. On disk the checkpoint holds
the raw heap and an offset column (D28 A). A resident engine
(`Engine` with `one_shot == false`, `engine.rs:213`) then calls
`Catalog::into_resident`, which sorts every name on up to eight threads
into the interned dictionary D54 B chose, on every open. A one-shot
command keeps the raw heap. So every name accessor in `read/names.rs` and
`NameReader` has two branches, and name search has two paths (a pass over
all names; the resident `NameIndex`).

**Dead already.** `Catalog::name_heap`, `name_start` and `name_at` have no
caller outside tests and `examples/`. They are the D14 heap-scan interface,
and they are what the "legacy heap" in item 3 serves. Delete them with
item 3; that needs no format change.

**The larger change (format bump, allowed).** Write the interned
dictionary, row keys and row postings into the checkpoint and read them
from both kinds of engine. That removes the build at open, the raw heap
and offset column, and one branch of every accessor. Estimate: 500 to 900
lines, and a faster daemon start.

**Measure before building**, because this could be a regression for
one-shot commands: time `ferret find` one-shot against the heap today, and
the dictionary's load cost if it were a section (D38 B loads sections
lazily; D54's bench in `~/w/name-index-bench` has the build cost). If a
one-shot name query gets slower, stop and report.

### 14. One checkpoint serializer

`build/write.rs` (from walk batches) and `compact.rs` (from a view with its
overlay) each implement the whole snapshot format: a sizing pass that
computes every column's base and width, then a writer per section. Each
column is therefore described in four places. They have already drifted in
form: `compact` writes the revealed list inside `write_names` and
`build` after the tables; `compact::write_dirs` appends search-suppressed
bits to the traversed section and `build::write_dirs` has no such code.

**That difference is known and worked around** (checked 2026-11-14).
`ferret-crawl/src/coverage/replay.rs:231` says "The legacy full builder
cannot express an independently suppressed old directory. Refuse that rare
protected case", and returns `None`, which sends the crawl down a fallback.
A batch carries one `traversed` flag; the format has two bit planes. So the
two serializers differ in what they can express, and a caller pays for it.
One writer removes the refusal as well as the duplicate.

**Then** put the format behind one writer fed by a row source: a trait
with the names in order, the directory rows, the inode rows, the string
tables and the documents; `build::Plan` and `compact::Plan` implement it.
Estimate: 300 to 400 lines removed. The D40 memory rule (bounded buffers,
batches freed as sections finish) must survive; `build` frees structures
between sections and the trait must let it.

### 15. Catalog packing under the D143 rule

Item 6 names `packed`. The catalog has three more hand-rolled packers that
the same rule covers: `format/encode.rs` `Bits` (a bit writer, which
`intpack::bits` already is), and in `resident_names.rs` the owned
fixed-width array and `PackedStrings`. Do them with item 6.

## Not surveyed in depth

Say so in the done-note if you find something larger than the items above:

- `ferret-catalog` product code (13,400 lines): `read`, `format`, `overlay`,
  `build` and `log` were sized but not read for simplification.
- `ferret/src/daemon/` (4,000 lines) and the three ways a command reaches an
  engine (in-process, batch, socket), beyond the batch cut in item 9.
- `crates/ferret/src/search.rs` is off limits by standing instruction.
- Small duplicates worth fixing in passing: `regular.rs` exists in both
  `ferret-catalog` (118) and `ferret-index` (94) with a comment admitting it;
  item 5 makes the copy legitimate, otherwise fold them.

## How to work

- One item per branch and worktree; commit at each green boundary; never push.
  Gates and the extended gate are in CLAUDE.md. Baseline at `76c9a6fc`: **2,221
  passed / 0 failed / 11 ignored**; extended **10 passed**.
- Report lines removed per item with
  `git diff --shortstat <base>..<tip> -- '*.rs'`, product and tests separately.
- No new external dependencies. No `#[allow]`, `.expect` or `unsafe` added to
  make a deletion compile.
- Line numbers above were read at `76c9a6fc` and will drift; the symbol names
  are the anchor. If a checkable fact in this page is wrong, say so in the
  done-note and fix the page.
- Isolate XDG directories for any run of the product (see ENV.md).
