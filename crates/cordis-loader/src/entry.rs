//! Entry, EntryGroup and EntryTree.

use parking_lot::Mutex;
use std::any::Any;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

use arc_swap::ArcSwap;

use cordis_core::{Context, Fiber, Plugin, PluginSpec};
use serde::{Deserialize, Serialize};
use tokio::sync::Notify;

use crate::evaluator::{ConfigEvaluator, MinijinjaEvaluator, evaluate_config};

/// The tree's write callback (config write-back).
pub type WriteCallback = Arc<dyn Fn() + Send + Sync>;

/// A single entry's options (mirrors `EntryOptions` in entry.ts).
///
/// # Field admission rule
///
/// Typed fields are reserved for attributes the loader core must interpret
/// (tree structure, activation, dependency injection, context realms).
/// Plugin-domain configuration must live in `config` (parsed by the plugin)
/// or `extra` (round-tripped verbatim through `#[serde(flatten)]`) instead
/// of growing this struct — every typed field has to be mirrored in
/// `PartialEntryOptions`, `to_sorted_value` and the include patch mechanism.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct EntryOptions {
    /// Stable entry id. Set at creation and immutable afterwards (mirrors
    /// the TS side, where `update` excludes `id`).
    pub id: String,
    /// Plugin name (or `cordis:` builtin). Immutable after creation, like
    /// the id.
    pub name: String,
    /// Plugin config.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config: Option<serde_yaml_ng::Value>,
    /// Whether this entry is a group.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group: Option<bool>,
    /// Whether this entry is disabled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disabled: Option<bool>,
    /// Declared inject dependencies.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inject: Option<Vec<String>>,
    /// Per-service isolate scopes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub isolate: Option<std::collections::HashMap<String, IsolateValue>>,
    /// Per-service intercept overrides.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub intercept: Option<serde_yaml_ng::Value>,
    /// Extra keys preserved from the config file (mirrors the open
    /// `EntryOptions` object in entry.ts; include patches may write arbitrary
    /// keys here and they round-trip through write-back).
    #[serde(flatten, default)]
    pub extra: std::collections::HashMap<String, serde_yaml_ng::Value>,
}

/// An isolate declaration: `true` for a local realm, a string for a shared
/// label.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum IsolateValue {
    /// `true` creates a local realm (label derived from the entry id);
    /// `false` disables isolation.
    Flag(bool),
    /// A shared label.
    Label(String),
}

/// A group of entries (mirrors `EntryGroup` in group.ts).
///
/// A group node is immutable: structural changes never mutate it in place.
/// New nodes are built from the old ones (sharing unchanged `entries` and
/// `subgroups` values) and published as part of a new [`TreeState`].
pub struct EntryGroup {
    /// The group's context; entries inherit its isolate and intercept
    /// layers. The handle points to the owning entry's shared context
    /// (or the tree context for the root group).
    pub ctx: Context,
    /// The entry that owns this group (`None` for the root group).
    pub entry: Option<Arc<Entry>>,
    /// Direct child entries of this group, in config order.
    pub entries: im::Vector<Arc<Entry>>,
    /// The subgroups attached under group-child entries (owning entry →
    /// subgroup node).
    pub subgroups: Arc<Vec<(Arc<Entry>, Arc<EntryGroup>)>>,
}

impl std::fmt::Debug for EntryGroup {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EntryGroup")
            .field("entries", &self.entries.len())
            .field("subgroups", &self.subgroups.len())
            .finish()
    }
}

/// The whole structural state of the tree.
///
/// The value is immutable: every structural change builds a new [`TreeState`]
/// from the current snapshot (sharing untouched subtrees) and publishes it
/// with a single compare-and-swap. Readers load one snapshot and never
/// observe partial changes.
pub struct TreeState {
    /// The root group of the tree.
    pub root: Arc<EntryGroup>,
    /// Entry key → containing group's owner entry key (`0` for the root
    /// group). This is the tree's reverse index, used by ancestor walks and
    /// subgroup lookups; it is maintained together with the root in every
    /// commit. Group identity is stable across rebuilds, so rebuilding a
    /// group node never rewrites this map: only [`TreeState::groups`] is
    /// refreshed.
    pub parent_of: im::HashMap<u64, u64>,
    /// Owner entry key (`0` for the root group) → current group node. Every
    /// rebuilt group re-registers its node here; `parent_of` values stay
    /// untouched because they address groups by identity, not by node.
    pub groups: im::HashMap<u64, Arc<EntryGroup>>,
    /// Short id → entry (mirrors the TS flat `tree.store`). Short ids are
    /// immutable after creation, so this reverse index only changes on
    /// create/remove; moving an entry keeps the same short id.
    pub short_ids: im::HashMap<Arc<str>, Arc<Entry>>,
    /// Context inner pointer → entry. An entry's root fiber's parent context
    /// shares its inner, so the loader's fiber→entry lookups are O(1) on
    /// this index instead of walking the whole tree. The inner is unique per
    /// entry and stable for its lifetime, so only create/remove touch it.
    pub by_ctx: im::HashMap<usize, Arc<Entry>>,
}

impl TreeState {
    /// Creates the initial state with an empty root group.
    fn root(ctx: Context) -> Self {
        let root = Arc::new(EntryGroup {
            ctx,
            entry: None,
            entries: im::Vector::new(),
            subgroups: Arc::new(Vec::new()),
        });
        Self {
            root: root.clone(),
            parent_of: im::HashMap::new(),
            groups: im::HashMap::unit(0, root),
            short_ids: im::HashMap::new(),
            by_ctx: im::HashMap::new(),
        }
    }

    /// Resolves an entry by id within this snapshot, returning the entry and
    /// the root-first chain of group nodes containing it.
    pub(crate) fn resolve_chain(
        &self,
        id: &str,
    ) -> Result<(Arc<Entry>, Vec<Arc<EntryGroup>>), String> {
        let parts: Vec<&str> = id.split(EntryTree::SEP).collect();
        let mut current = self.root.clone();
        let mut chain = vec![current.clone()];
        for (index, part) in parts.iter().enumerate() {
            let is_last = index + 1 == parts.len();
            let entry = current
                .entries
                .iter()
                .find(|entry| entry.short_id.as_ref() == *part)
                .cloned()
                .ok_or_else(|| format!("cannot resolve entry {id}"))?;
            if is_last {
                return Ok((entry, chain));
            }
            current = current
                .subgroups
                .iter()
                .find(|(owner, _)| Arc::ptr_eq(owner, &entry))
                .map(|(_, subgroup)| subgroup.clone())
                .ok_or_else(|| format!("cannot resolve entry {id}"))?;
            chain.push(current.clone());
        }
        Err(format!("cannot resolve entry {id}"))
    }

    /// Resolves an entry by its full path, falling back to its stable short
    /// id (mirrors the TS flat store, where `tree.store[id]` resolves an
    /// entry no matter where it currently lives). Returns the entry and its
    /// root-first containing chain.
    pub(crate) fn resolve_any(
        &self,
        id: &str,
    ) -> Result<(Arc<Entry>, Vec<Arc<EntryGroup>>), String> {
        // Path ids (containing `:`) keep the hierarchical resolution;
        // anything else is a short id and hits the flat store directly
        // (mirrors `tree.store[id]`), avoiding a per-group scan.
        if id.contains(EntryTree::SEP)
            && let Ok(found) = self.resolve_chain(id)
        {
            return Ok(found);
        }
        let entry = self
            .short_ids
            .get(id)
            .cloned()
            .ok_or_else(|| format!("cannot resolve entry {id}"))?;
        let chain = self
            .chain_by_key(entry.key)
            .ok_or_else(|| format!("cannot resolve entry {id}"))?;
        Ok((entry, chain))
    }

    /// The root-first chain of groups containing the entry identified by
    /// `key`. The key is the entry's stable identity, so the lookup works
    /// across relocations (a path-based lookup would go stale).
    pub(crate) fn chain_by_key(&self, key: u64) -> Option<Vec<Arc<EntryGroup>>> {
        let owner = self.parent_of.get(&key)?;
        let group = self.groups.get(owner)?.clone();
        chain_to_group(self, &group)
    }

