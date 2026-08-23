# `.so` Plugin ABI Protocol

This document defines the cross-library protocol between the host
(`cordis-loader`) and `.so` plugins (`cordis-sdk`): entry symbols, versioning,
vtable layout, handle lifecycle, allocator discipline and error conventions.

> 中文版见 [docs/abi_cn.md](abi_cn.md) · English version: this file.

## 1. Entry symbols and versioning

Every plugin cdylib must export the following symbols. The host validates each
one at load time and rejects the plugin when a symbol is missing or the ABI
version mismatches:

| Symbol | Signature | Description |
| --- | --- | --- |
| `plugin_api_version` | `fn() -> u32` | The ABI version the plugin implements; must equal the host's `PLUGIN_API_VERSION` |
| `plugin_create` | `fn(*const HostVtable) -> *mut PluginHandle` | Creates a plugin instance; returns null on version mismatch |
| `plugin_dispose` | `fn(*mut PluginHandle)` | Destroys a plugin instance |
| `plugin_meta` | `fn() -> *const c_char` | (optional) Metadata JSON: `name`/`version`/`inject`/`provide`/`deps` |
| `plugin_validate_config` | `fn(*const c_char) -> i32` | (optional) Config validation; 0 = valid, non-zero = rejected |
| `plugin_apply` | `fn(*mut PluginHandle, *const c_char) -> i32` | (optional) Applies a config; runs inside a host session |

Current version: `PLUGIN_API_VERSION = 5`.

- v2: entry protocol + async bridge (`log`/`spawn`).
- v3: the vtable gains five Context bridge entries:
  `provide`/`get`/`on`/`emit`/`effect_disposer`.
- v4: the async bridge moves to `async-ffi` — `spawn` hands the host an
  `FfiFuture<()>` (a `#[repr(C)]` handle with poll/drop function pointers)
  instead of a hand-rolled boxed future with a shared refcounted waker cell.
- v5: the vtable gains two host async services, `sleep` (host timer) and
  `spawn_blocking` (host blocking pool), both `FfiFuture`-based.

### Versioning policy

The current policy is **strict equality**: every ABI change — additive or
breaking — bumps `PLUGIN_API_VERSION`, and both sides reject mismatches
(the host at load time, the plugin in `plugin_create`). This is the
simplest correct choice while the plugin ecosystem is empty. The genuinely
breaking change so far is v4: `spawn`'s signature changed when the async
bridge moved to `async-ffi`, so v3 plugins cannot run on v4+ hosts no matter
how the check is phrased.

The cost of strict equality is that additive changes also reject every older
plugin. v5 is such a case: `sleep`/`spawn_blocking` only add new entries, and
a v4 plugin would have been layout-compatible with a v5 host had the fields
been appended — but v5 inserted them between `spawn` and `provide`, shifting
every later field. That is why the version check cannot simply be relaxed to
a range comparison today.

### Layout discipline (since v5)

`HostVtable` field order is part of the ABI contract. New fields **must** be
appended after `host_version`, and existing fields must never be reordered,
resized or removed. This keeps plugins compiled against older layouts
compatible with newer hosts, so a future additive-capability mechanism (for
example capabilities declared in `plugin_meta`) can load old plugins without
recompilation. v5 is the first version where this discipline applies.

Plugins are normally written with the declarative `cordis_plugin!` macro from
`cordis-sdk`, which generates all six entry symbols from metadata, a config
type and an apply function (see §9). The table above is the protocol those
entry points implement; hand-written plugins must match it exactly.

`deps` declares the host crates/services the plugin links against; the HMR
plugin uses it for dependency classification.

## 2. Host vtable layout

`HostVtable` is a `#[repr(C)]` struct passed by the host at `plugin_create`;
the plugin holds its pointer for the instance's lifetime. All function
pointers are only invoked on the host thread (single-thread discipline, §6).
New fields must be appended at the end of the struct (after `host_version`),
never inserted or reordered (see §1 "Layout discipline").

```rust
pub struct HostVtable {
    pub log: extern "C" fn(message: *const c_char),          // logging
    pub spawn: HostSpawn,                                    // async bridge
    pub sleep: HostSleep,                                    // host timer service
    pub spawn_blocking: HostSpawnBlocking,                   // host blocking pool
    pub provide: HostProvide,                                // register a service
    pub get: HostGet,                                        // read a service
    pub on: HostOn,                                          // register an event listener
    pub emit: HostEmit,                                      // emit an event
    pub effect_disposer: HostEffectDisposer,                 // register a fiber disposer
    pub data: *mut c_void,                                   // host runtime handle
    pub host_version: u32,                                   // host ABI version
}
```

