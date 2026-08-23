#!/usr/bin/env bash
# Runs the entry-tree benchmarks on both implementations and prints a
# side-by-side table.
#
# Usage: scripts/bench.sh [workers] [size] [rounds]
#   workers  worker tasks per benchmark (default 4)
#   size     per-workload op budget (default 1000)
#   rounds   measured rounds, median is reported (default 5)
#
# The JS checkout location can be overridden with $JS_CORDIS_ROOT; its
# dependencies must already be installed (see bench/README.md).
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
js_root="${JS_CORDIS_ROOT:-$HOME/codespace/cordis}"

workers="${1:-4}"
size="${2:-1000}"
rounds="${3:-5}"

rust_out="$(mktemp)"
js_out="$(mktemp)"
trap 'rm -f "$rust_out" "$js_out"' EXIT

echo "== rust (crates/cordis-loader/examples/tree_bench.rs) =="
(cd "$root" && cargo run -p cordis-loader --release --example tree_bench -- "$workers" "$size" "$rounds") > "$rust_out"
cat "$rust_out"

echo
echo "== js (bench/tree-bench.mts run against the JS checkout) =="
(cd "$js_root" && JS_CORDIS_ROOT="$js_root" yarn tsx "$root/bench/tree-bench.mts" "$workers" "$size" "$rounds") > "$js_out"
cat "$js_out"

echo
printf '%-24s %10s %12s | %10s %12s | %7s\n' workload rust_ms rust_ops_s js_ms js_ops_s ratio
printf '%s\n' '------------------------------------------------------------------'
missing=""
for metric in serial_create parallel_create mixed same_entry_contention; do
    grep -q "${metric}_ms=" "$rust_out" || missing="$missing rust/$metric"
    grep -q "${metric}_ms=" "$js_out" || missing="$missing js/$metric"
done
if [ -n "$missing" ]; then
    echo "error: missing benchmark metrics:$missing (did one side fail?)" >&2
    exit 1
fi
for metric in serial_create parallel_create mixed same_entry_contention; do
    rust_ms="$(grep -o "${metric}_ms=[0-9.]*" "$rust_out" | head -1 | cut -d= -f2)"
    rust_ops="$(grep -o "${metric}_ops_s=[0-9.]*" "$rust_out" | head -1 | cut -d= -f2)"
    js_ms="$(grep -o "${metric}_ms=[0-9.]*" "$js_out" | head -1 | cut -d= -f2)"
    js_ops="$(grep -o "${metric}_ops_s=[0-9.]*" "$js_out" | head -1 | cut -d= -f2)"
    ratio="$(awk -v r="$rust_ms" -v j="$js_ms" 'BEGIN { if (r + 0 == 0) { print "n/a"; exit 0 } printf "%.2fx", j / r }')"
    printf '%-24s %10.2f %12.0f | %10.2f %12.0f | %7s\n' \
        "$metric" "$rust_ms" "$rust_ops" "$js_ms" "$js_ops" "$ratio"
done
