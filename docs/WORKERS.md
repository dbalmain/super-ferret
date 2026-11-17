# Worker pools: a comparison (IMPROVEMENTS item 8, step 1)

Written 2026-11-16 against main at `387f71fe`. A read-only survey. No product
code changed and nothing was benchmarked. Every number below is quoted from a
decision, a doc or a code comment, and the source is named.

## Verdict

Outcome (a), partial, and far smaller than the item estimated.

The six modules solve four different scheduling problems, and nearly all of
their lines are policy that a measurement paid for, not machinery. The
schedulers stay. What is duplicated is the thin layer under them: starting
threads when the system may refuse, poison-tolerant locks, and the stop and wake
guards that run on drop or on panic. That layer can be shared by every module
here, and by four fork-join sites in `ferret-index` that the item did not list.

- **Share:** a std-only leaf crate (working name `ferret-threads`) holding
  `spawn` with refusal handling, `fork` (a thread, or inline if refused),
  `Shortfall`, the descriptor-table reservation, `lock`/`wait`, the
  `on_drop`/`on_panic` guards, and `fan_out` moved from `ferret-catalog`.
- **Stay:** grep's completion feed, find's lending walk, the crawl's job stack,
  the verify ring and the extraction claims. Each difference that keeps them
  apart is listed under [What stays](#what-stays-and-why).
- **Optional, last:** the `--files` listing moves onto `lane_groups`, after a
  per-worker ordering race in `Lane::hand` is fixed. Riskiest step.
- **Lines:** about 120 to 150 net, not 600 to 1,000. The larger gain is
  behaviour: the crawl and the index panic today when a thread is refused.

The item's framing is partly wrong, in three ways. Sharing already happened
where it paid: D105 made find's walk scheduler generic, and grep's live walk and
the `--files` listing both run on it; completion, find and the verify ring
already share `threads.rs` and `budget.rs`. "Six schedulers" are really four
problems. And the cost of a shared primitive is a new crate, since the four
crates have no common dependency, which the item did not price.

## The modules, and their sizes

Measured at `387f71fe` with `wc -l`. "Product" stops at the file's test module;
a few `#[cfg(test)]` fields and seams inside product code are counted as
product.

| Module                              | Item | Now | Product |
| ----------------------------------- | ---: | --: | ------: |
| `ferret-query/src/completion.rs`    |  771 | 774 |     772 |
| `ferret-query/src/find/schedule.rs` |  420 | 420 |     396 |
| `ferret-index/src/extract.rs`       |  380 | 393 |     311 |
| `ferret/src/grep/names/parallel.rs` |  309 | 308 |     308 |
| `ferret-query/src/verify/ring.rs`   |  282 | 282 |     282 |
| `ferret-crawl/src/walk/schedule.rs` |  151 | 151 |     151 |
| `ferret-catalog/src/fan_out.rs`     |  142 | 142 |      95 |
| `ferret-query/src/threads.rs`       |   99 |  97 |      95 |

Three moved: `completion.rs` (+3), `extract.rs` (+13), `threads.rs` (-2);
`names/parallel.rs` is one line shorter. `fan_out.rs` carries a 47-line test
seam inside the file.

Not in the item's table, and part of the same story:

- `ferret-query/src/budget.rs` (87): the 64 MiB input-byte budget shared by the
  verify ring and completion groups.
- `ferret-query/src/verify.rs`, about 90 lines of the ring's driver: the spawn
  loop (lines 173-197), `Pool::work` and `Pool::read` (522-589).
- `ferret-crawl/src/walk.rs` lines 263-280: the crawl's spawn and join.
- `ferret/src/grep/groups/walk.rs`: grep's live walk (D105), already built from
  find's schedule plus completion's `lane_groups`.
- `ferret/src/grep/names.rs` lines 478-503: a chunked fan-out that stats paths
  for `--sort modified`, with its own refusal fallback.
- Four scoped fork-joins in `ferret-index`: `store/follow.rs:47` (segment write
  behind the follow pass), `store.rs:631` (trigram and term outputs written
  together), `store/merging.rs:115` (one thread per merge job),
  `segment/invert.rs:229` (parallel sort of parts).

## Per-module notes

Short tags used in the tables below: **CG** completion groups, **FS** find
schedule, **EX** extraction, **NP** names-only parallel listing, **VR** verify
ring, **CW** crawl walk, **FO** catalog fan-out.

### CG: grep's completion groups (`completion.rs`)

Schedules file tasks for `ferret grep`: check a path, read, search, render a
group. Two entry points. `completion_groups_with_handoff` runs a producer thread
(catalog enumeration or a serial walk) that fills a bounded feed; `lane_groups`
gives each worker a `Lane` and lets the workers find their own tasks, which is
how grep's live walk (D105) uses find's schedule.

Input side, `Feed`: a FIFO `VecDeque` of `threads * 4` tasks (at least 16 in
index mode). In index mode a worker takes a run of up to 16 consecutive tasks
totalling 64 KiB, and an idle worker steals the far half of another's run (D106
B). The indexed producer pushes 16 tasks under one lock, or fewer once the first
has waited 100 µs, and wakes one worker per batch (D107 B).