### Context bridge entry semantics

| vtable entry | Signature | Semantics |
| --- | --- | --- |
| `provide` | `fn(handle, name, payload_json) -> i32` | Registers a service on the plugin's current fiber; `payload_json` is a JSON value; 0 = ok, non-zero = failed (duplicate registration / no session) |
| `get` | `fn(handle, name) -> *const c_char` | Reads a service back as a JSON string; null when missing or not serializable |
| `on` | `fn(handle, event, callback) -> *mut c_void` | Registers a listener; returns an opaque host-owned listener handle; removed automatically when the fiber unloads |
| `emit` | `fn(handle, event, payload_json)` | Emits an event; `payload_json` must be a JSON array of arguments |
| `effect_disposer` | `fn(handle, disposer_fn)` | Registers a disposer on the plugin's current fiber; runs in reverse registration order on unload |

Plugins call these entries through the SDK's `ContextBridge`:

```rust
use cordis_sdk::{ContextBridge, HostVtable, PluginHandle};

unsafe extern "C" fn plugin_apply(handle: *mut PluginHandle, config: *const c_char) -> i32 {
    let vtable = /* host vtable saved at plugin_create */;
    // SAFETY: the current call runs inside a host session.
    let bridge = unsafe { ContextBridge::new(vtable, handle) };
    bridge.provide("greeting", "\"hello\"").unwrap();
    let _ = bridge.get("greeting");                    // Some("\"hello\"")
    bridge.on("demo/event", on_demo_event).unwrap();
    bridge.effect_disposer(disposer);
    bridge.emit("demo/event", "[\"hi\"]");
    0
}
```

### Async bridge (`spawn`)

The SDK's `spawn(vtable, future)` wraps the future as an
`async_ffi::FfiFuture<()>` (one plugin-side allocation) and passes it by
value to the host. The host drives it as a normal tokio task and drops it
through async-ffi's plugin drop function when it completes or when the
plugin instance is disposed.

- The `FfiFuture` handle is `#[repr(C)]` (opaque data pointer + poll/drop
  function pointers); the plugin allocates the boxed future and the host
  only ever polls it through those pointers. Allocation never crosses the
  boundary.
- The waker is adapted by async-ffi: each poll carries a borrowed
  `FfiContext`; waker clones are host-side boxes wrapping the host's real
  tokio `Waker`, so a wake from any plugin thread re-schedules the host task
  and late wakes after cancellation are safe (tokio ignores wakers of
  finished tasks). No refcounted state is shared across the boundary.
- A panicking plugin future is caught by async-ffi (`FfiPoll::Panicked`)
  and re-raised on the host, instead of unwinding across the FFI boundary.

### Async services (`sleep` / `spawn_blocking`)

The vtable exposes two host-owned async services so plugin code can use the
host runtime instead of spawning its own threads or timers:

- `sleep(millis) -> FfiFuture<()>`: builds `tokio::time::sleep` on the host
  and returns the future handle. The plugin awaits it like any future;
  dropping it cancels the timer. The SDK wrapper is
  `cordis_sdk::sleep(vtable, duration)`.
- `spawn_blocking(work, arg)`: runs `work(arg)` exactly once on the host's
  blocking pool. **Ownership of `arg` transfers to `work`**, which must free
  it (or leak); the plugin must not touch `arg` after the call. The host
  keeps the plugin library mapped until the callback returns, and the SDK
  wrapper (`cordis_sdk::spawn_blocking(vtable, closure)`) delivers the
  result back through the same oneshot handshake as `spawn`. A blocking
  task cannot be cancelled once started.
- The SDK composes two more helpers on top of `sleep`, with no extra ABI:
  `cordis_sdk::timeout(vtable, duration, future)` races a future against the
  host timer, and `cordis_sdk::Interval::new(vtable, period)` yields
  drift-free periodic ticks.

All three vtable entries must be called from a **runtime context** (a host
callback or spawned async code): they touch tokio's `Handle::current()`, so
calling them from a plugin-owned thread outside the runtime is an error,
exactly like `spawn`.

## 3. Session model (handle → Context)

