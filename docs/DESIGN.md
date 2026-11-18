# Design

How Super Ferret is put together. Decisions referenced as D*n* are in
[DECISIONS.md](DECISIONS.md); the goals are in [GOALS.md](GOALS.md) and the
order of work in [ROADMAP.md](ROADMAP.md). This document describes the design as
intended; each section says which slice first builds it, and sections are
revised as the slices land.

## Shape in one paragraph

A **catalog** records every file and directory under the configured roots as a
tree of names over inodes, and every distinct file content as a **document**
with an ordinal id, dense when allocated but holed by deletion (D4, D5,
D36). An **index** over documents holds structures
that each turn a query atom into a set of _candidate_ documents — postings,
filters, trigram filters, possibly positions (D6). A **verifier** scans the
candidates' bytes so every answer is exact. A **planner** composes candidate
sources without knowing their formats, and results come out per path (D15).
Renames, moves and duplicates change the catalog only; the index changes only
when content changes, a failed read recovers, or content is explicitly rebuilt.

## Crates

`ferret` also builds `ferretd`, the socket host and retained serial writer. std supplies
Unix sockets, file locking and Linux no-follow opens through OpenOptionsExt.
Retained directory handles anchor endpoint operations through /proc/self/fd.
S1b M5a routes index/root commands to an existing compatible host. An in-process
index or roots remove spawns ferretd after that call returns the writer lock,
never before; `FERRET_NO_DAEMON` does not spawn.

`ferret index --rebuild` rebuilds content from the existing catalog, keeping
roots and settings; it rejects directory operands. The daemon performs it when
running, retaining the old immutable content descriptors for queries until the
replacement finishes. Without a daemon, the same catalog writer lock protects
the reset and build. Full `index` passes and daemon backstops retry live
unreadable ids once (D142); recovery batches one paced replacement per owning
segment, keeping disjoint ranges and manifest v4, or inserts a pair if a merge
dropped that range. Backstop retries skip busy content until the next full pass.
Existing postings survive recovery, including dead ids with dormant revival
permissions.

One cargo workspace (D1). Each line lists a crate's dependencies; there are no
cycles. This block is enforced: `crates/ferret/tests/layering.rs` fails when a
crate's `Cargo.toml` disagrees with it.

```text
ferret         → ferret-query, ferret-crawl, ferret-catalog, ferret-index, ferret-verify, ferret-policy, ferret-threads
ferret-query   → ferret-index (the candidate seam only), ferret-catalog, ferret-verify, ferret-text, ferret-glob, ferret-threads, rustix, memchr (line ends when streaming a document)
ferret-crawl   → ferret-policy, ferret-catalog, ferret-threads, rustix, blake3
ferret-index   → ferret-text, ferret-threads, intpack (git dependency pinned by rev — D59), blake3 (segment checksums)
ferret-catalog → ferret-threads, blake3 (checkpoint integrity), intpack (git dependency pinned by rev — D59)
ferret-verify  → ferret-text (the phrase matcher tokenizes documents — S2), regex, regex-syntax (the regex-to-trigram derivation — S3), memchr (line ends around a required run's hits)
ferret-policy  → ferret-glob
ferret-glob    → (std only)
ferret-text    → (std only)
ferret-threads → rustix (the descriptor-table reservation)
ferret-bench   → anything; nothing depends on it
```

| Crate            | Owns                                                                                                                                   | Knows nothing about                  |
| ---------------- | -------------------------------------------------------------------------------------------------------------------------------------- | ------------------------------------ |
| `ferret-policy`  | `DirRules::decide(path, entry) -> Decision`, `sniff`; `.ferretignore` / `.rgignore` / `.ignore` / `.gitignore` / global (D13, D126); the defaults setup writes | the catalog, the index               |
| `ferret-crawl`   | walking roots, `statx`, change detection against the catalog, hashing; the stat/read bracket around reading a document                 | query, index formats                 |
| `ferret-catalog` | names, inodes, documents, storage, name dictionary and catalog row postings (D54, S1b)                                                 | content tokens and document postings |
| `ferret-glob`    | compiling and matching one glob in a named dialect (gitignore, rg override, find, search); the bracket grammar each reads (D147 C) | paths, components, `**`, ignore files |
| `ferret-text`    | the tokenizer and identifier splitting (D9); versioned                                                                                 | files, ids                           |
| `ferret-threads` | starting threads that may be refused, poison-tolerant locks, drop/panic guards, `fan_out`; the per-pass refusal collector (D151, D152) | what a task is; every queue and scheduler |
| `ferret-index`   | segments over doc ids; each structure is a `Source` of the candidate seam                                                              | source/document files, paths, inodes |
| `ferret-verify`  | matching a query atom against bytes a host has read (the crawl bracket, adapted by `ferret`); GNU find regex dialects                  | how candidates were found            |
| `ferret-query`   | query syntax, planning, execution, result rows; find's parser, walk and actions; grep's argv, line records and verification scheduling | any structure's on-disk format       |
| `ferret`         | CLI, config, XDG, JSON output, query log; shared engine coordination and daemon host (S1b)                                             | —                                    |

The host coordinates D60 A′ revival permissions without a crate edge: under
its writer gate, `ferret` grants dormancy from the selected index's coverage
and revokes permissions in exact merge input ranges before pinning liveness.
The catalog stores retained identities and checked transitions; it never
reads content postings. Merges keep content ownership through publication and
retirement while catalog refresh can proceed.

Grep M1 (2026-10-16) adds no dependency edge: query’s `line_grep` owns
rg argv parsing, candidate selection and line records; verify owns its resolved
line profile and matcher; policy owns override globs/hidden selection; the
`ferret::grep` host owns operand resolution and grouped plain output. Search and
grep share the candidate seam, crawl reader adaptation and query’s streaming
core. Find exposes source constructors without requiring a parsed expression.

Grep M2 (2026-10-17) keeps that graph: the existing query verification scheduler
also carries bounded line-group payloads. Its producer runs on its own thread;
workers never call it. Streaming feeds queue at most four paths per worker.
Indexed feeds queue at most max(4T, 16) paths and wake a worker at each 16 queued
paths, then everyone when enumeration ends (D107 B). Workers take consecutive
runs of at most 16 files or 64 KiB of summed catalog sizes, with larger files
alone (D106 B). Each run's pending tail remains shared: idle workers steal its
far end even while the owner is blocked in a file read, so a slow file holds no
other file's path. At most 15 pending paths per worker join the producer
backlog; these hold no input-byte reservation or rendered capture. That is the
indexed producer path. The D105 parallel live walk (`-uu`, `--live`) has no
producer: workers lend each other subtrees of a directory operand, so there a
slow file holds only its own worker. Two bends keep operand order. A segment's
file operands are searched in order by one worker, so a slow one delays the
files after it. Each directory operand is its own scheduler run, a barrier: it
starts after the operands before it finish and ends before the next starts.
A refused thread runs the search on fewer and warns once (D108 B).
Workers own checked reads and line rendering. Grep workers send completed
groups through a bounded completion queue (D92 B); the
calling host publishes each whole group. One thread keeps walk order. A
publication mutex excludes live policy warnings from groups; per-file
diagnostics share the host. Workers batch groups: a group whose capture
holds 64 KiB or more goes alone, smaller ones travel together up to 64 KiB or
16 groups. The host takes every held batch whenever its queue is empty, and
with nothing held sleeps at most 500 µs before looking again. So a held group
waits on other output or at most 500 µs, never on its worker's next file or on
a worker asleep waiting for the producer, and no worker wakes the host for a
partial batch. For configured concurrency T,
the queue holds at most T handoffs, each worker one group in progress and a
batch of at most 64 KiB, and the host one handoff. Captures share one allocation
budget of (2T + 1) × 4 MiB across workers, queued groups and the publisher
(D109 B); a single waiting file may use most of it. Charges cover buffer
capacity, remain with completed groups through publication/discard, and return
only after the corresponding allocation is freed. Live capture allocations
plus handoff buffers remain bounded by (2T + 1) × 4 MiB + (4T + 1) × 64 KiB,
under 269 MiB at 32 threads (D93). The 64 KiB terms cover held batches,
stream buffering, one queued and one sending chunk per worker, and the
publisher's current chunk. This is not a peak-RSS bound. RSS adds the base heap
(77 MiB on the 112k-file flat index at one thread), per-worker read and matcher state, and freed captures
that glibc keeps: once a large block is freed its dynamic mmap threshold rises,
so later captures come from per-thread arenas that each keep their own high
water. Before streaming, flat `--json -F the` at 32 threads measured 436 MiB
(226 MiB with `MALLOC_MMAP_THRESHOLD_=131072`), against rg's 591 MiB. D93
permits peak RSS up to rg's at the same thread count; these historical figures
are not a new streaming measurement. The producer's queue holds paths, not
captures.

