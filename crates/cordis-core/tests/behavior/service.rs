//! Ported cases from `packages/core/tests/service.spec.ts` and
//! `decorator.spec.ts`.

use parking_lot::Mutex;
use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, Ordering};
use std::task::{Poll, Waker};

use cordis_core::{
    Context, Effect, EventOptions, FiberState, Inject, Plugin, Service, ShadowContext, service,
    service_async, service_sync, sync_disposer, sync_listener,
};

/// A manually completed future used to block a service `init`.
#[derive(Clone)]
struct Gate {
    fired: Arc<AtomicBool>,
    waker: Arc<Mutex<Option<Waker>>>,
}

impl Gate {
    fn new() -> Self {
        Self {
            fired: Arc::new(AtomicBool::new(false)),
            waker: Arc::new(Mutex::new(None)),
        }
    }

    fn wait(&self) -> impl Future<Output = ()> {
        let gate = self.clone();
        std::future::poll_fn(move |cx| {
            *gate.waker.lock() = Some(cx.waker().clone());
            if gate.fired.load(Ordering::SeqCst) {
                Poll::Ready(())
            } else {
                Poll::Pending
            }
        })
    }

    fn fire(&self) {
        self.fired.store(true, Ordering::SeqCst);
        if let Some(waker) = self.waker.lock().take() {
            waker.wake();
        }
    }
}

#[derive(Debug)]
struct Foo;

impl Service for Foo {
    const NAME: &'static str = "foo";
}

#[derive(Debug)]
struct Qux;

impl Service for Qux {
    const NAME: &'static str = "qux";
}

#[service]
struct Database {
    url: String,
}

#[tokio::test(flavor = "current_thread")]
async fn service_pending_inject() {
    async {
        let root = Context::new();
        let callback = Arc::new(AtomicU32::new(0));
        let consumer = {
            let callback = callback.clone();
            root.inject(
                &["foo"],
                Arc::new(move |_ctx: &Context, _config| {
                    callback.store(callback.load(Ordering::SeqCst) + 1, Ordering::SeqCst);
                    Effect::None
                }),
            )
        };
        assert_eq!(callback.load(Ordering::SeqCst), 0);

        // `Service.init` blocks the injector until it resolves.
        let gate = Gate::new();
        let provider = {
            let gate = gate.clone();
            root.plugin(
                &Plugin {
                    is_group: false,
                    name: None,
                    inject: Vec::new(),
                    apply: Arc::new(move |ctx: &Context, _config| {
                        drop(ctx.provide::<Foo>(Arc::new(Foo)).unwrap());
                        let gate = gate.clone();
                        Effect::Async(Box::pin(async move {
                            gate.wait().await;
                            Ok(sync_disposer(|| {}))
                        }))
                    }),
                },
                None,
            )
        };
        tokio::task::yield_now().await;
        assert_eq!(
            callback.load(Ordering::SeqCst),
            0,
            "inject blocked by Service.init"
        );

        gate.fire();
        provider.wait().await.unwrap();
        consumer.wait().await.unwrap();
        assert_eq!(callback.load(Ordering::SeqCst), 1);
    }
    .await;
}

/// provide() stores the given Arc without double-wrapping, so get() returns
/// the very same allocation (mirrors provide_service_arc identity).
#[tokio::test(flavor = "current_thread")]
async fn provide_keeps_arc_identity() {
    async {
        let root = Context::new();
        let service = Arc::new(Foo);
        let _handle = root.provide(service.clone()).unwrap();
        let fetched = root.get::<Foo>().unwrap();
        assert!(Arc::ptr_eq(&service, &fetched));
    }
    .await;
}

#[tokio::test(flavor = "current_thread")]
async fn service_check_gates_injector() {
    async {
        let root = Context::new();
        let available = Arc::new(AtomicBool::new(false));
        let callback = Arc::new(AtomicU32::new(0));
        let consumer = {
            let callback = callback.clone();
            root.inject(
                &["foo"],
                Arc::new(move |_ctx: &Context, _config| {
                    callback.store(callback.load(Ordering::SeqCst) + 1, Ordering::SeqCst);
                    Effect::None
                }),
            )
        };
        let check = {
            let available = available.clone();
            Arc::new(move |_ctx: &Context| available.load(Ordering::SeqCst))
                as Arc<dyn Fn(&Context) -> bool + Send + Sync>
        };
        let handle = root
            .provide_named_with_check("foo", Arc::new(Foo), Some(check.clone()))
            .unwrap();
        consumer.wait().await.unwrap();
        assert_eq!(
            callback.load(Ordering::SeqCst),
            0,
            "check=false keeps the injector pending"
        );
        assert_eq!(consumer.state(), FiberState::Pending);

        // Re-provide with the check now passing to trigger re-resolution.
        handle.dispose().await.unwrap();
        available.store(true, Ordering::SeqCst);
        drop(
            root.provide_named_with_check("foo", Arc::new(Foo), Some(check))
                .unwrap(),
        );
        consumer.wait().await.unwrap();
        assert_eq!(callback.load(Ordering::SeqCst), 1);
    }
    .await;
}

