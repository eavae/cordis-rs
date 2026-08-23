//! EntryGroup and the Group plugin.

use parking_lot::Mutex;
use std::any::Any;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

use cordis_core::{Context, Effect, sync_disposer};
use cordis_loader::{EntryOptions, Loader, PartialEntryOptions};

fn group_opts(id: &str, config: Vec<EntryOptions>) -> EntryOptions {
    EntryOptions {
        id: id.to_string(),
        name: "@cordisjs/plugin-group".to_string(),
        config: Some(serde_yaml_ng::to_value(config).unwrap()),
        group: Some(true),
        disabled: None,
        inject: None,
        isolate: None,
        intercept: None,
        extra: HashMap::default(),
    }
}

fn foo_opts() -> EntryOptions {
    EntryOptions {
        id: String::new(),
        name: "foo".to_string(),
        config: None,
        group: None,
        disabled: None,
        inject: None,
        isolate: None,
        intercept: None,
        extra: HashMap::default(),
    }
}

#[tokio::test(flavor = "current_thread")]
async fn group_initialize_and_disable_chain() {
    async {
        let root = Context::new();
        let loader = Loader::new(&root);
        let foo_count = Arc::new(AtomicU32::new(0));
        let dispose_count = Arc::new(AtomicU32::new(0));
        let foo_count_apply = foo_count.clone();
        let dispose_count_apply = dispose_count.clone();
        loader.mock(
            "foo",
            Arc::new(move |_ctx: &Context, _config| {
                foo_count_apply.store(foo_count_apply.load(Ordering::SeqCst) + 1, Ordering::SeqCst);
                let dispose_count = dispose_count_apply.clone();
                Effect::Disposer(sync_disposer(move || {
                    dispose_count.store(dispose_count.load(Ordering::SeqCst) + 1, Ordering::SeqCst);
                }))
            }),
        );
        let tree = loader.tree_handle();

        let outer = tree.create(group_opts("", vec![foo_opts()]), None, 0).await;
        tree.await_tree().await;

        eprintln!(
            "[test] after outer: {:?}",
            tree.entries().iter().map(|e| e.id()).collect::<Vec<_>>()
        );
        eprintln!(
            "[test] outer subgroup len: {:?}",
            outer.subgroup().map(|sg| sg.entries.len())
        );
        let inner = tree
            .create(group_opts("", vec![foo_opts()]), Some(&outer.id()), 0)
            .await;
        tree.await_tree().await;

        assert_eq!(foo_count.load(Ordering::SeqCst), 2);
        assert_eq!(dispose_count.load(Ordering::SeqCst), 0);
        assert_eq!(tree.entries().len(), 4);

        // Disable the inner group: its subtree unloads.
        tree.update_entry(
            &inner.id(),
            PartialEntryOptions {
                disabled: Some(true),
                ..Default::default()
            },
        )
        .expect("update_entry");
        tree.await_tree().await;
        assert_eq!(foo_count.load(Ordering::SeqCst), 2);
        assert_eq!(dispose_count.load(Ordering::SeqCst), 1);
        assert_eq!(tree.entries().len(), 4);

        // Disable the outer group: its subtree (inner's foo) unloads too,
        // but the inner's foo was already disposed.
        tree.update_entry(
            &outer.id(),
            PartialEntryOptions {
                disabled: Some(true),
                ..Default::default()
            },
        )
        .expect("update_entry");
        tree.await_tree().await;
        assert_eq!(foo_count.load(Ordering::SeqCst), 2);
        eprintln!(
            "[test] after disable outer entries: {:?}",
            tree.entries().iter().map(|e| e.id()).collect::<Vec<_>>()
        );
        let outer_entry = tree.resolve(&outer.id()).unwrap();
        eprintln!(
            "[test] outer subgroup: {:?}",
            outer_entry.subgroup().map(|sg| sg.entries.len())
        );
        assert_eq!(tree.entries().len(), 4);

        // Enable inner only: outer still disabled, nothing applies.
        tree.update_entry(
            &inner.id(),
            PartialEntryOptions {
                disabled: Some(false),
                ..Default::default()
            },
        )
        .expect("update_entry");
        tree.await_tree().await;
        assert_eq!(foo_count.load(Ordering::SeqCst), 2);

        // Enable outer: both foo entries apply again.
        tree.update_entry(
            &outer.id(),
            PartialEntryOptions {
                disabled: Some(false),
                ..Default::default()
            },
        )
        .expect("update_entry");
        tree.await_tree().await;
        // The outer re-read reconciles against its own config: the
        // dynamically-added inner group is dropped (mirrors TS
        // `group.update(config)` replacing `this.data`).
        assert_eq!(foo_count.load(Ordering::SeqCst), 3);
        assert_eq!(tree.entries().len(), 2);
    }
    .await;
}

