//! Provider-attached value serialization across the `.so` bridge.
//!
//! Covers the two extension paths added for the open/closed review: a typed
//! service opting into JSON via `Service::to_json_value`, and an untyped
//! value carrying an explicit serializer via `provide_named_with_json`. Both
//! are readable through the vtable `get` without modifying host code, and a
//! `set_named` update keeps the attached serializer.

use std::any::Any;
use std::ffi::{CStr, CString};
use std::sync::Arc;

use cordis_core::{Context, Service};
use cordis_loader::context_bridge;

/// A host-side service that opts into JSON serialization.
struct Greeting {
    text: String,
}

impl Service for Greeting {
    const NAME: &'static str = "greeting";

    fn to_json_value(&self) -> Option<String> {
        serde_json::to_string(&self.text).ok()
    }
}

/// A dangling handle is enough for session-scoped vtable calls: the bridge
/// never dereferences it, it only matches the session by address.
fn fake_handle() -> *mut cordis_sdk::PluginHandle {
    std::ptr::NonNull::<cordis_sdk::PluginHandle>::dangling().as_ptr()
}

/// Reads `name` through the vtable `get` inside a session, returning the
/// JSON string (or `None` when the bridge returns null).
fn host_get_json(ctx: &Context, name: &str) -> Option<String> {
    let handle = fake_handle();
    let name = CString::new(name).unwrap();
    context_bridge::with_session(handle, ctx, || {
        let got = unsafe { context_bridge::host_get(handle, name.as_ptr()) };
        if got.is_null() {
            None
        } else {
            // SAFETY: the pointer is the session scratch for this call.
            Some(
                unsafe { CStr::from_ptr(got) }
                    .to_string_lossy()
                    .into_owned(),
            )
        }
    })
}

/// A typed service overriding `Service::to_json_value` is readable over the
/// bridge without touching the host type whitelist.
#[test]
fn typed_service_serializer_crosses_host_get() {
    let root = Context::new();
    root.provide(Arc::new(Greeting {
        text: "hi".to_string(),
    }))
    .expect("provide greeting");

    let serializer = root.serializer_of("greeting").expect("attached");
    let value = root.get_named("greeting").expect("resolved");
    assert_eq!(
        serializer(value.as_ref()).as_deref(),
        Some("\"hi\""),
        "the attached serializer must render the service value"
    );

    assert_eq!(
        host_get_json(&root, "greeting").as_deref(),
        Some("\"hi\""),
        "host_get must use the provider-attached serializer"
    );
}

/// An untyped value with an explicit serializer (`i32` is not in the built-in
/// whitelist) becomes readable over the bridge, and a `set_named` update keeps
/// the serializer attached.
#[test]
fn provide_str_with_json_and_set_preserves_serializer() {
    let root = Context::new();
    let serializer: cordis_core::ValueSerializer = Arc::new(|value: &dyn Any| {
        value
            .downcast_ref::<i32>()
            .map(std::string::ToString::to_string)
    });
    root.provide_named_with_json("count", Arc::new(42_i32), serializer)
        .expect("provide count");

    assert_eq!(host_get_json(&root, "count").as_deref(), Some("42"));

    // A same-fiber update replaces the value but keeps the serializer.
    root.set_named("count", Arc::new(43_i32))
        .expect("set count");
    assert_eq!(host_get_json(&root, "count").as_deref(), Some("43"));

    // Without an attached serializer the built-in whitelist still applies:
    // `i32` was never serializable, so the bridge keeps returning null.
    root.provide_named("plain", Arc::new(7_i32))
        .expect("provide plain");
    assert_eq!(
        host_get_json(&root, "plain"),
        None,
        "unattached i32 stays non-serializable"
    );
}