    /// Resolves a group, returning the root-first chain to it (`None`
    /// resolves the root group).
    pub(crate) fn resolve_group_chain(
        &self,
        id: Option<&str>,
    ) -> Result<Vec<Arc<EntryGroup>>, String> {
        match id {
            None => Ok(vec![self.root.clone()]),
            Some(id) => {
                let (entry, mut chain) = self.resolve_chain(id)?;
                let subgroup = chain
                    .last()
                    .and_then(|group| {
                        group
                            .subgroups
                            .iter()
                            .find(|(owner, _)| Arc::ptr_eq(owner, &entry))
                            .map(|(_, subgroup)| subgroup.clone())
                    })
                    .ok_or_else(|| format!("entry {id} is not a group"))?;
                chain.push(subgroup);
                Ok(chain)
            }
        }
    }
}

/// The entry tree container (mirrors `EntryTree` in tree.ts).
///
/// # Lock ordering
///
/// Structural nodes are immutable snapshots published through `state`
/// (`ArcSwap`), so group access never takes a group lock. Traversal stays
/// top-down (`group.entries → entry.subgroup`); subgroups are re-resolved
/// from the current snapshot instead of following stale handles upward.
/// The per-entry `options`/`fiber`/`lifecycle` locks are short critical
/// sections and are never held while taking a structural snapshot or across
/// an await. They are also never acquired under a group lock: group handles
/// are snapshot values, and fiber lifecycle callbacks re-enter the tree
/// through `read_group`/`create`/`update`, so `entry.fiber`/`entry.parent`
/// must not be reached while a group is locked.
pub struct EntryTree {
    /// The tree's context (the loader's own context).
    pub ctx: Context,
    /// The config expression evaluator used for `!expr` in entry configs
    /// (defaults to [`MinijinjaEvaluator`]). Replaceable at runtime, so a
    /// different evaluator or custom `!expr` functions never require
    /// touching the entry core.
    evaluator: Mutex<Arc<dyn ConfigEvaluator>>,
    /// Whether apply/reload logs are emitted.
    pub enable_logs: bool,
    /// Name → plugin table (builtins/mocks; `.so` loading is handled by the
    /// loader). Each entry carries its config validator so registration and
    /// updates reject invalid config before the running instance is touched.
    pub plugins: Arc<ArcSwap<HashMap<String, PluginSpec>>>,
    /// `cordis:` builtin plugins.
    pub builtins: Arc<ArcSwap<HashMap<String, PluginSpec>>>,
    /// Called after every structural change (config write-back).
    pub write_callback: ArcSwap<Option<WriteCallback>>,
    /// The entire structural state. Readers load an immutable snapshot;
    /// writers build a new state and publish it with a single
    /// compare-and-swap, so no writer lock is needed.
    pub state: ArcSwap<TreeState>,
    /// Allocates stable entry keys (used by the `parent_of` index).
    next_key: AtomicU64,
    /// Number of pending entry tasks (used by the `await` intercept).
    pub tasks: Arc<AtomicUsize>,
    /// Notifies waiters when a pending entry task settles.
    pub tasks_notify: Arc<Notify>,
}

impl EntryTree {
    /// The id separator (mirrors `EntryTree.sep`).
    pub const SEP: &'static str = ":";

    /// Creates a tree with an empty root group.
    pub fn new(ctx: &Context) -> Arc<Self> {
        Self::with_evaluator(ctx, Arc::new(MinijinjaEvaluator::new()))
    }

    /// Creates a tree with an explicit config expression evaluator.
    pub fn with_evaluator(ctx: &Context, evaluator: Arc<dyn ConfigEvaluator>) -> Arc<Self> {
        Arc::new(Self {
            ctx: ctx.clone(),
            evaluator: Mutex::new(evaluator),
            enable_logs: true,
            plugins: Arc::new(ArcSwap::from_pointee(HashMap::new())),
            builtins: Arc::new(ArcSwap::from_pointee(HashMap::new())),
            write_callback: ArcSwap::from_pointee(None),
            state: ArcSwap::from_pointee(TreeState::root(ctx.clone())),
            next_key: AtomicU64::new(1),
            tasks: Arc::new(AtomicUsize::new(0)),
            tasks_notify: Arc::new(Notify::new()),
        })
    }

    /// The config expression evaluator used for `!expr` in entry configs.
    pub fn evaluator(&self) -> Arc<dyn ConfigEvaluator> {
        self.evaluator.lock().clone()
    }

    /// Replaces the config expression evaluator at runtime.
    pub fn set_evaluator(&self, evaluator: Arc<dyn ConfigEvaluator>) {
        *self.evaluator.lock() = evaluator;
    }

    /// Resolves a plugin by name. `cordis:` names hit builtins only; other
    /// names resolve through user-registered plugins first, with builtin
    /// aliases as a fallback (mirrors the TS loader, where `cordis:` hits
    /// builtins and package names are user-resolvable).
    pub fn import(&self, name: &str) -> Result<PluginSpec, String> {
        if let Some(builtin) = name.strip_prefix("cordis:") {
            return self
                .builtins
                .load_full()
                .get(builtin)
                .cloned()
                .ok_or_else(|| format!("cannot resolve builtin \"{name}\""));
        }
        if let Some(plugin) = self.plugins.load_full().get(name).cloned() {
            return Ok(plugin);
        }
        if let Some(plugin) = self.builtins.load_full().get(name).cloned() {
            return Ok(plugin);
        }
        Err(format!("cannot resolve plugin \"{name}\""))
    }

    /// Registers a plugin under a name (mock/builtin table).
    pub fn register_plugin(&self, name: &str, plugin: Plugin) {
        let spec = PluginSpec::new(plugin, None);
        self.plugins.rcu(|table| {
            let mut next = (**table).clone();
            next.insert(name.to_string(), spec.clone());
            Arc::new(next)
        });
    }

    /// Runs the write callback (mirrors `tree.write()`).
    pub fn write(&self) {
        // Load the callback as a lock-free snapshot: user callbacks may
        // re-enter the tree, and no lock is held while they run.
        let callback = self.write_callback.load_full();
        if let Some(callback) = callback.as_ref() {
            callback();
        }
    }

    /// The number of pending init tasks.
    pub fn get_tasks(&self) -> usize {
        // Fast path: the counter already reports pending tasks, so there is
        // no need to walk the whole tree. The walk only matters when the
        // counter is zero, to catch inertia-active fibers whose init task
        // has already finished (a value above zero is conservative but
        // correct for every caller, which only checks `== 0`).
        let tasks = self.tasks.load(Ordering::Relaxed);
        if tasks > 0 {
            return tasks;
        }
        let pending = self
            .entries()
            .iter()
            .filter(|entry| {
                entry.init_task.load(Ordering::Acquire)
                    || entry
                        .fiber
                        .lock()
                        .as_ref()
                        .is_some_and(|fiber| fiber.inertia_active())
            })
            .count();
        tasks.max(pending)
    }

    /// All entries in the tree (depth-first).
    pub fn entries(&self) -> Vec<Arc<Entry>> {
        let state = self.state.load_full();
        let mut result = Vec::new();
        collect_entries(&state.root, &mut result);
        result
    }

    /// Finds an entry by id.
    pub fn resolve(&self, id: &str) -> Option<Arc<Entry>> {
        self.entries().into_iter().find(|entry| entry.id() == id)
    }

    /// Resolves an entry by id, walking nested groups via `:` separators.
    pub fn resolve_path(&self, id: &str) -> Result<Arc<Entry>, String> {
        let state = self.state.load_full();
        state.resolve_chain(id).map(|(entry, _)| entry)
    }

    /// Resolves an entry by its full path, falling back to its stable short
    /// id (mirrors the TS flat store: `tree.store[id]` resolves an entry no
    /// matter where it currently lives).
    pub fn resolve_any(&self, id: &str) -> Result<Arc<Entry>, String> {
        self.state
            .load_full()
            .resolve_any(id)
            .map(|(entry, _)| entry)
    }

    /// Resolves a group; `None` resolves the root group.
    pub fn resolve_group(&self, id: Option<&str>) -> Result<Arc<EntryGroup>, String> {
        let state = self.state.load_full();
        state
            .resolve_group_chain(id)
            .map(|chain| chain.last().expect("group chain").clone())
    }

    /// Generates a non-colliding 8-character hex id (mirrors `ensureId`).
    pub fn ensure_id(&self, options: &mut EntryOptions) -> String {
        if !options.id.is_empty() {
            return options.id.clone();
        }
        loop {
            let id = random_hex(8);
            if !self.state.load_full().short_ids.contains_key(id.as_str()) {
                options.id = id.clone();
                return id;
            }
        }
    }