Output side, `Lane`: each worker holds completed groups up to 64 KiB or 16
groups, and sends full batches through a `sync_channel(threads)`; a group of 64
KiB or more goes alone. The caller sweeps every held slot when the channel is
empty and sleeps at most 500 µs. One thread writes stdout (D95 A). Each task
also reserves its input bytes from the shared `Budget`.

### FS: find's lending walk (`find/schedule.rs`)

A parallel depth-first walk, generic over a `Split` (the walk) and a `Visitor`
(the per-entry work). The caller walks alone until the first split; then a pool
starts. A task lends half of its shallowest level's unvisited siblings every 64
steps while fewer than two tasks per worker are queued or running, and at any
step while a worker is idle, with a backoff after a failed offer (D130). A
lender that has lent waits for its borrowers before completing that level: it
suspends, goes back on the queue and frees its worker. `Visitor::lend` runs
under the queue lock so the lender publishes whatever must precede the
borrower's entries first. Used by `ferret find`, grep's live walk and the
`--files` listing.

### EX: content extraction (`extract.rs`)

Follow-pass readers read documents and extract their distinct trigram keys and
terms; the writer appends postings in DocId order, so a pass on several readers
writes the same segment as a pass on one. Readers claim the next document from a
shared iterator under a mutex, within a window of 64 documents per reader past
the writer and while results held ahead of it are under 64 MiB. Each sends its
result tagged with a sequence number on an unbounded `mpsc` channel; the writer
reorders through a `BTreeMap` and notifies all waiting readers after each
document it consumes.

### NP: `grep --files` on a live walk (`grep/names/parallel.rs`)

An adapter, not a scheduler (D130). One extra thread runs find's schedule over a
`LiveWalk`; each worker gathers 16 KiB of names and sends chunks, or a
diagnostic or policy warnings, through a `sync_channel(threads * 4)`. The
calling thread alone writes. About 90 of its 308 lines are thread and channel
plumbing; the rest is selection, presentation and output errors.

### VR: the verify ring (`verify/ring.rs` and `verify.rs`)

