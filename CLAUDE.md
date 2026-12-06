# Super Ferret — working guide

Linux desktop search in Rust. Read [docs/DESIGN.md](docs/DESIGN.md) for the
shape and [docs/ROADMAP.md](docs/ROADMAP.md) for where work stands; decisions,
with their reasons, are in [docs/DECISIONS.md](docs/DECISIONS.md).

## Gates

All green with zero warnings before a change is done:

```sh
nix run .#fmt        # cargo fmt --all with the pinned nightly rustfmt
nix develop --command cargo clippy --workspace --all-targets -- -D warnings
nix develop --command cargo test --workspace
nix develop --command cargo doc --workspace --no-deps --document-private-items
```

Optional extended gate, after risky index, query, protocol, crawl or watcher
slices and before handing them off:

```sh
nix develop --command python3 tests/extended.py
```

The runner builds in release, requires the nine named correctness and GNU
differential tests to be collected, then runs and times each. The checked
verification and steady-follow measurements are `ferret-bench verify-100k`
and `ferret-bench steady-content-follow`; fault-pass timing stays an ignored
crawl test because it calls private `content_faults`, and the runner excludes
it by name. Measured on 2026-11-07 on the Ryzen 9 9955HX: **10 passed in
145.194 s** of serial test wall time; release compilation is additional.
Since the D148 timezone sweep (2026-11-18) the GNU differential alone takes
about 215 s, and the gate about 335-345 s.
The ordinary gate has 10 ignored tests.

The dev shell supplies the pinned GNU findutils 4.11.0 differential oracle via
`FERRET_GNU_FIND`. Missing or different oracle versions fail the tests.
Python (`FERRET_PYTHON`) drives grep's real-pty differential tests using its
standard-library `os.openpty`; it is test tooling only.

Every environment variable and debug seam, and who may rely on it, is listed
in [docs/ENV.md](docs/ENV.md); add a row when you add one.

Formatting needs nightly rustfmt because `rustfmt.toml` wraps comments; the
flake pins it, and the build stays on stable. Plain `cargo fmt` with stable
rustfmt warns about the unstable options and leaves comments unwrapped. Add
`-- --check` to verify without writing.

Comment wrapping reflows any paragraph with an over-long line, joining its
lines. Put a diagram, table or other hand-laid-out text in a comment inside a
` ```text ` fence, which rustfmt leaves alone; indented lines are also left
alone. Review formatting diffs to comments like any other change.

Style: `~/style-guide/rust.md` and `~/style-guide/common.md`
(github.com/dbalmain/style-guide).

## Where things go

| Change                                                 | Crate                           |
| ------------------------------------------------------ | ------------------------------- |
| ignore rules, size cap, binary check                   | `ferret-policy`                 |
| walking roots, change detection, hashing               | `ferret-crawl`                  |
| names, inodes, documents, name search, storage         | `ferret-catalog`                |
| what a token is                                        | `ferret-text`                   |
| a new index structure                                  | `ferret-index`                  |
| matching a candidate's bytes                           | `ferret-verify`                 |
| GNU regex dialects for `-regex`; the only `regex` user | `ferret-verify`, `src/dialect*` |
| query syntax, planning, result rows                    | `ferret-query`                  |
| `find`: parser, evaluator, walk, actions               | `ferret-query`, `src/find/`     |
| CLI flags, output, config, query log                   | `ferret`                        |
| `find`'s CLI host                                      | `ferret`, `src/find.rs`         |

The crate graph is enforced: `crates/ferret/tests/layering.rs` fails if any
crate's `[dependencies]` differ from the graph in DESIGN.md § Crates. To add a
dependency, change the design line in the same commit — and if the new edge
points somewhere the design says a crate "knows nothing about", stop and raise
it instead.

## Rules

- `unsafe` is denied workspace-wide. Where a measurement justifies it (D11),
  allow it on the item with a comment saying why.
- Compiler-steering code — an `#[inline(always)]`/`#[inline(never)]` chosen for
  speed, an `asm!` hint, a `target_feature`-gated SIMD arm — goes in the crate's
  toolchain ledger, with the bench row and number that justified it. The first
  such item creates the ledger, copying intpack's pattern (`build.rs` records
  rustc; `src/toolchain.rs` fails a test when it moves). SIMD arms compile for
  tests on any x86_64 and run under runtime detection.
- Open questions for Dave go into DECISIONS.md as briefs: question, named
  options, tradeoff per option, recommendation, and the fact that would change
  it. He answers inline with `> Dave:` comments.
- Offloaded agents: never `git push`; never edit `Cargo.toml` or `Cargo.lock`
  unless the brief says to; one benchmark run at a time on the machine.