    /// Creates an entry under a parent group (mirrors `tree.create`).
    ///
    /// Resolves once the entry is committed and its fiber is *registered*
    /// (plugin imported, fiber created), mirroring the TS `create`, which
    /// awaits the registration step of `entry.init`. Full settle (apply,
    /// pending injects, disposers) is tracked by [`EntryTree::await_tree`].
    pub async fn create(
        self: &Arc<Self>,
        options: EntryOptions,
        parent: Option<&str>,
        position: usize,
    ) -> Arc<Entry> {
        let mut options = options;
        self.ensure_id(&mut options);
        let entry = {
            // Resolve the parent group for the new entry's context; the
            // group's context handle is stable across rebuilds.
            let group = {
                let state = self.state.load_full();
                let chain = state
                    .resolve_group_chain(parent)
                    .expect("cannot resolve parent group");
                chain.last().expect("group chain").clone()
            };
            let entry = Entry::new(self.clone(), group, options.clone());
            self.state.rcu(|old| {
                let chain = old
                    .resolve_group_chain(parent)
                    .expect("cannot resolve parent group");
                let group = chain.last().expect("group chain").clone();
                let mut entries = group.entries.clone();
                let position = position.min(entries.len());
                if position == 0 {
                    entries.push_front(entry.clone());
                } else if position == entries.len() {
                    entries.push_back(entry.clone());
                } else {
                    entries.insert(position, entry.clone());
                }
                let change = StructuralChange {
                    chain,
                    apply: Box::new(move |node| {
                        rebuild_group(node, entries.clone(), node.subgroups.clone())
                    }),
                };
                let mut parent_of = old.parent_of.clone();
                parent_of.insert(entry.key, group_owner_key(&group));
                let mut groups = old.groups.clone();
                let mut short_ids = old.short_ids.clone();
                short_ids.insert(entry.short_id.clone(), entry.clone());
                let mut by_ctx = old.by_ctx.clone();
                by_ctx.insert(entry.ctx.inner_ptr(), entry.clone());
                let new_root = rebuild_tree(&old.root, &[change], &mut groups);
                Arc::new(TreeState {
                    root: new_root,
                    parent_of,
                    groups,
                    short_ids,
                    by_ctx,
                })
            });
            entry
        };
        self.write();
        entry.update(PartialEntryOptions::from_options(&options), true, false);
        self.ensure_registered(&entry);
        entry
    }

    /// Registers the entry's fiber synchronously (so `create` resolves with
    /// an initialized entry) and hands the settle bookkeeping to a
    /// background task. Single-flight via `init_task`: only the first caller
    /// may own the init for an entry at a time.
    fn ensure_registered(self: &Arc<Self>, entry: &Arc<Entry>) {
        if entry.init_task.swap(true, Ordering::AcqRel) {
            return;
        }
        let Some(fiber) = entry.prepare_fiber() else {
            entry.init_task.store(false, Ordering::Release);
            self.tasks_notify.notify_waiters();
            return;
        };
        let tree = self.clone();
        let entry = entry.clone();
        tokio::task::spawn(async move {
            tree.await_init_settle(&entry, fiber).await;
        });
    }

    /// Schedules a deferred init for `entry` unless one is already pending
    /// or running. Used by lifecycle side effects (moves, updates) that must
    /// not register the fiber inline.
    fn schedule_init(self: &Arc<Self>, entry: &Arc<Entry>) {
        if entry.init_task.swap(true, Ordering::AcqRel) {
            return;
        }
        let entry = entry.clone();
        tokio::task::spawn(async move {
            entry.init_inner().await;
        });
    }

    /// Removes an entry (mirrors `tree.remove`).
    ///
    /// `id` may be the entry's full path or its stable short id; returns an
    /// error (instead of panicking) when the entry cannot be resolved.
    pub fn remove(self: &Arc<Self>, id: &str) -> Result<(), String> {
        let entry = self.resolve_any(id)?;
        let missing = std::cell::Cell::new(false);
        let removed_subtree = std::cell::RefCell::new(Vec::<Arc<Entry>>::new());
        self.state.rcu(|old| {
            // Locate the entry through the stable key so a concurrent
            // relocation cannot invalidate the id mid-commit.
            let Some(containing_owner) = old.parent_of.get(&entry.key).copied() else {
                missing.set(true);
                return Arc::clone(old);
            };
            let Some(containing) = old.groups.get(&containing_owner).cloned() else {
                missing.set(true);
                return Arc::clone(old);
            };
            let Some(chain) = chain_to_group(old, &containing) else {
                missing.set(true);
                return Arc::clone(old);
            };
            // Capture the removed entry's subtree from the committed state:
            // the group's stop disposer only sees its apply-time snapshot,
            // so entries created after the group settled must be collected
            // and disposed here (mirrors removing a group stopping its
            // whole subtree).
            removed_subtree.replace(collect_subtree_entries(&containing, &entry));
            let entry_for_change = entry.clone();
            let change = StructuralChange {
                chain,
                apply: Box::new(move |node| {
                    // Remove by index: `im::Vector` removal is O(log n), and
                    // the linear scan is the same cost a full filtered
                    // rebuild would pay, without the tree-node churn.
                    let mut entries = node.entries.clone();
                    if let Some(index) = entries
                        .iter()
                        .position(|candidate| Arc::ptr_eq(candidate, &entry_for_change))
                    {
                        entries.remove(index);
                    }
                    let subgroups: Vec<(Arc<Entry>, Arc<EntryGroup>)> = node
                        .subgroups
                        .iter()
                        .filter(|(owner, _)| !Arc::ptr_eq(owner, &entry_for_change))
                        .cloned()
                        .collect();
                    rebuild_group(node, entries, Arc::new(subgroups))
                }),
            };
            let mut parent_of = old.parent_of.clone();
            parent_of.remove(&entry.key);
            // Drop the removed entry's group node as well (if it owns a
            // subgroup). Subtree entries keep their `parent_of` entries,
            // which now fail to resolve, mirroring the pre-refactor
            // behavior.
            let mut groups = old.groups.clone();
            groups.remove(&entry.key);
            let mut short_ids = old.short_ids.clone();
            short_ids.remove(entry.short_id.as_ref());
            let mut by_ctx = old.by_ctx.clone();
            by_ctx.remove(&entry.ctx.inner_ptr());
            let new_root = rebuild_tree(&old.root, &[change], &mut groups);
            Arc::new(TreeState {
                root: new_root,
                parent_of,
                groups,
                short_ids,
                by_ctx,
            })
        });
        if missing.get() {
            return Err(format!("cannot resolve entry {id}"));
        }
        let fiber = entry.detach_and_clear_fiber();
        if let Some(fiber) = fiber {
            self.spawn_dispose(fiber);
        }
        for child in removed_subtree.into_inner() {
            if let Some(fiber) = child.detach_and_clear_fiber() {
                self.spawn_dispose(fiber);
            }
        }
        self.write();
        Ok(())
    }

    /// Disposes a fiber as a counted tree task, so [`EntryTree::await_tree`]
    /// waits for it (mirrors `tree.await` observing `fiber.inertia`).
    pub(crate) fn spawn_dispose(self: &Arc<Self>, fiber: Arc<Fiber>) {
        self.tasks.fetch_add(1, Ordering::AcqRel);
        let tree = self.clone();
        tokio::task::spawn(async move {
            let _ = fiber.dispose().await;
            tree.tasks.fetch_sub(1, Ordering::AcqRel);
            tree.tasks_notify.notify_waiters();
        });
    }

