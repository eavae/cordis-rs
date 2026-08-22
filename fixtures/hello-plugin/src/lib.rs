//! A minimal `.so` fixture plugin written with the `cordis_plugin!` macro.
//!
//! The apply path logs through the host vtable; the dispose hook records the
//! teardown for the loader tests.

#![allow(missing_docs)]

use cordis_sdk::{ContextBridge, cordis_plugin};
use serde::Deserialize;
use std::sync::atomic::{AtomicU32, Ordering};

/// Number of times `plugin_dispose` has been called in this process.
static DISPOSE_COUNT: AtomicU32 = AtomicU32::new(0);

/// The plugin's config: no fields.
#[derive(Deserialize)]
struct Config {}

/// Logs through the host vtable so tests can observe the apply path.
fn apply(bridge: &ContextBridge, _config: &Config) -> Result<(), String> {
    bridge.log("hello from fixture plugin");
    Ok(())
}

/// Records plugin teardown (runs inside the macro-generated `plugin_dispose`).
fn dispose() {
    DISPOSE_COUNT.fetch_add(1, Ordering::SeqCst);
}

cordis_plugin! {
    meta: c"{\"name\":\"cordis-hello\",\"version\":\"0.1.0\",\"inject\":[],\"provide\":[]}",
    config: Config,
    apply: apply,
    dispose: dispose,
}

/// Host-side test helper: how many times `plugin_dispose` was called.
#[unsafe(no_mangle)]
pub extern "C" fn plugin_dispose_count() -> u32 {
    DISPOSE_COUNT.load(Ordering::SeqCst)
}
