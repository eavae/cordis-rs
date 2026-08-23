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

# JS alone (inside the JS checkout, after `yarn install`)
yarn tsx bench/tree-bench.ts 4 1000 5
```

The JS checkout defaults to `$HOME/codespace/cordis` and can be overridden
with `JS_CORDIS_ROOT`.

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
- **Same-entry contention.** Rust re-resolves the path by id, so a move can
  panic when another worker relocates the entry between the id read and the
  commit; those panics are caught, counted, and printed as
  `stale_path_panics`. JS resolves the entry object once and never hits
  this. The throughput number counts attempted moves on both sides.

Always build Rust in `--release` mode and run on a quiet machine; use the
same `workers`/`size`/`rounds` arguments on both sides.