    /// Moves an entry to another group (mirrors `tree.update(id, {}, parent)`).
    ///
    /// The entry's context is re-parented against the new group so isolate
    /// and intercept realms follow the move. The fiber is only restarted when
    /// a realm label actually changes; plain moves keep the fiber running
    /// (mirrors the TS patch-context flow). `id` may be the entry's full
    /// path or its stable short id; returns an error (instead of panicking)
    /// when the entry or the target group cannot be resolved.
    pub fn move_entry(self: &Arc<Self>, id: &str, parent: Option<&str>) -> Result<(), String> {
        let entry = self.resolve_any(id)?;
        // Pre-checks from the current snapshot (same no-op semantics as the
        // original): reject moves into the entry's own subtree (a cycle) and
        // same-group moves.
        {
            let state = self.state.load_full();
            let source_chain = state
                .chain_by_key(entry.key)
                .ok_or_else(|| format!("cannot resolve entry {id}"))?;
            let target_chain = state
                .resolve_group_chain(parent)
                .map_err(|error| format!("cannot resolve parent group: {error}"))?;
            let source = source_chain
                .last()
                .ok_or_else(|| format!("cannot resolve entry {id}"))?
                .clone();
            let target = target_chain
                .last()
                .ok_or_else(|| "cannot resolve parent group".to_string())?
                .clone();
            let moves_into_own_subtree = target_chain.iter().any(|group| {
                group
                    .entry
                    .as_ref()
                    .is_some_and(|owner| Arc::ptr_eq(owner, &entry))
            });
            if moves_into_own_subtree || Arc::ptr_eq(&source, &target) {
                return Ok(());
            }
        }
        // Commit the structural move atomically (CAS on the root).
        let mut applied = false;
        let missing = std::cell::Cell::new(false);
        let committed_target = std::cell::RefCell::new(None::<Arc<EntryGroup>>);
        self.state.rcu(|old| {
            let source_chain = match old.chain_by_key(entry.key) {
                Some(chain) => chain,
                None => {
                    missing.set(true);
                    return Arc::clone(old);
                }
            };
            let target_chain = match old.resolve_group_chain(parent) {
                Ok(chain) => chain,
                Err(_) => {
                    missing.set(true);
                    return Arc::clone(old);
                }
            };
            let source = source_chain.last().expect("source chain").clone();
            let target = target_chain.last().expect("target chain").clone();
            // Defensive: a concurrent same-entry operation may have
            // invalidated the pre-check; keep the old state in that case.
            let moves_into_own_subtree = target_chain.iter().any(|group| {
                group
                    .entry
                    .as_ref()
                    .is_some_and(|owner| Arc::ptr_eq(owner, &entry))
            });
            if moves_into_own_subtree || Arc::ptr_eq(&source, &target) {
                return Arc::clone(old);
            }
            applied = true;
            committed_target.replace(Some(target.clone()));
            let subgroup_of_entry = source
                .subgroups
                .iter()
                .find(|(owner, _)| Arc::ptr_eq(owner, &entry))
                .map(|(_, subgroup)| subgroup.clone());
            let entry_for_source = entry.clone();
            let source_change = StructuralChange {
                chain: source_chain,
                apply: Box::new(move |node| {
                    let mut entries = node.entries.clone();
                    if let Some(index) = entries
                        .iter()
                        .position(|candidate| Arc::ptr_eq(candidate, &entry_for_source))
                    {
                        entries.remove(index);
                    }
                    let subgroups: Vec<(Arc<Entry>, Arc<EntryGroup>)> = node
                        .subgroups
                        .iter()
                        .filter(|(owner, _)| !Arc::ptr_eq(owner, &entry_for_source))
                        .cloned()
                        .collect();
                    rebuild_group(node, entries, Arc::new(subgroups))
                }),
            };
            let entry_for_target = entry.clone();
            let subgroup_for_target = subgroup_of_entry.clone();
            let target_change = StructuralChange {
                chain: target_chain,
                apply: Box::new(move |node| {
                    let mut entries = node.entries.clone();
                    entries.push_back(entry_for_target.clone());
                    let mut subgroups = node.subgroups.as_ref().clone();
                    if let Some(subgroup) = &subgroup_for_target {
                        subgroups.push((entry_for_target.clone(), subgroup.clone()));
                    }
                    rebuild_group(node, entries, Arc::new(subgroups))
                }),
            };
            let mut parent_of = old.parent_of.clone();
            parent_of.insert(entry.key, group_owner_key(&target));
            let mut groups = old.groups.clone();
            let short_ids = old.short_ids.clone();
            let by_ctx = old.by_ctx.clone();
            let new_root = rebuild_tree(&old.root, &[source_change, target_change], &mut groups);
            Arc::new(TreeState {
                root: new_root,
                parent_of,
                groups,
                short_ids,
                by_ctx,
            })
        });
        if missing.get() {
            return Err(format!("cannot resolve entry {id}"));
        }
        if !applied {
            return Ok(());
        }
        // The target group captured from the committed snapshot: re-resolving
        // the path after the commit could fail if the group was removed
        // concurrently, which would otherwise panic mid-side-effects.
        let target_group = committed_target
            .into_inner()
            .expect("committed move must carry its target group");

        // Same-entry side effects are serialized by the entry's lifecycle
        // lock so concurrent moves of the same entry stay ordered with the
        // commits.
        let fiber_to_dispose = {
            let _guard = entry.lifecycle.lock();
            // Names whose realm might change with the move: the plugin's
            // declared injects (entry options may leave them to the plugin),
            // plus the service it provides under its own name.
            let mut names: Vec<String> = entry.options.lock().inject.clone().unwrap_or_default();
            if let Ok(spec) = self.import(&entry.options.lock().name) {
                for (name, _) in &spec.plugin().inject {
                    if !names.contains(name) {
                        names.push(name.clone());
                    }
                }
            }
            let own_name = entry.options.lock().name.clone();
            if !names.contains(&own_name) {
                names.push(own_name);
            }
            let old_labels: HashMap<String, Option<cordis_core::Label>> = names
                .iter()
                .map(|name| (name.clone(), entry.ctx.isolate_label(name)))
                .collect();

            // Re-point the context chain at the new parent and re-apply the
            // entry's own overlay layers.
            entry.ctx.reparent(&target_group.ctx);
            entry.apply_overlay_layers();

            let changed: Vec<(
                String,
                Option<cordis_core::Label>,
                Option<cordis_core::Label>,
            )> = names
                .into_iter()
                .filter_map(|name| {
                    let old = old_labels.get(&name).cloned().flatten();
                    let new = entry.ctx.isolate_label(&name);
                    (old != new).then_some((name, old, new))
                })
                .collect();
            if !changed.is_empty() {
                // The realm changed: restart the moved entry's fiber (clear
                // it first so the loader's self-dispose hook stays silent).
                // Once the entry re-provides under the new realm, wake
                // dependents so their inject checks re-run (mirrors the TS
                // patch-context order).
                let fiber = entry.fiber.lock().clone();
                *entry.fiber.lock() = None;
                if !entry.disabled() && entry.options.lock().group != Some(true) {
                    let notify: Vec<(String, Vec<cordis_core::Label>)> = changed
                        .iter()
                        .map(|(name, old, new)| {
                            let mut labels = Vec::new();
                            if let Some(old) = old {
                                labels.push(old.clone());
                            }
                            if let Some(new) = new {
                                labels.push(new.clone());
                            }
                            (name.clone(), labels)
                        })
                        .collect();
                    if !entry.init_task.swap(true, Ordering::AcqRel) {
                        let this = entry.clone();
                        tokio::task::spawn(async move {
                            this.init_inner().await;
                            for (name, labels) in notify {
                                let _ = this.ctx.notify_with_labels(&name, &labels);
                            }
                        });
                    }
                }
                fiber
            } else if entry.disabled() {
                let fiber = entry.fiber.lock().clone();
                *entry.fiber.lock() = None;
                fiber
            } else if entry.fiber.lock().is_none() && entry.options.lock().group != Some(true) {
                self.schedule_init(&entry);
                None
            } else {
                None
            }
        };
        if let Some(fiber) = fiber_to_dispose {
            self.spawn_dispose(fiber);
        }
        self.write();
        Ok(())
    }

    /// Updates an entry's options (mirrors `tree.update`).
    ///
    /// `id` may be the entry's full path or its stable short id; returns an
    /// error (instead of panicking) when the entry cannot be resolved.
    pub fn update_entry(&self, id: &str, options: PartialEntryOptions) -> Result<(), String> {
        let entry = self.resolve_any(id)?;
        entry.update(options, false, false);
        if entry.fiber.lock().is_none()
            && !entry.disabled()
            && entry.options.lock().disabled != Some(true)
        {
            entry.tree.schedule_init(&entry);
        }
        Ok(())
    }