Before calling into the plugin (apply, event listener, or disposer), the host
pushes a **session** that binds the plugin `handle` to the current fiber's
`Context`. Each vtable entry looks up the innermost session matching the
passed `handle`, then executes `provide`/`get`/`on`/`emit`/`effect_disposer`
on that `Context`.

Key points:

- A single `.so` instance may be shared by multiple fibers (multi-instance
  fixture); sessions distinguish "handle + call time", so services
  registered by one fiber never leak into another.
- Sessions nest: when a plugin event callback calls `emit` or registers a
  disposer, a new session is pushed and popped on return.
- Sessions only exist on the host thread; vtable calls from other threads
  fail silently (`provide` returns non-zero, `get` returns null, `on` returns
  null).
- **Async limitation**: tasks spawned via `spawn` run on the host runtime
  but outside any session; plugins must not call
  `provide`/`get`/`on`/`emit`/`effect_disposer` from spawned async code.
  Copy values out with `get` during apply/callbacks, or register listeners in
  advance.

## 4. Handle lifecycle

- After `plugin_create` succeeds, the host's `SoPlugin` owns the handle;
  `SoPlugin::drop` calls `plugin_dispose` and unregisters the handle.
- The host keeps a live-handle registry. Deferred callbacks (event listeners,
  disposers) check liveness before invoking plugin code: if the instance has
  been disposed while its fiber is still unloading, the callback is skipped
  (an error is logged) and freed plugin code is never called.
- The listener handle returned by `on` is an opaque host-owned pointer for
  identification only; plugins must not dereference it. This version has no
  `off`; listeners are removed automatically when the fiber unloads.

## 5. Allocator discipline and value passing

**Allocation never crosses the boundary**.

- Cross-boundary values are carried as JSON strings; the caller owns the
  string during the call and the host copies and parses it immediately.
