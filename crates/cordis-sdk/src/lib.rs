//! Cordis plugin SDK.
//!
//! The only crate a plugin needs to depend on. Re-exports the plugin
//! contract from `cordis-core` (for in-process plugins) and provides the
//! plugin ABI surface for `.so` plugins ([`cordis_plugin!`], the
//! [`ContextBridge`], and the host async services).
//!
//! # Writing a plugin
//!
//! ## In-process (linked as a library, no ABI)
//!
//! Use the typed closure adapters and register through
//! [`PluginSpec::register`]:
//!
//! ```rust
//! use cordis_sdk::{Context, Inject, PluginOutput, plugin_sync};
//! use std::sync::Arc;
//!
//! struct GreetConfig {
//!     greeting: String,
//! }
//!
//! let runtime = tokio::runtime::Builder::new_current_thread().build().unwrap();
//! runtime.block_on(async {
//!     let root = Context::new();
//!     let spec = plugin_sync::<GreetConfig, _>("greeter", Inject::none(), |_ctx, config| {
//!         println!("hello {}", config.greeting);
//!         Ok(PluginOutput::infallible(|| println!("goodbye")))
//!     })
//!     .with_validator(|config: &GreetConfig| {
//!         if config.greeting.is_empty() {
//!             Err("greeting must not be empty")
//!         } else {
//!             Ok(())
//!         }
//!     });
//!     let fiber = spec.register(&root, Some(Arc::new(GreetConfig {
//!         greeting: "world".to_string(),
//!     })));
//!     fiber.wait().await.unwrap();
//! });
//! ```
//!
//! The config is type-checked up front, and [`PluginSpec::with_validator`]
//! attaches domain rules (same signature as the `validate:` arm of
//! [`cordis_plugin!`]): a wrong-typed or domain-invalid update fails
//! validation without tearing down the running instance. Async apply and
//! service-providing plugins are built with [`plugin_async`],
//! [`service_sync`] and [`service_async`]; dependencies are declared with
//! [`Inject`].
//!
//! ## `.so` plugin (cdylib, C ABI)
//!
//! Write the metadata, a `Deserialize` config and an apply function, and let
//! [`cordis_plugin!`] generate the ABI entry points (`plugin_api_version`,
//! `plugin_create`, `plugin_dispose`, `plugin_meta`,
//! `plugin_validate_config`, `plugin_apply`). Inside apply, reach the host
//! through the [`ContextBridge`]: services ([`provide`](ContextBridge::provide) /
//! [`get`](ContextBridge::get)), events ([`on`](ContextBridge::on) /
//! [`emit`](ContextBridge::emit)), fiber-bound disposers
//! ([`on_unload`](ContextBridge::on_unload)), logging
//! ([`log`](ContextBridge::log)) and async work
//! ([`spawn`](ContextBridge::spawn), [`sleep`](ContextBridge::sleep),
//! [`spawn_blocking`](ContextBridge::spawn_blocking),
//! [`timeout`](ContextBridge::timeout)). All values cross the boundary as
//! JSON strings; allocations never cross.
//!
//! The protocol itself is documented in `docs/abi.md` in the repository.

pub use cordis_core::{
    ApplyFn, Context, CordisError, Effect, EffectHandle, Fiber, FiberError, FiberState, Inject,
    Plugin, PluginOutput, PluginSpec, Service, async_disposer, disposer, plugin_async, plugin_sync,
    service_async, service_sync, sync_disposer, typed_validator,
};
pub use cordis_macros::{inject, service};

pub mod abi;
pub use abi::{
    ContextBridge, HostVtable, Interval, PLUGIN_API_VERSION, PluginEventCallback, PluginHandle,
    PluginUnloadCallback, Spawned, TimeoutError, sleep, spawn, spawn_blocking, timeout,
};
#[cfg(feature = "abi-exports")]
pub use abi::{plugin_api_version, plugin_create, plugin_dispose};
/// FFI-safe future handle used by the async bridge (`spawn` / vtable `spawn`).
pub use async_ffi::FfiFuture;

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(feature = "abi-exports")]
    mod host_vtable_stubs {
        use super::*;

        pub extern "C" fn noop_log(_message: *const std::ffi::c_char) {}

        pub unsafe extern "C" fn noop_spawn(_data: *mut std::ffi::c_void, _future: FfiFuture<()>) {}

        pub extern "C" fn noop_sleep(_data: *mut std::ffi::c_void, _millis: u64) -> FfiFuture<()> {
            use async_ffi::FutureExt;
            async {}.into_ffi()
        }

        pub unsafe extern "C" fn noop_spawn_blocking(
            _data: *mut std::ffi::c_void,
            _work: unsafe extern "C" fn(*mut std::ffi::c_void),
            _arg: *mut std::ffi::c_void,
        ) {
        }

        pub unsafe extern "C" fn noop_provide(
            _handle: *mut PluginHandle,
            _name: *const std::ffi::c_char,
            _payload: *const std::ffi::c_char,
        ) -> i32 {
            0
        }

        pub unsafe extern "C" fn noop_get(
            _handle: *mut PluginHandle,
            _name: *const std::ffi::c_char,
        ) -> *const std::ffi::c_char {
            std::ptr::null()
        }

        pub unsafe extern "C" fn noop_on(
            _handle: *mut PluginHandle,
            _event: *const std::ffi::c_char,
            _callback: super::PluginEventCallback,
        ) -> *mut std::ffi::c_void {
            std::ptr::null_mut()
        }

        pub unsafe extern "C" fn noop_emit(
            _handle: *mut PluginHandle,
            _event: *const std::ffi::c_char,
            _payload: *const std::ffi::c_char,
        ) {
        }

        pub unsafe extern "C" fn noop_on_unload(
            _handle: *mut PluginHandle,
            _callback: super::PluginUnloadCallback,
        ) {
        }
    }

    #[cfg(feature = "abi-exports")]
    #[test]
    fn abi_symbols_are_exported() {
        assert_eq!(plugin_api_version(), PLUGIN_API_VERSION);
        // SAFETY: the vtable is valid for the call.
        let vtable = abi::HostVtable {
            log: host_vtable_stubs::noop_log,
            spawn: host_vtable_stubs::noop_spawn,
            sleep: host_vtable_stubs::noop_sleep,
            spawn_blocking: host_vtable_stubs::noop_spawn_blocking,
            provide: host_vtable_stubs::noop_provide,
            get: host_vtable_stubs::noop_get,
            on: host_vtable_stubs::noop_on,
            emit: host_vtable_stubs::noop_emit,
            on_unload: host_vtable_stubs::noop_on_unload,
            data: std::ptr::null_mut(),
            host_version: PLUGIN_API_VERSION,
        };
        let handle = unsafe { plugin_create(&vtable) };
        assert!(!handle.is_null());
        // SAFETY: handle comes from plugin_create.
        unsafe { plugin_dispose(handle) };
    }

    #[test]
    fn contract_types_are_re_exported() {
        fn _assert_contract(_: Option<Context>, _: Option<EffectHandle>, _: Option<Fiber>) {}
        let _ = _assert_contract;
    }
}