    /// Awaits all pending entry tasks (mirrors `tree.await`).
    ///
    /// In-flight fiber cycles are awaited directly (event-driven, like the
    /// TS `entry.fiber.inertia` promise); init tasks settle through
    /// `init_inner`, which notifies `tasks_notify`.
    pub async fn await_tree(&self) {
        loop {
            let pending_fibers: Vec<Arc<Fiber>> = self
                .entries()
                .iter()
                .filter_map(|entry| {
                    entry
                        .fiber
                        .lock()
                        .as_ref()
                        .filter(|fiber| fiber.inertia_active())
                        .cloned()
                })
                .collect();
            if pending_fibers.is_empty() && self.get_tasks() == 0 {
                return;
            }
            for fiber in pending_fibers {
                let _ = fiber.wait().await;
            }
            // Remaining pending entries are init tasks; wait for the next
            // completion notification, re-checking the condition so a
            // notification that fired before subscribing is not missed.
            while self.get_tasks() != 0 {
                let notified = self.tasks_notify.notified();
                if self.get_tasks() == 0 {
                    break;
                }
                notified.await;
            }
        }
    }

    /// Awaits a registered fiber's inertia, then performs the settle
    /// bookkeeping (task count, init flag, notifications). Mirrors the TS
    /// `entry.init()` continuation, which fires `fiber.await().finally(...)`
    /// without blocking `create` on pending injects.
    pub(crate) async fn await_init_settle(self: &Arc<Self>, entry: &Arc<Entry>, fiber: Arc<Fiber>) {
        let result = fiber.wait().await.map_err(|error| error.to_string());
        self.tasks.fetch_sub(1, Ordering::AcqRel);
        self.tasks_notify.notify_waiters();
        if let Err(error) = result {
            entry.ctx.logger().error(error);
        }
        // The current init task is finishing; clear its flag so the settle
        // check below sees a quiet tree (mirrors the TS `entry.init`, which
        // notifies `loader` once all tasks settle).
        entry.init_task.store(false, Ordering::Release);
        self.tasks_notify.notify_waiters();
        if self.get_tasks() == 0 {
            let _ = entry.ctx.notify("loader");
        }
    }

    /// Attaches a subgroup under `entry` (used by the builtin group plugin
    /// and the include plugin). Idempotent: re-attachment returns the
    /// existing subgroup. Commits the new structure atomically.
    /// Attaches a subgroup under `entry` (used by the builtin group plugin
    /// and the include plugin). Idempotent: re-attachment returns the
    /// existing subgroup. Commits the new structure atomically.
    pub fn attach_subgroup(self: &Arc<Self>, entry: &Arc<Entry>) -> Arc<EntryGroup> {
        self.state.rcu(|old| {
            let containing_owner = old
                .parent_of
                .get(&entry.key)
                .copied()
                .expect("cannot attach subgroup: entry is not in the tree");
            let containing = old
                .groups
                .get(&containing_owner)
                .cloned()
                .expect("cannot attach subgroup: entry is not in the tree");
            if containing
                .subgroups
                .iter()
                .any(|(owner, _)| Arc::ptr_eq(owner, entry))
            {
                return Arc::clone(old);
            }
            let subgroup = Arc::new(EntryGroup {
                ctx: entry.ctx.clone(),
                entry: Some(entry.clone()),
                entries: im::Vector::new(),
                subgroups: Arc::new(Vec::new()),
            });
            let chain = chain_to_group(old, &containing).expect("containing group chain");
            let entry_for_change = entry.clone();
            let subgroup_for_change = subgroup.clone();
            let change = StructuralChange {
                chain,
                apply: Box::new(move |node| {
                    let mut subgroups = node.subgroups.as_ref().clone();
                    subgroups.push((entry_for_change.clone(), subgroup_for_change.clone()));
                    rebuild_group(node, node.entries.clone(), Arc::new(subgroups))
                }),
            };
            let parent_of = old.parent_of.clone();
            let mut groups = old.groups.clone();
            let short_ids = old.short_ids.clone();
            let by_ctx = old.by_ctx.clone();
            // Register the new subgroup node under the owning entry's key so
            // chain resolution and `subgroup_of` can reach it.
            groups.insert(entry.key, subgroup.clone());
            let new_root = rebuild_tree(&old.root, &[change], &mut groups);
            Arc::new(TreeState {
                root: new_root,
                parent_of,
                groups,
                short_ids,
                by_ctx,
            })
        });
        // `rcu` returns the previous value; reload to get the committed
        // state.
        let state = self.state.load_full();
        let containing_owner = state.parent_of.get(&entry.key).expect("containing group");
        let containing = state
            .groups
            .get(containing_owner)
            .expect("containing group");
        containing
            .subgroups
            .iter()
            .find(|(owner, _)| Arc::ptr_eq(owner, entry))
            .map(|(_, subgroup)| subgroup.clone())
            .expect("attached subgroup")
    }

    /// The current node for `group`, resolving through its owning entry so
    /// stale handles stay valid. Structural nodes are immutable snapshots:
    /// callers holding a group handle across commits should re-resolve
    /// before reading its lists.
    pub fn current_group(&self, group: &Arc<EntryGroup>) -> Arc<EntryGroup> {
        let state = self.state.load_full();
        current_group_chain(&state, group)
            .map(|(group, _)| group)
            .unwrap_or_else(|| group.clone())
    }

    /// The subgroup attached under `entry` in the current tree, if any.
    pub(crate) fn subgroup_of(&self, entry: &Arc<Entry>) -> Option<Arc<EntryGroup>> {
        let state = self.state.load_full();
        let owner = state.parent_of.get(&entry.key)?;
        let group = state.groups.get(owner)?;
        group
            .subgroups
            .iter()
            .find(|(owner, _)| Arc::ptr_eq(owner, entry))
            .map(|(_, subgroup)| subgroup.clone())
    }
}

/// Builds a group node from `node`, sharing its context and owning entry
/// while replacing the structural lists.
pub(crate) fn rebuild_group(
    node: &Arc<EntryGroup>,
    entries: im::Vector<Arc<Entry>>,
    subgroups: Arc<Vec<(Arc<Entry>, Arc<EntryGroup>)>>,
) -> Arc<EntryGroup> {
    Arc::new(EntryGroup {
        ctx: node.ctx.clone(),
        entry: node.entry.clone(),
        entries,
        subgroups,
    })
}

/// The identity key of `group` (`0` for the root group). Group identity is
/// stable across rebuilds, which is what lets `parent_of` values survive
/// without being rewritten.
pub(crate) fn group_owner_key(group: &EntryGroup) -> u64 {
    group.entry.as_ref().map_or(0, |entry| entry.key)
}

/// Points `groups` at `node`, a freshly rebuilt group node. Only the node's
/// own entry is touched: the entries under it address this group by its
/// stable identity, so their `parent_of` entries are still valid.
fn register_group(node: &Arc<EntryGroup>, groups: &mut im::HashMap<u64, Arc<EntryGroup>>) {
    groups.insert(group_owner_key(node), node.clone());
}

/// Rebuilds the tree so that each `(chain, replacement)` pair replaces the
/// group at the end of its chain, sharing every node outside the affected
/// paths. Every rebuilt node is re-registered in `groups`; `parent_of` is
/// updated explicitly by the caller for the entries it creates, moves or
/// removes.
pub(crate) fn rebuild_tree(
    node: &Arc<EntryGroup>,
    changes: &[StructuralChange],
    groups: &mut im::HashMap<u64, Arc<EntryGroup>>,
) -> Arc<EntryGroup> {
    let refs: Vec<GroupChangeRef<'_>> = changes
        .iter()
        .map(|change| (change.chain.clone(), change.apply.as_ref()))
        .collect();
    rebuild_tree_refs(node, &refs, groups)
}