- The `get` result points into a per-session scratch buffer on the host; it
  is only valid until the next host call into the same session. Plugins must
  copy it right away (the SDK's `ContextBridge::get` already does).
- Event arguments are serialized by the host into a JSON array;
  non-serializable arguments (`Rc<dyn Any>` objects) are encoded as `null`.
- Non-JSON object services (e.g. host-side Rust services) cannot cross the
  boundary; `get` returns null. Plugins should declare dependencies via the
  metadata `inject` field and let the host resolve them.
- Spawned futures cross as `FfiFuture<()>` handles: the future box is
  allocated plugin-side and freed plugin-side (through async-ffi's drop
  function); waker clones are allocated host-side and freed host-side.

## 6. Threading model

Host tasks are `Send` and run on the tokio worker pool (stage 2 of the
multithreading plan):

- Compile time: host and SDK state is `Send + Sync` (`Arc`, atomics, lock-free
  snapshots and short-scoped `Mutex`es).
- **Plugin Send contract (stage 3 decision)**: plugin futures handed to the
  host through `spawn` must be `Send` (the SDK enforces this at compile time
  via `async-ffi`, including the completion value that travels back through
  the oneshot channel) and thread-agnostic. The host may poll a plugin
  future on any runtime thread and may migrate it between threads across
  await points, so plugin code must not depend on thread-local state or on
  a fixed host thread.
- Runtime: sessions are pushed on the thread driving the current host→plugin
  call, so vtable calls from a thread without a session fail gracefully
  instead of panicking. The live-handle registry is process-wide, so
  deferred callbacks skip disposed plugins from any thread.
- Plugins must not bring their own runtime; all async goes through the
  SDK's `spawn(vtable, future)` to the host.

## 7. Error conventions

- `plugin_create`: returns null on version mismatch or invalid vtable.
- `plugin_validate_config` / `plugin_apply`: 0 = success, non-zero = failure.
- `provide` / `on`: a non-zero/null return means failure (duplicate
  registration, no session, disposed fiber).
- `get` / `emit`: null / silent ignore on failure; the host logs diagnostics
  through its logger.

## 8. SDK public surface (`cordis::Context` shape inside `.so`)

`.so` plugins cannot hold the core `Context` directly; the equivalent is the
vtable plus `ContextBridge`. Since ABI v5 the bridge exposes a convenience
method for every host service — `log`, `vtable`, `spawn`, `sleep`,
`spawn_blocking` and `timeout` — so apply code rarely touches the raw vtable;
the free SDK functions remain available for code that only holds a vtable.

| core API | `.so` equivalent | Notes |
| --- | --- | --- |
| `ctx.provide(name, value)` | `bridge.provide(name, json)` | The value must be JSON-serializable data |
| `ctx.get(name)` | `bridge.get(name) -> Option<String>` | Only JSON data services come back |
| `ctx.on(event, cb)` | `bridge.on(event, callback)` | Callback signature `fn(handle, args_json)` |
| `ctx.emit(event, ...args)` | `bridge.emit(event, args_json)` | Arguments are a JSON array |
| `Effect::Disposer(d)` | `bridge.effect_disposer(fn)` | Runs in reverse registration order on unload |
| `ctx.logger()` | `bridge.log(message)` | String-only logging, no structured logger (low-level: vtable `log`) |
| `tokio::task::spawn_local` | `bridge.spawn(future)` | The host runtime drives the task (low-level: `spawn(vtable, future)`) |
| `tokio::time::sleep` | `bridge.sleep(duration)` | Host timer; dropping cancels (low-level: `sleep(vtable, duration)`) |
| `tokio::time::timeout` | `bridge.timeout(duration, future)` | Composed from `sleep` (low-level: `timeout(vtable, duration, future)`) |
| `tokio::time::interval` | SDK `Interval::new(vtable, period)` | Drift-free periodic ticks |
| `tokio::task::spawn_blocking` | `bridge.spawn_blocking(closure)` | Host blocking pool (low-level: `spawn_blocking(vtable, closure)`) |

Limitations:

- Object services cannot cross the boundary or be invoked from plugins; only
  data services and events are supported.
- During apply the fiber is `LOADING`; strict service lookup (`get`) requires
  the provider fiber to be `ACTIVE`, so reading a value provided in the same
  apply fails. Read values once the fiber is `ACTIVE` (e.g. inside an event
  callback; see the Context bridge fixture).
- Listeners/disposers are bound to the fiber lifecycle and cannot be removed
  manually (`off` is planned for a later version).

## 9. Writing a plugin with `cordis_plugin!`

The recommended way to author a plugin is the declarative `cordis_plugin!`
macro from `cordis-sdk`. Given the metadata, a `Deserialize` config type and
an apply function, it generates the entire ABI surface from §1 —
`plugin_api_version`, `plugin_create`, `plugin_dispose`, `plugin_meta`,
`plugin_validate_config` and `plugin_apply` — so no hand-written
`extern "C"` boilerplate is needed:

```rust
use cordis_sdk::{ContextBridge, cordis_plugin};
use serde::Deserialize;

#[derive(Deserialize)]
struct Config {
    greeting: String,
}

fn validate(config: &Config) -> Result<(), String> {
    if config.greeting.is_empty() {
        Err("greeting must not be empty".into())
    } else {
        Ok(())
    }
}

fn apply(bridge: &ContextBridge, config: &Config) -> Result<(), String> {
    bridge.log(&format!("greeting: {}", config.greeting));
    let payload = serde_json::to_string(&config.greeting)?;
    bridge.provide("greeting", &payload)?;
    Ok(())
}

cordis_plugin! {
    meta: c"{\"name\":\"cordis-hello\",\"version\":\"0.1.0\",\"inject\":[],\"provide\":[\"greeting\"]}",
    config: Config,
    apply: apply,
    validate: validate,
}
```

- `plugin_create` checks the host version and returns null on mismatch,
  exactly like the hand-written protocol; the generated instance keeps the
  host vtable for its lifetime.
- The optional `validate:` arm (signature `fn(&Config) -> Result<(), E>`)
  backs `plugin_validate_config`; without it the symbol only parses the JSON.
- The optional `dispose:` arm (signature `fn()`) runs inside
  `plugin_dispose` before the instance is dropped — a natural place for
  process-level counters or teardown that does not need a session.
- Event listeners and disposers receive the raw `handle`; recover the host
  vtable with the generated `cordis_plugin_vtable(handle)` helper instead of
  reaching into the generated instance struct:

  ```rust
  // SAFETY: the host passes a live handle for the current callback.
  let vtable = unsafe { &*cordis_plugin_vtable(handle) };
  let bridge = unsafe { ContextBridge::new(vtable, handle) };
  ```

The plugin crate must depend on `serde_json` (needed for config parsing) and
re-allow `unsafe_code`, because the generated entry points are inherently
unsafe FFI. The host and loader are unchanged: they only see the same six
symbols as any hand-written plugin.
