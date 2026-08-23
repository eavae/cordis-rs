# Design differences from upstream Cordis

中文:[design_cn.md](design_cn.md) · English (this file)

These are the architectural points where this Rust port deliberately diverges
from the JS original. Details and rationale live in the module-level docs of
each crate and in [abi.md](abi.md).

## Plugin loading: in-process modules ↔ cdylib + C ABI

Upstream plugins are JS modules sharing the host process and heap, passing arbitrary objects freely. Here plugins compile to cdylibs; the host loads them via `libloading` and validates every exported symbol. A plugin only sees an opaque handle plus a host function-pointer table; every value crossing the boundary is a JSON string, and **allocations never cross**. Before calling into a plugin, the host binds a session from the handle to the current fiber's Context, so one `.so` instance can serve many fibers without cross-talk. The cost: non-JSON object services cannot cross the boundary — a `.so` declares them in its `inject` metadata and the host resolves them.

## Concurrency: Node event loop ↔ multi-threaded tokio runtime

Upstream drives everything on a single event loop. This port runs on a multi-threaded tokio runtime: core data structures are `Send + Sync` (`Arc` + `parking_lot`), and lifecycle/async work is dispatched with `tokio::spawn` so it can run on worker threads. The loader's `.so` session registry is `thread_local`, so vtable calls from other threads fail silently instead of panicking. Plugins must not bring their own runtime; async work goes through the host's spawn so it is driven by the host.

## Context passing: `this` closures / Proxy ↔ explicit parameters

Upstream service methods reach the root context through `this` closures, and service access goes through the dynamic `ctx[name]` proxy. The port makes everything explicit: service methods receive a shadow context that distinguishes the service's own scope from the caller's scope, and typed accessors replace the proxy; dynamic string-based access remains available.

## Memory and lifetimes: GC ↔ ownership

The original relies on the GC for cycles; the port manages ownership by hand — the service store holds only weak references to avoid reference cycles, and the host keeps a liveness registry of plugin handles, checking it before invoking deferred callbacks (listeners / disposers) so freed plugin code is never called.

## Effects and error model

The four JS effect return shapes are modeled as an `Effect` enum; internal errors use `Result`, degrading to C conventions across the ABI (`0` / null mean failure, with host-side logging).

## HMR: module-cache clearing ↔ atomic handle swap + rollback

The original clears the Node module cache and re-imports; the port registers the new artifact, re-applies each affected entry, and rolls back to the old artifact on failure. The dependency graph comes from the `.so`'s declarative `deps` metadata instead of source analysis. macOS dyld never unloads images with TLS (tokio pulls in TLS), so reload artifacts are named by content hash to keep `dlopen` from returning the stale image.

## Crate layout mirrors the npm packages

`cordis` is a facade crate (mirroring the npm `cordis` package); `cordis-loader` stands alone (mirroring `@cordisjs/plugin-loader`); `cordis-plugin-group` is just an alias crate for the loader's built-in group plugin — matching upstream, where that package is only a re-export.