/// The workhorse behind [`rebuild_tree`]: applies `changes` (root-first
/// chains plus transforms) to the subtree rooted at `node`. Child rebuilds
/// happen first, then each node's own transform runs on the rebuilt node, so
/// a transform for an ancestor sees its rebuilt descendants.
fn rebuild_tree_refs(
    node: &Arc<EntryGroup>,
    changes: &[GroupChangeRef<'_>],
    groups: &mut im::HashMap<u64, Arc<EntryGroup>>,
) -> Arc<EntryGroup> {
    let here: Vec<_> = changes
        .iter()
        .filter(|(chain, _)| chain.first().is_some_and(|first| Arc::ptr_eq(first, node)))
        .collect();
    if here.is_empty() {
        return node.clone();
    }

    // Rebuild children that lead to deeper changes (deepest first).
    let mut subgroups = node.subgroups.clone();
    let mut child_changed = false;
    let mut visited: Vec<Arc<EntryGroup>> = Vec::new();
    for (chain, _) in &here {
        if chain.len() <= 1 {
            continue;
        }
        let child = &chain[1];
        if visited.iter().any(|seen| Arc::ptr_eq(seen, child)) {
            continue;
        }
        visited.push(child.clone());
        let tail: Vec<_> = here
            .iter()
            .filter(|(candidate, _)| candidate.len() > 1 && Arc::ptr_eq(&candidate[1], child))
            .map(|(candidate, apply)| (candidate[1..].to_vec(), *apply))
            .collect();
        let rebuilt = rebuild_tree_refs(child, &tail, groups);
        if !Arc::ptr_eq(&rebuilt, child) {
            let mut pairs = subgroups.as_ref().clone();
            for (_, subgroup) in pairs.iter_mut() {
                if Arc::ptr_eq(subgroup, child) {
                    *subgroup = rebuilt.clone();
                }
            }
            subgroups = Arc::new(pairs);
            child_changed = true;
        }
    }

    // Apply this node's own transform on top of the rebuilt children.
    let mut current = if child_changed {
        rebuild_group(node, node.entries.clone(), subgroups)
    } else {
        node.clone()
    };
    for (chain, apply) in &here {
        if chain.len() == 1 {
            current = apply(&current);
        }
    }
    if !Arc::ptr_eq(&current, node) {
        register_group(&current, groups);
    }
    current
}

/// A pending structural change: rebuild the group at the end of `chain`
/// (root-first, current nodes) using `apply`. The transform runs after the
/// node's descendants are rebuilt, and must derive everything from the node
/// it receives (transforms may run more than once on rcu retries).
pub(crate) struct StructuralChange {
    pub(crate) chain: Vec<Arc<EntryGroup>>,
    pub(crate) apply: GroupApply,
}

/// The transform producing a group node's replacement.
type GroupApply = Box<dyn Fn(&Arc<EntryGroup>) -> Arc<EntryGroup>>;

/// A borrowed structural change for the rebuild engine.
type GroupChangeRef<'a> = (
    Vec<Arc<EntryGroup>>,
    &'a dyn Fn(&Arc<EntryGroup>) -> Arc<EntryGroup>,
);

/// The root-first chain of groups leading to `group` within `state`, walking
/// up through the `parent_of` (group identity) and `groups` (current node)
/// indexes.
fn chain_to_group(state: &TreeState, group: &Arc<EntryGroup>) -> Option<Vec<Arc<EntryGroup>>> {
    let mut chain = vec![group.clone()];
    let mut current = group.clone();
    loop {
        match &current.entry {
            None => break,
            Some(owner) => {
                let parent_owner = state.parent_of.get(&owner.key)?;
                let parent = state.groups.get(parent_owner)?.clone();
                chain.push(parent.clone());
                current = parent;
            }
        }
    }
    chain.reverse();
    Some(chain)
}

/// Resolves the current node and root-first chain for `group` (which may be
/// stale), using the owning entry's key.
pub(crate) fn current_group_chain(
    state: &TreeState,
    group: &Arc<EntryGroup>,
) -> Option<(Arc<EntryGroup>, Vec<Arc<EntryGroup>>)> {
    match &group.entry {
        None => Some((state.root.clone(), vec![state.root.clone()])),
        Some(owner) => {
            let containing_owner = state.parent_of.get(&owner.key)?;
            let containing = state.groups.get(containing_owner)?.clone();
            let subgroup = containing
                .subgroups
                .iter()
                .find(|(entry, _)| Arc::ptr_eq(entry, owner))
                .map(|(_, subgroup)| subgroup.clone())?;
            let chain = chain_to_group(state, &subgroup)?;
            Some((subgroup, chain))
        }
    }
}

fn random_hex(length: usize) -> String {
    let mut result = String::with_capacity(length);
    for _ in 0..length {
        let digit = (fast_random() % 16) as u8;
        result.push(char::from_digit(digit as u32, 16).expect("hex digit"));
    }
    result
}

fn fast_random() -> u64 {
    use std::cell::Cell;
    use std::time::{SystemTime, UNIX_EPOCH};
    thread_local! {
        static STATE: Cell<u64> = const { Cell::new(0) };
    }
    STATE.with(|state| {
        let seed = state.get();
        let next = if seed == 0 {
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(1, |d| d.as_nanos() as u64)
        } else {
            seed
        };
        // xorshift
        let mut x = next;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        state.set(x);
        x
    })
}

fn collect_entries(group: &Arc<EntryGroup>, result: &mut Vec<Arc<Entry>>) {
    for entry in group.entries.iter() {
        result.push(entry.clone());
        if let Some((_, subgroup)) = group
            .subgroups
            .iter()
            .find(|(owner, _)| Arc::ptr_eq(owner, entry))
        {
            collect_entries(subgroup, result);
        }
    }
}

/// Collects every entry reachable through the subgroup owned by `entry`
/// (its whole subtree), depth-first, excluding `entry` itself.
fn collect_subtree_entries(containing: &Arc<EntryGroup>, entry: &Arc<Entry>) -> Vec<Arc<Entry>> {
    let mut result = Vec::new();
    let Some((_, subgroup)) = containing
        .subgroups
        .iter()
        .find(|(owner, _)| Arc::ptr_eq(owner, entry))
    else {
        return result;
    };
    for child in subgroup.entries.iter() {
        result.push(child.clone());
        result.extend(collect_subtree_entries(subgroup, child));
    }
    result
}

/// A single config entry (mirrors `Entry` in entry.ts).
pub struct Entry {
    /// The owning tree.
    pub tree: Arc<EntryTree>,
    /// The entry's context; re-parented when the entry moves between groups.
    /// The handle is immutable; overlay changes are atomic snapshot stores on
    /// the shared inner, so no lock is needed around it.
    pub ctx: Context,
    /// Stable identity key used by the tree's `parent_of` index. Never
    /// reused, so the index stays valid for the entry's whole lifetime.
    pub(crate) key: u64,
    /// The entry's short id (its `options.id` at creation). Immutable after
    /// creation (mirrors the TS side, where `update` excludes `id` and
    /// `name`), so it can be read and indexed without taking the options
    /// lock.
    pub(crate) short_id: Arc<str>,
    /// The entry's resolved options.
    pub options: Mutex<EntryOptions>,
    /// The entry's root fiber, once applied.
    pub fiber: Mutex<Option<Arc<Fiber>>>,
    init_task: AtomicBool,
    /// Set when the entry is detached from the tree so a still-pending init
    /// task does not start a fiber on a removed entry.
    detached: AtomicBool,
    /// Serializes the entry's lifecycle side effects (ctx re-parenting,
    /// fiber clearing, detached marking, and the init-vs-remove check). This
    /// is the only lock left on the structural path, and it is per-entry:
    /// operations on different entries never contend on it.
    lifecycle: Mutex<()>,
}

impl Entry {
    /// Creates an entry; call `update` immediately afterwards.
    pub fn new(tree: Arc<EntryTree>, parent: Arc<EntryGroup>, options: EntryOptions) -> Arc<Self> {
        let ctx = parent.ctx.clone();
        let ctx = ctx.with_isolate_layer().with_intercept_layer();
        let key = tree.next_key.fetch_add(1, Ordering::Relaxed);
        let short_id: Arc<str> = Arc::from(options.id.as_str());
        let entry = Arc::new(Self {
            tree,
            ctx,
            key,
            short_id,
            options: Mutex::new(options),
            fiber: Mutex::new(None),
            init_task: AtomicBool::new(false),
            detached: AtomicBool::new(false),
            lifecycle: Mutex::new(()),
        });
        entry.apply_overlay_layers();
        entry
    }

    /// The subgroup attached under this entry, if any (mirrors
    /// `entry.subgroup`). The subgroup lives in the containing group node's
    /// `subgroups` list; the lookup resolves the entry's current containing
    /// node so stale structural handles stay valid.
    pub fn subgroup(self: &Arc<Self>) -> Option<Arc<EntryGroup>> {
        self.tree.subgroup_of(self)
    }

    /// Marks the entry as detached from the tree; pending init tasks check
    /// this before starting a fiber.
    /// Detaches the entry from the tree and returns its fiber (if any) for
    /// disposal. The detached marking, fiber snapshot and clear are
    /// serialized with init via the lifecycle lock, so a pending init task
    /// never starts a fiber on a removed entry.
    pub(crate) fn detach_and_clear_fiber(&self) -> Option<Arc<Fiber>> {
        let _guard = self.lifecycle.lock();
        self.detached.store(true, Ordering::Release);
        let fiber = self.fiber.lock().clone();
        *self.fiber.lock() = None;
        fiber
    }

