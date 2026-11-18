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
| 1   | Tag and delete concluded bench experiments         | 9,000 (measured)             | low    | done       |
| 2   | Delete the unused fingerprint term codec           | 1,000 to 1,400 (estimate)    | low    | done       |
| 3   | Delete legacy catalog formats                      | 450 plus tests (estimate)    | low    | done       |
| 4   | Table-drive the tests                              | 10,000 to 20,000 (estimate)  | medium | in part    |
| 5   | Deferred: content index stays here (D143)          | 0                            |        | answered   |
| 6   | Port `packed` improvements into intpack; no change here| 0                            | low    | done       |
| 7   | One glob engine instead of four                    | 145 net product (measured)   | medium | done       |
| 8   | One worker-pool primitive instead of six           | +137 net product (measured)  | high   | done       |
| 9   | Delete the batch host and example binaries         | 3,600 (measured)             | low    | done       |
| 10  | Archive closed docs to a companion repository      | 30,000 non-Rust (estimate)   | low    | answered A |
| 11  | Build the D66 phrase pair filter (adds code)       | adds about 1,500             | high   | done, D150 C |
| 12  | Regex engine: measure before deciding              | 0 now                        |        | D146       |

### 1. Tag and delete concluded bench experiments

**Why.** `ferret-bench` holds the code of experiments whose answers are recorded
and closed. D68 B built neither per-document filter; D76 chose "build neither"
for rare-literal screens; [SPARSE.md](https://github.com/dbalmain/super-ferret-archive/blob/main/docs/SPARSE.md), [SCREENS.md](https://github.com/dbalmain/super-ferret-archive/blob/main/docs/SCREENS.md) and [FMINDEX.md](https://github.com/dbalmain/super-ferret-archive/blob/main/docs/FMINDEX.md) are the records.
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
3. In [SPARSE.md](https://github.com/dbalmain/super-ferret-archive/blob/main/docs/SPARSE.md), [SCREENS.md](https://github.com/dbalmain/super-ferret-archive/blob/main/docs/SCREENS.md) and any doc that names a deleted command, add one
   line under the title: "The code this page describes is at tag
   `bench-experiments-2026-11`, not on main." Splice it in; do not reflow.
4. Drop `memchr` from `ferret-bench/Cargo.toml` if nothing left uses it, and
   update the DESIGN.md crate block if it changes.

**Proof.** Gates green. The test count drops by exactly the deleted crate's
tests; record before and after.

**Done (2026-11-14).** Removed the concluded bench experiments (8,852 net
Rust lines); shared workload and postings helpers moved to `workload.rs`
because `content-query` and `regex-volume` use them. `regex-volume` does not
use sparse, and `memchr` remains needed by `scan`.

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
the tag in [D65C.md](https://github.com/dbalmain/super-ferret-archive/blob/main/docs/D65C.md) and [S3.md](https://github.com/dbalmain/super-ferret-archive/blob/main/docs/S3.md) where codec 2 is described.

**Proof.** Gates green; the extended gate (index slice). If a stored index on a
host was ever built with codec 2 it will now refuse to open, which is
acceptable: run `ferret index --rebuild`.

**Done (2026-11-14).** Removed codec 2 and its writer, reader, query and merge
plumbing (1,555 net Rust lines); codec 1 remains. The cut also reached postings
certainty, candidate estimates and merge accounting beyond the original list.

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

**Done (2026-11-14).** Removed the v3 importer and resident legacy heap,
314 net Rust lines. The unindexed resident query path now scans names without
a contiguous heap; the engine normally supplies a name index. Two catalog
tests and a CLI test used the importer, not three catalog tests. The allocator
and sparse-stats tests retain their coverage with v6 fixtures.

### 4. Table-drive the tests

**Why.** Tests are 90,000 of 175,000 lines. The largest files are sequences of
near-identical functions, each building a fixture, running one command and
comparing output.

**Targets, in order** (at `cb5be68a`; explicit test definitions, excluding
macro expansions, for every row):

| File                                         | Lines | Tests |
| -------------------------------------------- | ----- | ----- |
| `crates/ferret/tests/grep.rs`                | 7,235 | 161   |
| `crates/ferret/tests/daemon.rs`              | 4,352 | 82    |
| `crates/ferret/tests/cli.rs`                 | 2,827 | 63    |
| `crates/ferret-index/src/store/tests.rs`     | 2,683 | 61    |
| `crates/ferret/tests/watch.rs`               | 2,365 | 54    |
| `crates/ferret-crawl/src/tests/` (directory) | 9,243 | 192   |
| `crates/ferret-catalog/src/tests/decode.rs`  | 1,527 | 31    |
| `crates/ferret-verify/src/trigram/tests.rs`  | 1,501 | 29    |
| `crates/ferret/src/grep/groups/tests.rs`     | 1,408 | 25    |

Also merge the three milestone-named find files (`find_m2a.rs`, `find_m5c.rs`,
`find_review.rs`, 1,839 lines together) into one file named for what it tests,
and move the fixture code each integration file repeats (spawning `ferretd`,
waiting for "state ready", scratch roots, isolated XDG directories) into
`tests/support/fixture.rs`. Start with `daemon.rs` and `grep.rs`; their
fixtures and command assertions repeat across many functions.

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

**Done in part; premise measured false (2026-11-15).** Kept: shared scratch,
XDG, daemon spawning and readiness reads in `tests/support/fixture.rs`;
socket binds and connects through a directory handle, so a long TMPDIR no
longer breaks tests (a regression starts a real daemon over a 108-byte path);
the three find files merged into `tests/find_cli.rs` with all 52 tests.

Dropped: converting `grep.rs` (609 rows, 146 functions kept) and `daemon.rs`
(52 rows, 78 functions kept) to tables removed 68 lines net out of about
11,500: grep -113, daemon +46. Most scenarios carry bespoke set-up or
lifecycle checks that do not fit a row. The conversion is kept on branch
`i4` (`61c65a67`, `026777cd`) for reference. Do not table-drive the other
targets for size; do it only where a file's rows really share one shape.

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

**Done (2026-11-16, branch `i6`, with item 15).** `packed` was a third
general thing, not a copy of `bits` or `bitpack`: random access by row at
widths up to 64, which `bits::Reader` (57 bits, zero-padded loads) and
`bitpack` (128-value lane-interleaved blocks) do not do. It moved whole
into intpack as `column` (`Column`, `Writer`, `runs`, `Blocked`,
`BlockedWriter`, `BlockSizer`, and an owned `Array`), with its twelve
tests. The nullable blocked column moved too: its none flag is part of the
block table, and a nullable integer column is general. The catalog's
single-frame none sentinel and its codings stay in `format`. There were no
toolchain-ledger rows to move: the module has no inlining hints, and its
unaligned load is a plain safe slice read. Catalog bytes are unchanged
(built from one fixture tree with the base and new binaries, `cmp`
identical) and `ferret-bench open` is within noise. Landed on main after
D149 with the intpack rev bumped to `fdf3f134`.

### 7. One glob engine instead of four (done, D147 C)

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

**Done (2026-11-18, D147 C).** Commits from `f39ebd34` on branch `glob`. The
std-only crate `ferret-glob` holds one tokeniser, one bracket parser and one
matcher; `Dialect` names the four (`Gitignore`, `Override`, `Find { fold }`,
`Search { fold }`), and their differences sit in one table in `class.rs`.
Public surface: `Glob::new`, `matches`, `shape` (exact, prefix, suffix or
contains literal, read by the policy buckets; folding globs have none),
`required_literal` (the search name scan), `can_match`, and the `Dialect`,
`Error` and `Shape` types. A `Glob` never splits its subject; gitignore
and rg keep their component layer (`**`, anchoring, cursor stepping) in
`ferret-policy`, and search path globs keep a 70-line component layer
(`PathGlob`) in `pattern.rs` in place of lowering to a regex string. rg's
`{a,b}` expansion and its whole-pattern validation stay in `grep.rs`: they
run over the whole argv glob before it is split into components, with rg's
own error wording. The fixed-suffix gitignore bucket is gone; `Glob` checks
a leading star's fixed-width tail itself. Lines, merge base to tip by file:
product +783 / -928 (net -145, counting the 147 lines of test modules inside
the two deleted files as tests), test files +331 / -177. The 400-700
estimate did not hold: the old modules' glob code was about 800 product
lines, and the new crate is 577 with its documentation.

Speed, a micro loop over 3.9M names in i13's `unique` shape, main's two
matchers copied verbatim against `ferret-glob`, best of 7 per row, three
runs: total 1.70-1.76 s before, 0.85 s after (-50%). Every gitignore row is
47-72% faster, star-heavy find rows 13-40% faster; find `*.rs` and
`Cargo.toml` are level. Two cheap find rows stay slower by about 0.6 ns a
name: `*.[ch]` (+11-17%) and `-iname '*.RS'` (+5-10%); a 256-byte class
table, main's find representation, made every row slower.

### 8. One worker-pool primitive instead of six (done, D151 A, D152 B)

**Done (2026-11-18, D151 A, D152 B).** Commits `c34d3ea3` to `2b05a430`,
merged at `ee18914b`. The crate `ferret-threads` (std plus `rustix`, for the
D130 descriptor reservation) holds thread start with refusal handling,
poison-tolerant `lock`/`wait`, `on_drop`/`on_panic` guards, `spawn_up_to`,
`fork`, `fan_out`, `Shortfall`, the per-pass `noting` collector and the
`Hooks` test seam. `ferret-catalog/src/fan_out.rs` and
`ferret-query/src/threads.rs` are deleted; the six schedulers are unchanged.
A refused thread in the crawl walk, every index fork and the extract readers
now degrades and warns once per pass. Product +137 lines, tests +300: sharing
saved about 120, and D152's degrade paths and collector added about 250.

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

### 9. Delete the batch host and example binaries (done, D144 A)

Candidates, each measured:

- **The batch host**, `crates/ferret/src/batch.rs` (577) with `tests/batch.rs`
  (853): a sequential JSON-lines host over one resident engine, built in S1b
  before the daemon existed. The daemon now serves the same protocol over a
  socket.
- **Example binaries**, 2,214 lines across `ferret-catalog/examples`,
  `ferret-crawl/examples` and `ferret/examples`: early drivers (`recrawl.rs`
  alone is 818). Milestone docs reference them; the product and gates do not.

**Done (2026-11-14).** Deleted the sequential host and seven examples;
shared query execution and bounded framing now live in `daemon/query.rs`.
Seven protocol tests now drive real sockets; nine host-only or covered tests
were deleted. Removed the unused query-only reload path and its regression.
The removed code is at local tag `batch-host-2026-11`.

### 10. Archive closed docs and raw measurements (decision D145)

The tree tracks 64,000 non-Rust lines. About 15,000 are two result JSON files
under `docs/measurements/`, 11,000 are research HTML, 5,800 are the closed
milestone docs (S1B, S1PLUS, S2, S3), and DECISIONS.md is 8,430 lines of which
only the open briefs are live. This costs nothing at build time but every agent
that greps `docs/` pays for it.

**Done (2026-11-18, D145 A, merge `d0ee41c9`).** Closed docs, research pages
and raw results moved to github.com/dbalmain/super-ferret-archive; citations in
the Rust sources and docs point there.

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

**Done (2026-11-16, M0–M4, `0419a46c..6f66e17d`).** Units come from the
verifier's own stream; filters are stored per segment (manifest v4),
carried through merge and retry, read as absent when missing or bad, and
probed only on the adjacent-unit arm. Phrase p90 on the live index fell
from 156 to 40 ms warm and 937 to 206 ms evicted, for +45.9% index bytes
and +33% one-reader follow time. Built as A, always on; D150 C made it opt-in.

**Opt-in (2026-11-18, D150 C, branch `d150`).** The pair file is written
only when the index's settings hold `phrase_filter = on`; the default is
off. Switching either way needs no reindex: see D150's "Acted on" note.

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

### 13. One representation of names (done, D149)

**What is there.** Names exist in two forms. On disk the checkpoint holds
the raw heap and an offset column (D28 A). A resident engine
(`Engine` with `one_shot == false`, `engine.rs:213`) then calls
`Catalog::into_resident`, which sorts every name on up to eight threads
into the interned dictionary D54 B chose, on every open. A one-shot
command keeps the raw heap. So every name accessor in `read/names.rs` and
`NameReader` has two branches, and name search has two paths (a pass over
all names; the resident `NameIndex`).

**Current (2026-11-14).** The product query runner uses `name_heap` and
`name_start` only for unindexed, nonresident catalogs. Resident unindexed
queries scan the interned names; `name_at` and the resident heap copy are gone.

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

**Measured (2026-11-15, `7288639f`): stopped after Phase 1.** A real-file
prototype improved repeated names at 10.166M rows and a saved Nix-dump
fixture at 12.626M. At 10.166M mostly distinct names, literal find rose from
213 ms (205-221) to 403 ms (398-409), and peak RSS from 219 to 379 MiB.
Even dictionary walking without postings rose to 282 ms and 342 MiB.
This exceeds the query's own spread and the large-scale memory bar. No
product change or format bump was made. Options and the next measurement
are [D149](DECISIONS.md); commands, samples and size accounting are in
[the report](https://github.com/dbalmain/super-ferret-archive/blob/main/docs/research/i13/report.md) and [kit](https://github.com/dbalmain/super-ferret-archive/blob/main/docs/research/i13/README.md).

**Done (2026-11-18, D149's `fc4-512`, format v7).** Commits `7fff4105` to
`fd9ba6fa` on branch `d149` (a streaming-writer attempt and its revert
included), then the doc commit and a doc-comment fix, `9d2d7caa`. One name table replaces the raw heap, the
offset column and the resident build; every name accessor has one branch.
Lines, `a9f53cfb..fd9ba6fa` by file: product +2,410 / -1,399 (net
+1,011), test files +624 / -407 (net +217). The 1,399 removed include
`resident_names.rs` (741), about 200 of which moved to `packed_lists.rs`.
The estimate of 500-900 lines removed did not hold: the codec, writer,
checks and search are 1,737 product lines in `names*`. A follow-up
(branch `simplify-names`) cut them to 1,545 and `packed_lists.rs` from 202
to 174, with the bytes, the interface, commit time, writer peak and every
query time unchanged. Measured with
release builds, serial runs and isolated XDG homes:

| Synthetic 10.166M distinct names | main | d149 |
| --- | --- | --- |
| one-shot literal, median (range) | 202.6 ms (198.1-207.8) | 153.8 ms (148.9-161.4) |
| one-shot `-size +1M` | 308.1 ms | 267.7 ms |
| one-shot `*con*` | 252.9 ms | 202.4 ms |
| one-shot `*.rs` | 216.9 ms | 168.0 ms |
| one-shot peak RSS | 200-205 MiB | 139-144 MiB |
| daemon ready | 2,088 ms, 1,126-1,168 MiB | 683 ms, 467 MiB |
| checkpoint commit | 4.02-4.10 s | 4.35-4.47 s (+8%) |
| checkpoint writer peak | 1,522 MiB | 1,700-1,720 MiB |
| checkpoint file | 225.2 MB | 160.7 MB |

On a sparse 195k-file tree the daemon's queries stay within a few
percent or ms: literal 2.01 against 2.00 ms, `-size` 31.9 against 28.1,
`*con*` 4.08 against 4.45, `*.rs` 11.35 against 12.73.

A second follow-up (branch `writer-peak`) cut the writer's peak without
an interface change: the sort no longer keeps a by-part row array, a
postings array or per-part vectors (parts write into spans of one array,
row ids are stored in place, the postings are rebuilt from the row ids
after the names are dropped), the records are placed without a per-name
key array (keys are read back from the records), and the parts' sort
buffers are one allocation by the caller, since buffers freed by worker
threads stayed in the allocator's arenas, about 60 MiB at 10M rows. On a
different 390-name list from the table's, interleaved release runs at
10.166M rows: distinct names 1,784-1,799 to 1,673-1,675 MiB (-116), commit
4.45-4.81 to 4.53-4.64 s (same within noise); repeated names 1,556-1,557
to 1,499 MiB, where the build's own planning (1,498 MiB) is now the
peak. The output is byte-identical.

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
protected case", and returns `None`, aborting an already-fallback rewalk.
A batch carries one `traversed` flag; the format has two bit planes. So the
two serializers differ in what they can express, and a caller pays for it.
One writer removes the refusal as well as the duplicate.

**Then** put the format behind one writer fed by a row source: a trait
with the names in order, the directory rows, the inode rows, the string
tables and the documents; `build::Plan` and `compact::Plan` implement it.
Estimate: 300 to 400 lines removed. The D40 memory rule (bounded buffers,
batches freed as sections finish) must survive; `build` frees structures
between sections and the trait must let it.

**Done (2026-11-15).** `checkpoint` now sizes and writes ordered rows from
both plans, with bounded buffers and releases as sections finish. The byte
contract exposed a different DirName frame; build's existing layout is
canonical, with no format change. Batches carry both bit planes, so retained
independent suppression survives full rewalks and kept roots. Tests pin the
format and cover both sources, checkpoint retention, observation replay,
marker clearing and suppression-only reconciliation.

### 15. Catalog packing under the D143 rule

Item 6 names `packed`. The catalog has three more hand-rolled packers that
the same rule covers: `format/encode.rs` `Bits` (a bit writer, which
`intpack::bits` already is), and in `resident_names.rs` the owned
fixed-width array and `PackedStrings`. Do them with item 6.

**Done (2026-11-16, with item 6).** `Bits` became intpack's
`column::Writer` with `finish_unpadded`: `bits::Writer` appends to a
`Vec`, and these sections stream through bounded buffers. Their readers
use `bits::Reader`. `Keys`, the owned fixed-width array, was already built
on `intpack::bits`; it is now `column::Array`, which also lifts its
57-bit limit. `PackedStrings` stays: it is a byte-string table, not
integer packing, and its offsets are an intpack `Array`.

D149 moved `Keys` and `PackedStrings` to `packed_lists.rs` and added the
name table's `names::Packed`, a header in front of a fixed-width column
written and read through `intpack::bits`. On landing after D149, `Keys` is
again `column::Array`, and `Packed` writes with `column::Writer` and reads
with `column::Column`; its width/length header and the 57-bit open check
are the catalog's format and stay. The name table's bytes are unchanged:
the checkpoint golden digest passes unedited.

## Architecture review (2026-11-14)

A second pass at `a7d699e2`, from the top down, against the tests in
Ousterhout's _A Philosophy of Software Design_: deep modules, information
hiding, no pass-through parameters, errors defined out of existence, comments
that say what the code cannot. Counts below came from grep at that commit;
verify each before relying on it and report any that is wrong.

**What is right and should not move.** The crate graph, and the test that
enforces it. `ferret-index` never opens a document and never sees the catalog:
it takes a `CatalogView` and a read callback. `ferret-query` reaches the index
through the candidate seam only. `ferret-text` is the one place a token is
defined. These are deep seams with small interfaces. The weak places are above
them, in the host crate, and in three concerns that cut across every crate.

Items 16 to 21 are ranked by value. They mostly narrow interfaces rather than
remove lines, so judge each by the public functions and parameters it removes.

### 16. Give the engine one writer interface (done)

`crates/ferret/src/lib.rs` said the crate was "wiring only; behaviour lives in
the library crates". It holds 22,000 non-test lines. `engine.rs` owns the rule
that keeps the catalog and the content index consistent: lock `writer` before
`content`, revoke dormant permissions before a merge, clear them when the
index resets. The engine's interface was wide despite owning that invariant:

- five opening paths (`open`, `open_one_shot`, `open_with_content`,
  `reload_with_content`, `from_writer`);
- `follow_content` and `try_follow_content`; `retry_content` and
  `try_retry_content`; `merge_content`, `merge_closing_content`,
  `merge_all_content` and `merge_content_at`, two of which have no product
  caller;
- on `QuerySession`: `search`, `search_in`, `search_until`, `search_content`,
  `search_content_threads`. Below them `ferret-query` has six entry points
  (`run`, `run_indexed`, `run_indexed_until`, `run_indexed_plan`,
  `run_content`, `run_content_parallel`).

The callers then choose the order. `index.rs` (near lines 102 and 755) and
`daemon/writer/content.rs` each sequence attach, rebuild or retry, follow and
closing merge. The pairs differ only in policy: wait or skip when a merge
holds the index, paced or unpaced.

**Proposal.**

1. One policy value replaces the pairs: explicit (wait, unpaced) or background
   (skip when busy, paced by a limiter). `follow`, `retry` and `merge` take it.
2. One engine operation owns the sequence for a full pass, so `ferret index`
   and the daemon call the same thing and the order is written once.
3. One search entry point taking an options struct (scope, uncovered bound,
   threads, stop). The same in `ferret-query`: one `run` with options, the
   forced plan among them.
4. Delete the variants with no product caller after moving their tests to the
   remaining entry point. No assertion changes.
5. Correct the `lib.rs` paragraph to say what the crate holds.

**Done so far (2026-11-14, steps 1, 2 and half of 4).** The content writer
went from eleven operations to seven. `Engine::complete_content(Pass, budget)`
owns retry, then rebuild or follow-until-covered; `ferret index`,
`ferret index --rebuild` and the daemon's explicit commands all call it.
`close_content` owns the closing-merge loop. `merge_content` takes the admitted
pin as an option, replacing `merge_content_at`; `merge_all_content` is
test-only; `retry_content` and `rebuild_content` are private. The policy is two
named functions, not a value, because the return types differ: an explicit
`follow_content(budget)` always runs, and `try_follow_content(budget, limiter)`
may skip. The invalid combinations (paced and waiting, unpaced and skipping)
no longer type-check. One behaviour change: the daemon's debug checkpoint
counter for the `explicit` phase now runs across a command's passes instead of
restarting on each. Gates: 2,221 / 0 / 11.

**Done (part 2, 2026-11-14).** `QuerySession::search` takes `SearchOptions`
for scope, uncovered limit, threads and cancellation. `search_in` did exist;
it, `search_until` and `search_content_threads` are gone. `search_content`
remains a thin crate-private wrapper for the protected `search.rs` caller.
`Query::run` and `run_content` take `RunOptions`; the latter remains because
it needs a pinned content view and checked readers. The indexed, cancellation
and parallel runner variants are gone; `Readers::Pool` carries its threads,
and the bound moved from `Content` into options. Cancellation retains the atomic
flag: the pooled runner shares it and the planner uses its presence to choose
cancellable cursor handling; changing that belongs with item 18.
`open_one_shot` is gone; one-shot loading is already a parameter of
`open_with_content`. `open` and `open_with_content` retain the signatures used
by the protected CLI caller; reload can update the existing engine without
returning a new one, and `from_writer` adopts an owned writer and its lock.
The original five "constructors" were five opening paths: reload is
crate-private. Nine public entry points were removed. `lib.rs` now states that
this crate owns the engine's consistency rule, daemon and CLI hosts.
Each step's gates: 2,221 passed / 0 failed / 11 ignored, zero Rust warnings;
extended after step 3b and at the end: 10 passed each.

**Done (part 3, 2026-11-19, `d947dd91`).** The remaining duplication is
gone. `complete_content` and `rebuild_content` share one follow-until-covered
loop; follow and retry share one document-reader builder; the four content
`try_lock` sequences (follow, retry, merge prepare, closing merge) share one
private helper. `retry_content_with(wait)` became `retry_content` (explicit,
waits) and `try_retry_content` (background, skips). `reset_content` is
test-only. Lock order is unchanged. The product line count did not drop
(+9 lines in `engine.rs` and `prepared.rs`): the two named retry functions
cost what the shared loops saved. Gates: 2,262 / 0 / 11.

Do not move the engine to a new crate: it would add a crate and a graph edge
and remove nothing. Risk is medium: the lock order and the D60 A′ dormant
rules must come through unchanged, and `engine/tests/dormant.rs` is the check.
Run the extended gate.

### 17. The catalog loads its own sections

`Catalog::load(&[Section::…])` is a caller's obligation, and an accessor
called without it panics: "catalog section … read before it was loaded"
(`read/sections.rs`). Eighteen non-test call sites in five crates carry that
knowledge, for example `plan/doc_names.rs` loading `Names` and `Doc`, and
`engine.rs` loading `Docs` before `changed_docs`. `Section` has 20 variants
and is public. `Catalog` has about 107 public functions. Which accessor needs
which section is written down nowhere a compiler can check. This is the
lazily read file (`Source::File`) leaking through the interface.

**Proposal.** A caller asks for a projection and gets a value whose methods
cannot fail:

```text
let names = catalog.names()?;      // loads and checks what names need
names.get(id)                      // infallible; no section in sight
```

A handful of projections (names, inodes, documents, roots, links) replace the
section list. `Section` and `load` become private to the crate. The panics in
`section()`, `overlay.rs` ("family not loaded", "namespace not loaded") and
`log.rs` ("was not loaded") become unreachable by construction and are
deleted. Measure the one-shot open before and after: a projection must load
no more than the section list it replaces did (D146 puts the one-shot catalog
open at 20.7% of CPU on real searches).

Do this after items 3, 13 and 14, which remove accessors and a
representation first.

**Done (2026-11-16, `3dbd1e71..63b0135f`).** `Section` (28 variants, not 20)
and every load are crate-private. A `Catalog` is now always loaded and
checked, so its accessors cannot fail. `LazyCatalog` is the opened file: it
hands out a whole `Catalog` (`load_all`, `into_resident`), the configured
roots, or a `Tree`, the one partial projection: the namespace plus the
stored `Fields` a find expression or grep listing reads. Tree field
accessors return `None` for a field it was not opened with; find then stats
live, as it already did for unindexed paths. The four "not loaded" panics
(`section()`, two in `overlay.rs`, `log.rs`) are deleted. The query engine
already loaded everything for a one-shot, so its section lists were no-ops
and are gone. Bench tools that loaded subsets now load every section;
product paths read the same bytes as before (one-shot rchar identical on
search, find and grep listing; daemon start unchanged). Catalog's own public
functions went from 95 to 92, plus 8 on `LazyCatalog` and 22 on `Tree`.
Gates: 2,216 / 0 / 11 (two tests of loading less were deleted, one
Tree-vs-Catalog agreement test added, which also pins the exact sections
each `Fields` loads). In debug builds a partial catalog asserts on reading a
section it did not load, and find asserts on reading a field its plan did
not request, instead of silently stat-ing live.

### 18. One spelling for "stop"

Cancellation is passed down by hand. Outside tests there are 45 functions
named `*_until`, and 19 of them have a twin without the suffix that passes
"never". The parameter has four spellings: `&dyn Fn() -> bool` (about 150
uses), `&AtomicBool` (39), `Option<&AtomicBool>` (16) and `impl Fn() -> bool`
(12), named `stopped`, `cancelled` or `stop`. Each boundary converts.
Catalog document scans also use `FnMut() -> bool` for stop callbacks;
callers that count scanned rows need interior mutability when borrowing `Fn`.

**Proposal.** Below the host, one spelling: `stopped: &dyn Fn() -> bool`,
which is already the common one and needs no shared type or new crate edge.
The host builds the closure from its flag once. Then delete each non-`_until`
twin that only forwards, and drop the suffix from the survivor. A test passes
`&|| false`.

Mechanical, and wide. Do it per crate, bottom up (`ferret-index`,
`ferret-catalog`, `ferret-crawl`, `ferret-query`, then the host), a commit
each. Where item 16 introduces an options struct, `stopped` goes in it.

**Done for the library crates (2026-11-15, `5649c90a..e84cefd7`).** All four
library crates take `stopped`; forwarding twins are gone and survivors lost
the suffix, except six `_until` functions that collide with an unsuffixed
sibling of a different contract. Kept on purpose: the cursor
`checkpoint: &mut impl FnMut` hot path, and `RunOptions` choosing
`next_geq` or `next_geq_until` by whether a flag is present. Gates 2,170 /
0 / 11; extended 10 passed.

**Done for the host (2026-11-15).** Host reads pass `stopped`; writable and
shared state stays atomic, with methods adapting it where needed. The CLI
search adapter keeps its signature for `search.rs`. `RunOptions` now takes
an optional predicate, preserving the presence-based cursor fast path.
The forwarding `doc_names` twin and listing-hook `RefCell` are gone.
Catalog-scan tests use `Catalog::CHECK_EVERY`; bitmap and DocNames scans
use `DocSet::CHECK_EVERY`, with the combined fixture sized for both. Gates
2,181 / 0 / 11; extended 10 passed.

### 19. Typed operations in the daemon client

`daemon/client.rs` (760 lines) runs one event loop for every command and
decides behaviour by comparing `op: &str`: 20 comparisons such as
`op == "search"`, `matches!(op, "find" | "grep")`. What a command does with a
row, a broken pipe, a log line and its exit status is spread over those
branches, and adding a command means finding all of them.

**Proposal.** An `Op` enum parsed once, with the per-command facts in one
table or one `match` per question (accepted events, broken-pipe exit, whether
it is a writer command). The strings stay on the wire only. Small, low risk,
suited to a cheaper model. No output byte may change: the socket tests in
`tests/daemon.rs` are the check.

**Done (2026-11-15, `328942a2`; marked 2026-11-18).** The client parses
`Op` once (`Op::from_name`); one `for_op` table holds each command's
accepted events, broken-pipe exit and writer flag, and `failure_exit`
matches on `Op`. No `op` string comparison is left in the client; the
strings stay on the wire.

### 20. Comments state the rule, not the decision number

Source outside the bench holds 446 references to decision numbers in 145
files, 131 milestone tags (`S1b`, `M5a`, `S5`), and 29 references to documents
that item 10 moves out of the repository. `docs/DECISIONS.md` is 707 KB. A
header such as "(D26 A′, D31, D33, D34, D37)" explains nothing to a reader
without that file, and some comments describe plans, not code ("M5's daemon
will want D30's lazy inverse instead").

**Rule.** A comment states the rule and its reason in a sentence. A decision
number may follow as a pointer; it never stands in for the sentence. No
milestone names, and no history or plans, in source.

**Done:** Comments under `crates/*/src` and `crates/*/tests` state the
implemented rules without milestone-document paths. Decision numbers are
pointers, not substitutes for the rule. `ferret/src/search.rs` remains excluded
by standing instruction. Benchmark output labels and identifiers, the verify
`M7` diagnostic and a crawl assertion string remain unchanged. Identifiers
include `s1_indexed`, `s1_run`, `Policy::M3`, benchmark constants and the
`m1_*`, `m4_*`–`m9_*` and `t1_*` tests; fixture strings also remain unchanged.
The integration-test difference label keeps its `D89/D90` text. POSIX timezone rules and grep `-M` options are not
milestone tags. Item 10 still needs to move the milestone documents to
the companion repository and update references outside this audited scope.

### 21. Read the environment in one place

**Done (2026-11-16).** The host snapshots variable inputs once in
`environment::read`, then supplies crawl priority/checkpoints and find's
PATH, cwd, environment budget and spill directory through options retained
by the parsed find plan.
Catalog and index publication faults and query thread refusal retain one
seam reader per crate. Find's lazy TZ/TZDIR reads remain because GNU parity
runs the library in fresh zone-specific subprocesses without the host.

The base has 45 direct variable-read expressions across five crates, rather
than the proposal's 44. The fifteen-release-hooks claim was stale: the
existing fault readers already had `debug_assertions` guards. There are now
seven expressions: one host enumeration, two catalog reads in one function,
one index read, one query seam read, and the two timezone exceptions. Crawl
has none. `search.rs` was untouched and contains no environment read.

`environment_inventory_matches_runtime_readers` compares the real reader
lists against ENV.md's runtime tables and rejects reads outside those
readers. The ordinary gate passed: 2,185 passed, 0 failed, 11 ignored (the
inventory guard and two process-input regressions were added). The extended
gate passed all 10 tests. All four gates were green with zero compiler
warnings.

### Noted, not listed

- Consider reusing `ferret-verify`'s `scan::Finder` for content verification;
  the earlier source comment proposed this, but it is not a scheduled change.
- Consider a lazy document-to-name inverse for content following and search;
  those paths currently build `DocNames` when needed. Measured 2026-11-18:
  the build takes 220 ms at 12.6M names (7.2M documents), 24 ms at 1.7M
  names, where it is about 30% of an 81 ms one-shot content search. The
  read-only catalog has no inode-to-name or document-to-inode route, so any
  lazy form still passes every name; the per-name `doc` and liveness reads,
  not the child-column decode, dominate. A persisted inverse is the
  remaining option.

- `follow_locked` builds DocNames with a never predicate despite having
  `budget.stopped` in scope. Passing it would be wrong: the daemon's follow
  predicate also stops at 100 ms, which a 220 ms build at 12.6M names would
  hit every slice, so the build would never publish and following would
  never progress.

- `crates/ferret/src/grep/` is about 7,000 lines in the host, and
  `grep/groups/` (job, publish, capture, render) solves the problem
  `ferret-query/src/verify/` solves for search: read a candidate, check it is
  the catalogued version, match, publish in bounded memory. Item 8's written
  comparison should cover these two as one question, not only the pools.
- "index" names three things: the `ferret index` command and the crawl that
  publishes a catalog generation (`ferret-crawl/src/index.rs`), the content
  index (`ferret-index`), and the name planner (`NameIndex`). The engine
  already says "content" for the second. Renaming is not worth a slice on its
  own; prefer "content" and "crawl" in any code items 16 and 17 touch.

- **Write-error text differs between daemon and in-process** (found
  2026-11-15 in item 19's review; exit codes match). On a full disk the
  daemon prints `ferret: search: writing stdout: …`, in-process search
  prints `ferret: writing results: …` (`search.rs`, off limits by standing
  instruction). Find now agrees: in-process and daemon both print
  `ferret: find: writing stdout: …`, and in-process names a failed
  `-fprint`-style file as `ferret: find: <file>: …`.

- **A name selection could stream its own candidates** (codex depth review,
  2026-11-18). `Query::s1_indexed` bypasses `NameSelection::rows` for an
  unscoped scope walk so it can stream `NameReader::runs_from` rather than
  allocate every name id. A `NameSelection::names` iterator returning
  `(NameId, Name)` would move that choice into the selection. It touches
  the common-name query path, so it needs a before/after measurement;
  per-id `catalog.name()` calls or boxed dispatch per row would regress it.
  The same review's two smaller cuts were taken (2026-11-18): the unused
  `NameIndex::generation` is gone, `select` is crate-private (external
  engine tests go through `Query::name_selection`), and find's
  `can_accelerate_find` / `select` / reject-`ScopeWalk` / `rows` sequence
  is one crate-private `NameIndex::find_rows` returning
  `Option<Vec<NameId>>`. Rejecting a scope walk there is a cost guard, not
  a correctness one: find re-tests every candidate, so no test fails
  without it.

## Not surveyed in depth

Say so in the done-note if you find something larger than the items above:

- `ferret-catalog` product code (13,400 lines): `read`, `format`, `overlay`,
  `build` and `log` were sized but not read for simplification.
  **Surveyed 2026-11-18 (branch `catalog-simplify`):** of 361 public items,
  only three had no caller (`Transaction::commit_then`,
  `reused_file_count`, `log::Writer::commit_with_sniffer`, now deleted) and
  three were used only inside the crate (now crate-private). The wide
  observation interface on `Batch` is crawl's reconciliation seam, `Tree`'s
  forwarding methods are item 17's projection, and overlay validation checks
  log records where `format::check` checks checkpoint bytes: no duplicate.
  No larger cut was found that keeps the format and behaviour.
- `ferret/src/daemon/` (5,124 lines at `69d61677`, not 4,000) beyond the
  client (item 19) and the batch cut in item 9: `writer/`, `requests.rs`
  and the endpoint were sized but not read.
  **Surveyed 2026-11-18 (branch `daemon-simplify`):** the host-facing
  interface is twelve names, each a real entry point; no interface cut was
  found. The scheduler was a parameter threaded beside the host through
  thirteen writer functions and an always-`Some` status field; it is now a
  `Host` field. Smaller duplicates are folded: the socket and directory
  identity checks (three and two copies) live on `Endpoint`, the content
  pacer (three closures) is one function, the client reuses `event()`,
  `has_capability` and one status query, and the writer's log kind is
  `Op::name()`. 5,124 to 5,034 lines; the rest is near its floor.
- `crates/ferret/src/search.rs` is off limits by standing instruction.
- Small duplicates worth fixing in passing: `regular.rs` exists in both
  `ferret-catalog` (118) and `ferret-index` (94) with a comment admitting it;
  item 5 makes the copy legitimate, otherwise fold them.

## How to work

- One item per branch and worktree; commit at each green boundary; never push.
  Gates and the extended gate are in CLAUDE.md. Baseline at `7288639f`: **2,182
  passed / 0 failed / 11 ignored**; extended **10 passed**.
- Report lines removed per item with
  `git diff --shortstat <base>..<tip> -- '*.rs'`, product and tests separately.
- No new external dependencies. No `#[allow]`, `.expect` or `unsafe` added to
  make a deletion compile.
- Line numbers above were read at `76c9a6fc` and will drift; the symbol names
  are the anchor. If a checkable fact in this page is wrong, say so in the
  done-note and fix the page.
- Isolate XDG directories for any run of the product (see ENV.md).
