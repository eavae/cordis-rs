# Cordis (Rust Edition)

中文:[README_cn.md](README_cn.md) · English (this file)

An **unofficial Rust implementation** of [Cordis](https://github.com/cordisjs/cordis) — a framework for plugin-based applications.

A cordis application consists of a host program and a set of plugins compiled as dynamic libraries. The host reads a YAML config, loads the plugins, resolves the services each plugin depends on, and manages their startup, reload, and unload.

> This is a from-scratch port. It is not affiliated with or endorsed by the
> official Cordis project. Both upstream and this port are under active
> development; the API is not yet stable and may change without notice.

## Features

- Plugins compile to `.so` / `.dylib` dynamic libraries. The host validates the ABI version and exported symbols on load, and can reload a plugin without restarting the application.
- Plugins declare dependencies in `inject` metadata. A plugin starts only after the services it requires are active.
- Each plugin instance (fiber) has a managed lifecycle. On unload, registered cleanup callbacks (disposers) run in reverse registration order.
- Plugins form a tree of contexts. Services and events are scoped to subtrees rather than global.
- The workspace includes timer, console logger, config-include, group, and HMR plugins.

## How it works

Each plugin instance lives as a *fiber* with a well-defined lifecycle:

[![Plugin lifecycle state machine](docs/figures/lifecycle.png)](docs/figures/lifecycle.html)

Applications are composed as a tree of contexts. Plugins provide services, and consumers declare what they inject:

[![Context tree: how plugins compose](docs/figures/tree.png)](docs/figures/tree.html)

(Each diagram links to an interactive version with links into the source.)

## Quick start

> This project is not published to crates.io yet; everything below works from
> a source checkout (Rust 1.97+ required).

### 1. Scaffold

```bash
cargo build -p cordis-cli
target/debug/cordis-cli create my-app
cd my-app
```

The generated project is a cargo workspace: `app/` (the host, calling `cordis_cli::run`), `plugins/hello/` (an example plugin), and `cordis.yml` (the entry config).

### 2. Build and place the plugin

```bash
cargo build
cp target/debug/libcordis_hello.dylib plugins/   # macOS; use .so on Linux
```

### 3. Configure and run

`cordis.yml` is a list of entries:

```yaml
- id: 'hello'
  name: cordis-hello      # the `name` from the plugin's plugin_meta
  config:
    greeting: hi          # JSON config passed to the plugin
```

```bash
../target/debug/cordis-cli                 # reads ./cordis.yml, scans ./plugins
# or: cordis-cli -c app.yml --plugins-dir ./plugins
# Ctrl-C (SIGINT/SIGTERM) shuts down gracefully
```

### 4. Writing a plugin

A plugin is a cdylib that speaks the plugin ABI. The `cordis_plugin!` macro generates all entry points; the plugin itself provides a config type and an `apply` function:

```rust
use cordis_sdk::{ContextBridge, cordis_plugin};
use serde::Deserialize;

#[derive(Deserialize)]
struct Config {
    greeting: String,
}

fn apply(bridge: &ContextBridge, config: &Config) -> Result<(), String> {
    bridge.log(&format!("{} from my plugin", config.greeting));
    Ok(())
}

cordis_plugin! {
    meta: c"{\"name\":\"my-plugin\",\"version\":\"0.1.0\",\"inject\":[],\"provide\":[]}",
    config: Config,
    apply: apply,
}
```

Through the `ContextBridge` a plugin can provide and consume services, listen to and emit events, register disposers, log, and spawn async work on the host runtime. See [docs/abi.md](docs/abi.md) for the full protocol and the `cordis-sdk` crate docs for the authoring API. There is also an **in-process plugin** form (linked as a library, no ABI) for first-party plugins shipped with the app — see [crates/cordis-sdk/examples/hello.rs](crates/cordis-sdk/examples/hello.rs).

## Command-line usage

```text
cordis-cli                                  # reads ./cordis.yml, scans ./plugins
cordis-cli -c app.yml --plugins-dir ./plugins
cordis-cli create my-app                    # scaffold a new project (--force overwrites)
```

SIGINT / SIGTERM (Ctrl-C) trigger a graceful shutdown: entries are unloaded and their disposers run to completion.

## Configuration

The config file (yaml or json) is a list of entries. Each entry accepts these fields:

| Field | Meaning |
| --- | --- |
| `id` | Stable entry id; immutable after creation. |
| `name` | Plugin name, matching the `name` in the plugin's `plugin_meta`. |
| `config` | Plugin config, validated and passed to `apply`. Values may use `!expr` config expressions. |
| `group` | Marks the entry as a group; nested entries form a subtree. |
| `disabled` | Disables the entry without removing it. |
| `inject` | Overrides the plugin's declared inject dependencies. |
| `isolate` | Per-service isolate scopes: `true` for a local realm, or a shared label. |
| `intercept` | Per-service intercept overrides. |

Unknown fields are preserved verbatim and written back when the config is updated at runtime.

## Version alignment

The API surface and system design of this port follow upstream **`cordis` 4.0.0-rc.8** (the JS/TS package, `packages/core` in the upstream repo). Every crate in this workspace shares a single version that is **kept identical to the upstream core package** — when upstream releases a new version, this repo adapts and then bumps to the same number.

| Upstream package (npm) | Upstream version | Crate in this repo |
| --- | --- | --- |
| `cordis` | 4.0.0-rc.8 | `cordis` / `cordis-core` |
| `@cordisjs/plugin-loader` | 1.0.0-rc.5 | `cordis-loader` |
| `@cordisjs/plugin-group` | 1.0.0 | `cordis-plugin-group` |
| `@cordisjs/plugin-include` | 1.0.4 | `cordis-plugin-include` |
| `@cordisjs/plugin-hmr` | 1.0.15 | `cordis-plugin-hmr` |
| `@cordisjs/plugin-timer` | 1.1.2 | `cordis-plugin-timer` |
| `@cordisjs/plugin-logger-console` | 1.0.0 | `cordis-plugin-logger-console` |
| `@cordisjs/utils` | 1.0.0 | `cordis-utils` |
| `create-cordis` | 0.3.0 | `cordis-cli create` (local template) |

Independent of the crate version there is a **plugin ABI version**: `PLUGIN_API_VERSION = 5`. The host checks it for strict equality when loading a `.so` plugin and rejects mismatches. See [docs/abi.md](docs/abi.md) ([中文](docs/abi_cn.md)).

## Benchmark

An end-to-end comparison with the JS reference implementation
(`@cordisjs/plugin-loader`), measuring the loader's entry-tree operations —
the work that dominates plugin startup, dynamic plugin management and
shutdown:

[![Entry-tree benchmark: cordis-rs vs cordis (JS)](docs/figures/bench.png)](bench/README.md)

Median end-to-end wall time (lower is better), 4 workers / 1000 ops / 7 rounds:

| workload | real-world analogue | ops | rust ms | rust ops/s | js ms | js ops/s | JS/Rust |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| `serial_create` | loading plugins sequentially at startup | 1000 | 11.69 | 85 532 | 145.35 | 6 880 | 12.4× |
| `parallel_create` | starting independent plugin groups concurrently | 1000 | 10.44 | 95 759 | 135.12 | 7 401 | 12.9× |
| `mixed` | dynamic add / move / remove while running | 3248 | 45.46 | 71 444 | 186.87 | 17 381 | 4.1× |
| `same_entry_contention` | concurrent updates of one shared entry | 1000 | 2.65 | 377 519 | 19.48 | 51 330 | 7.4× |

Both sides run identical workloads and report the median of `rounds` runs
after one warm-up, measuring end-to-end wall time from the first issued
operation until the tree settles. Rust runs in `--release` on a
multi-threaded tokio runtime with 4 worker threads; JS runs on Node's
single event loop.

**Environment:** macOS 26.6, Apple M4 (10 cores, 16 GB RAM), 2026-08-23.
Rust 1.97.1 @ `1235d93` · Node v24.14.0 @ `8cc9e33` (upstream). Raw output
is kept in [`bench/results/`](bench/results); regenerate the chart with
`scripts/bench_chart.py`.

Read the numbers fairly:

- **Threading.** Rust uses 4 tokio workers; JS has one event loop, so
  `parallel_create` measures scaling on Rust but only interleaving on JS.
- **Settle semantics.** Both sides wait for the tree to settle after the
  last operation; per-call latency is not compared directly.
- **Move semantics.** Rust re-resolves the entry path inside the CAS and
  rebuilds the context chain per move, while JS resolves the entry once and
  mutates it — the narrower `mixed` gap (4.1×) reflects this heavier move.
- **Scope.** Both sides register a no-op plugin and disable logs and
  write-back; plugin `apply()` bodies, I/O and ABI serialization are not
  measured.
- **Scale.** At 5000 ops the JS create workloads grow superlinearly
  (~4 s vs ~60 ms on Rust), so the gap widens to roughly 10×–68×; the
  1000-ops numbers above represent typical plugin counts in real
  applications.

Definitions, counting rules and reproducibility live in
[bench/README.md](bench/README.md); both benchmark sources are kept in this
repository ([crates/cordis-loader/examples/tree_bench.rs](crates/cordis-loader/examples/tree_bench.rs)
and [bench/tree-bench.mts](bench/tree-bench.mts)); `scripts/bench.sh` runs
both sides.

## Repository layout

```
crates/
  cordis/                    facade crate: top-level re-exports
  cordis-core/               core runtime: context, fiber, events, registry, logger
  cordis-sdk/                plugin-author SDK: the only crate `.so` plugins need
  cordis-macros/             procedural macros: `#[service]`, `#[inject]`
  cordis-loader/             plugin loader: entry tree, group/include semantics, config loading
  cordis-plugin-group/       group plugin (nested entry trees)
  cordis-plugin-include/     include plugin (yaml/json file-backed subtrees)
  cordis-plugin-hmr/         HMR plugin (file watching, dependency classification, reload)
  cordis-plugin-timer/       timer plugin (timeout/interval/throttle/debounce)
  cordis-plugin-logger-console/  default console logger exporter
  cordis-utils/              shared utilities
  cordis-cli/                command-line launcher (cordis / cordis create)
fixtures/                    example `.so` plugins used by tests
docs/                        ABI protocol & design documentation (Chinese & English)
docs/figures/                architecture diagrams (PNG + interactive HTML)
```

## Development

```bash
./scripts/quality.sh    # fmt + clippy + test + doc — required before committing
```

## References

- ABI protocol: [docs/abi.md](docs/abi.md) · [docs/abi_cn.md](docs/abi_cn.md)
- Design differences from upstream: [docs/design.md](docs/design.md) · [docs/design_cn.md](docs/design_cn.md)
- Plugin-authoring API: `cargo doc -p cordis-sdk --open`
- Working plugin examples: [fixtures/](fixtures)
- Upstream: [cordisjs/cordis](https://github.com/cordisjs/cordis) · paper [_A Programming Paradigm for Spatiotemporal Composability_](https://github.com/cordiverse/paper)

## License

MIT. This is an unofficial port and is not affiliated with the cordisjs organization.