    /// Merges this entry's `inject` declarations into `fiber`'s inject map
    /// (mirrors `Inject.resolve(entry.options.inject, fiber.inject)`; the
    /// entry's declaration wins on conflicts).
    pub(crate) fn merge_inject_into(&self, fiber: &Arc<Fiber>) {
        let Some(names) = self.options.lock().inject.clone() else {
            return;
        };
        let mut inject = fiber.inject.lock();
        for name in names {
            inject.insert(name, None);
        }
    }

    /// Rebuilds the entry's top overlay layer from its options.
    ///
    /// The isolate labels and intercept overrides are published together in a
    /// single atomic snapshot store ([`Context::apply_overlay`]), so readers
    /// never observe a half-applied overlay reconfiguration.
    fn apply_overlay_layers(&self) {
        let isolate = self.options.lock().isolate.clone().unwrap_or_default();
        let id = self.short_id.to_string();
        let intercept = self.options.lock().intercept.clone().unwrap_or_default();
        let mut isolate_map: HashMap<String, cordis_core::Label> = HashMap::new();
        for (name, value) in isolate {
            let label = match value {
                IsolateValue::Flag(true) => Arc::<str>::from(format!("{name}#{id}")),
                IsolateValue::Label(label) => Arc::<str>::from(format!("{name}@{label}")),
                IsolateValue::Flag(false) => continue,
            };
            isolate_map.insert(name, label);
        }
        // The entry's own intercept overrides fill its top overlay layer;
        // parent layers stay reachable through the context chain (mirrors
        // the TS `entry.ctx[Context.intercept]` prototype chain).
        let mut intercept_map: HashMap<String, Arc<dyn Any + Send + Sync>> = HashMap::new();
        if let serde_yaml_ng::Value::Mapping(map) = intercept {
            for (name, value) in map {
                if let Some(name) = name.as_str() {
                    intercept_map.insert(name.to_string(), Arc::new(value));
                }
            }
        }
        self.ctx.apply_overlay(&isolate_map, &intercept_map);
    }

    /// The full id, prefixed by ancestor entry ids (mirrors `entry.id`).
    pub fn id(&self) -> String {
        match self.ancestor_entry() {
            Some(ancestor) => format!("{}{}{}", ancestor.id(), EntryTree::SEP, self.short_id),
            None => self.short_id.to_string(),
        }
    }

    fn ancestor_entry(&self) -> Option<Arc<Self>> {
        let state = self.tree.state.load_full();
        let owner = state.parent_of.get(&self.key)?;
        let group = state.groups.get(owner)?;
        group.entry.clone()
    }

    /// Whether the entry (or an ancestor) is disabled (mirrors `entry.disabled`).
    pub fn disabled(&self) -> bool {
        if self.options.lock().group == Some(true) {
            return false;
        }
        if self.options.lock().disabled == Some(true) {
            return true;
        }
        let mut entry = self.ancestor_entry();
        while let Some(current) = entry {
            if current.options.lock().disabled == Some(true) {
                return true;
            }
            entry = current.ancestor_entry();
        }
        false
    }

    /// Applies a partial options update (mirrors `entry.update`).
    pub fn update(
        self: &Arc<Self>,
        options: PartialEntryOptions,
        create: bool,
        clear_missing: bool,
    ) {
        let legacy = self.options.lock().clone();
        {
            let mut current = self.options.lock();
            if create {
                *current = options.into_options(current.id.clone(), current.name.clone());
            } else if clear_missing {
                options.apply_full(&mut current);
            } else {
                options.apply_to(&mut current);
            }
        }

        // Groups are always "enabled" per `disabled()`, but explicitly
        // disabling a group entry still stops its subtree.
        let group_disabled =
            self.options.lock().group == Some(true) && self.options.lock().disabled == Some(true);
        if group_disabled || self.disabled() {
            let fiber = self.fiber.lock().clone();
            if let Some(fiber) = fiber {
                self.tree.spawn_dispose(fiber);
            }
            *self.fiber.lock() = None;
            return;
        }

        let changed = self.options.lock().diff(&legacy);
        if changed
            .iter()
            .any(|key| *key == "isolate" || *key == "intercept")
        {
            let old_isolate = legacy.isolate.clone().unwrap_or_default();
            let new_isolate = self.options.lock().isolate.clone().unwrap_or_default();
            let changed_names: Vec<String> = new_isolate
                .keys()
                .chain(old_isolate.keys())
                .filter(|name| new_isolate.get(*name) != old_isolate.get(*name))
                .cloned()
                .collect();
            let old_labels: HashMap<String, cordis_core::Label> = changed_names
                .iter()
                .map(|name| {
                    let label = self
                        .ctx
                        .isolate_label(name)
                        .unwrap_or_else(|| Arc::from("") as cordis_core::Label);
                    (name.clone(), label)
                })
                .collect();
            self.apply_overlay_layers();
            let fiber = self.fiber.lock().clone();
            let is_group = self.options.lock().group == Some(true);
            if is_group
                && let Some(fiber) = &fiber
                && fiber.uid().is_some()
            {
                let config = self.resolve_applied_config();
                let fiber = fiber.clone();
                tokio::task::spawn(fiber.update_with(config, true));
            } else if fiber.is_some() {
                // Migrate services provided by this entry's fiber to the new
                // labels (mirrors the loader's store migration; the provider
                // may be a child entry living under the changed realm).
                for (name, old_label) in &old_labels {
                    let new_label = self.ctx.isolate_label(name);
                    if let Some(new_label) = new_label {
                        self.ctx.migrate_label(name, old_label, &new_label);
                    }
                }
            }
            // Wake fibers that depend on the re-scoped names.
            for name in &changed_names {
                let mut labels = Vec::new();
                if let Some(old) = old_labels.get(name) {
                    labels.push(old.clone());
                }
                let new = self.ctx.isolate_label(name);
                if let Some(new) = new {
                    labels.push(new);
                }
                let _ = self.ctx.notify_with_labels(name, &labels);
            }
            return;
        }

        let has_fiber = self.fiber.lock().is_some();
        if has_fiber {
            if changed.is_empty() {
                return;
            }

            self.patch_context();
        }
    }

    fn patch_context(&self) {
        // Clone out of the lock first: the config resolution below must not
        // run while the fiber guard is held (re-entry would self-deadlock).
        let fiber = self.fiber.lock().clone();
        if let Some(fiber) = fiber {
            let config = self.resolve_applied_config();

            tokio::task::spawn(fiber.update_with(config, true));
        }
    }

    /// Resolves the config for the currently registered plugin (mirrors the
    /// TS `_resolveConfig(this.fiber.runtime!.callback)`), falling back to the
    /// raw config when the plugin cannot be re-imported.
    fn resolve_applied_config(&self) -> Option<Arc<dyn Any + Send + Sync>> {
        let name = self.options.lock().name.clone();

        match self.tree.import(&name) {
            Ok(plugin) => match self.resolve_config_value(plugin.plugin()) {
                Ok(config) => config,
                Err(error) => {
                    // Re-evaluation failed mid-lifecycle: keep the previous
                    // config and surface the error through the logger.
                    self.tree.ctx.logger().error(error);
                    self.raw_config()
                }
            },
            Err(_) => self.raw_config(),
        }
    }

    fn resolve_config_value(
        &self,
        plugin: &Plugin,
    ) -> Result<Option<Arc<dyn Any + Send + Sync>>, String> {
        // Group plugins receive their config list as-is (mirrors the TS
        // `_resolveConfig` check against `EntryGroup.key`).
        if plugin.is_group {
            return Ok(self.raw_config());
        }
        // Non-group plugins: evaluate `!expr` in the config (mirrors the TS
        // `_resolveConfig` interpolation).
        let Some(config) = self.options.lock().config.clone() else {
            return Ok(None);
        };
        let Some(loader) = self.tree.ctx.get::<crate::Loader>() else {
            return Ok(Some(Arc::new(config) as Arc<dyn Any + Send + Sync>));
        };
        let evaluator = self.tree.evaluator();
        evaluate_config(&config, &*evaluator, &loader.eval_env())
            .map(|value| Some(Arc::new(value) as Arc<dyn Any + Send + Sync>))
            .map_err(|error| format!("config evaluation failed: {error}"))
    }

    fn raw_config(&self) -> Option<Arc<dyn Any + Send + Sync>> {
        self.options
            .lock()
            .config
            .clone()
            .map(|value| Arc::new(value) as Arc<dyn Any + Send + Sync>)
    }

