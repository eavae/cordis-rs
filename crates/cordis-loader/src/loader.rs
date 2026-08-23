//! The Loader service.

use parking_lot::Mutex;
use std::any::Any;
use std::ops::Deref;
use std::sync::Arc;

use cordis_core::{
    ApplyFn, ConfigValidator, Context, Effect, EventOptions, Fiber, Plugin, PluginSpec, Service,
    ValidationError, async_callback, sync_callback,
};

use crate::context_bridge::PluginHandlePtr;
use crate::entry::{Entry, EntryOptions, EntryTree, PartialEntryOptions};
use crate::evaluator::{ConfigEvaluator, EvalEnv};
use crate::group_tree::{
    CommitError, CommitOutcome, EntryGroup, IndexDeltas, PlannedChange, StructuralChange,
    TreeState, group_owner_key, live_group_chain, plan_remove, rebuild_group,
};
use crate::so::{NativePluginLoader, PluginArtifact, PluginLoader};

/// The plugin loader service (mirrors `Loader` in loader/index.ts).
pub struct Loader {
    /// The context the loader was created on (its own scope).
    pub ctx: Context,
    /// The underlying entry tree.
    pub tree: Arc<EntryTree>,
    /// Registered artifact loaders, consulted in order by
    /// [`Loader::load_plugins_from`]. New formats register a
    /// [`PluginLoader`] here instead of modifying the loader core.
    pub plugin_loaders: Mutex<Vec<Arc<dyn PluginLoader>>>,
    /// `CORDIS_SHARED` env data (mirrors `loader.envData`).
    pub env_data: serde_json::Value,
    /// The base url exposed to `!expr` as `base_url()` (defaults to the
    /// current working directory; mirrors `ctx.baseUrl` in the TS loader).
    base_url: Mutex<String>,
}

impl Service for Loader {
    const NAME: &'static str = "loader";
}

impl Deref for Loader {
    type Target = EntryTree;

    fn deref(&self) -> &Self::Target {
        &self.tree
    }
}

impl Loader {
    /// Creates a loader on `ctx`, provides `ctx.loader` and registers the
    /// internal hooks (write-back, reload log, self-dispose).
    pub fn new(ctx: &Context) -> Arc<Self> {
        let shared = std::env::var("CORDIS_SHARED").ok();
        Self::with_shared(ctx, shared)
    }

    /// Creates a loader with explicit `CORDIS_SHARED` data.
    pub fn with_shared(ctx: &Context, shared: Option<String>) -> Arc<Self> {
        let env_data = shared
            .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok())
            .unwrap_or_else(|| serde_json::json!({}));
        let tree = EntryTree::new(ctx);
        let loader = Arc::new(Self {
            ctx: ctx.clone(),
            tree,
            plugin_loaders: Mutex::new(vec![Arc::new(NativePluginLoader)]),
            env_data,
            base_url: Mutex::new(
                std::env::current_dir()
                    .map_or_else(|_| ".".to_string(), |path| path.display().to_string()),
            ),
        });
        let group_plugin = group_plugin(&loader);
        loader.tree.builtins.rcu(|builtins| {
            let mut next = (**builtins).clone();
            next.insert(
                "@cordisjs/plugin-group".to_string(),
                PluginSpec::new(group_plugin.clone(), None),
            );
            Arc::new(next)
        });