#[tokio::test(flavor = "current_thread")]
async fn service_check_may_reenter_notify() {
    async {
        let root = Context::new();
        let callback = Arc::new(AtomicU32::new(0));
        let consumer = {
            let callback = callback.clone();
            root.inject(
                &["foo"],
                Arc::new(move |_ctx: &Context, _config| {
                    callback.store(callback.load(Ordering::SeqCst) + 1, Ordering::SeqCst);
                    Effect::None
                }),
            )
        };
        // The check re-enters the registry notify path while the
        // framework is itself inside `notify`. Before the
        // snapshot-collection refactor, `notify` held the `runtimes`
        // lock while running this closure, so the nested `ctx.notify()`
        // self-deadlocked (std `Mutex` is not reentrant). The guard
        // keeps the re-entry one-shot so the nested notify terminates.
        let reentered = Arc::new(AtomicBool::new(false));
        let check = {
            let reentered = reentered.clone();
            Arc::new(move |ctx: &Context| {
                if !reentered.swap(true, Ordering::SeqCst) {
                    let _ = ctx.notify("foo");
                }
                true
            }) as Arc<dyn Fn(&Context) -> bool + Send + Sync>
        };
        let _handle = root
            .provide_named_with_check("foo", Arc::new(Foo), Some(check))
            .unwrap();
        consumer.wait().await.unwrap();
        assert_eq!(callback.load(Ordering::SeqCst), 1);
        assert!(reentered.load(Ordering::SeqCst));
    }
    .await;
}

#[tokio::test(flavor = "current_thread")]
async fn service_multiple_injects() {
    async {
        let root = Context::new();
        let foo_count = Arc::new(AtomicU32::new(0));
        let bar_count = Arc::new(AtomicU32::new(0));
        let qux_count = Arc::new(AtomicU32::new(0));

        let foo_fiber = root.plugin(
            &Plugin {
                is_group: false,
                name: None,
                inject: vec![("qux".to_string(), None)],
                apply: {
                    let foo_count = foo_count.clone();
                    Arc::new(move |ctx: &Context, _config| {
                        foo_count.store(foo_count.load(Ordering::SeqCst) + 1, Ordering::SeqCst);
                        drop(ctx.provide::<Foo>(Arc::new(Foo)).unwrap());
                        Effect::None
                    })
                },
            },
            None,
        );
        let bar_fiber = root.plugin(
            &Plugin {
                is_group: false,
                name: None,
                inject: vec![("foo".to_string(), None), ("qux".to_string(), None)],
                apply: {
                    let bar_count = bar_count.clone();
                    Arc::new(move |_ctx: &Context, _config| {
                        bar_count.store(bar_count.load(Ordering::SeqCst) + 1, Ordering::SeqCst);
                        Effect::None
                    })
                },
            },
            None,
        );
        let qux_fiber = root.plugin(
            &Plugin {
                is_group: false,
                name: None,
                inject: Vec::new(),
                apply: {
                    let qux_count = qux_count.clone();
                    Arc::new(move |ctx: &Context, _config| {
                        qux_count.store(qux_count.load(Ordering::SeqCst) + 1, Ordering::SeqCst);
                        drop(ctx.provide::<Qux>(Arc::new(Qux)).unwrap());
                        Effect::None
                    })
                },
            },
            None,
        );
        qux_fiber.wait().await.unwrap();
        foo_fiber.wait().await.unwrap();
        bar_fiber.wait().await.unwrap();

        assert_eq!(foo_count.load(Ordering::SeqCst), 1);
        assert_eq!(bar_count.load(Ordering::SeqCst), 1);
        assert_eq!(qux_count.load(Ordering::SeqCst), 1);
    }
    .await;
}