Above 4 MiB, a growing capture takes the exclusive streaming slot when free
and hands an active stream through the same completion queue, flushing that
worker's held batch first. The publisher writes the prefix and consumes a
one-slot channel of 64 KiB chunks until the file's closing check finishes
(D103 A). Other workers keep capturing past 4 MiB within the shared budget,
waiting only when it is full (D109 B). A still-growing file takes the slot on
its next write after the previous stream ends; budget waiters wake for slot
release as well as freed bytes. A file that finishes capturing first publishes
a complete checked group. Streaming ownership is granted before checking space
and held through the publisher's finish message. The owner replays its prefix
and finishes without ever waiting for capture bytes, even with a full budget.
Feed and D105 walk workers use the same lane handoff. No worker holds a
queue-slot, feed/run or publication lock while sending. The stream owner keeps
its input reservation until it finishes, but the publisher never reserves input
bytes or waits for other workers; it drains only that owner's chunk channel.
Each read also holds its full descriptor admission through the closing version
check, including capture waits. Neither streaming owner nor publisher needs a
blocked reader's admission; no input or context spool releases and reacquires
one. Thus neither byte nor descriptor waits can block the stream's progress.
Indexed pending tails remain stealable while their owner streams. Live policy
warnings acquire the publication lock outside reads and handoffs, so a streaming
owner never needs a lock held by its publisher. Reservations release on unwind;
the walk scheduler's panic hook stops the lane pool and wakes budget waiters.
Sender/receiver drop releases channel waiters on cancellation or panic. Capture
budget waits poll the combined stop predicate at most every 20 ms, covering
external cancellation, quiet hits, publication faults and scheduler panic.
Single-thread and spawn-fallback feed handoffs publish synchronously; stdin uses
a direct writer. Find retains its ordered publication path.

Rendered grep captures never spill, whether scanning, queued, or re-rendered
from cached records. Only the separate rolling before-context spool spills,
past 64 KiB, with its existing disk bound. Its faults fail the input file and
continue with exit 2 (D102 A). Before publication the capture is discarded;
after publication the prefix remains and the diagnostic names the input and
temporary-file fault. Streamed files never retry. Up to 4 MiB, publication
retains one checked version per file; larger captures waiting for the streaming
slot retain that transaction too. Once streaming starts it promises **one
version, or a diagnostic**. A changed closing version or later file error
retains printed output, diagnoses the file, and sets exit 2. JSON closes its
begun group with observed partial statistics. A broken stdout pipe remains silent exit 0 (D94).
The queue lets workers prepare ahead while the host waits on stdout; direct worker publication
regressed pipe throughput in the D92 measurements, despite reducing caller CPU
work. Bounded catalog-version line records are reused only after each alias's
own stat; current-byte answers stay local.

Grep M6 (2026-10-17) keeps the graph. Host namespace adapters choose find's
catalog or physical live constructors; policy-preserving live search loads
validated root anchors and reconstructs D13 with the existing pure DirRules.
Scoped ignore-file I/O uses crawl’s shared single-directory loader (review
correction, 2026-10-17); it lives neither in policy nor in the query walker.
Unrestricted live search needs no catalog. All content reads still use the
same bracket/retry and bounded worker/group engine.

Grep M7 (2026-10-17) keeps the graph. Verify resolves multiline/dotall and
conservative LF exclusion alongside the shared HIR/necessary query. Query's
multiline scanner buffers one checked attempt with fallible allocation, then
takes one pass of whole matches over it (D98): the `-m` limit, counts, rendering,
replacement captures and JSON submatches all read those spans, and lines after
the limit are context that is never searched. Host records retain cross-line
highlight spans through bounded duplicate caching; rendering does not re-run a
cross-line pattern on detached line contents.

Grep M8 (2026-10-17) extends GrepFlags' shared profile compilation with
replacement reference resolution. Verify owns capture spans and byte expansion;
query projects expanded records one displayed line at a time, preserving the
original source boundaries independently of display numbers. Host caches those
records and highlights through the existing checked capture/stream transaction.
No input write path or dependency edge is added.

Two boundaries carry the design, and both are where D1 said the thought goes:

- **`ferret-index` knows doc ids and byte strings, not files.** It is the part
  reusable for a VictoriaLogs-style embeddable store (D6). Anything with a path
  in it lives in the catalog.
- **The planner sees the candidate seam, never a format.** Adding a
  structure (a trigram filter, positions) is a new `Source` variant and its
  arms; the planner does not change. That is the orthogonality test for this
  crate: a new structure must not require reading `ferret-query`.

