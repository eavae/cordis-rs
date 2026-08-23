# Entry-tree benchmarks

End-to-end benchmarks of the loader entry-tree (create / move / remove +
settle), comparing the Rust port against the JS reference
(`@cordisjs/plugin-loader`).

## Workloads

| workload | description |
| --- | --- |
| `serial_create` | issue N creates sequentially, settle once |
| `parallel_create` | W workers issue N creates concurrently, settle once |
| `mixed` | pre-create G groups; W workers each create / move / remove their own entries, settle once |
| `same_entry_contention` | W workers move one shared entry between groups concurrently |

All workloads measure **end-to-end wall time**: from issuing the first
operation until the tree settles (`await_tree` / `tree.await()`). The
median of `rounds` runs is reported, after one warm-up round per workload.
Both sides register a no-op plugin and keep logs and write-back disabled.

## Running

```sh
# Rust + JS, with a side-by-side table (JS deps must be installed first)
scripts/bench.sh [workers] [size] [rounds]

# Rust alone
cargo run -p cordis-loader --release --example tree_bench -- 4 1000 5

# JS alone (the script lives in this repo; run it with the JS checkout's
# toolchain, after `yarn install`)
cd "$JS_CORDIS_ROOT" && yarn tsx /path/to/cordis-rs/bench/tree-bench.mts 4 1000 5
```

The JS checkout defaults to `$HOME/codespace/cordis` and can be overridden
with `JS_CORDIS_ROOT`.

## JS benchmark source

The JS workload is vendored at [`tree-bench.mts`](tree-bench.mts) so both
sides can be reviewed side by side. It mirrors upstream
`cordis/bench/tree-bench.ts` (commit `8cc9e33`); only the imports are
changed — the upstream packages are resolved from `JS_CORDIS_ROOT` instead
of the checkout-relative layout. The benchmark body is otherwise identical.

## Counting

`serial_create`, `parallel_create` and `same_entry_contention` always issue
exactly `size` operations: when `size` is not divisible by `workers`, the
remainder is spread one extra op per worker. In `mixed` every worker issues
at least one create, so the total creates are `workers * max(1, floor(size /
workers))`; the reported op count includes the creates, moves and removes
issued by the workers (the pre-created groups are excluded).

## Reading the results

The two runtimes are fundamentally different shapes, so a single ratio is
not the whole story:

- **Threading.** Rust runs on a multi-threaded tokio runtime (W workers);
  JS runs on one event loop. `parallel_create` on the Rust side shows how
  the tree scales with W; on the JS side it only measures interleaving.
- **Create semantics.** JS `create()` resolves after the entry's fiber is
  *registered* (it does not wait for pending injects or the apply to
  settle); the Rust `create()` is now async and mirrors that: it commits the
  entry and registers the fiber before resolving, while full settle is
  tracked by `await_tree`. The end-to-end measurement keeps both
  comparable, but per-call latency is not directly comparable.
- **Moves.** The Rust `move_entry` re-resolves the full entry path inside
  the CAS and re-parents the context chain on every move; JS `update()`
  resolves the entry once and splices options. This makes the Rust move
  heavier per op, which the `mixed` workload shows.
- **Same-entry contention.** Both sides move the entry by its stable short
  id: the Rust `move_entry`/`remove` resolve by short id (mirroring the JS
  flat store) and return `Result` instead of panicking when the entry or the
  target group is gone, so a relocation racing another worker's move is
  either applied or reported as an error, never a panic. The Rust benchmark
  records any error returned by a contended move and fails the run if one
  occurs, so a regression in the fallible path is caught instead of silently
  swallowed. The throughput number counts attempted moves on both sides.

Always build Rust in `--release` mode and run on a quiet machine; use the
same `workers`/`size`/`rounds` arguments on both sides.

## Results and chart

Snapshot runs are kept in [`results/`](results) together with the measured
machine environment (`2026-08-23-*.txt`). The README chart is rendered from
the default-parameter snapshot:

```sh
scripts/bench_chart.py bench/results/2026-08-23-4-1000-7.txt -o docs/figures/bench.png
```

The snapshot also includes a 5000-ops run (and a JS-only rerun) used for
the scale note in the README.