#[tokio::test(flavor = "current_thread")]
async fn decorator_method_injection_equivalent() {
    async {
        // TS `@Inject('foo')` on a class method maps to a plugin whose
        // inject list declares `foo`; the method runs when `foo` becomes
        // available and its disposer runs when it is removed.
        let root = Context::new();
        let callback = Arc::new(AtomicU32::new(0));
        let dispose_called = Arc::new(AtomicU32::new(0));
        let bar = Plugin {
            is_group: false,
            name: None,
            inject: vec![("foo".to_string(), None)],
            apply: {
                let callback = callback.clone();
                let dispose_called = dispose_called.clone();
                Arc::new(move |_ctx: &Context, _config| {
                    callback.store(callback.load(Ordering::SeqCst) + 1, Ordering::SeqCst);
                    let dispose_called = dispose_called.clone();
                    Effect::Disposer(sync_disposer(move || {
                        dispose_called
                            .store(dispose_called.load(Ordering::SeqCst) + 1, Ordering::SeqCst);
                    }))
                })
            },
        };
        let bar_fiber = root.plugin(&bar, None);
        tokio::task::yield_now().await;
        assert_eq!(callback.load(Ordering::SeqCst), 0);
        assert_eq!(dispose_called.load(Ordering::SeqCst), 0);

        let foo_fiber = root.plugin(
            &Plugin {
                is_group: false,
                name: None,
                inject: Vec::new(),
                apply: Arc::new(|ctx: &Context, _config| {
                    drop(ctx.provide::<Foo>(Arc::new(Foo)).unwrap());
                    Effect::None
                }),
            },
            None,
        );
        foo_fiber.wait().await.unwrap();
        bar_fiber.wait().await.unwrap();
        assert_eq!(callback.load(Ordering::SeqCst), 1);
        assert_eq!(dispose_called.load(Ordering::SeqCst), 0);

        foo_fiber.dispose().await;
        bar_fiber.wait().await.unwrap();
        assert_eq!(callback.load(Ordering::SeqCst), 1);
        assert_eq!(dispose_called.load(Ordering::SeqCst), 1);
    }
    .await;
}

#[tokio::test(flavor = "current_thread")]
async fn service_macro_accessor() {
    async {
        use crate::behavior::service::DatabaseServiceExt;

        let root = Context::new();
        assert!(root.database().is_none());
        drop(
            root.provide::<Database>(Arc::new(Database {
                url: "cordis://local".to_string(),
            }))
            .unwrap(),
        );

        let accessor = root.database().expect("database");
        let typed = root.get::<Database>().expect("database");
        assert_eq!(accessor.url, "cordis://local");
        assert!(Arc::ptr_eq(accessor.service(), &typed));
    }
    .await;
}

#[tokio::test(flavor = "current_thread")]
async fn service_macro_accessor_uses_shadow() {
    async {
        use crate::behavior::service::DatabaseServiceExt;

        let root = Context::new();
        // The database lives only in the own realm.
        let ctx_own = root.isolate("database", Arc::from("own"));
        drop(
            ctx_own
                .provide::<Database>(Arc::new(Database {
                    url: "cordis://own".to_string(),
                }))
                .unwrap(),
        );
        // The caller realm cannot see it.
        let ctx_caller = root.isolate("database", Arc::from("caller"));
        assert!(ctx_caller.database().is_none());

        // The macro accessor on a ShadowContext resolves through the
        // service's own scope (JS: `this.ctx['database']`), not the
        // caller's.
        let shadow = ctx_own.shadow_of("database").expect("shadow");
        let service_ctx = ShadowContext::new(shadow.ctx, ctx_caller);
        let accessor = service_ctx.database().expect("database via own scope");
        assert_eq!(accessor.url, "cordis://own");
        // The caller chain still resolves nothing: the accessor did not
        // fall back to the caller's view.
        assert!(service_ctx.caller().database().is_none());
    }
    .await;
}

/// A counter whose `increase` registers an effect on the *traced* (caller)
/// fiber — the explicit counterpart of the TS "traceable effect" cases in
/// service.spec.ts.
#[service]
struct TraceableCounter {
    value: Arc<AtomicI32>,
}

