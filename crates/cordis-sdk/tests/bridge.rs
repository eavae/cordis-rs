//! The `ContextBridge` convenience surface: `log` / `vtable` / `spawn` /
//! `spawn_blocking` / `sleep` / `timeout` call through the host vtable.

use std::future::Future;
use std::task::{Context as TaskContext, Poll};

use cordis_sdk::{
    ContextBridge, FfiFuture, HostVtable, PLUGIN_API_VERSION, PluginHandle, TimeoutError,
};
use parking_lot::Mutex;

static LOGGED: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// Polls a future to completion with a no-op waker. The futures under test
/// complete without yielding, so this terminates.
fn drive<F: Future>(future: F) -> F::Output {
    let waker = std::task::Waker::noop();
    let mut cx = TaskContext::from_waker(waker);
    let mut future = std::pin::pin!(future);
    loop {
        match future.as_mut().poll(&mut cx) {
            Poll::Ready(output) => return output,
            Poll::Pending => std::thread::yield_now(),
        }
    }
}

extern "C" fn capture_log(message: *const std::ffi::c_char) {
    // SAFETY: the bridge passes a NUL-terminated string.
    let text = unsafe { std::ffi::CStr::from_ptr(message) }
        .to_string_lossy()
        .to_string();
    LOGGED.lock().push(text);
}

/// Drives the spawned future to completion, delivering its result through
/// the oneshot channel the SDK embeds.
unsafe extern "C" fn drive_spawn(_data: *mut std::ffi::c_void, future: FfiFuture<()>) {
    let waker = std::task::Waker::noop();
    let mut cx = TaskContext::from_waker(waker);
    let mut future = std::pin::pin!(future);
    while future.as_mut().poll(&mut cx).is_pending() {
        std::thread::yield_now();
    }
}

/// Returns an immediately-ready host sleep future.
extern "C" fn ready_sleep(_data: *mut std::ffi::c_void, _millis: u64) -> FfiFuture<()> {
    use async_ffi::FutureExt;
    async {}.into_ffi()
}

/// Runs the blocking callback immediately (the host pool contract).
unsafe extern "C" fn run_spawn_blocking(
    _data: *mut std::ffi::c_void,
    work: unsafe extern "C" fn(*mut std::ffi::c_void),
    arg: *mut std::ffi::c_void,
) {
    // SAFETY: the SDK hands ownership of `arg` to this callback.
    unsafe { work(arg) };
}

unsafe extern "C" fn noop_provide(
    _handle: *mut PluginHandle,
    _name: *const std::ffi::c_char,
    _payload: *const std::ffi::c_char,
) -> i32 {
    0
}

unsafe extern "C" fn noop_get(
    _handle: *mut PluginHandle,
    _name: *const std::ffi::c_char,
) -> *const std::ffi::c_char {
    std::ptr::null()
}

unsafe extern "C" fn noop_on(
    _handle: *mut PluginHandle,
    _event: *const std::ffi::c_char,
    _callback: cordis_sdk::PluginEventCallback,
) -> *mut std::ffi::c_void {
    std::ptr::null_mut()
}

unsafe extern "C" fn noop_emit(
    _handle: *mut PluginHandle,
    _event: *const std::ffi::c_char,
    _payload: *const std::ffi::c_char,
) {
}

unsafe extern "C" fn noop_on_unload(
    _handle: *mut PluginHandle,
    _callback: cordis_sdk::PluginUnloadCallback,
) {
}

fn test_vtable() -> HostVtable {
    HostVtable {
        log: capture_log,
        spawn: drive_spawn,
        sleep: ready_sleep,
        spawn_blocking: run_spawn_blocking,
        provide: noop_provide,
        get: noop_get,
        on: noop_on,
        emit: noop_emit,
        on_unload: noop_on_unload,
        data: std::ptr::null_mut(),
        host_version: PLUGIN_API_VERSION,
    }
}

fn bridge() -> ContextBridge<'static> {
    // SAFETY: the vtable is leaked for the test's lifetime and the handle is
    // never dereferenced by the no-op host functions.
    let vtable: &'static HostVtable = Box::leak(Box::new(test_vtable()));
    unsafe {
        ContextBridge::new(
            vtable,
            std::ptr::NonNull::<PluginHandle>::dangling().as_ptr(),
        )
    }
}

#[test]
fn bridge_log_calls_through_to_host() {
    LOGGED.lock().clear();
    bridge().log("hello from plugin");
    assert_eq!(LOGGED.lock().as_slice(), &["hello from plugin".to_string()]);
}

#[test]
fn bridge_vtable_returns_the_host_vtable() {
    let vtable: &'static HostVtable = Box::leak(Box::new(test_vtable()));
    // SAFETY: the vtable outlives the bridge.
    let bridge = unsafe {
        ContextBridge::new(
            vtable,
            std::ptr::NonNull::<PluginHandle>::dangling().as_ptr(),
        )
    };
    assert!(std::ptr::eq(vtable, bridge.vtable()));
}

#[test]
fn bridge_spawn_runs_on_host_and_returns_result() {
    let spawned = bridge().spawn(async { 7_u32 });
    assert_eq!(drive(spawned).unwrap(), 7);
}

#[test]
fn bridge_spawn_blocking_runs_on_host_pool() {
    let spawned = bridge().spawn_blocking(|| 40 + 2);
    assert_eq!(drive(spawned).unwrap(), 42);
}

#[test]
fn bridge_sleep_returns_host_built_future() {
    drive(bridge().sleep(std::time::Duration::from_millis(1)));
}

#[test]
fn bridge_timeout_completes_inner_first() {
    let result = drive(bridge().timeout(std::time::Duration::from_millis(1), async { 7_u32 }));
    assert_eq!(result, Ok(7));
}

#[test]
fn bridge_timeout_elapses_when_inner_is_pending() {
    let result = drive(bridge().timeout(
        std::time::Duration::from_millis(1),
        std::future::pending::<u32>(),
    ));
    assert_eq!(result, Err(TimeoutError));
}