#[tokio::test(flavor = "current_thread")]
async fn read_group_removes_group_with_subtree() {
    async {
        let root = Context::new();
        let loader = Loader::new(&root);
        let tree = loader.tree_handle();
        let foo_count = Arc::new(AtomicU32::new(0));
        let dispose_count = Arc::new(AtomicU32::new(0));
        let foo_count_apply = foo_count.clone();
        let dispose_count_apply = dispose_count.clone();
        loader.mock(
            "foo",
            Arc::new(move |_ctx: &Context, _config| {
                foo_count_apply.store(foo_count_apply.load(Ordering::SeqCst) + 1, Ordering::SeqCst);
                let dispose_count = dispose_count_apply.clone();
                Effect::Disposer(sync_disposer(move || {
                    dispose_count.store(dispose_count.load(Ordering::SeqCst) + 1, Ordering::SeqCst);
                }))
            }),
        );

        // A group with one child, read through the group plugin.
        let g = tree
            .create(group_opts("G", vec![foo_opts()]), None, 0)
            .await;
        tree.await_tree().await;
        assert_eq!(tree.entries().len(), 2);
        assert_eq!(foo_count.load(Ordering::SeqCst), 1);

        let g_id = g.id();
        let foo = g
            .subgroup()
            .expect("subgroup")
            .entries
            .get(0)
            .cloned()
            .expect("child");
        let foo_id = foo.id();
        let foo_short = foo_id.rsplit(':').next().unwrap().to_string();

        // Re-reading the root without `G` removes the group and its whole
        // subtree: entries, indexes and fibers.
        let root_group = tree.resolve_group(None).expect("root group");
        loader.read_group(&root_group, vec![]).await;
        tree.await_tree().await;

        assert_eq!(tree.entries().len(), 0);
        assert!(tree.resolve(&g_id).is_err());
        assert!(tree.resolve(&foo_id).is_err());
        assert!(tree.resolve(&foo_short).is_err());
        assert_eq!(foo_count.load(Ordering::SeqCst), 1);
        assert_eq!(dispose_count.load(Ordering::SeqCst), 1);
    }
    .await;
}

#[tokio::test(flavor = "current_thread")]
async fn group_stop_disposes_subtree() {
    async {
        let root = Context::new();
        let loader = Loader::new(&root);
        let dispose_count = Arc::new(AtomicU32::new(0));
        let dispose_count_apply = dispose_count.clone();
        loader.mock(
            "foo",
            Arc::new(move |_ctx: &Context, _config| {
                let dispose_count = dispose_count_apply.clone();
                Effect::Disposer(sync_disposer(move || {
                    dispose_count.store(dispose_count.load(Ordering::SeqCst) + 1, Ordering::SeqCst);
                }))
            }),
        );
        let tree = loader.tree_handle();
        let outer = tree.create(group_opts("", vec![foo_opts()]), None, 0).await;
        tree.await_tree().await;
        assert_eq!(dispose_count.load(Ordering::SeqCst), 0);

        // Disposing the group entry's fiber stops the whole subtree.
        loader.expect_fiber(&outer.id()).dispose().await;
        tree.await_tree().await;
        assert_eq!(dispose_count.load(Ordering::SeqCst), 1);
    }
    .await;
}

/// Removing a group entry stops its whole subtree: children created inside
/// the group *after* it settled are taken out of the tree and their fibers
/// disposed (the group's stop disposer only sees its apply-time snapshot, so
/// removal itself must collect and dispose the current children).
#[tokio::test(flavor = "current_thread")]
async fn remove_group_disposes_late_children() {
    async {
        let root = Context::new();
        let loader = Loader::new(&root);
        let dispose_count = Arc::new(AtomicU32::new(0));
        let dispose_count_apply = dispose_count.clone();
        loader.mock(
            "foo",
            Arc::new(move |_ctx: &Context, _config| {
                let dispose_count = dispose_count_apply.clone();
                Effect::Disposer(sync_disposer(move || {
                    dispose_count.store(dispose_count.load(Ordering::SeqCst) + 1, Ordering::SeqCst);
                }))
            }),
        );
        let tree = loader.tree_handle();
        let group = tree.create(group_opts("", vec![]), None, 0).await;
        tree.await_tree().await;
        // Created after the group settled, so it is absent from the group's
        // apply-time stop snapshot.
        let child = tree.create(foo_opts(), Some(&group.id()), 0).await;
        tree.await_tree().await;
        assert_eq!(tree.entries().len(), 2);

        tree.remove(&group.id()).expect("remove group");
        tree.await_tree().await;

        assert_eq!(tree.entries().len(), 0);
        assert!(tree.resolve(&child.id()).is_err());
        assert!(
            child.fiber.lock().is_none(),
            "removed subtree entries must not keep a fiber"
        );
        assert_eq!(dispose_count.load(Ordering::SeqCst), 1);
    }
    .await;
}