    /// Initializes the entry: imports the plugin and creates its fiber
    /// (idempotent, mirrors `entry.init`).
    pub async fn init(self: &Arc<Self>) {
        if self.init_task.swap(true, Ordering::AcqRel) {
            return;
        }
        self.init_inner().await;
        self.init_task.store(false, Ordering::Release);
    }

    /// Reloads the entry with the plugin currently registered under its
    /// name: disposes the old fiber and re-applies.
    pub async fn reload(self: &Arc<Self>) -> Result<(), String> {
        // Clear the fiber first so the loader's self-dispose hook does not
        // mistake this intentional reload for a plugin self-dispose.
        let fiber = self.fiber.lock().clone();
        *self.fiber.lock() = None;
        if let Some(fiber) = fiber {
            let _ = tokio::task::spawn(fiber.dispose()).await;
        }
        self.init_task.store(false, Ordering::Release);
        self.init().await;
        match self.fiber.lock().clone() {
            Some(fiber) if fiber.state() == cordis_core::FiberState::Failed => {
                Err(format!("entry {} failed to reload", self.id()))
            }
            Some(_) => Ok(()),
            None => Err(format!("entry {} failed to reload", self.id())),
        }
    }

    /// Ungated initialization: registers the fiber and awaits its settle.
    /// Used by deferred init paths (`schedule_init`, `Entry::init`).
    pub(crate) async fn init_inner(self: &Arc<Self>) {
        // The entry may have been detached (removed) while this init task
        // was pending; never start a fiber on an entry that is no longer in
        // the tree. Mirror the settle bookkeeping so `await_tree` does not
        // wait forever on a task that never ran.
        let Some(fiber) = self.prepare_fiber() else {
            self.init_task.store(false, Ordering::Release);
            self.tree.tasks_notify.notify_waiters();
            return;
        };
        self.tree.await_init_settle(self, fiber).await;
    }

    /// Creates the entry's fiber under its lifecycle lock: the detached
    /// check, plugin import, config resolution and fiber registration are
    /// atomic with respect to a concurrent removal, so a removed entry never
    /// ends up with a running fiber. The returned fiber is awaited by the
    /// caller outside the lock.
    fn prepare_fiber(self: &Arc<Self>) -> Option<Arc<Fiber>> {
        let _guard = self.lifecycle.lock();
        if self.disabled() || self.detached.load(Ordering::Acquire) {
            return None;
        }
        // Single-flight init: deferred inits (`schedule_init`) and a
        // concurrent create on the same entry may race here. The lifecycle
        // lock makes the fiber check atomic with fiber creation, so only one
        // task ever registers the plugin (a second task sees the fiber and
        // no-ops instead of double-applying).
        if self.fiber.lock().is_some() {
            return None;
        }
        // The plugin is always resolved by `options.name` (mirrors the TS
        // `entry._init`, which imports `this.options.name`). `group: true`
        // only carries the lifecycle semantics of being a group container.
        let spec = match self.tree.import(&self.options.lock().name) {
            Ok(spec) => spec,
            Err(error) => {
                self.ctx.logger().error(error);
                return None;
            }
        };
        let config = match self.resolve_config_value(spec.plugin()) {
            Ok(config) => config,
            Err(error) => {
                self.ctx.logger().error(error);
                return None;
            }
        };
        self.tree.tasks.fetch_add(1, Ordering::AcqRel);
        // Clone the context out of the lock before registering: the plugin
        // registration emits `internal/plugin`, whose loader callback
        // re-enters this entry's context (self-deadlock if the guard is
        // held).
        let ctx = self.ctx.clone();
        let fiber = ctx.plugin_with_validator(spec.plugin(), config, spec.validator().cloned());
        *self.fiber.lock() = Some(fiber.clone());
        if let Some(loader) = ctx.get::<crate::Loader>() {
            loader.show_log("apply", self);
        }
        Some(fiber)
    }

    /// The outer stack lines for error reporting (mirrors `getOuterStack`).
    pub fn get_outer_stack(&self) -> Vec<String> {
        let mut result = Vec::new();
        let mut entry: Option<Arc<Self>> = self.ancestor_entry();
        let mut own_id = self.short_id.to_string();
        loop {
            let base = "cordis";
            result.push(format!("    at {base}#{own_id}"));
            match entry {
                Some(current) => {
                    own_id = current.short_id.to_string();
                    entry = current.ancestor_entry();
                }
                None => break,
            }
        }
        result
    }
}

impl std::fmt::Debug for Entry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Snapshot the fields before formatting: the `options` lock guard
        // must not outlive the statement (it would self-deadlock when
        // `disabled()` re-locks `options`).
        let id = self.id();
        let name = self.options.lock().name.clone();
        let disabled = self.disabled();
        f.debug_struct("Entry")
            .field("id", &id)
            .field("name", &name)
            .field("disabled", &disabled)
            .finish()
    }
}

/// Partial entry options for `update` (mirrors the TS `update` signature,
/// `Omit<EntryOptions, 'id' | 'name'>`: the id and name are immutable after
/// creation, so they are not part of an update).
#[derive(Clone, Debug, Default)]
pub struct PartialEntryOptions {
    /// Plugin config.
    pub config: Option<serde_yaml_ng::Value>,
    /// Whether this entry is a group.
    pub group: Option<bool>,
    /// Whether this entry is disabled.
    pub disabled: Option<bool>,
    /// Declared inject dependencies.
    pub inject: Option<Vec<String>>,
    /// Per-service isolate scopes.
    pub isolate: Option<std::collections::HashMap<String, IsolateValue>>,
    /// Per-service intercept overrides.
    pub intercept: Option<serde_yaml_ng::Value>,
    /// Extra keys preserved from the config file.
    pub extra: Option<std::collections::HashMap<String, serde_yaml_ng::Value>>,
}

impl PartialEntryOptions {
    /// Builds a full `EntryOptions` for creation.
    pub fn into_options(&self, id: String, name: String) -> EntryOptions {
        EntryOptions {
            id,
            name,
            config: self.config.clone(),
            group: self.group,
            disabled: self.disabled,
            inject: self.inject.clone(),
            isolate: self.isolate.clone(),
            intercept: self.intercept.clone(),
            extra: self.extra.clone().unwrap_or_default(),
        }
    }

    fn apply_to(&self, current: &mut EntryOptions) {
        if let Some(config) = &self.config {
            current.config = Some(config.clone());
        }
        if let Some(group) = self.group {
            current.group = Some(group);
        }
        if let Some(disabled) = self.disabled {
            current.disabled = Some(disabled);
        }
        if let Some(inject) = &self.inject {
            current.inject = Some(inject.clone());
        }
        if let Some(isolate) = &self.isolate {
            current.isolate = Some(isolate.clone());
        }
        if let Some(intercept) = &self.intercept {
            current.intercept = Some(intercept.clone());
        }
        if let Some(extra) = &self.extra {
            current.extra = extra.clone();
        }
    }

    /// Applies every field; `None` values clear the current value.
    fn apply_full(&self, current: &mut EntryOptions) {
        current.config = self.config.clone();
        current.group = self.group;
        current.disabled = self.disabled;
        current.inject = self.inject.clone();
        current.isolate = self.isolate.clone();
        current.intercept = self.intercept.clone();
        current.extra = self.extra.clone().unwrap_or_default();
    }

    /// Builds a partial update from a full options set (used by `read`).
    pub fn from_options(options: &EntryOptions) -> Self {
        Self {
            config: options.config.clone(),
            group: options.group,
            disabled: options.disabled,
            inject: options.inject.clone(),
            isolate: options.isolate.clone(),
            intercept: options.intercept.clone(),
            extra: Some(options.extra.clone()),
        }
    }
}

impl EntryOptions {
    /// Returns the keys whose values differ from `legacy`.
    fn diff(&self, legacy: &Self) -> Vec<&'static str> {
        let mut changed = Vec::new();
        if self.config != legacy.config {
            changed.push("config");
        }
        if self.disabled != legacy.disabled {
            changed.push("disabled");
        }
        if self.inject != legacy.inject {
            changed.push("inject");
        }
        if self.name != legacy.name {
            changed.push("name");
        }
        if self.isolate != legacy.isolate {
            changed.push("isolate");
        }
        if self.intercept != legacy.intercept {
            changed.push("intercept");
        }
        changed
    }
}
