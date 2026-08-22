//! Fixture plugin: the Context bridge across FFI.
//!
//! Exercises every vtable entry the host exposes for services, events and
//! fiber-bound disposers: `provide`/`get`, `on`/`emit` and
//! `effect_disposer` — written with the declarative `cordis_plugin!` macro.

#![allow(missing_docs)]

use std::ffi::{CStr, c_char};
use std::sync::atomic::{AtomicI32, AtomicU32, Ordering};

use cordis_sdk::{ContextBridge, PluginHandle, cordis_plugin};
use serde::Deserialize;

static APPLY_COUNT: AtomicU32 = AtomicU32::new(0);
static EVENT_COUNT: AtomicU32 = AtomicU32::new(0);
/// How many disposers have run (0-based run order).
static DISPOSER_RUNS: AtomicU32 = AtomicU32::new(0);
/// Run order of the disposer registered first (-1 = not run).
static FIRST_ORDER: AtomicI32 = AtomicI32::new(-1);
/// Run order of the disposer registered second (-1 = not run).
static SECOND_ORDER: AtomicI32 = AtomicI32::new(-1);

/// The plugin's config: a greeting string stored as a service.
#[derive(Deserialize)]
struct Config {
    #[serde(default = "default_greeting")]
    greeting: String,
}

fn default_greeting() -> String {
    "hello".to_string()
}

/// Applies through the Context bridge — provides a greeting service,
/// registers a `demo/event` listener and two fiber-bound disposers.
fn apply(bridge: &ContextBridge, config: &Config) -> Result<(), String> {
    APPLY_COUNT.fetch_add(1, Ordering::SeqCst);
    let greeting = config.greeting.clone();
    let payload = serde_json::to_string(&greeting).map_err(|error| error.to_string())?;
    bridge.provide("greeting", &payload)?;
    bridge.log(&format!("context provided greeting: {greeting}"));
    bridge.on("demo/event", on_demo_event)?;
    bridge.log("context listener registered: demo/event");
    bridge.effect_disposer(disposer_first);
    bridge.effect_disposer(disposer_second);
    Ok(())
}

cordis_plugin! {
    meta: c"{\"name\":\"cordis-context\",\"version\":\"1.0.0\",\"inject\":[\"logger\"],\"provide\":[\"greeting\"]}",
    config: Config,
    apply: apply,
}

/// The `demo/event` listener: logs the JSON args and round-trips the
/// greeting service through `get` (the fiber is ACTIVE during event
/// dispatch, so strict lookup resolves the value provided in apply).
///
/// # Safety
///
/// `handle` must be the plugin handle of the current host call; `args` must
/// be a NUL-terminated JSON string valid for the call.
unsafe extern "C" fn on_demo_event(handle: *mut PluginHandle, args: *const c_char) {
    EVENT_COUNT.fetch_add(1, Ordering::SeqCst);
    // SAFETY: the host passes a NUL-terminated string.
    let text = unsafe { CStr::from_ptr(args) }.to_string_lossy();
    // SAFETY: the accessor returns the host vtable for a live handle.
    let vtable = unsafe { &*cordis_plugin_vtable(handle) };
    // SAFETY: the vtable is the one the host provided for this handle and
    // the callback runs inside a host session.
    let bridge = unsafe { ContextBridge::new(vtable, handle) };
    bridge.log(&format!("context event fired: {text}"));
    match bridge.get("greeting") {
        Some(value) => bridge.log(&format!("context get greeting: {value}")),
        None => bridge.log("context get greeting: <missing>"),
    }
}

/// The first-registered disposer: records its run order.
///
/// # Safety
///
/// `handle` must be the plugin handle of the current host call.
unsafe extern "C" fn disposer_first(handle: *mut PluginHandle) {
    let order = DISPOSER_RUNS.fetch_add(1, Ordering::SeqCst);
    FIRST_ORDER.store(order as i32, Ordering::SeqCst);
    // SAFETY: the accessor returns the host vtable for a live handle.
    let vtable = unsafe { &*cordis_plugin_vtable(handle) };
    // SAFETY: the vtable is the one the host provided for this handle.
    let bridge = unsafe { ContextBridge::new(vtable, handle) };
    bridge.log(&format!("context disposer first (order {order})"));
}

/// The second-registered disposer: records its run order.
///
/// # Safety
///
/// `handle` must be the plugin handle of the current host call.
unsafe extern "C" fn disposer_second(handle: *mut PluginHandle) {
    let order = DISPOSER_RUNS.fetch_add(1, Ordering::SeqCst);
    SECOND_ORDER.store(order as i32, Ordering::SeqCst);
    // SAFETY: the accessor returns the host vtable for a live handle.
    let vtable = unsafe { &*cordis_plugin_vtable(handle) };
    // SAFETY: the vtable is the one the host provided for this handle.
    let bridge = unsafe { ContextBridge::new(vtable, handle) };
    bridge.log(&format!("context disposer second (order {order})"));
}

/// Host test helpers.
#[unsafe(no_mangle)]
pub extern "C" fn plugin_reset() {
    APPLY_COUNT.store(0, Ordering::SeqCst);
    EVENT_COUNT.store(0, Ordering::SeqCst);
    DISPOSER_RUNS.store(0, Ordering::SeqCst);
    FIRST_ORDER.store(-1, Ordering::SeqCst);
    SECOND_ORDER.store(-1, Ordering::SeqCst);
}

#[unsafe(no_mangle)]
pub extern "C" fn plugin_apply_count() -> u32 {
    APPLY_COUNT.load(Ordering::SeqCst)
}

#[unsafe(no_mangle)]
pub extern "C" fn plugin_event_count() -> u32 {
    EVENT_COUNT.load(Ordering::SeqCst)
}

#[unsafe(no_mangle)]
pub extern "C" fn plugin_disposer_order_first() -> i32 {
    FIRST_ORDER.load(Ordering::SeqCst)
}

#[unsafe(no_mangle)]
pub extern "C" fn plugin_disposer_order_second() -> i32 {
    SECOND_ORDER.load(Ordering::SeqCst)
}