As built in S2 M4a (`ferret-index`'s `candidate` and `cursor` modules; the
reasoning is [S2.md § The candidate seam](https://github.com/dbalmain/super-ferret-archive/blob/main/docs/S2.md#the-candidate-seam)), the seam
is two enums rather than a trait, and a certainty on every candidate rather
than one exact flag per source:

```rust
pub enum Atom<'q> { Term(&'q [u8]), Trigram([u8; 3]), Pairs(&'q [u64]) }
pub enum Certainty { Maybe, Yes }           // absence is No

impl Source<'_> {                           // one variant per structure
    /// Reads the answer now; None: this source does not answer such atoms.
    fn read(&self, atom: &Atom) -> Result<Option<Candidates>, ReadError>;
}
impl Candidates {                           // owned; cursors borrow it
    fn estimate(&self) -> Estimate;         // docs, exact, enumerable, bytes
    fn cursor(&self) -> Option<Cursor<'_>>; // None: probed only (pairs)
    fn probe(&self) -> Probe<'_>;           // Cursor, or Pairs (PAIRFILTER.md)
}
impl Cursor<'_> {                           // And, Or, AndNot, Filter, Maybe, Bits
    fn next_geq(&mut self, target: u32) -> Option<(u32, Certainty)>;
}
```

## The catalog (D4, D5)

Seven tables. `names` and `inodes` have `u32` ids that are dense in a checkpoint
and renumbered by each compaction (D27, D52 B). Between checkpoints they are
epoch-scoped: the log's births take new ids and its deaths leave holes until
the next compaction. `docs` holds live documents only, keyed by a `DocId`
permanently bound to one content hash. `dormant` retains bounded permissions
to revive covered deaths (D60 A′), without moving the next-id counter;
forgotten ids stay holes. `roots`, `links` and `worktrees` hang off an existing
`InoId`. Raw inode numbers are data, never keys.

| Table       | Id       | Row                                                                                                                                                                     |
| ----------- | -------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `names`     | `NameId` | parent directory `InoId`, name bytes (in the name table, D149), child `InoId` or an ignored-type tag (no inode row)                                                     |
| `inodes`    | `InoId`  | `(dev, ino)`, size, mtime, ctime, mode, uid, gid, nlink, `DocId` or none; a 2-bit content state beside it (D37); a directory's raw entry count (D47)                    |
| `docs`      | `DocId`  | content hash (BLAKE3, 128 bits kept); rows sorted by id, with holes where content died, the ids a sequence column (implicit when there are no holes)                    |
| `dormant`   | `DocId`  | hash of covered dead content; one row per hash, capped at 1,000,000, lowest ids evicted |
| `roots`     | —        | configured root paths and the `InoId` of each; nested roots are separate trees, and adding or removing a root inside a kept root requires refreshing the kept one (D34) |
| `links`     | —        | a symlink's `InoId`, its target as `readlink` returned it (in the strings heap)                                                                                         |
| `worktrees` | —        | a work tree's top directory `InoId`, kind (main / linked / submodule), repository id (the common directory's `(dev, ino)`) and its path for display                     |

In a checkpoint, directories are numbered first, breadth-first from the roots
in path order, so their `InoId`s are `0..dirs` and a parent's id is always
below its child's. A directory born in the log takes the next epoch id instead,
so the effective view decides directory membership by kind, not by id range
(`Catalog::is_directory` in `ferret-catalog/src/read.rs`). The
snapshot persists each directory's own `NameId` (none for a root) and a bitset
of traversed directories, retained to exclude structural ancestors from
`ferret search` (D29). For find these ancestors are ordinary visible directories
when traversal found a re-included descendant. Traversal that finds none is
collapsed to one ignored directory name, with no inode or children. A path is
the walk from a name through its parent's name to a root. Nothing else is derived at open (D30): `hash → DocId` is built by the
writer only, and `DocId → [InoId]`, the full `InoId → [NameId]` and a
directory's work tree are built when a query first needs them.

Default `ferret find` traverses those catalog edges and reads stored stat
columns with snapshot freshness. It guarantees parent/child ordering, reverses
it for depth/delete, and honours prune; sibling GNU order is not promised.
Explicit ignored starts and opaque subtrees walk live. `-I` is unrestricted
live traversal. [FIND.md](FIND.md) describes field fallbacks and effectful
observations.

A symlink is catalogued as itself — an `inodes` row of kind symlink, named like
any file — and never followed. Its target text is stored now so that D18's
reverse map (target path → links) and content matches through links can be
derived at load later, without a re-crawl.

A work tree is recorded at its top directory so results can show a match once
across a repository's linked work trees (D23): by default a hit shows once with
a count of identical copies in other work trees, a copy that differs shows
separately, and hiding linked work trees entirely is a query flag. A submodule
is its own repository, not a duplicate.

What each change costs:

| Event                        | Catalog                                                    | Index                         |
| ---------------------------- | ---------------------------------------------------------- | ----------------------------- |
| rename / move (file or dir)  | one `names` row                                            | nothing                       |
| new file, known content      | `names` + `inodes` rows, inode → existing doc              | nothing                       |
| new file, new content        | `names` + `inodes` + `docs` row (next ordinal)             | the doc is added              |
| edit in place                | inode → new or existing doc; old doc dead if no inode left | new doc added; old tombstoned |
| delete                       | rows removed; doc dead if no inode left                    | tombstoned                    |
| metadata only (chmod, touch) | `inodes` row                                               | nothing                       |

Liveness is catalog state: a doc is live while some inode points at it. The
index reads a live-docs bitset from the catalog rather than keeping its own
tombstones, so there is one source of truth. A returning hash takes a live
match first, then consumes its dormant permission. Only a covered live→dead
transition can grant dormancy; advancing coverage never grants it later.
Every merge durably revokes dormant ids in its selected ranges before taking
its current liveness pin. Reset and unusable-index startup clear permissions
durably before follow or revival.

**Storage.** S1+ now publishes a checked v7 snapshot plus a bounded transaction
log under a manifest, with epoch-scoped inode/name ids and stable DocIds.
[S1PLUS.md](https://github.com/dbalmain/super-ferret-archive/blob/main/docs/S1PLUS.md) defines the implemented publication, recovery and
effective-reader contract. The column-layout description below records the
S1a/find baseline; its per-run snapshot replacement is superseded by S1+.
Version 5 (D127) adds the revealed section, the ids of hidden names that a
repository ignore file's `!` line reveals to `grep --rg`, and the matching
NamePut flag. Version 6 (D60 A′) adds dormant identities and checked log
transitions, migrating v5 without changing incarnation, live ids or the
allocation counter. Its distinct manifest magic makes old writers refuse
mutation. Version 7 (D149) replaces the name heap, the offset column and the
resident name build with the name table below; older versions re-index. [S1PLUS.md](https://github.com/dbalmain/super-ferret-archive/blob/main/docs/S1PLUS.md) has the current section count.
The snapshot contains a versioned header (magic, format version, sniffer version, next
`DocId`, the directory, inode, name and document counts), a table of 23 sections by
offset and length, a descriptor per packed column, and the sections themselves.
Every id and inode field is a bit-packed column (S1a): `count` values of
`width` bits, least significant bit first, ending in 8 bytes of padding
(written as zeros, not checked; reads never depend on it) so a read is one
unaligned 8-byte load, a shift and a mask, plus a ninth byte at widths 58 to 63
when the value straddles. A descriptor holds the column's
base, width and dictionary length. Every coding is a frame of reference
(value minus the minimum; times order-mapped from `i64` first). A directory's
name is one frame for the column that reserves all ones for none; `dev`,
`mode` and the `(uid, gid)` pair are indexes into a sorted dictionary at the
head of their section. The two name columns and every other inode field
(ino, size, the four time columns, `nlink`) are blocked: a frame of reference
per 128 rows, through a table of 16 B entries (base, offset and width) ahead
of the values, so a read stays O(1) and one outlier widens only its block. An
inode's `DocId` and a directory's entry count are nullable blocked: each block
is framed by its real values alone, and one that holds a none flags it beside
its width and reserves that width's all ones; a block of nothing but nones is
width 0. Neighbouring rows are close: offsets only grow, parents only rise, a
directory's children are numbered together, files numbered by name sit beside
siblings that share sizes, times and nearby inode numbers, and directories and
unhashed files leave document ids out in runs. At 10M names blocking took
heap offsets (a column until D149) from 35.9 to 16.3 MB, parents from 26.9 to 6.1 MB (smaller than a
per-directory child-range table, 7.2 MB, and still O(1) from a name to its
parent), children from 30.7 to 19.6 MB, size, mtime and ctime from 115.2 to
47.3 MB together, `nlink` from 12.8 to 1.8 MB, ino from 36.6 to 17.9 MiB, the
nanoseconds from 73.2 to 60.4 MiB, `DocId` from 28.1 to 8.3 MiB and entry
counts from 2.6 to 1.0 MiB; 64 and 256 rows measured within 1 MB either way on
offsets. Directory names stay one frame: blocked, they were 3 MiB smaller and a
scan of every name, which reads one per directory it enters, took 1.5-2%
longer. A scan reads
the name columns a block at a time, so a pass costs no table read per row.
Document ids are a sequence column, row `i` holding `id - i`: with no holes it
is width 0 and a row is found from its id by subtraction, and holes widen it
only to the bits of their total. Each inode field is its own section,
so a find walk loads only the fields it tests; the two name columns share one
section, since every name read needs both. The name table (D149,
`ferret-catalog/src/names.rs`) holds each distinct name once, front-coded
against its block's first name in blocks aligned to 512-byte units, then
each `NameId`'s key (its record's byte position, so a name is one key read
and two independent reads) and each distinct name's `NameId`s as `pfor128`
postings. One-shot and resident engines read it as it lies; nothing is
built at open. The open checks the table's frame only and every read is
bounds-checked; `Names::verify`, which the writer runs in debug builds and
`ferret healthcheck --full` runs on the catalog, reads every record and
posting. Filename search joins a run of names, 64 KiB at a time, and scans
that (D14). The strings heap holds root
paths, link targets and work-tree paths; roots, links, work trees and document
hashes stay fixed-width rows. A reader opens the file by reading its head alone (680
B), which fixes every section's and column's exact length, and then reads each
section positionally when a projection first needs it (D38 B), together with the
sections it is checked against (names need the name table; directory names need names;
roots need directory names and strings; links and work trees need strings).
Each section is validated as it loads: every offset, index, dictionary index
and ordering a reader will follow is checked, so a corrupt or truncated file is
an error from the load that reads the bad section, never a panic or a loop, and
a query that does not read a section is not failed by it. A file in another
format version is not read at all: a query says to re-index, and `ferret index
DIR...` replaces it as though there were no previous generation. The writer
holds an advisory lock on `lock` for the whole run, writes `catalog.tmp`, fsyncs
it, renames it over `catalog` and fsyncs the directory; a reader holding the old
generation keeps it (D32). Measured on `$HOME` before S1a (D28, D30): 51.2 MB
for 435k names, of which inode rows (64 B) were 27.8 MB, name rows (12 B) 5.2
MB, the name heap 10.6 MB and doc rows (20 B) 7.1 MB. A sanity check after S1a
on an 88k-name source tree: 51.0 B per name against 97.8 B, the inode fields
23 B against 64 B and the name columns 6.4 B against 12 B; the sub-second times
(30 bits each) are the largest inode fields.
The memory budget is a config value, defaulted from measurement (D5).

The writer is built for 10M entries (D40). Workers fill columnar batches, about
120 B per entry. The build first decides every id with a few `u32` index arrays
per entry, deduplicating inodes and documents by sorting rather than through
maps, so every build error comes before a byte is written. The name table is
built in memory: the names sorted in eight parts per thread (on fewer
threads when one part holds most rows), each part
writing its distinct names into its rows' span of one array and each row's
name id in place, then the records laid out in order and written by chunk on
every thread, then the postings and keys read back once the names are
dropped; identical bytes at any thread count. Its sort and its records pass
share the checkpoint's peak, 1,703 MiB at 10.166M distinct names against
the heap's 1,522 MiB when D149 shipped and about 115 MiB lower since
(IMPROVEMENTS item 13); streaming the records to the file was tried and
saved nothing, since the peak was the sort. Once the document
ids are decided it keeps each file inode's content state and frees the batches'
hashes. It then streams the columns to their places in `catalog.tmp`, each
through a bounded 64 KiB buffer that a larger write bypasses, freeing batch
names once the name sections are out, and reads the file back for the decode
check only after the batches are gone. The old generation is released before
the build. Synthetic 10M (the `$HOME` dump under 23 prefixes; 1.18 GB file at
S1): first build peak 1.66 GB, commit 5.5 s; a re-run peaks at 2.56 GB during
the walk, since the old generation (read into memory) and the new batches are
both live. 40M: 6.4 GB and 10.1 GB, commit 23 s. After S1a (580 MB file) the
first build peaks at 1,604 MiB in the commit and 1,401 MiB while filling, and a
re-run that carries every file at 2,014 MiB. The writer releases its lock with `LOCK_UN` on drop,
because a child forked by any thread shares the lock's file description until it
execs.

**Change detection.** A re-crawl compares `(size, mtime, ctime)` with the
catalog row; unchanged means no read and no hash. A reused `(dev, ino)` after a
delete carries a new ctime, so it is re-read and re-hashed like any change.

**Ignored names and find sources (4a).** Format v3 reserves child values
`u32::MAX - 1 ..= u32::MAX - 7` for ignored directory, file, symlink, FIFO,
socket, block and character types, respectively. `u32::MAX - 8` is reserved
for future tombstones and is rejected today; inode ids stop below the top 16
values. An ignored name has no inode, stat, content state or document. An
ignored directory is one opaque marker, with no names underneath. Workers keep
ignored names in a separate compact batch vector, without stat data. The writer
checks directory reachability before pruning unsuccessful re-inclusion traversal,
then propagates visible descendants upward and numbers the retained directories.
The surviving ancestors have stat rows and ordinary find visibility; the old
traversed bit still suppresses them in search to preserve existing result counts.

FIFOs, sockets and devices have ordinary names and stat rows, with Unindexed
content and no document. A sparse `Specials` section holds `(InoId, kind)` pairs
for those visible types, in inode order. `Links` loads this small table too, so
kind lookup and name search need no mode-column load. Search continues to return
only regular files, directories and symlinks; special entries are available to
find through the catalog API. Search tests special kinds after its existing
name, metadata and path filters, so rejected path matches need no kind lookup.
EACCES while opening or
listing a directory retains its ordinary directory inode, no children and an
unknown raw entry count. Other coverage faults are retained or block
publication as § Policy and crawl describes; a new disjoint root that faults is
withdrawn and the rest publishes (D119).

The read API for find is `Catalog::entries(dir)` (name id, raw basename, kind and
`Target::Inode(id)` or `Target::Ignored(kind)`), `contents(target)` (catalogued,
ignored opaque, or unreadable opaque), `has_children(dir)` (raw count nonzero,
unknown if unreadable), and `resolve(absolute_bytes)`. Resolution returns a root
or name target plus any unresolved suffix below an opaque marker, for a live
source to finish; it never follows symlinks or resolves `..`. Children need Names
and Links; contents/emptiness need Entries; resolution needs Roots and Entries.
The legacy name accessors expose the raw tagged child; callers must check
`Name::target()` before using it as an inode id. Search filters ignored tags
before stat reads in every candidate strategy, and content-fault reporting and
root carry-forward do the same. The stats census counts ignored names by type
without reading a stat row and reports visible special inodes separately. Format v2 is refused with the version error and
re-indexed by the writer.

Measured at 10M (D40/D43): v2 592.6 MB, v3 594.8 MB for 43,010 additional
ignored names, with identical inode/document counts and stat-column sizes;
peak build RSS 1,630 → 1,641 MiB. The high-sentinel encoding is retained after
measuring an adjacent tag range that saved 1.18 MB (0.20% of the snapshot).
Name-search row counts stay identical; the final warm full listing costs 1.2%
more in the resumed baseline/final series.
[ROADMAP § S1c](ROADMAP.md#s1c--ferret-find-in-find1-syntax) summarises the
section bytes, build time and query timings; D47's 4a brief has the encoding
comparison.

## Policy and crawl (D10, D13)

`ferret-policy` is pure: the crawler carries a `DirRules` per directory (`root`,
then `enter` with that directory's ignore-file contents, or `traverse`), asks it
to `decide` each entry using a borrowed root-relative path, and `sniff`s file
heads; it is tested against a golden corpus of trees and expected decisions.
Precedence, most specific first: a `.ferretignore` in the directory or an
ancestor within the configured root; then rg's `.rgignore` and then `.ignore`
files, in or out of a work tree, each outranking every git source (D126);
`.gitignore` and `.git/info/exclude` inside a work tree that starts at or below
the configured root (a `.git` file contributes exclude from its gitdir, or from
that gitdir's `commondir` when it has one; a symlinked `.git` contributes none,
and a symlinked `.gitignore` is disregarded, as git does; a gitdir or common
directory that no longer exists contributes none and is not a fault, as in rg,
D26); the user's global ignore file (`$XDG_CONFIG_HOME/ferret/ignore`), which
setup seeds once with the defaults (`node_modules/`, `target/`, `.venv/`, …) and
which is the user's to edit from then on. A size cap and a binary check sit
beside the patterns. `!pat` in a `.ferretignore` overrides an ancestor
`.ferretignore` or any `.gitignore`, and can re-include below an excluded
directory; the walker traverses an excluded directory (its ignore files unread)
only when an anchored `.ferretignore` `!` pattern could match inside it — never
for an unanchored one such as `!*.pdf`. A `.ferretignore` inside an excluded
directory is never read; overriding an exclusion takes a `!` pattern at that
directory's level or above (D13). D16 replaces the first implementation's
`ignore` crate edge with an in-crate matcher. The crawler owns the candidate
path so policy decisions do not allocate a joined path per entry. Re-inclusion
pruning discards negations that a later exclusion provably supersedes; uncertain
overlaps still permit traversal.

Each directory's rules are one list (D19). Concatenating the files lowest
precedence first — global ferret rules, `info/exclude`, then `.gitignore`,
`.ignore`, `.rgignore` and `.ferretignore`, each root to here — and taking the
last matching line gives the precedence above. Every rule in the list matches an
entry's name alone. A pattern with no slash before its last character applies
unchanged in every directory. An anchored one (`/build/`, `docs/**/*.tmp`) is
followed by cursors, positions in the pattern stepped one component per
directory entered, which put its last component into the list only where it can
match. A run of `**/` compiles to one globstar, and a step marks positions in a
bitset, so a pattern of k components costs O(k) per directory however its
globstars fall. Only ignore files at or below the configured root contribute
rules (D22). The same cursors answer whether a `.ferretignore` `!` pattern
reaches below an excluded directory. No whole path is ever matched.

A list is identified by its rules' text and flags in order, band included: a
`.ferretignore` line differs from the same `.gitignore` line. It is compiled
once into a bucketed last-match index, shared through an `Arc` by every
directory with that list, whichever files it came from. A directory holds its
path, that handle and its cursors; a child whose cursors and files do not change
shares its parent's. The rule and list tables live per root, behind one mutex
each. A directory reaches the list table only when its list differs from its
parent's, and a miss compiles outside the lock. On `~/w` with 16 workers, 88
lists serve 6,071 directories, and 24 of 1,117 lock acquisitions wait, for under
30 µs in total. Neither table evicts. The rule table is bounded by the distinct
lines of the ignore files read under the root, and the list table by the
directories entered; in practice far fewer (611 lists for 76,771 directories
under `~`). Total retained positions are the sum of the lengths of the distinct
lists, which is quadratic in depth for a chain in which every level adds rules.
Both are dropped with the root's last `DirRules`.

The walk goes through directory handles (D21): the root is opened by path, and
everything below it with `openat(O_NOFOLLOW)` plus a `(dev, ino)` check against
the stat that `decide` saw. `walk_parallel` lists directories on N worker
threads. Each worker keeps its own stack of unfinished parent listings and hands
the oldest one over only while another worker is idle. Each worker's visitor is
built by a factory and returned at the end, so a consumer accumulates per thread
with no lock. At most 128 waiting listings keep a descriptor. The rest reopen
from the root one checked step at a time, which bounds the walker at 128 + 4N
descriptors. `walk` is the same code with one worker. By default N is the
available parallelism capped at 16 (D24).

A thread the system refuses costs speed, not the index (D152 B), as in grep:
the walk goes on with the workers that started, or on the calling thread; each
`ferret-index` fork (a pair's trigram write, a follow's drain and segment
write, a merge job, a sort part) runs on the caller; extraction reads with the
readers that started. A pool stops at its first refused start, since the next
would most likely be refused too. Each notes a `Shortfall` for `ferret_threads::noting`,
which the host wraps around a pass to warn once: an explicit `ferret index` or
rebuild on stderr or in the daemon's reply, background daemon passes once per
process on its log, since a follow slice is a pass.

What the walker hands the catalog, besides decisions and stats: each directory
it enters carries a small token the visitor chose, returned from that
directory's `Decided` (or from `root` for the root), and every child event
carries its parent's token, on whichever worker reports it (D29). `Entered`
marks a directory as listed, with the work tree whose top it is — main, linked
or submodule, and the common directory's path and `(dev, ino)` (D23, D33). A
file's `Decided` lends its parent's descriptor and its name, for a race-free
`openat` (D33). Faults are typed by operation and by what they are about: the
root, a directory that has its token, or a named entry of one (D26). Inner roots
are given as boundaries, matched by root-relative path and optionally checked by
`(dev, ino)`; the walk reports each and does not enter it (D34).

A configured root is always walked. Ignore configuration above it is not read
(D22); global rules and ignore files at the root and below still apply to its
contents (D25). The walk crosses into file systems mounted below a root (D20).

Two levels of inclusion: **catalogued** (name searchable, metadata filterable)
and **content-indexed** (also hashed and tokenized). Binary files and files over
the size cap are catalogued, not content-indexed.

`ferret_crawl::index` is one run: take the writer lock, widen the refresh set so
that any root with a root added or removed strictly inside it is refreshed
(D34), walk each refreshed root with its inner roots as boundaries, keep the
others, commit. On a worker, a file the policy sends to the index is first
offered to carry-over (D26: equal `(dev, ino, size, mtime, ctime)` reuses the
old hash, except an old `Unindexed`, which is read, D37); otherwise it is opened
through its parent's descriptor, its `fstat` must match the walk's `lstat`, and
it is sniffed and BLAKE3-hashed with a second `fstat` bracketing the read. A
file with more than one link goes through a per-run cache keyed by `(dev, ino)`:
the first name to claim it reads it, a later name takes the stored observation
whole if its own stat agrees and is a content fault if not, and a name that
meets the inode in flight is set aside and resolved once the inode is finished
(the backlog is drained as inodes finish, and the rest when its root's walk
ends, so no root's backlog outlives it), so no worker ever waits on another.
Faults are typed (D26 A′, amended): EACCES from opening or listing a directory
publishes its row without children and with an unknown entry count. Other
coverage faults — listing, opening or reopening a directory, reading an ignore
file, probing git, `readlink`, a root's lstat — keep the old rows of the
faulted scope while healthy observations elsewhere publish (S1+ M5,
`ferret-crawl/src/coverage.rs`). Each scope is checked against the old
generation: a directory, a file edge, or a new unreadable child left opaque.
A fault with no checked anchor is a new root's: the first index, or a root
added to an existing one. When that root is disjoint from every other
configured root, it alone is withdrawn (D119): its observations are
discarded, it is not configured, and the healthy roots publish, so
`ferret index ROOT` adds it once repaired. Content it shares with a healthy
root through a hard link publishes through that root's name; content only it
names publishes nowhere. The command exits 4 and names each withdrawn root
with its faults. The run publishes nothing and leaves the old generation when
every refreshed root was withdrawn, when the unanchored root overlaps another
(it changes which rules govern the other's subtree, D34), when the old
generation moved under the run, or when a policy or sniffer change would need
retention. The global ignore file is read before the walk: missing is the
defaults, unreadable fails the run. An entry that vanished before its `lstat` is
a deletion; a content fault — open, stat or read failing, the bracket moving,
aliases disagreeing — publishes the file with content state failed and no
document, and it is re-read next run. The build is the authority on which inodes
fault, since only it sees every name's observation; the report lists every name,
under a refreshed root, of an inode it published as a fault. Those paths are
resolved from the new catalog, not held through the walk. That pass is timed as
the report's `fault_time`, outside `commit_time`: 52 ms at 10M with no faults,
289 ms with 8,142.

`ferret_crawl::index_change` is the same run given a change to the root set
(roots to add, roots to remove) rather than the whole set. It applies the change
to the previous generation's roots under the writer lock, so two concurrent
`ferret index` commands cannot each drop the root the other added. The CLI uses
it for every command that touches roots.

## Content: documents, tokens, structures (D6, D8, D9)

**Doc ids** are assigned in the order content is first seen, so a first crawl in
directory order produces near-path-sorted ids, and a segment covers a contiguous
range of ids. Merging segments concatenates ranges.

**Tokens** (`ferret-text`): maximal alphanumeric-and-underscore runs,
lowercased, plus identifier parts at camelCase, TitleCase, snake and digit
boundaries (`parseHTTPRequest2` → `parsehttprequest2`, `parse`, `http`,
`request`, `2`). The tokenizer has a version; segments record the version that
wrote them. Query terms go through the same function.

**Base64-like runs leave the term index (T1, D65 token policy, 2026-10-12).**
`ferret-text`'s `tokenize_terms` drops every token overlapping a run of the
base64 or base64url alphabet that looks random rather than written: at least
20 characters once written edge segments (`sha512-`, `forms/d/`) are trimmed,
not all hex, with digits, mixed case changing often, short lowercase runs and
few vowels. On `$HOME` that halves codec 1's steady term index (450 → 221 MB)
for 2.6% more follow CPU ([TOKENS.md](https://github.com/dbalmain/super-ferret-archive/blob/main/docs/TOKENS.md)). Trigrams still see every
byte. What the term index holds is `TERM_VERSION` (2: the tokenizer less
blobs), which term segments and the manifest record in place of the bare
tokenizer version; an index recording anything else, such as 1 from before T1,
is discarded and rebuilt through coverage.

- **Blob arguments.** A `text:` argument in which the same detector finds a
  run is screened by trigrams instead of terms (`ferret-query`'s
  `answered_by_trigrams`): the trigrams of each distinct ASCII unit of three
  bytes or more, ranked and capped as a `grep:` literal's are, then verified by
  the usual `Text` matcher. The answer is the one the terms gave before T1,
  respellings included; only the screen is weaker, since a blob's units are
  short (one spelled only in units under three bytes is screened by nothing).
  Without a trigram source every live document is a candidate, as for `grep:`,
  so `ferret search` may ask for `--scan`.
- **Accepted loss.** A word that occurs only inside a blob, such as `fox` in
  `…UaPL+fox+KKcX…`, no longer matches `text:fox`; `grep:fox` still finds it.
  Likewise a fragment of a blob too short to be detected on its own (under 20
  characters) is answered from terms, which lack it. About 4% of reviewed code runs, identifiers built from short
  capitalised words and digits, are suppressed this way, as is SVG path data.

**Structures**, each a candidate `Source` over doc ids, and each a row in the
experiments:

| Structure                        | Atom             | Exact?                 | First built |
| -------------------------------- | ---------------- | ---------------------- | ----------- |
| term postings (intpack)          | term             | yes, for a single term | S2          |
| per-doc term filter (bloom/fuse) | term             | no                     | S3 exp.     |
| per-doc trigram filter           | regex, substring | no                     | S3          |
| trigram postings                 | regex, substring | no                     | S3 exp.     |
| positions                        | phrase           | yes                    | experiment  |

Phrase without positions: intersect the terms' postings, verify the survivors.
Regex: derive a trigram query from the regex (Cox), take candidates from a
trigram structure, verify. The research's size arithmetic for these on `~/w` is
in [architecture.html § The size budget](https://github.com/dbalmain/super-ferret-archive/blob/main/docs/research/claude/architecture.html); the
experiments replace it with measurements.

**Segments.** Immutable files per structure over a doc-id range, committed by a
manifest rename. S2 ships front-coded dictionary blocks (codec 1).

**What main ships.** Every writer, merges included, uses codec 1 by default.
Every term is a dictionary entry, and a df = 1 term inlines its one doc. A
lookup binary-searches the resident first terms of every 16th 32-term
block, decodes at most 15 more index entries from the resident Index bytes
(D129 C), then decodes one block (`ferret-index/src/segment/mod.rs`, `segment/read.rs`).
There is no block-key FST, and no query expands a prefix, regex or edit
distance over the dictionary. D65 slice C keeps codec 1 the only term
codec (ROADMAP § S3). The D65 paragraphs below give its target design and the
`term-dict-bench` measurements behind it, not main's behaviour.

**Static term dictionary (D65 target, decided 2026-10-11; not built).** The
fully merged index would keep terms with df ≥ 2 in **front-coded blocks on
disk, routed by a small resident FST over block keys** (Lucene's layout; bench
arm 4). Each block holds
32 codec-1 entries (term suffix, df, list length) and starts with its full first
term and postings base. The FST maps the shortest separator between adjacent
blocks to the block's offset. Rare terms (df = 1) are 32-bit fingerprint
records, not dictionary entries. On p16s's `$HOME` (10.3M terms) the resident
part is 17 MB, of which the FST is 3.2 MB, and opening costs 23 ms cold.

- **Exact lookup:** one FST walk, then one block read and decode: 4 µs warm,
  150 µs cold.
- **Prefix, regex and Levenshtein expansion:** the automaton walks the blocks
  and skips any block whose common prefix leaves it dead. A Levenshtein query
  takes 40 ms, against 821 ms for a scan; a two-word alternation takes 4 ms.
  Expansion is best effort, because rare terms are not in the dictionary.

A full term FST (term → postings offset, arm 3) was measured too: 134 MB
resident, a 266 ms cold open, and Levenshtein in 7 ms. It is not stored.
**Possible later addition:** build it in memory on demand from the blocks,
which already hold the terms in sorted order. That costs about 7 s of
background CPU on p16s and 134 MB while it is resident, and it needs no extra
disk. Add it if measured query logs show term-level automaton queries are
common enough for 40 ms → 7 ms to matter. Measured in `dbalmain/term-dict-bench`
(slice 1 `results/*-2026-10-10.txt`, reviewed in `results/review-1-astra.md`;
slice 2 `results/*-2026-10-11-slice2.txt`).

**Alternative kept open: term ordinals.** With fixed 32-entry blocks, a term's
position in the sorted sequence is implicit: block number × 32 + slot. Ordinal
→ term is one block decode, and the dictionary needs no extra structure to
expose it. Ordinals give a dense, exact 24-bit id per dictionary term and a
home for per-term columns indexed by ordinal. Nothing uses them yet. Every
merge renumbers them, rare terms have none, and the phrase-pair filter is keyed
by fingerprints, which avoid both problems. **Use ordinals when a design needs
either of these:**

- a per-term value resident for query planning, such as exact df, where a list's
  byte length is not a good enough proxy;
- a structure rebuilt with each merge anyway that benefits from small exact term
  ids, such as a per-segment filter over dictionary terms only.

The reasoning, with diagrams:
[Term Ordinals for D65](https://claude.ai/artifact/EeBPfDj46NVpnGNW6Ub4h9).

**Measured, not pursued: permanent term ids.** Ids assigned when a term first
reaches df 2, stable across merges, would let segments key postings by id and
drop their own term strings. On p16s they add 39 MB (29%) to the global
dictionary. Dropping per-segment strings covers that only at 16 unmerged
segments: a net saving of 38 MB. At 4 segments the net is −42 MB, and at 1 it is
−79 MB. Index-time lookups were not the obstacle: a file's distinct terms (p50
about 75) resolve in 0.26 ms warm and 2 ms cold from disk blocks.

## Find syntax

`ferret-query::find` owns `ferret find`: the GNU argument parser, the
expression evaluator, the walk over the catalog or the live tree, the parallel
scheduler and the actions. It reaches the outside world only through its
`Effects` trait, which `ferret` implements in `src/find.rs` for output,
diagnostics and running commands; `ferret` also owns the flags, the config file
and opening the index.

The walk reads directories with `rustix` (`RawDir` getdents, for the entry
kinds) and uses it for `statx`, `access` and `statfs`. That is the
`ferret-query → rustix` edge in § Crates; the policy-driven crawler in
`ferret-crawl` stays separate.

`-regex` and `-iregex` compile through `ferret-verify`, which holds the GNU
regex dialects. The `regex` crate stays a dependency of `ferret-verify` alone.

What `find` does — modes, freshness, order, concurrency, exit status and the
differences from GNU — is specified in [FIND.md](FIND.md).

## Query (S1 for names and metadata, S2 onwards for content)

1. **Parse** one atom or operator per shell argument. Adjacent atoms imply
   AND; `AND`, `OR` and `NOT` accept any case, with AND tighter than OR and
   NOT tightest. Parentheses group expressions. Bare words search names;
   `name:or` escapes an operator word. `text:WORDS` (alias `content:WORDS`)
   searches content terms or phrases, and `grep:REGEX` searches content bytes.
   `re:REGEX` searches names. Name and text atoms fold by default; `case:`
   makes them exact, including `case:content:`. `grep:` is case-sensitive
   by default, with `(?i)` for Unicode folding; `case:grep:` is a no-op.
   Its `^`/`$` match lines; `(?-m)` restores whole-document anchors. Metadata
   predicates include `ext:`, `size:`, `mtime:`, `type:` and `path:`. An
   argument with an operator word and a later atom prefix is an error asking
   for separate arguments; `text:"this or that"` remains a phrase (D71 A).
2. **Plan.** Each content atom asks the registered sources for estimates and
   takes the cheapest; name and metadata atoms go to the catalog.
3. **Execute** in doc space (leapfrog intersection over `Cursor`s), map live
   docs to inodes to names, apply name and metadata atoms per name.
4. **Verify** Maybe rows against bracketed current bytes. Cache content facts
   only when the read matches the catalog's full version key; every other copy
   gets its own checked stat before reuse. Directory descriptors are checked
   against the catalog when opened, then reused without checking their paths
   again while they stay held (D135); one closed and reopened is checked
   again. A moved directory keeps serving its old path while held. Changed files use their own current bytes; vanished paths are
   dropped. Exact answers remain snapshots of the last follow
   ([S2.md](https://github.com/dbalmain/super-ferret-archive/blob/main/docs/S2.md) § Coverage).
5. **Emit** one row per path (D15): path, doc id, and match offsets. Human
   output by default; JSON lines behind a flag.

A metadata-only or name-only query never touches the index.

**S1's name and metadata queries** (`ferret-query`; grammar in its crate doc).
The longest literal any name atom guarantees (a word, `ext:`'s `.EXT`, a glob's
or a regex's longest literal run) drives a scan of the name table's distinct
names, joined a run at a time, with `ferret-verify`'s case-folding two-byte
filter (D41); each hit is mapped to its name by a search over the run's name
starts, and the scan resumes at the next name. The matched names' postings
give their `NameId`s, each tested once. A query with metadata atoms and no literal tests every inode row
first and then walks the name rows for the inodes that pass, decoding the name
rows only if one does; the inode test is a pass over each column it reads,
decoding only the runs of 64 inodes
that an earlier test left a bit set in, and a test that leaves none ends the
conjunction with the later columns untouched. Everything else tests every name, read in decoded
runs. A query runs over a whole loaded `Catalog`; only a `LazyCatalog`
projection loads part of one: a find or grep listing's `Tree` holds the
namespace and the stored `Fields` its expression reads (item 17 in
IMPROVEMENTS.md). Paths are resolved once per
parent directory, and a directory's from its parent's when the directory before
it was a sibling, which breadth-first numbering makes the common case. Measured (`ferret-bench`, D43): a rare word is 5 ms warm at
`$HOME`, 206 ms at 10M and 763 ms at 40M, nearly all of it the section loads.

## Experiments and metrics

An experiment is a comparison of two or more implementations of one role —
usually two `Source`s for the same atom — on bytes, build CPU, and
query latency by atom class. It lives in `ferret-bench` and writes results to
`experiments/<name>/` (JSON rows, a `report.md`, the machine description), the
way [intpack-bench](https://github.com/dbalmain/intpack-bench) does. Codec-level
questions stay in intpack-bench; see [docs/intpack/](intpack/) for its results
and decisions to date.

Later, a structure that is not clearly better ships with an opt-in mode that
builds both and logs one against the other on the user's corpus, and an opt-in
upload of those logs and the local query log. The local query and timing log
exists from S1 and is the source of both.

The log is `$XDG_STATE_HOME/ferret/log.jsonl` (mode 0600), one JSON line per
`search`, per index run (`ferret index`, `ferret roots remove`) and per daemon
refresh, each with `"v":1`. A `search` line records:

- the query atoms, the plan (`explain()`) and the strategy;
- `Stats`, the rows, the time to the first row and the total time;
- the bytes the reader read, and the catalog's name and inode counts.
- for a content query, `content.pairs` (D150): `phrases`, its text atoms
  with several units; `files` and `segments`, the view's segments with a
  pair file and all of them; `probed` and `ruled_out`, the documents a pair
  file answered for and those it ruled out, each document once whichever
  pass asked first. Added under `"v":1`, so a
  content line without it predates D150.

An index line records:

- the outcome and the exit status, with `failed_roots` counting roots D119
  withdrew (outcome `partial`, exit 4);
- the walk, hash, commit and content-fault-pass times, and the peak RSS;
- the crawl's counts and the published generation's counts.

A `refresh` line is the daemon's own, one per backstop, overflow or poll
refresh it runs, so what the hourly backstop costs (D121) can be read from
real use. An inotify burst is not logged, since one can follow every save. The
line records the `kind` (`backstop`, `overflow` or `poll`), the `outcome`
(`published`, `unchanged`, `deferred`, `retry` or `error`), `total_us`, and
the index line's crawl fields. A deferred or failing refresh is retried every
second while its cause lasts, and only the first line of such a run is
written.

No field holds an id (D27 renumbers them), a result path or a root path. The
query atoms are logged as typed, though, so query text may itself contain a path
(`search path:/home/me/private`) or any name the user searched for (D45). The file
is set to 0600 on every append, and each line is written under an exclusive
`flock`, so concurrent processes never interleave within a line. The lock is
tried for at most 150 ms, then the line is dropped with a warning, so a stopped
lock holder cannot hang a finished command. That bound is on the lock wait
only, not on the whole append. The file is opened without blocking and must be
a regular file or a symlink to one; a FIFO, socket or device there drops the
line with a warning instead of hanging the open or the write. Writing is
best-effort: a line that cannot be written is a warning, never a failed command.

The CLI's JSON lines write a path that is not UTF-8 as `path` (lossy text) plus
`path_base64` (the exact bytes). The `ferret` crate doc states this contract.

## Resident engine and daemon (S1b — D46, D49, D54)

[S1B.md](https://github.com/dbalmain/super-ferret-archive/blob/main/docs/S1B.md) defines one library engine in `ferret`, with a `ferretd`
binary in that package as its resident host. The current dependency graph
already permits that coordination. There is no separate daemon crate. D57 A and D58 B select the shared bounded
JSON-lines reader and event writer; no external parser dependency is needed.

The daemon opens checked catalog buffers resident, validates the effective
snapshot-plus-overlay view (D53 A), and pins generations per query. The
content index is `ferret-index`, under the catalog directory (S2).
D54 adds resident interned names and row postings in catalog, and a name-term
index/planner in query using text's tokenizer, retaining BFS. These catalog
row postings do not change the content-index boundary. D55 is answered (D + F
with an exact per-block max) but not built: the checkpoint still stores mtime
and ctime as whole-second and nanosecond columns
(`ferret-catalog/src/format.rs`).

Indexed directory grep (D111 A) uses the same host with an explicit pinned
session, cwd, stdout writer and stderr sink. Its client sends resolved terminal,
colour, heading, numbering and thread settings, pattern-file bytes and its
absolute temporary directory, where before-context spools spill; the server
never resolves those against its own environment. Stdout/stderr frames
preserve host flush boundaries and grep's native 0/1/2 exits. Connection hangup
or cancel stops grep through the scheduler's existing cancellation flag.
The server takes grep threads from the shared query-worker pool, capped by the
requested count and the resident search-verification grant, before sizing
pools. Descriptor allowances reserve fixed shares per
admitted request because RLIMIT_NOFILE and retained parent caches are
process-wide. Query admission is at most four and falls to the number of
complete read allowances at low descriptor limits (two at NOFILE=64). A stalled
request cannot consume another admitted request's share. Each request retains
its own capture budget and streaming owner.

Search, default find and covered directory grep connect to the daemon, spawning
it on first use. `status` and `stats` (text or `--json`) connect without
spawning, else answer locally. Unavailable background operation or
`FERRET_NO_DAEMON` answers in process: search and grep with the same engine,
find by walking the checked catalog without building the name planner. Such an
answer from a catalog whose `current` was renamed into place over 60 s ago
prints one stderr warning that it may miss later changes;
`FERRET_STALE_NOTICE=0` silences it (D117 B).
`healthcheck` never spawns or drains: it reads disk afresh in the client and
asks an existing daemon only for hello and status, within 500 ms (D141).
D56 A keeps effectful find in the local client; live/information-only find
remain local too. M5a retains one WriterSession and its lock;
explicit index/root commands are ordering barriers in one writer queue. Each
runs on a thread spawned before the writer lowers itself to nice 19, so the
crawl and the unpaced content follow keep the nice the process started with.
Workers of that crawl inherit it; background workers still lower themselves.
That follow reads and tokenizes on a thread per walk worker, each at most 16
documents ahead of the thread writing segments, which consumes them in DocId
order; background follow reads on the writer alone.
The command replies only after that follow finishes. An unprivileged process
cannot raise a thread's nice (RLIMIT_NICE is a hard ceiling), so the writer
stays at nice 19 for its whole life. A merge already holding the content
index stops at its next checkpoint, because a queued command is urgent, and
the follow then takes that lock. A merge the follow makes due stays on the
nice-19 merge worker and runs after the reply. Watch refreshes stay queued
behind the command. A client hangup leaves the command running: the crawl
runs to publication, and the follow finishes before the reply is sent.
No-daemon indexing stays direct and fails promptly against a daemon-held lock.
A direct index or roots remove that finishes then spawns ferretd, unless
`FERRET_NO_DAEMON` is set.
Queries pin the last checked view while refresh/recovery runs. Recovery retains
the same lock and revalidates the durable prefix before rebuilding writer lookups.

D114 runs content merges on a separate nice-19 thread with the content-index
mutex and the catalog pin used for admission. Catalog refreshes continue on the
writer. Background follow uses try-lock and retries after a merge; edited
documents receive new uncovered DocIds and queries verify their bytes directly.
Above 10,000 uncovered live documents, default content queries return
`IndexIncomplete` until follow catches up; `--scan-uncovered` explicitly
permits the larger scan. Watch traffic never cancels a merge. A queued
command, battery pause, drain and shutdown cancel background follow and an
in-flight merge at cooperative checkpoints. An explicit command's own follow
stops for drain and shutdown. If documents remain, that is a content error:
the client exits 3 and is told to run `ferret index` again. The catalog
change is already published. Writer teardown cancels and joins the merge
before releasing the catalog lock, then removes the socket (D110).
A fatal accept error and a dead accept thread leave through that teardown.
So does a writer that stops with an error once the engine is ready, such as
a content publication that fails: the daemon logs the cause, drains (queued
writer commands get `WriterUnavailable`, idle connections close) and exits 3,
rather than answer `ready` from a catalog nothing refreshes. A poisoned index
writer is never retried; the next client runs in process or starts a fresh
daemon. A writer that fails while loading leaves the same way, after
answering `failed` to, or closing, any client already waiting: a catalog from another
format version, a corrupt one or a lock held elsewhere. A writer command
that meets a failed or closing owner waits for its socket to go and runs in
process, so `ferret index ROOT...` replaces an unreadable catalog and starts
a fresh daemon. Each auto-starting command against a catalog that stays
unreadable starts a daemon that leaves at once.
Watch intake leaves the same way: a panic on its thread, or any inotify read
error but EINTR, is logged and drains the host. A blocking inotify read fails
only with EINVAL, EFAULT or EBADF, each of which would repeat on retry; queue
overflow arrives as an `IN_Q_OVERFLOW` event, not an error, and backstops.
ECONNABORTED, EINTR, EPROTO, EMFILE, ENFILE, ENOBUFS and ENOMEM are logged
once per streak and retried; EMFILE and ENFILE pause briefly so a full
descriptor table cannot spin the listener.
Content publications check incarnation, high water and monotonic manifest
sequence under the publication lock, including reader opens; catalog publication
preserves the latest matching content view under that same lock. Status reports
`merge_running` beside the writer's `current_operation` and `writer_busy`.

Crawl owns one rustix inotify instance (blocking in ferretd's intake thread)
and compact physical-identity,
parent/name locators, independent of catalog ids. It arms through observed handles
before listing; a separate thread drains during refresh/compaction. A 200 ms
trailing/1 s maximum debounce pairs unique move cookies, bounded at 100,000 scopes
and 16 MiB; loss/reuse becomes all-root Overflow. Notifications never delete rows.
Known directory endpoints observe subtrees; self/unknown locators and policy
boundaries conservatively refresh roots. Watch failures
and a configurable cap (default seven eighths of the kernel limit) report gaps.
Startup/hourly backstops and five-minute polling of the actual uncovered,
retained, relocated, unproven-link and network/FUSE roots use the same serial
producer. Retained means a catalog `retained_at` marker; EACCES-opaque
directories are not polled. A chmod reaches them through the parent's
`IN_ATTRIB`, but a permission change that raises no event (LSM policy, group
membership, FUSE, a mount appearing) waits for the hourly backstop. M5b maps
every proven rooted occurrence onto a shared physical watch;
notifications refresh every locator, and S1+ promotes kept shared aliases. Sparse
hard-link proofs count physical parent/name pairs against `nlink`, preserving
polling for names outside observed roots. Only a file already seen with more
than one link has such a record: a file indexed with one link that later gains
a name outside every root, and is then rewritten in place through it, waits
for the hourly backstop, and `watch_uncovered=false` cannot rule that out
(D120 A; D121 measured a `~/w` re-walk at 0.1 s). Watches and policy inputs
share the physical identity map and cap.

Crawl's actual policy-read callbacks supply dependencies, including absent files,
gitdir/commondir metadata and the global ferret ignore file. Input-parent watches
catch saves, creation, replacement and ancestor symlink changes. Only complete
unprotected root observations retire old inputs. Global ferret rules and the
reserved config entry share those parent watches. Unwatchable inputs poll.
A dangling policy symlink is an absent input, watched where its target would
appear, not an unwatchable one.
`fstatfs` classifies NFS, CIFS/SMB/SMB2, 9P and FUSE as
polling-dependent, even after watch installation; classification failure also
polls. Remote/userspace writes may not emit local notifications.

D51 A pauses the writer at idle boundaries while queries keep old views. M5a
provides the serial writer and real-inotify full-index oracle tests. M5b provides
multi-occurrence watches, external policy dependencies and typed status/stat JSON,
including local no-host state, checked protection/opacity, queued freshness,
coverage, budgets, RSS, old pinned epochs, census and D54 planner counters; M6 supplies a one-Hz procfs/sysfs signal source, the worker ratchet, bulk gates
and configurable admission under the writer lock. Full-build memory scales
from 3 GiB at 10M live names; checkpoint RAM/disk from 700 MB, with fixed floors
and watch/alias/dependency estimates. Deferred bulk work keeps the current
planner and generation and becomes a complete backstop. Already admitted
publication completes. Shared byte pacing covers bulk source reads and
checkpoint writes, excluding query reads and small log commits. Sequential
source advice is enabled; no-reuse is disabled and unmeasured. S1B records
configuration, status and the required M7 reserve/cache measurements.

M6's revised priority decision uses per-thread nice 19 only, via rustix's
`process`/`thread` features. Background workers, the writer and merges use
it. An explicit command runs on a thread created before that lower, and its
crawl workers keep the process's starting nice. No idle I/O class or
SCHED_IDLE is applied.
Default Linux best-effort I/O priority derives level 7 from nice 19 where the
scheduler honours it (BFQ); Dave's nine devices use `none` and ignore I/O
priority, so bulk byte pacing supplies the I/O protection. SCHED_IDLE offers
only a small CFS/EEVDF weight difference. Consider unsafe under D11 only if M7
finds foreground harm with nice 19 plus the limiter.

## Not yet designed

Decided inside the slice that needs them, recorded in DECISIONS.md if they
become Dave's call: the live (unmerged) term dictionary's structure; multiple
devices and bind mounts under one root; extraction for PDFs and media metadata
(after the agent skill); TUI and GUI (much later). Segment file layout, merge
policy and catalog snapshot layout were on this list; they are implemented,
with their contracts in `ferret-index/src/segment/mod.rs`,
`ferret-index/src/merge.rs` and `ferret-catalog/src/format.rs`.