Verifies a query's candidate names in name order. Positions split into batches
(16 per thread, at most 256 positions each); workers claim batches from an
atomic counter and post each finished position to its batch's slot in a ring of
`threads * 16` slots. The caller takes batches strictly in order, partial
batches included. The wake protocol pairs a sequentially consistent store with a
"someone is waiting" word so that nobody signals a thread that is not asleep;
that is what took futex calls per query from 994,206 to 766 ([SCAN.md](https://github.com/dbalmain/super-ferret-archive/blob/main/docs/SCAN.md) step 1).
Reads reserve bytes from the shared `Budget`.

### CW: the crawl's directory jobs (`walk/schedule.rs`)

Directory jobs for `ferret index` and the daemon's crawl. Each worker keeps a
local LIFO deque; when another worker is idle it moves its oldest job (the one
nearest the root) to a shared stack. An `outstanding` count ends the walk.
Queued jobs holding an open directory descriptor are capped at 128; past that
the job drops its descriptor and the taker reopens it. Event order is
unspecified across workers; each worker returns its own visitor for merging.

### FO: catalog setup fan-out (`fan_out.rs`)

Runs a `Vec` of catalog setup tasks (name index builds, format checks, section
loads) on the caller plus up to `threads - 1` helpers. Items are claimed in
order from an atomic counter; results come back in input order. A refused helper
leaves its share to the others, the caller at least.

### The thread starter (`threads.rs`)

`spawn_named` names a thread, honours an injected refusal (a test seam, and
`FERRET_TEST_REFUSE_THREADS` in debug builds), and grows the descriptor table
once before the first worker shares it. That growth avoided a 46-49 ms RCU wait
in a 520 ms index grep at 32 threads, and 20 ms on `--files` (D130). Also
`Shortfall`, and poison-tolerant `lock` and `wait`.

## Comparison table

### What it schedules, and the queue

| Tag | Work                     | Queue discipline                     |
| --- | ------------------------ | ------------------------------------ |
| CG  | file tasks: read, search | FIFO feed; runs of 16 with half-tail |
|     |                          | stealing (index mode)                |
| FS  | subtrees of a live walk  | work lending; take newest runnable   |
|     |                          | task (LIFO); suspended lenders queue |
| EX  | documents: read, extract | claim next from an iterator, FIFO    |
| NP  | names of a live walk     | FS underneath; chunks over a channel |
| VR  | candidate positions      | batches claimed by atomic counter;   |
|     |                          | ring of finished batches             |
| CW  | directory jobs           | local LIFO deque; oldest job handed  |
|     |                          | to a shared stack when one is idle   |
| FO  | catalog setup tasks      | claim next by atomic counter         |

### Ordering guarantee to the consumer

| Tag | Guarantee                                                    |
| --- | ------------------------------------------------------------ |
| CG  | completion order across files (D92 B); a file's groups never |
|     | interleave; one thread keeps source order                    |
| FS  | none of its own; a lender publishes before its borrower runs |
| EX  | strict DocId order (the segment must not depend on readers)  |
| NP  | none across workers; per worker, a diagnostic follows the    |
|     | names listed before it                                       |
| VR  | strict position (name) order, streamed within a batch        |
| CW  | none; per-worker visitors are merged afterwards              |
| FO  | input order, all results returned at the end                 |

### Backpressure

| Tag | Bound, and who blocks                                           |
| --- | --------------------------------------------------------------- |
| CG  | producer blocks on a full feed (threads x 4); workers block on  |
|     | the 64 MiB input budget and on a full channel (threads batches) |
| FS  | none in the scheduler; lending stops at 2 tasks per worker      |
| EX  | readers block on the window (64 docs per reader) or 64 MiB held |
| NP  | workers block on the channel (threads x 4 chunks of 16 KiB)     |
| VR  | workers block on ring room (threads x 16 batches) and on the    |
|     | 64 MiB input budget                                             |
| CW  | none on jobs; open descriptors in queued jobs capped at 128     |
| FO  | none; every result is held until the end                        |

### Cancellation and shutdown

| Tag | Stop flag              | Worker panic             | Consumer leaves   |
| --- | ---------------------- | ------------------------ | ----------------- |
| CG  | caller's flag or gate; | `StopOnPanic` halts and  | `emit` breaks:    |
|     | halt wakes budget      | wakes; scope re-raises   | channel dropped,  |
|     |                        |                          | sends fail        |
| FS  | `quit`; `Step::Quit`   | `PanicStop` sets quit    | visitor returns   |
|     |                        | under lock, `on_panic`   | `Quit`            |
| EX  | `Fault::Stop` from a   | `Stop` guard ends claims | `consume` false:  |
|     | read ends all claims   |                          | `Stop` on drop    |
| NP  | `cancelled`; FS `quit` | channel closes; re-raise | write error sets  |
|     |                        |                          | cancelled, drains |
| VR  | `halt` wakes room and  | `LostOnPanic` wakes the  | `ledger.halt`;    |
|     | budget                 | caller, which returns    | `StopOnDrop`      |
| CW  | none in the scheduler; | `catch_unwind` sets      | n/a               |
|     | visitors decline work  | `cancelled`, wakes       |                   |
| FO  | none                   | caller keeps claiming;   | n/a               |
|     |                        | scope re-raises          |                   |

### Thread start and refusal

| Tag | Spawned with  | On refusal                                      |
| --- | ------------- | ----------------------------------------------- |
| CG  | `spawn_named` | fewer workers; producer refused: caller alone;  |
|     |               | returns `Shortfall` (warned, D108 B)            |
| FS  | `spawn_named` | fewer workers; `on_refused(Shortfall)`          |
| EX  | `scope.spawn` | **panics**                                      |
| NP  | `Builder`     | walk thread: serial listing; FS workers: silent |
| VR  | `spawn_named` | fewer workers, none: caller alone; silent       |
| CW  | `scope.spawn` | **panics**                                      |
| FO  | own `Builder` | caller and started helpers do the rest; silent  |

### Machinery against domain

Estimates by reading, in product lines. "Machinery" is code that would be the
same for any task type: threads, queues, wakes, guards. "Policy" is generic in
type but tuned to one workload: runs, stealing, lending cadence, batch sizes,
wake thresholds. "Domain" knows what the work is.

| Tag | Machinery | Policy | Domain |
| --- | --------: | -----: | -----: |
| CG  |       230 |    480 |     60 |
| FS  |       120 |    250 |     25 |
| EX  |       120 |     50 |    140 |
| NP  |        90 |      0 |    220 |
| VR  |       200 |     80 |     90 |
| CW  |        70 |     60 |     40 |
| FO  |        60 |     10 |     25 |

Of roughly 890 machinery lines, the part that is the same across modules (thread
start, guards, locks) is about 250. The rest is machinery shaped by its module's
queue: a ring slot protocol is not a feed is not a lending queue.

## What the latency numbers were bought with

| Tag | Measurement and number                    | Source            |
| --- | ----------------------------------------- | ----------------- |
| CG  | deep tree, index, 32 threads: 0.70 s to   | D106 B, D107 B    |
|     | about 0.50 s; switches 374k to 103k       |                   |
| CG  | `grep -l fn ~/w`, 16 workers: 114 to      | `completion.rs`   |
|     | 83 ms (batched push)                      | comment           |
| CG  | same, 32 workers: 152 to 127 ms (the      | `completion.rs`   |
|     | `stealable` counter, 2026-10-31)          | comment           |
| CG  | 2.3 GB output at 32 threads: completion   | D92 B, D93 B,     |
|     | order, 64 KiB handoffs, one writer        | D95 A             |
| FS  | `ferret find -I`, deep tree: 0.07-0.09 s  | D105 context      |
|     | on about 15 threads                       |                   |
| NP  | `--files`, cargo registry: 77.8 ms serial | D130 (`d130-b2`)  |
|     | to 20.1 (8 thr), 25.5 (32), 17.8 (dflt)   |                   |
| EX  | fresh 48k-file index: 6.9 to 6.0 s at 16  | `extract.rs`      |
|     | ahead; 3.7 to 3.2 s at 64, +25 MB peak    | comment           |
| VR  | futex calls per query 994,206 to 766;     | [SCAN.md](https://github.com/dbalmain/super-ferret-archive/blob/main/docs/SCAN.md) steps 1-2 |
|     | ring 4 to 16 per thread removed ~30 ms    |                   |
|     | of waiting per worker in a 160 ms scan    |                   |
| CW  | `$HOME` warm, 16 workers: 0.097 s;        | D24               |
|     | `~/w`: 0.018 s                            |                   |
| FO  | catalog setup on threads: e2e warm        | [SCAN.md](https://github.com/dbalmain/super-ferret-archive/blob/main/docs/SCAN.md)           |
|     | 163-175 to 146-155 ms (ci)                | "parallel setup"  |

D108 is not a latency number: it decided that a refused grep thread degrades the
search and warns once, without changing the exit status.

## The proposed primitive

A std-only leaf crate. Nothing in it knows what a task is; nothing in it
schedules. It replaces the layer every module rewrote and stops short of any
queue.

```text
// crate ferret-threads: std (plus rustix for the descriptor table)

/// Poison-tolerant: a worker holds no pool lock across user code.
pub fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T>;
pub fn wait<'a, T>(c: &Condvar, g: MutexGuard<'a, T>)
    -> MutexGuard<'a, T>;

/// Runs `f` when dropped; `on_panic` runs it only while unwinding.
pub fn on_drop(f: impl FnOnce()) -> impl Drop;
pub fn on_panic(f: impl FnOnce()) -> impl Drop;

/// Starts a named scoped thread. A refusal is an `Err`, never a panic:
/// real (EAGAIN), from FERRET_TEST_REFUSE_THREADS in debug builds, or
/// from a thread-local test hook. Reserves the descriptor table on
/// the first call.
pub fn spawn<'s, R: Send + 's>(
    scope: &'s Scope<'s, '_>, name: &'static str, i: usize,
    f: impl FnOnce() -> R + Send + 's,
) -> io::Result<ScopedJoinHandle<'s, R>>;

/// Starts `work(i)` for i in 0..n, stopping at the first refusal.
pub fn spawn_up_to<'s, R: Send + 's, F: FnOnce() -> R + Send + 's>(
    scope: &'s Scope<'s, '_>, name: &'static str, n: usize,
    work: impl FnMut(usize) -> F,
) -> Started<'s, R>;
pub struct Started<'s, R> {
    pub handles: Vec<ScopedJoinHandle<'s, R>>,
    pub refused: Option<io::Error>,
}

/// `f` on a new scoped thread, or run now on this one if refused.
pub fn fork<'s, R: Send + 's>(
    scope: &'s Scope<'s, '_>, name: &'static str,
    f: impl FnOnce() -> R + Send + 's,
) -> Forked<'s, R>;
impl<R> Forked<'_, R> { pub fn join(self) -> R; } // re-raises panics

pub struct Shortfall { pub running: usize, pub asked: usize,
                       pub cause: io::Error }
pub fn reserve_descriptor_table();

/// Moved unchanged from ferret-catalog.
pub fn fan_out<I: Send, T: Send>(items: Vec<I>, threads: usize,
    work: impl Fn(I) -> T + Sync) -> Vec<T>;
pub fn cores() -> usize;

/// Test hook, debug builds: helpers from index `from` are refused on
/// this thread and on threads it starts through `spawn`.
pub fn refusing(from: usize) -> impl Drop;
```

The test hook is the part that is more work than it looks. Today query and
catalog each keep a `#[cfg(test)]` thread-local seam inside the crate that
spawns. `cfg(test)` does not cross a crate boundary, so a shared `spawn` needs a
hook compiled in debug builds and set at run time; the existing tests that
inject a refusal (`fail_spawn_at`, `fail_from`) move onto it.

### Who adopts it, and what each loses

| Adopter                   | Uses                         | Lines |
| ------------------------- | ---------------------------- | ----: |
| CG `completion.rs`        | spawn, guards, Shortfall     |   -25 |
| FS `find/schedule.rs`     | spawn_up_to, on_panic        |   -15 |
| VR `ring.rs`, `verify.rs` | spawn_up_to, guards          |   -25 |
| EX `extract.rs`           | spawn_up_to, guard, lock     |   -10 |
| CW `walk/schedule.rs`     | spawn_up_to, on_panic, lock  |   -10 |
| FO `fan_out.rs`           | moves into the crate         |   -30 |
| `threads.rs`              | moves into the crate         |   -10 |
| `grep/names.rs` stat fan  | fan_out                      |   -15 |
| 4 `ferret-index` forks    | fork                         |     0 |
| per-crate `lock` helpers  | lock                         |   -20 |
| new crate                 | Cargo.toml, lib, DESIGN line |   +25 |
| **net**                   |                              |  -135 |

EX and CW lose few lines because they gain the refusal fallback they lack: EX
must run inline when no reader starts, CW must go on with fewer workers. The
four index forks lose nothing; they stop panicking.

Optional, after the above: **NP onto `lane_groups`**. `lane_groups` already does
what NP's plumbing does (a walk thread, a bounded hand-off to the caller, a stop
on a failed send) and adds held batching and the input budget. NP would lose
about 30 lines more. It needs the ordering fix below first, because NP promises
that a worker's diagnostic follows the names it listed before it, and
`Lane::hand` can break that.

## Adoption order and benchmarks

One step per commit, gates green and the extended gate run after each step that
touches a scheduler crate. One benchmark at a time on the machine.

1. **Create the crate with `lock`, `wait`, `on_drop`, `on_panic`; adopt in query
   (CG, FS, VR), then crawl, index, catalog.** No scheduling change, so no
   benchmark is owed. Check: the guards still run in the same order relative to
   scope join (CG's halt must precede the join; FS's quit is stored under the
   queue lock, and must stay so).
2. **Move `spawn_named`, `Shortfall`, the descriptor reservation and the refusal
   seam; adopt in CG, FS, VR.** Hold: `grep -l fn ~/w` at 16 and 32 workers, 83
   and 127 ms; `--files` on the cargo registry at default threads, 17.8 ms.
   These catch a lost descriptor reservation, which the gates cannot: dropping
   it costs 20 to 49 ms and changes no output.
3. **Move `fan_out`; adopt in catalog and the `--sort modified` stat fan.**
   Hold: the [SCAN.md](https://github.com/dbalmain/super-ferret-archive/blob/main/docs/SCAN.md) end-to-end warm figure for a one-shot search (139-151 ms ci
   at `111d2bc`), which includes catalog setup on threads.
4. **Refusal handling in CW, EX and the index forks.** This is a behaviour
   change (see the brief below). Hold: `$HOME` warm crawl at 16 workers, 0.097 s
   (D24); a fresh index of the 48k-file tree, 3.2 s, and
   `ferret-bench steady-content-follow`. Add a test per site that injects a
   refusal and checks the result equals the serial one.
5. **Optional: fix the `Lane::hand` ordering race, then move NP onto
   `lane_groups`.** Hold all four D130 rows on the cargo registry: 77.8 ms at 1
   thread, 20.1 at 8, 25.5 at 32, 17.8 at default; and a tty `--files` listing
   must still show each name promptly (`flush_each`).

**Riskiest adoption: step 5.** It changes the hand-off on a path whose number
was bought separately (D130), it is the only step that changes what a worker's
output may overtake, and its gain is about 30 lines. Skip it unless the ordering
fix is wanted for its own sake. Of the steps that must happen, step 2 is the
riskiest, because its one failure mode is a silent slowdown with green gates.

## What stays, and why

Considered and rejected merges, with the difference that makes each one
essential.

- **CG feed into anything else.** Runs with half-tail stealing keep a
  directory's files on one worker for the checked-path rule (D21): 514k
  directory opens at 32 threads against 84k at 1 (D106). Batched producer wakes
  cut switches 374k to 103k (D107). Neither has a meaning for a ring or a
  lending walk.
- **FS and CW, one walk scheduler.** FS's suspension is essential: a lender
  waits for its borrowers before finishing a level, which find needs for
  post-order actions and for publishing before a borrower runs. CW has no such
  constraint and instead caps open descriptors in queued jobs at 128. Moving FS
  into the shared crate would let CW use it, replacing 151 lines with a `Split`
  and a `Visitor` of about 80, but CW is the leanest scheduler here and its D24
  numbers would need re-measuring on cold and warm trees. Not worth 70 lines.
- **VR and EX, one ordered pool.** Both deliver results in claim order under a
  bound, and EX could in principle become a client of a generic ring. But VR
  bounds finished batches and streams partial batches to keep futex calls per
  query in the hundreds; EX bounds result bytes (keys reach four times a
  document's size) and claims from an iterator, one document at a time. A shared
  ring would need both bounds and both claim shapes in the hot path of
  `ferret search`. If tried, VR must hold the [SCAN.md](https://github.com/dbalmain/super-ferret-archive/blob/main/docs/SCAN.md) figures and EX the 3.2 s
  fresh index; I would not try it.
- **FO and VR or EX.** FO's caller works and nothing is bounded, because setup
  tasks are few and large. It moves into the crate as it is.
- **The two byte budgets.** `budget.rs` bounds input bytes in flight; EX's
  `HELD` bounds results awaiting the writer. Different quantities, different
  waiters.

## Open decisions

These belong in DECISIONS.md as briefs; this survey may not edit it.

### Where does shared thread code live?

The four crates involved (`ferret-query`, `ferret-crawl`, `ferret-index`,
`ferret-catalog`) have no common dependency.

| Option              | Costs                     | Buys                       |
| ------------------- | ------------------------- | -------------------------- |
| A. New std-only     | +25 lines, a DESIGN line, | Every adoption above,      |
| leaf crate          | an edge from each library | about -135 net; one place  |
| `ferret-threads`    | crate                     | for refusal policy         |
| B. Share inside     | Crawl and index keep      | About -40 (query guards    |
| `ferret-query` only | their own copies, fixed   | and spawn only); no graph  |
|                     | locally                   | change                     |
| C. Put it in        | Threads are not catalog   | Crawl and query share it;  |
| `ferret-catalog`    | business; index left out  | about -100                 |

Recommendation: A. The fact that would change it: Dave counting a crate as a
cost in itself, against the goal of a smaller codebase; then B.

### What should a refused thread do in the crawl and the index?

Today `scope.spawn` panics on refusal in the crawl's walk and in every
`ferret-index` fork. Query and catalog degrade; grep also warns (D108 B).

| Option               | Costs                       | Buys                    |
| -------------------- | --------------------------- | ----------------------- |
| A. Degrade silently  | A slow crawl under a thread | Same result as serial;  |
|                      | limit has no visible cause  | matches catalog, verify |
| B. Degrade, log once | A daemon log line per run;  | Visible cause, as D108  |
|                      | a latch per pass            | B gives grep            |
| C. Keep the panic    | A crawl or index pass dies  | No code                 |
|                      | under `RLIMIT_NPROC`        |                         |

Recommendation: B, through `Shortfall`, which every adopter then returns. The
fact that would change it: the daemon log not being read by anyone; then A.

## Things that looked like bugs

Noticed while reading; none was run or reproduced.

1. **Spawn refusal panics in the crawl and the index.**
   `ferret-crawl/src/walk.rs:265` and `:270`, `ferret-index/src/extract.rs:193`,
   `store/follow.rs:47`, `store.rs:631`, `store/merging.rs:115`,
   `segment/invert.rs:229` all use `scope.spawn`, which panics when the system
   refuses a thread. `extract.rs`'s `Stop` guard comment names "a failed spawn",
   so the readers do get released, but the writer then panics instead of
   carrying on with fewer readers.
2. **`Lane::hand` can publish a worker's later group before its earlier batch**
   (`ferret-query/src/completion.rs:606-616`). When a group crosses the held
   limit, `Held::add` takes the old batch and holds the new group, and the slot
   lock is released before the old batch is sent. In that window `collect`
   (`:660-664`) can find the channel empty, sweep the slot and publish the new
   group first. Harmless under D92 B for grep's file groups; wrong for any
   consumer that needs per-worker order, which is why it blocks step 5.
3. **`grep --files` never reports a refused thread** (D108 B).
   `ferret/src/grep/names/parallel.rs:117` passes `on_refused: None`, and a
   refused walk thread falls back to the serial listing silently
   (`grep/names.rs:351`). Content grep warns in both cases. Possibly intended,
   since D130 came after D108; worth a line in D130 either way.
4. **CG's no-producer fallback ignores the gate** (`completion.rs:550`). It
   passes `requested`, not the combined `stopped`, so if a started worker
   panicked before the producer was refused, the caller searches every operand
   alone before the scope re-raises the panic. Wasted work, not wrong output.
5. **Minor: FO keeps claiming after a helper panics**
   (`ferret-catalog/src/fan_out.rs:128-136`). The caller runs every remaining
   item before the scope re-raises. Same shape as 4.
