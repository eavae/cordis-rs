#!/usr/bin/env python3
"""Render the cordis-rs vs cordis (JS) benchmark chart.

Reads a `scripts/bench.sh` output file: the two sides print ``key=value``
lines (``<workload>_ms=... <workload>_ops=... <workload>_ops_s=...``)
separated by ``== rust ...`` / ``== js ...`` section headers.  The script
plots the median end-to-end wall time per workload on a log scale, with
the JS/Rust ratio annotated, and writes a PNG.

Usage:
  scripts/bench_chart.py bench/results/2026-08-23-4-1000-7.txt \
      -o docs/figures/bench.png
"""

import argparse
import re

import matplotlib

matplotlib.use("Agg")
import matplotlib.pyplot as plt

WORKLOADS = [
    "serial_create",
    "parallel_create",
    "mixed",
    "same_entry_contention",
]

LABELS = {
    "serial_create": "serial create\n(sequential plugin load)",
    "parallel_create": "parallel create\n(concurrent plugin load)",
    "mixed": "mixed add / move / remove\n(dynamic plugin management)",
    "same_entry_contention": "shared-entry contention\n(concurrent reconfiguration)",
}

RUST_COLOR = "#c2410c"
JS_COLOR = "#64748b"
BAR_BASE_MS = 0.8


def parse(path: str) -> tuple[dict[str, float], dict[str, float]]:
    """Return ({workload: ms}, {workload: ms}) for rust and js sections."""
    rust: dict[str, float] = {}
    js: dict[str, float] = {}
    section = None
    with open(path, encoding="utf-8") as f:
        for line in f:
            if line.startswith("== rust"):
                section = "rust"
                continue
            if line.startswith("== js"):
                section = "js"
                continue
            if section is None:
                continue
            for match in re.finditer(r"(\w+)_ms=([0-9.]+)", line):
                name, ms = match.group(1), float(match.group(2))
                (rust if section == "rust" else js)[name] = ms
    if not rust or not js:
        raise SystemExit(
            f"error: expected both '== rust' and '== js' sections with "
            f"<workload>_ms=... lines in {path}"
        )
    return rust, js


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("input", help="bench.sh output file")
    parser.add_argument("-o", "--output", default="docs/figures/bench.png")
    parser.add_argument("--dpi", type=int, default=200)
    args = parser.parse_args()

    rust, js = parse(args.input)
    workloads = [w for w in WORKLOADS if w in rust and w in js]
    missing = [w for w in WORKLOADS if w not in workloads]
    if missing:
        print(f"warning: skipping workloads missing from input: {missing}")

    fig, ax = plt.subplots(figsize=(9.2, 4.4))
    bar_height = 0.36
    global_max = max(max(rust.values()), max(js.values()))
    n = len(workloads)

    for i, workload in enumerate(workloads):
        y = n - 1 - i  # first workload on top
        rust_ms = rust[workload]
        js_ms = js[workload]
        ratio = js_ms / rust_ms

        ax.barh(
            y + bar_height / 2,
            rust_ms - BAR_BASE_MS,
            left=BAR_BASE_MS,
            height=bar_height,
            color=RUST_COLOR,
            label="cordis-rs (Rust)" if i == 0 else None,
        )
        ax.barh(
            y - bar_height / 2,
            js_ms - BAR_BASE_MS,
            left=BAR_BASE_MS,
            height=bar_height,
            color=JS_COLOR,
            label="cordis (JS)" if i == 0 else None,
        )
        # Concrete times live inside each bar (visually centered on the
        # log axis); the speedup ratio hangs just right of the rust bar.
        ax.text(
            (BAR_BASE_MS * rust_ms) ** 0.5,
            y + bar_height / 2,
            f"{rust_ms:.2f} ms",
            ha="center",
            va="center",
            fontsize=8.5,
            color="#ffffff",
            fontweight="bold",
        )
        ax.text(
            (BAR_BASE_MS * js_ms) ** 0.5,
            y - bar_height / 2,
            f"{js_ms:.2f} ms",
            ha="center",
            va="center",
            fontsize=8.5,
            color="#ffffff",
            fontweight="bold",
        )
        ax.text(
            rust_ms * 1.08,
            y + bar_height / 2,
            f"{ratio:.1f}\u00d7",
            ha="left",
            va="center",
            fontsize=10.5,
            color="#334155",
            fontweight="bold",
        )

    ax.set_yticks(range(n))
    ax.set_yticklabels(
        [LABELS[w] for w in reversed(workloads)], fontsize=10, va="center"
    )
    ax.set_ylim(-0.5, n + 0.75)  # headroom above the top row for the legend
    ax.set_xscale("log")
    ax.set_xlim(BAR_BASE_MS, global_max * 1.12)
    ax.set_xlabel(
        "median end-to-end wall time (ms, log scale, lower is better)"
    )
    ax.legend(loc="upper right", frameon=False)
    ax.grid(axis="x", color="#e2e8f0", linewidth=0.8)
    ax.spines[["top", "right", "left"]].set_visible(False)

    fig.tight_layout()
    fig.savefig(args.output, dpi=args.dpi)
    print(f"wrote {args.output}")


if __name__ == "__main__":
    main()