#[service]
impl TraceableCounter {
    /// Registers an increment effect on the traced context's fiber (the
    /// caller's scope): the value increments while that scope is alive and
    /// decrements when it is disposed.
    pub fn increase(&self, ctx: &ShadowContext) {
        let value = self.value.clone();
        drop(
            ctx.effect(
                move || {
                    value.store(value.load(Ordering::SeqCst) + 1, Ordering::SeqCst);
                    Effect::Disposer(sync_disposer(move || {
                        value.store(value.load(Ordering::SeqCst) - 1, Ordering::SeqCst);
                    }))
                },
                "counter.increase",
            )
            .unwrap(),
        );
    }
}

#[service]
struct TraceableFoo;

#[service]
impl TraceableFoo {
    /// Resolves the counter through the traced context's own scope and
    /// forwards the context, so the counter's effect follows the caller.
    pub fn increase(&self, ctx: &ShadowContext) {
        ctx.traceable_counter().expect("counter").increase();
    }
}

#[tokio::test(flavor = "current_thread")]
async fn traceable_effect_follows_call_site() {
    async {
        use crate::behavior::service::TraceableFooServiceExt;

        let root = Context::new();
        drop(
            root.provide::<TraceableCounter>(Arc::new(TraceableCounter {
                value: Arc::new(AtomicI32::new(0)),
            }))
            .unwrap(),
        );
        drop(
            root.provide::<TraceableFoo>(Arc::new(TraceableFoo))
                .unwrap(),
        );
        let value = || {
            root.get::<TraceableCounter>()
                .unwrap()
                .value
                .load(Ordering::SeqCst)
        };

        // Called through the root accessor: the effect lands on the
        // root fiber and survives the inject fiber's disposal.
        root.traceable_foo().expect("foo").increase();
        assert_eq!(value(), 1);

        // Called through the inject callback's accessor: the effect
        // lands on the inject fiber.
        let fiber = root.inject(
            &["traceable_foo"],
            Arc::new(|ctx: &Context, _config| {
                ctx.traceable_foo().expect("foo").increase();
                Effect::None
            }),
        );
        fiber.wait().await.unwrap();
        assert_eq!(value(), 2);

        // Disposing the inject fiber disposes only the effect registered
        // through its accessor — the traceable effect follows the call
        // site.
        fiber.dispose().await;
        assert_eq!(value(), 1);

        root.traceable_foo().expect("foo").increase();
        assert_eq!(value(), 2);
    }
    .await;
}

#[tokio::test(flavor = "current_thread")]
async fn service_events_during_init() {
    async {
        // The pending-inject spec resolves `Service.init` through an
        // event; verify the event-based wake-up path.
        let root = Context::new();
        let callback = Arc::new(AtomicU32::new(0));
        let consumer = {
            let callback = callback.clone();
            root.inject(
                &["foo"],
                Arc::new(move |_ctx: &Context, _config| {
                    callback.store(callback.load(Ordering::SeqCst) + 1, Ordering::SeqCst);
                    Effect::None
                }),
            )
        };
        let gate = Gate::new();
        let provider = {
            let gate = gate.clone();
            root.plugin(
                &Plugin {
                    is_group: false,
                    name: None,
                    inject: Vec::new(),
                    apply: Arc::new(move |ctx: &Context, _config| {
                        drop(ctx.provide::<Foo>(Arc::new(Foo)).unwrap());
                        let gate = gate.clone();
                        Effect::Async(Box::pin(async move {
                            gate.wait().await;
                            Ok(sync_disposer(|| {}))
                        }))
                    }),
                },
                None,
            )
        };
        // A listener firing the gate mirrors `ctx.on('custom-event')`
        // resolving the init promise.
        drop(
            root.on(
                "custom-event",
                sync_listener(move |_| gate.fire()),
                EventOptions::default(),
            )
            .unwrap(),
        );
        tokio::task::yield_now().await;
        assert_eq!(callback.load(Ordering::SeqCst), 0);
        root.emit("custom-event", &[]).unwrap();
        provider.wait().await.unwrap();
        consumer.wait().await.unwrap();
        assert_eq!(callback.load(Ordering::SeqCst), 1);
    }
    .await;
}

/// `service_sync` registers the constructed service under its `Service::NAME`
/// and removes it with the plugin's fiber.
#[tokio::test(flavor = "current_thread")]
async fn service_sync_registers_and_removes_typed_service() {
    async {
        let root = Context::new();
        let spec =
            service_sync::<Foo, (), _>("foo-provider", Inject::none(), |_ctx, _config| Ok(Foo));
        let fiber = spec.register(&root, Some(Arc::new(())));
        fiber.wait().await.unwrap();
        assert!(root.get::<Foo>().is_some());

        fiber.dispose().await;
        tokio::task::yield_now().await;
        assert!(root.get::<Foo>().is_none());
    }
    .await;
}