        // The loader service carries its availability check: while tasks are
        // pending under the `await` intercept, dependent fibers stay pending
        // (mirrors `ctx.reflect.provide('loader', this, this[Service.check])`).
        let loader_check = loader.clone();
        drop(
            ctx.provide_named_with_check(
                "loader",
                loader.clone(),
                Some(Arc::new(move |_ctx: &Context| loader_check.is_available())),
            )
            .unwrap(),
        );
        loader.register_internal_hooks();
        loader
    }

    /// Registers an additional artifact loader (e.g. for a future `.wasm`
    /// format). Consulted after the built-in native loader.
    pub fn register_plugin_loader(&self, loader: Arc<dyn PluginLoader>) {
        self.plugin_loaders.lock().push(loader);
    }

    /// The evaluation environment for `!expr` config expressions: the host
    /// platform, the loader's base url and the process environment.
    pub fn eval_env(&self) -> EvalEnv {
        EvalEnv {
            platform: platform_name(),
            base_url: self.base_url.lock().clone(),
            env_vars: std::env::vars().collect(),
        }
    }

    /// Overrides the base url used by `!expr` `base_url()`.
    pub fn set_base_url(&self, base_url: impl Into<String>) {
        *self.base_url.lock() = base_url.into();
    }

    /// Overrides the config expression evaluator used for `!expr` in entry
    /// configs (defaults to [`crate::MinijinjaEvaluator`]).
    ///
    /// A custom [`ConfigEvaluator`] (or a
    /// [`MinijinjaEvaluator`](crate::MinijinjaEvaluator) extended with
    /// [`with_function`](crate::MinijinjaEvaluator::with_function) functions)
    /// replaces the default without modifying the loader core.
    pub fn set_config_evaluator(&self, evaluator: Arc<dyn ConfigEvaluator>) {
        self.tree.set_evaluator(evaluator);
    }

    /// Returns the underlying tree handle.
    pub fn tree_handle(&self) -> Arc<EntryTree> {
        Arc::clone(&self.tree)
    }

    fn register_internal_hooks(self: &Arc<Self>) {
        // internal/update write-back hook: plugin self-updates write back to
        // the entry options.
        let loader = self.clone();
        drop(
            self.ctx
                .on(
                    "internal/update",
                    async_callback(move |args, next| {
                        let loader = loader.clone();
                        async move {
                            let no_save = args[1].downcast_ref::<bool>().copied().unwrap_or(false);
                            let fiber = args[2].clone().downcast::<Fiber>().ok();
                            let next =
                                next.expect("internal/update listener invoked without `next`");
                            if let Some(fiber) = fiber
                                && !no_save
                                && let Some(entry) = loader.find_entry_for_fiber(&fiber)
                                && !Loader::fiber_is_root_of(&entry, &fiber)
                                && let Ok(config) =
                                    args[0].clone().downcast::<serde_yaml_ng::Value>()
                            {
                                let mut options = entry.options.lock().clone();
                                options.config = Some((*config).clone());
                                *entry.options.lock() = options;
                                entry.tree.write();
                            }
                            let _ = next.next().await;
                            Ok(None)
                        }
                    }),
                    EventOptions {
                        prepend: true,
                        global: true,
                    },
                )
                .unwrap(),
        );

        // Reload log hook (global, non-prepend).
        let loader = self.clone();
        drop(
            self.ctx
                .on(
                    "internal/update",
                    async_callback(move |args, next| {
                        let loader = loader.clone();
                        async move {
                            let no_save = args[1].downcast_ref::<bool>().copied().unwrap_or(false);
                            let fiber = args[2].clone().downcast::<Fiber>().ok();
                            let next =
                                next.expect("internal/update listener invoked without `next`");
                            if !no_save
                                && let Some(fiber) = fiber
                                && let Some(entry) = loader.find_entry_for_fiber(&fiber)
                                && !Loader::fiber_is_root_of(&entry, &fiber)
                            {
                                loader.show_log("reload", &entry);
                            }
                            let _ = next.next().await;
                            Ok(None)
                        }
                    }),
                    EventOptions {
                        prepend: false,
                        global: true,
                    },
                )
                .unwrap(),
        );

        // internal/plugin self-dispose hook.
        let loader = self.clone();
        drop(
            self.ctx
                .on(
                    "internal/plugin",
                    sync_callback(move |args| {
                        let fiber = args[0].clone().downcast::<Fiber>().ok();
                        let Some(fiber) = fiber else {
                            return Ok(None);
                        };
                        // Merging entry-level inject happens on fiber
                        // creation; the entry is reachable from the root
                        // fiber's parent context.
                        if fiber.uid().is_some()
                            && let Some(entry) = loader.find_entry_for_parent(&fiber)
                        {
                            entry.merge_inject_into(&fiber);
                            return Ok(None);
                        }
                        // Only care about disposals (`uid` becomes None).
                        if fiber.uid().is_some() {
                            return Ok(None);
                        }
                        let Some(entry) = loader.find_entry_for_fiber(&fiber) else {
                            return Ok(None);
                        };
                        if entry.disabled() {
                            return Ok(None);
                        }
                        entry.options.lock().disabled = Some(true);
                        entry.tree.write();
                        Ok(None)
                    }),
                    EventOptions::default(),
                )
                .unwrap(),
        );
    }

    fn find_entry_for_fiber(&self, fiber: &Arc<Fiber>) -> Option<Arc<Entry>> {
        let parent = fiber.parent.as_ref()?;
        let state = self.tree.state.load_full();
        let entry = state.by_ctx.get(&parent.inner_ptr())?;
        // Only the entry's root fiber matches: child fibers share the parent
        // context but are not the published root fiber.
        entry
            .fiber
            .lock()
            .as_ref()
            .is_some_and(|root| Arc::ptr_eq(root, fiber))
            .then(|| entry.clone())
    }

    /// Finds the entry whose own context is `fiber`'s parent context (the
    /// entry's root fiber; mirrors `fiber.parent[Entry.key]`).
    fn find_entry_for_parent(&self, fiber: &Arc<Fiber>) -> Option<Arc<Entry>> {
        let parent = fiber.parent.as_ref()?;
        let state = self.tree.state.load_full();
        state.by_ctx.get(&parent.inner_ptr()).cloned()
    }

    /// Whether `fiber` is the root fiber of `entry` (mirrors
    /// `fiber.parent.fiber?.entry === fiber.entry`: child fibers under the
    /// same entry must not write back to the entry's config).
    fn fiber_is_root_of(entry: &Arc<Entry>, fiber: &Arc<Fiber>) -> bool {
        let Some(root) = entry.fiber.lock().clone() else {
            return false;
        };
        fiber
            .parent
            .as_ref()
            .is_some_and(|parent| Arc::ptr_eq(parent.fiber(), &root))
    }

    /// The builtin group plugin: syncs the entry's subgroup from its config.
    fn group_plugin_inner(self: &Arc<Self>) -> Plugin {
        let loader = self.clone();
        Plugin {
            is_group: true,
            name: Some("group".to_string()),
            inject: Vec::new(),
            apply: Arc::new(move |ctx: &Context, config: &Arc<dyn Any + Send + Sync>| {
                let fiber = ctx.fiber().clone();
                // `find_entry_for_fiber` can race the registration: the
                // apply task is spawned inside `registry_plugin`, before
                // `prepare_fiber` publishes `entry.fiber`. The fiber's
                // parent context is the entry's own context and is stable
                // from creation, so the parent lookup closes the window.
                if let Some(entry) = loader
                    .find_entry_for_parent(&fiber)
                    .or_else(|| loader.find_entry_for_fiber(&fiber))
                {
                    let configs: Vec<EntryOptions> = match config
                        .downcast_ref::<serde_yaml_ng::Value>()
                    {
                        Some(value) => serde_yaml_ng::from_value(value.clone()).unwrap_or_default(),
                        None => Vec::new(),
                    };
                    let subgroup = {
                        let existing = entry.subgroup();
                        if let Some(subgroup) = existing {
                            subgroup
                        } else {
                            loader.tree_handle().attach_subgroup(&entry)
                        }
                    };
                    // `Service.init` registers the stop disposer first.
                    // The disposer resolves the current subgroup node at
                    // stop time: structural snapshots are immutable, so the
                    // captured handle may be stale.
                    let stop_subgroup = subgroup.clone();
                    let stop_loader = loader.clone();
                    let _ = ctx.fiber().effect(
                        move || {
                            Effect::Disposer(cordis_core::sync_disposer(move || {
                                let subgroup = stop_loader.tree_handle().live_group(&stop_subgroup);
                                let entries: Vec<Arc<Entry>> =
                                    subgroup.entries.iter().cloned().collect();
                                for entry in entries {
                                    let fiber = entry.fiber.lock().clone();
                                    if let Some(fiber) = fiber {
                                        tokio::task::spawn(fiber.dispose());
                                    }
                                    *entry.fiber.lock() = None;
                                }
                            }))
                        },
                        "group.stop()",
                    );
                    let loader = loader.clone();
                    Effect::Async(Box::pin(async move {
                        loader.read_group(&subgroup, configs).await;
                        Ok(cordis_core::sync_disposer(|| {}))
                    }))
                } else {
                    Effect::None
                }
            }),
        }
    }

    /// Reads a config list and reconciles the tree (mirrors `tree.read`).
    pub async fn read(&self, configs: Vec<EntryOptions>) {
        let root = self.tree.state.load_full().root.clone();
        self.read_group(&root, configs).await;
    }

    /// Reconciles `configs` against the entries of `group`, creating,
    /// updating and disposing entries as needed (mirrors `tree.read` applied
    /// to a subgroup).
    pub async fn read_group(&self, group: &Arc<EntryGroup>, configs: Vec<EntryOptions>) {
        // Structural phase: reconcile membership in a single atomic commit.
        let (updates, created, removed, to_init) = {
            let mut updates: Vec<(Arc<Entry>, PartialEntryOptions)> = Vec::new();
            let mut created: Vec<Arc<Entry>> = Vec::new();
            let mut removed: Vec<Arc<Entry>> = Vec::new();
            let mut to_init: Vec<Arc<Entry>> = Vec::new();
            // The membership reconciliation must run against the committed
            // snapshot (rcu retries on contention), so it lives inside the
            // planner handed to the commit engine.
            let plan = |old: &TreeState| -> Result<Option<PlannedChange>, CommitError> {
                updates.clear();
                created.clear();
                removed.clear();
                to_init.clear();
                let (group, chain) = live_group_chain(old, group).expect("group");
                let mut next_entries: Vec<Arc<Entry>> = Vec::new();
                for options in &configs {
                    if options.group == Some(true) {
                        let mut options = options.clone();
                        self.tree.ensure_id(&mut options);
                        if let Some(existing) = Loader::find_matching(&group, &options) {
                            updates.push((
                                existing.clone(),
                                PartialEntryOptions::from_options(&options),
                            ));
                            next_entries.push(existing);
                        } else {
                            let entry =
                                Entry::new(self.tree_handle(), group.clone(), options.clone());
                            created.push(entry.clone());
                            next_entries.push(entry);
                        }
                        continue;
                    }
                    if let Some(existing) = Loader::find_matching(&group, options) {
                        updates
                            .push((existing.clone(), PartialEntryOptions::from_options(options)));
                        next_entries.push(existing);
                    } else {
                        let mut options = options.clone();
                        self.tree.ensure_id(&mut options);
                        let entry = Entry::new(self.tree_handle(), group.clone(), options.clone());
                        created.push(entry.clone());
                        next_entries.push(entry);
                    }
                }
                let local_removed: Vec<Arc<Entry>> = group
                    .entries
                    .iter()
                    .filter(|entry| !next_entries.iter().any(|next| Arc::ptr_eq(next, entry)))
                    .cloned()
                    .collect();
                let mut final_entries: im::Vector<Arc<Entry>> = group
                    .entries
                    .iter()
                    .filter(|entry| !local_removed.iter().any(|gone| Arc::ptr_eq(gone, entry)))
                    .cloned()
                    .collect();
                for entry in &created {
                    final_entries.push_back(entry.clone());
                }
                let change = StructuralChange {
                    chain,
                    apply: Box::new(move |node| {
                        rebuild_group(node, final_entries.clone(), node.subgroups.clone())
                    }),
                };
                let mut changes = vec![change];
                let mut index = IndexDeltas::default();
                for entry in &local_removed {
                    // Removal mirrors `GroupOp::RemoveEntry`: the whole
                    // subtree leaves the tree, its indexes are cleaned, and
                    // its fibers are disposed with the removed entry's.
                    let planned = plan_remove(old, entry)
                        .expect("removed entry in tree")
                        .expect("remove always plans");
                    changes.extend(planned.changes);
                    index.parent_of.extend(planned.index.parent_of);
                    index.short_ids.extend(planned.index.short_ids);
                    index.by_ctx.extend(planned.index.by_ctx);
                    index.groups.extend(planned.index.groups);
                    if let CommitOutcome::Applied {
                        removed: subtree, ..
                    } = planned.outcome
                    {
                        removed.extend(subtree);
                    }
                }
                for entry in &created {
                    index
                        .parent_of
                        .push((entry.key, Some(group_owner_key(&group))));
                    index
                        .short_ids
                        .push((entry.short_id.clone(), Some(entry.clone())));
                    index
                        .by_ctx
                        .push((entry.ctx.inner_ptr(), Some(entry.clone())));
                }
                removed.extend(local_removed);
                to_init.extend(
                    next_entries
                        .iter()
                        .filter(|entry| entry.fiber.lock().is_none())
                        .cloned(),
                );
                Ok(Some(PlannedChange {
                    changes,
                    index,
                    outcome: CommitOutcome::default(),
                }))
            };
            self.tree.state.commit_with(plan).expect("group");
            (updates, created, removed, to_init)
        };

        // Post-commit phase (no lock): option updates may run user callbacks,
        // removed fibers are disposed as counted tasks, new entries init.
        for (entry, options) in updates {
            entry.update(options, false, true);
        }
        for entry in &created {
            let options = PartialEntryOptions::from_options(&entry.options.lock().clone());
            entry.update(options, true, false);
        }
        for entry in &removed {
            let fiber = entry.detach_and_clear_fiber();
            if let Some(fiber) = fiber {
                self.tree.spawn_dispose(fiber);
            }
        }
        for entry in to_init {
            entry.init().await;
        }
    }

    /// Finds an existing entry by id, or by name when the new id is
    /// auto-generated (keeps structure stable across re-reads).
    fn find_matching(group: &Arc<EntryGroup>, options: &EntryOptions) -> Option<Arc<Entry>> {
        group
            .entries
            .iter()
            .find(|entry| {
                if !options.id.is_empty() {
                    entry.short_id.as_ref() == options.id.as_str()
                } else {
                    entry.options.lock().name == options.name
                        && entry.options.lock().group == options.group
                }
            })
            .cloned()
    }

    /// Registers a mock plugin under a name (test helper, mirrors `mock`).
    pub fn mock(&self, name: &str, apply: ApplyFn) -> String {
        self.mock_with_inject(name, Vec::new(), apply)
    }

    /// Registers a mock plugin with an inject list (test helper).
    pub fn mock_with_inject(&self, name: &str, inject: Vec<String>, apply: ApplyFn) -> String {
        let plugin = Plugin {
            is_group: false,
            name: None,
            inject: inject.into_iter().map(|name| (name, None)).collect(),
            apply,
        };
        self.tree.plugins.rcu(|plugins| {
            let mut next = (**plugins).clone();
            next.insert(name.to_string(), PluginSpec::new(plugin.clone(), None));
            Arc::new(next)
        });
        name.to_string()
    }

    /// Registers a loaded plugin artifact into the tree under its metadata
    /// name. The plugin's config validator and apply entry are bridged into
    /// a core [`PluginSpec`]: `plugin_validate_config` runs as the spec's
    /// validator, so a rejected config never creates or restarts a fiber.
    ///
    /// Registration works for any [`PluginArtifact`], so a new artifact
    /// format is supported without modifying the loader.
    pub fn register_plugin_artifact(
        &self,
        artifact: &dyn PluginArtifact,
    ) -> Result<String, String> {
        let metadata = artifact
            .metadata()
            .ok_or_else(|| "plugin does not export plugin_meta".to_string())??;
        let apply_entry = artifact.apply();
        let handle = artifact
            .handle_ptr()
            .ok_or_else(|| "plugin instance is not created".to_string())?;
        let handle = PluginHandlePtr(handle);
        let name = metadata.name.clone();
        let validator = artifact.validator().map(|validate| {
            let name_for_error = name.clone();
            let validator: ConfigValidator = Arc::new(move |config| {
                let config = config
                    .downcast_ref::<serde_yaml_ng::Value>()
                    .cloned()
                    .unwrap_or(serde_yaml_ng::Value::Null);
                let json = serde_json::to_string(&config).unwrap_or_else(|_| "null".to_string());
                let json = std::ffi::CString::new(json).expect("config has no NUL");
                if unsafe { validate(json.as_ptr()) } != 0 {
                    return Err(ValidationError::new(format!(
                        "config rejected by plugin {name_for_error}"
                    )));
                }
                Ok(())
            });
            validator
        });
        let name_for_apply = name.clone();
        let apply: ApplyFn = Arc::new(move |ctx: &Context, config: &Arc<dyn Any + Send + Sync>| {
            let handle = handle.get();
            let config = config
                .downcast_ref::<serde_yaml_ng::Value>()
                .cloned()
                .unwrap_or(serde_yaml_ng::Value::Null);
            let json = serde_json::to_string(&config).unwrap_or_else(|_| "null".to_string());
            let json = std::ffi::CString::new(json).expect("config has no NUL");
            if let Some(apply_entry) = apply_entry {
                if !crate::context_bridge::is_handle_live(handle) {
                    return Effect::Error(
                        format!("plugin {name_for_apply} instance is disposed").into(),
                    );
                }
                // SAFETY: the handle came from plugin_create and stays valid
                // while the owning SoPlugin is alive (held by the tree).
                // The session binds the handle to this fiber's context for
                // the duration of the call.
                crate::context_bridge::with_session(handle, ctx, || {
                    // SAFETY: handle and vtable are valid (live check above).
                    unsafe { apply_entry(handle, json.as_ptr()) };
                });
            }
            Effect::None
        });
        let spec = PluginSpec::new(
            Plugin {
                is_group: false,
                name: Some(name.clone()),
                inject: metadata
                    .inject
                    .iter()
                    .map(|name| (name.clone(), None))
                    .collect(),
                apply,
            },
            validator,
        );
        self.tree.plugins.rcu(|plugins| {
            let mut next = (**plugins).clone();
            next.insert(name.clone(), spec.clone());
            Arc::new(next)
        });
        Ok(name)
    }

    /// Loads every plugin artifact under `dir` using the registered
    /// [`PluginLoader`]s, creates each plugin instance and registers it in
    /// the tree.
    ///
    /// The returned artifacts must be kept alive by the caller (they own the
    /// plugin instances and keep the libraries mapped). `log` is the host
    /// log callback handed to each plugin's vtable.
    pub fn load_plugins_from(
        &self,
        dir: &std::path::Path,
        log: extern "C" fn(*const std::ffi::c_char),
    ) -> Result<Vec<Box<dyn PluginArtifact>>, String> {
        if !dir.exists() {
            return Ok(Vec::new());
        }
        let loaders = self.plugin_loaders.lock();
        let mut artifacts = Vec::new();
        for entry in std::fs::read_dir(dir).map_err(|error| error.to_string())? {
            let entry = entry.map_err(|error| error.to_string())?;
            let path = entry.path();
            let Some(loader) = loaders.iter().find(|loader| loader.can_load(&path)) else {
                continue;
            };
            // SAFETY: each artifact is only used on the calling thread.
            let mut artifact = unsafe { loader.load(&path) }.map_err(|error| error.to_string())?;
            artifact
                .initialize(log)
                .map_err(|error| format!("{error} for {}", path.display()))?;
            let name = self.register_plugin_artifact(&*artifact)?;
            self.ctx
                .logger()
                .info(format!("loaded plugin {name} ({})", path.display()));
            artifacts.push(artifact);
        }
        Ok(artifacts)
    }

    /// The fiber of the entry with the given id (test helper).
    pub fn expect_fiber(&self, id: &str) -> Arc<Fiber> {
        self.tree
            .entries()
            .into_iter()
            .find(|entry| entry.id() == id)
            .and_then(|entry| entry.fiber.lock().clone())
            .expect("entry fiber")
    }

    /// The raw options of every entry in the tree (test helper, mirrors
    /// `loader.data`).
    pub fn entry_options(&self) -> Vec<EntryOptions> {
        self.tree
            .entries()
            .iter()
            .map(|entry| entry.options.lock().clone())
            .collect()
    }

    /// The id of the entry owning `fiber` (mirrors `loader.locate`).
    pub fn entry_id_of(&self, fiber: &Arc<Fiber>) -> Option<String> {
        self.tree.entries().into_iter().find_map(|entry| {
            let matches = entry
                .fiber
                .lock()
                .as_ref()
                .is_some_and(|candidate| Arc::ptr_eq(candidate, fiber));
            if matches { Some(entry.id()) } else { None }
        })
    }

    /// Whether the loader is currently available (mirrors `Loader.check`).
    ///
    /// The loader is unavailable while tasks are pending when the `await`
    /// intercept is enabled, so dependent fibers stay `PENDING`.
    pub fn is_available(&self) -> bool {
        let await_config = self
            .ctx
            .resolve_config::<LoaderIntercept>("loader", None, None)
            .await_enabled;
        !(await_config && self.tree.get_tasks() > 0)
    }

    /// Logs an apply/reload message when logs are enabled.
    pub fn show_log(&self, r#type: &str, entry: &Entry) {
        let is_group = entry.options.lock().group == Some(true);
        if is_group || !self.enable_logs {
            return;
        }
        self.ctx
            .logger()
            .named("loader")
            .info(format!("{type} plugin {}", entry.options.lock().name));
    }
}

/// Returns the builtin group plugin bound to `loader` (the Rust counterpart
/// of the `Group` class in the TS loader). Re-exported by
/// `cordis-plugin-group`, mirroring the TS `@cordisjs/plugin-group` package.
pub fn group_plugin(loader: &Arc<Loader>) -> Plugin {
    loader.group_plugin_inner()
}

/// The TS-compatible platform name used by `!expr` (`darwin`/`win32`/`linux`).
fn platform_name() -> String {
    match std::env::consts::OS {
        "macos" => "darwin".to_string(),
        "windows" => "win32".to_string(),
        other => other.to_string(),
    }
}

/// The `loader` intercept config (mirrors `Loader.Intercept`).
#[derive(Clone, Debug, Default)]
pub struct LoaderIntercept {
    await_enabled: bool,
}

impl LoaderIntercept {
    /// An intercept that makes the loader unavailable while tasks are pending.
    pub fn awaiting() -> Self {
        Self {
            await_enabled: true,
        }
    }
}

impl cordis_core::Config for LoaderIntercept {
    fn merge(&self, other: &Self) -> Self {
        Self {
            await_enabled: other.await_enabled || self.await_enabled,
        }
    }
}