/// Moving an entry into a group that has been removed returns an error
/// instead of panicking (the fallible contract of `move_entry`), and the
/// entry stays where it was.
#[tokio::test(flavor = "current_thread")]
async fn move_into_removed_group_errors() {
    async {
        let root = Context::new();
        let loader = Loader::new(&root);
        loader.mock("foo", Arc::new(|_ctx: &Context, _config| Effect::None));
        let tree = loader.tree_handle();
        let group = tree.create(group_opts("", vec![]), None, 0).await;
        let victim = tree.create(foo_opts(), None, 0).await;
        tree.await_tree().await;
        tree.remove(&group.id()).expect("remove group");
        tree.await_tree().await;

        let error = tree
            .move_entry(&victim.id(), Some(&group.id()))
            .expect_err("move into a removed group must fail");
        assert!(error.contains("cannot resolve parent group"), "{error}");
        assert!(tree.resolve(&victim.id()).is_ok());
        assert_eq!(tree.entries().len(), 1);
    }
    .await;
}

#[tokio::test(flavor = "current_thread")]
async fn group_plugin_selection_follows_entry_name() {
    async {
        let root = Context::new();
        let loader = Loader::new(&root);
        let applied = Arc::new(AtomicU32::new(0));
        let applied_apply = applied.clone();
        loader.mock(
            "not-a-group",
            Arc::new(move |_ctx: &Context, _config| {
                applied_apply.store(applied_apply.load(Ordering::SeqCst) + 1, Ordering::SeqCst);
                Effect::None
            }),
        );
        let tree = loader.tree_handle();

        // `group: true` only carries container lifecycle semantics: the
        // entry still imports `options.name` (mirrors the TS loader).
        let flagged = tree
            .create(
                EntryOptions {
                    name: "not-a-group".to_string(),
                    config: None,
                    group: Some(true),
                    ..group_opts("", Vec::new())
                },
                None,
                0,
            )
            .await;
        tree.await_tree().await;
        assert_eq!(applied.load(Ordering::SeqCst), 1);
        assert!(
            flagged.subgroup().is_none(),
            "the group builtin must not apply for a non-group name"
        );

        // Conversely, naming the group builtin applies it even without the
        // `group: true` flag.
        let named = tree
            .create(
                EntryOptions {
                    name: "@cordisjs/plugin-group".to_string(),
                    config: Some(serde_yaml_ng::to_value(Vec::<EntryOptions>::new()).unwrap()),
                    group: None,
                    ..group_opts("", Vec::new())
                },
                None,
                0,
            )
            .await;
        tree.await_tree().await;
        assert_eq!(applied.load(Ordering::SeqCst), 1);
        assert!(
            named.subgroup().is_some(),
            "the group builtin must apply when selected by name"
        );
    }
    .await;
}

#[tokio::test(flavor = "current_thread")]
async fn user_plugin_overrides_builtin_group_alias() {
    async {
        let root = Context::new();
        let loader = Loader::new(&root);
        let applied = Arc::new(AtomicU32::new(0));
        let applied_apply = applied.clone();
        loader.mock(
            "@cordisjs/plugin-group",
            Arc::new(move |_ctx: &Context, _config| {
                applied_apply.store(applied_apply.load(Ordering::SeqCst) + 1, Ordering::SeqCst);
                Effect::None
            }),
        );
        let tree = loader.tree_handle();
        let entry = tree
            .create(
                EntryOptions {
                    name: "@cordisjs/plugin-group".to_string(),
                    config: Some(serde_yaml_ng::to_value(Vec::<EntryOptions>::new()).unwrap()),
                    group: Some(true),
                    ..group_opts("", Vec::new())
                },
                None,
                0,
            )
            .await;
        tree.await_tree().await;
        assert_eq!(applied.load(Ordering::SeqCst), 1);
        assert!(
            entry.subgroup().is_none(),
            "a user-registered plugin must shadow the builtin group alias"
        );
    }
    .await;
}

#[tokio::test(flavor = "current_thread")]
async fn group_config_stays_raw_and_children_evaluate() {
    async {
        let root = Context::new();
        let loader = Loader::new(&root);
        let sink = Arc::new(Mutex::new(None));
        let sink_apply = sink.clone();
        loader.mock(
            "foo",
            Arc::new(move |_ctx: &Context, config: &Arc<dyn Any + Send + Sync>| {
                if let Some(value) = config.downcast_ref::<serde_yaml_ng::Value>() {
                    *sink_apply.lock() = value.as_str().map(String::from);
                }
                Effect::None
            }),
        );
        let tree = loader.tree_handle();
        let child = EntryOptions {
            name: "foo".to_string(),
            config: Some(
                serde_yaml_ng::from_str("!expr env(\"CORDIS_LOADER_TEST_MISSING\") or \"Hi\"")
                    .unwrap(),
            ),
            ..foo_opts()
        };
        let outer = tree.create(group_opts("", vec![child]), None, 0).await;
        tree.await_tree().await;
        // The group's own config is passed through raw (it is a list of
        // entry options), while each child entry evaluates `!expr` when it
        // applies.
        assert_eq!(sink.lock().as_deref(), Some("Hi"));
        assert!(
            outer.subgroup().is_some(),
            "the group builtin must still apply"
        );
    }
    .await;
}