/// `service_async` stays `Pending` until its inject dependencies arrive,
/// then constructs and provides the service exactly once.
#[tokio::test(flavor = "current_thread")]
async fn service_async_defers_until_dependencies_arrive() {
    async {
        let root = Context::new();
        let built = Arc::new(AtomicU32::new(0));
        let spec = service_async::<Foo, (), _, _>("foo-async", Inject::new(["database"]), {
            let built = built.clone();
            move |_ctx: &Context, _config: &Arc<()>| {
                let built = built.clone();
                async move {
                    built.store(1, Ordering::SeqCst);
                    Ok(Foo)
                }
            }
        });
        let fiber = spec.register(&root, Some(Arc::new(())));
        assert_eq!(fiber.state(), FiberState::Pending);
        assert_eq!(built.load(Ordering::SeqCst), 0);

        drop(root.provide_named("database", Arc::new(7_u32)).unwrap());
        fiber.wait().await.unwrap();
        assert_eq!(built.load(Ordering::SeqCst), 1);
        assert!(root.get::<Foo>().is_some());
    }
    .await;
}

/// The provider-attached serializer travels with the store entry: typed
/// services opt in through `Service::to_json_value`, untyped values through
/// `provide_named_with_json`, and `set_named` keeps the serializer on updates.
#[tokio::test(flavor = "current_thread")]
async fn attached_serializer_travels_with_value() {
    async {
        struct JsonService;

        impl Service for JsonService {
            const NAME: &'static str = "json-service";

            fn to_json_value(&self) -> Option<String> {
                Some("{\"ok\":true}".to_string())
            }
        }

        let root = Context::new();
        root.provide(Arc::new(JsonService)).unwrap();
        let serializer = root.serializer_of("json-service").expect("attached");
        let value = root.get_named("json-service").unwrap();
        assert_eq!(serializer(value.as_ref()).as_deref(), Some("{\"ok\":true}"));

        let explicit: cordis_core::ValueSerializer = Arc::new(|raw: &dyn std::any::Any| {
            raw.downcast_ref::<i32>()
                .map(std::string::ToString::to_string)
        });
        root.provide_named_with_json("count", Arc::new(1_i32), explicit)
            .unwrap();
        assert_eq!(
            root.serializer_of("count")
                .and_then(|s| s(root.get_named("count").unwrap().as_ref()))
                .as_deref(),
            Some("1")
        );

        root.set_named("count", Arc::new(2_i32)).unwrap();
        assert_eq!(
            root.serializer_of("count")
                .and_then(|s| s(root.get_named("count").unwrap().as_ref()))
                .as_deref(),
            Some("2"),
            "set_named must preserve the attached serializer"
        );

        // `provide_named_with_options` composes a check and a serializer in
        // one registration (the combination no single convenience method
        // covers).
        let checked = Arc::new(AtomicU32::new(0));
        let check = {
            let checked = checked.clone();
            Arc::new(move |_ctx: &Context| {
                checked.store(checked.load(Ordering::SeqCst) + 1, Ordering::SeqCst);
                true
            }) as cordis_core::context::ServiceCheck
        };
        let to_json: cordis_core::ValueSerializer = Arc::new(|raw: &dyn std::any::Any| {
            raw.downcast_ref::<bool>()
                .map(std::string::ToString::to_string)
        });
        root.provide_named_with_options(
            "checked-json",
            Arc::new(true),
            cordis_core::ProvideOptions {
                check: Some(check),
                to_json: Some(to_json),
                ..cordis_core::ProvideOptions::default()
            },
        )
        .unwrap();
        assert_eq!(
            root.serializer_of("checked-json")
                .and_then(|s| s(root.get_named("checked-json").unwrap().as_ref()))
                .as_deref(),
            Some("true")
        );
        // A dependent fiber's re-check invokes the attached check.
        let _consumer = root.inject(
            &["checked-json"],
            Arc::new(|_ctx: &Context, _config| Effect::None),
        );
        assert!(
            checked.load(Ordering::SeqCst) >= 1,
            "check must be attached"
        );
    }
    .await;
}
