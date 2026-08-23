//! Persistent group tree and its atomic commit engine.
//!
//! The tree is an immutable snapshot value ([`TreeState`]) published through
//! an [`ArcSwap`]. Structural operations are expressed declaratively as
//! [`GroupOp`]s and committed through [`GroupTree::commit`]; the engine
//! resolves the affected paths, rebuilds the tree bottom-up with structural
//! sharing, and maintains the reverse indexes in the same commit.

use std::fmt;
use std::sync::Arc;

use arc_swap::ArcSwap;

use cordis_core::Context;

use crate::entry::{Entry, EntryTree};

/// A group node in the entry tree.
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

impl fmt::Debug for EntryGroup {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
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
pub(crate) struct TreeState {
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
    pub(crate) fn resolve(&self, id: &str) -> Result<(Arc<Entry>, Vec<Arc<EntryGroup>>), String> {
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
/// paths. Every rebuilt node is re-registered in `groups`; the commit engine
/// applies the remaining index deltas (`parent_of`, `short_ids`, `by_ctx`).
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

/// Resolves the live node and root-first chain for `group` (which may be
/// stale), using the owning entry's key.
pub(crate) fn live_group_chain(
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

/// Collects every entry reachable through `group`'s subtree, depth-first.
pub(crate) fn collect_entries(group: &Arc<EntryGroup>, result: &mut Vec<Arc<Entry>>) {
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

/// A declarative structural operation. All handles are stable identities
/// (entry keys), so plans stay valid across concurrent relocations.
pub(crate) enum GroupOp<'a> {
    /// Inserts `entry` into the group identified by `parent` at `position`
    /// (clamped to the group's length), registering its flat indexes.
    InsertEntry {
        entry: Arc<Entry>,
        parent: Option<&'a str>,
        position: usize,
    },
    /// Removes `entry` and its subtree from the tree, dropping every
    /// removed entry's group node and flat indexes. The committed
    /// snapshot's removed subtree is reported in the outcome.
    RemoveEntry { entry: Arc<Entry> },
    /// Moves `entry` (and its subgroup) to the end of `parent`'s entry list
    /// in one transaction. Same-group moves and moves into the entry's own
    /// subtree are no-ops.
    MoveEntry {
        entry: Arc<Entry>,
        parent: Option<&'a str>,
    },
    /// Attaches `subgroup` under its owner `entry` (no-op when the owner
    /// already has one).
    InsertSubgroup {
        entry: Arc<Entry>,
        subgroup: Arc<EntryGroup>,
    },
}

/// A fully planned commit: node transforms plus reverse-index deltas.
#[derive(Default)]
pub(crate) struct PlannedChange {
    pub(crate) changes: Vec<StructuralChange>,
    pub(crate) index: IndexDeltas,
    pub(crate) outcome: CommitOutcome,
}

/// Reverse-index updates applied by the commit engine. `Some` inserts,
/// `None` removes.
#[derive(Default, Clone)]
pub(crate) struct IndexDeltas {
    pub(crate) parent_of: Vec<(u64, Option<u64>)>,
    pub(crate) short_ids: Vec<(Arc<str>, Option<Arc<Entry>>)>,
    pub(crate) by_ctx: Vec<(usize, Option<Arc<Entry>>)>,
    pub(crate) groups: Vec<(u64, Option<Arc<EntryGroup>>)>,
}

/// What a commit did, for caller-side side effects.
#[derive(Default, Clone, Debug)]
pub(crate) enum CommitOutcome {
    /// Nothing changed (no-op commit).
    #[default]
    Noop,
    /// The commit applied.
    Applied {
        /// The committed target group (moves only).
        target_group: Option<Arc<EntryGroup>>,
        /// Entries removed from the tree by the commit (subtree children,
        /// excluding the removed entry itself), for caller-side disposal.
        removed: Vec<Arc<Entry>>,
    },
}

/// Why a commit could not apply.
#[derive(Debug)]
pub(crate) enum CommitError {
    /// The operation's subject entry is absent from the committed snapshot
    /// (callers add their id context).
    EntryMissing,
    /// A resolution failure with a ready message.
    Message(String),
}

impl fmt::Display for CommitError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CommitError::EntryMissing => f.write_str("entry not found in the tree"),
            CommitError::Message(message) => f.write_str(message),
        }
    }
}

/// The atomic tree container: immutable snapshots published through an
/// `ArcSwap`, with a transactional commit engine on top.
pub(crate) struct GroupTree {
    state: ArcSwap<TreeState>,
}

impl GroupTree {
    /// Creates an empty tree with a root group for `ctx`.
    pub(crate) fn new(ctx: Context) -> Self {
        Self {
            state: ArcSwap::from_pointee(TreeState::root(ctx)),
        }
    }

    /// Loads the current immutable snapshot.
    pub(crate) fn load_full(&self) -> Arc<TreeState> {
        self.state.load_full()
    }

    /// Commits declarative operations in a single atomic transaction.
    pub(crate) fn commit(&self, ops: &[GroupOp<'_>]) -> Result<CommitOutcome, CommitError> {
        self.commit_with(|old| plan_ops(old, ops))
    }

    /// Commits a caller-provided plan. The planner runs against each
    /// snapshot attempt (rcu retries on contention) and must be pure apart
    /// from its own bookkeeping. Returning `Ok(None)` keeps the current
    /// state unchanged (no-op commit).
    pub(crate) fn commit_with(
        &self,
        mut plan: impl FnMut(&TreeState) -> Result<Option<PlannedChange>, CommitError>,
    ) -> Result<CommitOutcome, CommitError> {
        let mut outcome = CommitOutcome::Noop;
        let mut error: Option<CommitError> = None;
        self.state.rcu(|old| {
            // Each attempt is authoritative on its own: rcu may re-run this
            // closure on contention, so per-attempt state is reset here.
            outcome = CommitOutcome::Noop;
            error = None;
            match plan(old) {
                Ok(Some(planned)) => {
                    outcome = planned.outcome.clone();
                    apply_plan(old, planned)
                }
                Ok(None) => Arc::clone(old),
                Err(message) => {
                    error = Some(message);
                    Arc::clone(old)
                }
            }
        });
        if let Some(error) = error {
            return Err(error);
        }
        Ok(outcome)
    }
}

fn plan_ops(state: &TreeState, ops: &[GroupOp<'_>]) -> Result<Option<PlannedChange>, CommitError> {
    let mut merged = PlannedChange::default();
    let mut any = false;
    for op in ops {
        let Some(planned) = plan_op(state, op)? else {
            continue;
        };
        any = true;
        merged.changes.extend(planned.changes);
        merged.index.parent_of.extend(planned.index.parent_of);
        merged.index.short_ids.extend(planned.index.short_ids);
        merged.index.by_ctx.extend(planned.index.by_ctx);
        merged.index.groups.extend(planned.index.groups);
        merged.outcome = planned.outcome;
    }
    Ok(any.then_some(merged))
}

fn plan_op(state: &TreeState, op: &GroupOp<'_>) -> Result<Option<PlannedChange>, CommitError> {
    match op {
        GroupOp::InsertEntry {
            entry,
            parent,
            position,
        } => {
            let chain = state.resolve_group_chain(*parent).map_err(|error| {
                CommitError::Message(format!("cannot resolve parent group: {error}"))
            })?;
            let group = chain.last().expect("group chain").clone();
            Ok(Some(PlannedChange {
                changes: vec![insert_entry_change(chain, entry.clone(), *position)],
                index: IndexDeltas {
                    parent_of: vec![(entry.key, Some(group_owner_key(&group)))],
                    short_ids: vec![(entry.short_id.clone(), Some(entry.clone()))],
                    by_ctx: vec![(entry.ctx.inner_ptr(), Some(entry.clone()))],
                    groups: vec![],
                },
                outcome: CommitOutcome::Applied {
                    target_group: None,
                    removed: vec![],
                },
            }))
        }
        GroupOp::RemoveEntry { entry } => plan_remove(state, entry),
        GroupOp::MoveEntry { entry, parent } => {
            let source = containing_group(state, entry)?;
            let source_chain = chain_to_group(state, &source).ok_or(CommitError::EntryMissing)?;
            let target_chain = state.resolve_group_chain(*parent).map_err(|error| {
                CommitError::Message(format!("cannot resolve parent group: {error}"))
            })?;
            let target = target_chain.last().expect("target group chain").clone();
            // Defensive: a concurrent same-entry operation may have
            // invalidated the caller's pre-check; keep the old state in that
            // case (mirrors the pre-refactor no-op semantics).
            let moves_into_own_subtree = target_chain.iter().any(|group| {
                group
                    .entry
                    .as_ref()
                    .is_some_and(|owner| Arc::ptr_eq(owner, entry))
            });
            if moves_into_own_subtree || Arc::ptr_eq(&source, &target) {
                return Ok(None);
            }
            let subgroup_of_entry = source
                .subgroups
                .iter()
                .find(|(owner, _)| Arc::ptr_eq(owner, entry))
                .map(|(_, subgroup)| subgroup.clone());
            Ok(Some(PlannedChange {
                changes: vec![
                    remove_entry_change(source_chain, entry.clone()),
                    insert_entry_with_subgroup_change(
                        target_chain,
                        entry.clone(),
                        subgroup_of_entry,
                    ),
                ],
                index: IndexDeltas {
                    parent_of: vec![(entry.key, Some(group_owner_key(&target)))],
                    short_ids: vec![],
                    by_ctx: vec![],
                    groups: vec![],
                },
                outcome: CommitOutcome::Applied {
                    target_group: Some(target.clone()),
                    removed: vec![],
                },
            }))
        }
        GroupOp::InsertSubgroup { entry, subgroup } => {
            let containing = containing_group(state, entry)?;
            if containing
                .subgroups
                .iter()
                .any(|(owner, _)| Arc::ptr_eq(owner, entry))
            {
                return Ok(None);
            }
            let chain = chain_to_group(state, &containing).ok_or(CommitError::EntryMissing)?;
            Ok(Some(PlannedChange {
                changes: vec![attach_subgroup_change(
                    chain,
                    entry.clone(),
                    subgroup.clone(),
                )],
                index: IndexDeltas {
                    parent_of: vec![],
                    short_ids: vec![],
                    by_ctx: vec![],
                    groups: vec![(entry.key, Some(subgroup.clone()))],
                },
                outcome: CommitOutcome::Applied {
                    target_group: None,
                    removed: vec![],
                },
            }))
        }
    }
}

/// Plans the removal of `entry` and its whole subtree: node transform,
/// reverse-index cleanup for every removed entry, and the removed subtree in
/// the outcome (for caller-side disposal). Used by [`GroupOp::RemoveEntry`]
/// and by callers that reconcile membership against a snapshot (e.g. the
/// loader's `read_group`).
pub(crate) fn plan_remove(
    state: &TreeState,
    entry: &Arc<Entry>,
) -> Result<Option<PlannedChange>, CommitError> {
    let containing = containing_group(state, entry)?;
    let chain = chain_to_group(state, &containing).ok_or(CommitError::EntryMissing)?;
    let removed = collect_subtree_entries(&containing, entry);
    let mut index = IndexDeltas {
        parent_of: vec![(entry.key, None)],
        short_ids: vec![(entry.short_id.clone(), None)],
        by_ctx: vec![(entry.ctx.inner_ptr(), None)],
        groups: vec![(entry.key, None)],
    };
    for child in &removed {
        index.parent_of.push((child.key, None));
        index.short_ids.push((child.short_id.clone(), None));
        index.by_ctx.push((child.ctx.inner_ptr(), None));
        index.groups.push((child.key, None));
    }
    Ok(Some(PlannedChange {
        changes: vec![remove_entry_change(chain, entry.clone())],
        index,
        outcome: CommitOutcome::Applied {
            target_group: None,
            removed,
        },
    }))
}

/// The group node containing `entry` in the current snapshot.
fn containing_group(state: &TreeState, entry: &Arc<Entry>) -> Result<Arc<EntryGroup>, CommitError> {
    let owner = state
        .parent_of
        .get(&entry.key)
        .copied()
        .ok_or(CommitError::EntryMissing)?;
    state
        .groups
        .get(&owner)
        .cloned()
        .ok_or(CommitError::EntryMissing)
}

fn insert_entry_change(
    chain: Vec<Arc<EntryGroup>>,
    entry: Arc<Entry>,
    position: usize,
) -> StructuralChange {
    let position = position.min(chain.last().expect("chain").entries.len());
    StructuralChange {
        chain,
        apply: Box::new(move |node| {
            let mut entries = node.entries.clone();
            if position == 0 {
                entries.push_front(entry.clone());
            } else if position == entries.len() {
                entries.push_back(entry.clone());
            } else {
                entries.insert(position, entry.clone());
            }
            rebuild_group(node, entries, node.subgroups.clone())
        }),
    }
}

fn remove_entry_change(chain: Vec<Arc<EntryGroup>>, entry: Arc<Entry>) -> StructuralChange {
    StructuralChange {
        chain,
        apply: Box::new(move |node| {
            // Remove by index: `im::Vector` removal is O(log n), and the
            // linear scan is the same cost a full filtered rebuild would
            // pay, without the tree-node churn.
            let mut entries = node.entries.clone();
            if let Some(index) = entries
                .iter()
                .position(|candidate| Arc::ptr_eq(candidate, &entry))
            {
                entries.remove(index);
            }
            let subgroups: Vec<(Arc<Entry>, Arc<EntryGroup>)> = node
                .subgroups
                .iter()
                .filter(|(owner, _)| !Arc::ptr_eq(owner, &entry))
                .cloned()
                .collect();
            rebuild_group(node, entries, Arc::new(subgroups))
        }),
    }
}

fn insert_entry_with_subgroup_change(
    chain: Vec<Arc<EntryGroup>>,
    entry: Arc<Entry>,
    subgroup: Option<Arc<EntryGroup>>,
) -> StructuralChange {
    StructuralChange {
        chain,
        apply: Box::new(move |node| {
            let mut entries = node.entries.clone();
            entries.push_back(entry.clone());
            let mut subgroups = node.subgroups.as_ref().clone();
            if let Some(subgroup) = &subgroup {
                subgroups.push((entry.clone(), subgroup.clone()));
            }
            rebuild_group(node, entries, Arc::new(subgroups))
        }),
    }
}

fn attach_subgroup_change(
    chain: Vec<Arc<EntryGroup>>,
    entry: Arc<Entry>,
    subgroup: Arc<EntryGroup>,
) -> StructuralChange {
    StructuralChange {
        chain,
        apply: Box::new(move |node| {
            let mut subgroups = node.subgroups.as_ref().clone();
            subgroups.push((entry.clone(), subgroup.clone()));
            rebuild_group(node, node.entries.clone(), Arc::new(subgroups))
        }),
    }
}

fn apply_plan(old: &TreeState, planned: PlannedChange) -> Arc<TreeState> {
    let mut parent_of = old.parent_of.clone();
    for (key, owner) in planned.index.parent_of {
        match owner {
            Some(owner) => {
                parent_of.insert(key, owner);
            }
            None => {
                parent_of.remove(&key);
            }
        }
    }
    let mut groups = old.groups.clone();
    for (key, node) in planned.index.groups {
        match node {
            Some(node) => {
                groups.insert(key, node);
            }
            None => {
                groups.remove(&key);
            }
        }
    }
    let mut short_ids = old.short_ids.clone();
    for (key, entry) in planned.index.short_ids {
        match entry {
            Some(entry) => {
                short_ids.insert(key, entry);
            }
            None => {
                short_ids.remove(&key);
            }
        }
    }
    let mut by_ctx = old.by_ctx.clone();
    for (ptr, entry) in planned.index.by_ctx {
        match entry {
            Some(entry) => {
                by_ctx.insert(ptr, entry);
            }
            None => {
                by_ctx.remove(&ptr);
            }
        }
    }
    let new_root = rebuild_tree(&old.root, &planned.changes, &mut groups);
    Arc::new(TreeState {
        root: new_root,
        parent_of,
        groups,
        short_ids,
        by_ctx,
    })
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::Arc;

    use cordis_core::Context;

    use super::*;
    use crate::entry::{Entry, EntryOptions, EntryTree};

    fn options(id: &str) -> EntryOptions {
        EntryOptions {
            id: id.to_string(),
            name: id.to_string(),
            config: None,
            group: None,
            disabled: None,
            inject: None,
            isolate: None,
            intercept: None,
            extra: HashMap::new(),
        }
    }

    fn new_entry(tree: &Arc<EntryTree>, parent: &Arc<EntryGroup>, id: &str) -> Arc<Entry> {
        Entry::new(tree.clone(), parent.clone(), options(id))
    }

    fn root(tree: &Arc<EntryTree>) -> Arc<EntryGroup> {
        tree.state.load_full().root.clone()
    }

    fn subgroup_of(owner: &Arc<Entry>) -> Arc<EntryGroup> {
        Arc::new(EntryGroup {
            ctx: owner.ctx.clone(),
            entry: Some(owner.clone()),
            entries: im::Vector::new(),
            subgroups: Arc::new(Vec::new()),
        })
    }

    #[test]
    fn insert_entry_registers_indexes() {
        let tree = EntryTree::new(&Context::new());
        let entry = new_entry(&tree, &root(&tree), "a");
        let outcome = tree
            .state
            .commit(&[GroupOp::InsertEntry {
                entry: entry.clone(),
                parent: None,
                position: 0,
            }])
            .expect("insert");
        assert!(matches!(outcome, CommitOutcome::Applied { .. }));
        let state = tree.state.load_full();
        assert_eq!(state.parent_of.get(&entry.key), Some(&0));
        assert!(Arc::ptr_eq(
            state.short_ids.get(&entry.short_id).expect("short id"),
            &entry,
        ));
        assert!(Arc::ptr_eq(
            state.by_ctx.get(&entry.ctx.inner_ptr()).expect("by ctx"),
            &entry,
        ));
        assert!(state.root.entries.iter().any(|e| Arc::ptr_eq(e, &entry)));
    }

    #[test]
    fn insert_entry_respects_position_and_clamps() {
        let tree = EntryTree::new(&Context::new());
        let a = new_entry(&tree, &root(&tree), "a");
        let b = new_entry(&tree, &root(&tree), "b");
        let c = new_entry(&tree, &root(&tree), "c");
        tree.state
            .commit(&[GroupOp::InsertEntry {
                entry: a.clone(),
                parent: None,
                position: 0,
            }])
            .unwrap();
        tree.state
            .commit(&[GroupOp::InsertEntry {
                entry: b.clone(),
                parent: None,
                position: 0,
            }])
            .unwrap();
        tree.state
            .commit(&[GroupOp::InsertEntry {
                entry: c.clone(),
                parent: None,
                position: 999,
            }])
            .unwrap();
        let state = tree.state.load_full();
        let ids: Vec<&str> = state
            .root
            .entries
            .iter()
            .map(|entry| entry.short_id.as_ref())
            .collect();
        assert_eq!(ids, vec!["b", "a", "c"]);
    }

    #[test]
    fn remove_entry_cleans_indexes_and_reports_subtree() {
        let tree = EntryTree::new(&Context::new());
        let g = new_entry(&tree, &root(&tree), "g");
        tree.state
            .commit(&[GroupOp::InsertEntry {
                entry: g.clone(),
                parent: None,
                position: 0,
            }])
            .unwrap();
        let subgroup = subgroup_of(&g);
        tree.state
            .commit(&[GroupOp::InsertSubgroup {
                entry: g.clone(),
                subgroup: subgroup.clone(),
            }])
            .unwrap();
        let x = Entry::new(tree.clone(), subgroup.clone(), options("x"));
        let y = Entry::new(tree.clone(), subgroup.clone(), options("y"));
        tree.state
            .commit(&[GroupOp::InsertEntry {
                entry: x.clone(),
                parent: Some("g"),
                position: 0,
            }])
            .unwrap();
        tree.state
            .commit(&[GroupOp::InsertEntry {
                entry: y.clone(),
                parent: Some("g"),
                position: 0,
            }])
            .unwrap();

        let outcome = tree
            .state
            .commit(&[GroupOp::RemoveEntry { entry: g.clone() }])
            .unwrap();
        let removed = match outcome {
            CommitOutcome::Applied { removed, .. } => removed,
            CommitOutcome::Noop => panic!("remove must apply"),
        };
        assert_eq!(removed.len(), 2);
        assert!(removed.iter().any(|entry| Arc::ptr_eq(entry, &x)));
        assert!(removed.iter().any(|entry| Arc::ptr_eq(entry, &y)));

        let state = tree.state.load_full();
        assert!(!state.parent_of.contains_key(&g.key));
        assert!(!state.groups.contains_key(&g.key));
        assert!(!state.short_ids.contains_key(&g.short_id));
        assert!(!state.by_ctx.contains_key(&g.ctx.inner_ptr()));
        assert!(
            state
                .root
                .entries
                .iter()
                .all(|entry| !Arc::ptr_eq(entry, &g))
        );
        assert!(!state.short_ids.contains_key(&x.short_id));
        assert!(!state.short_ids.contains_key(&y.short_id));
        assert!(!state.parent_of.contains_key(&x.key));
        assert!(!state.by_ctx.contains_key(&x.ctx.inner_ptr()));
        assert!(!state.parent_of.contains_key(&y.key));
        assert!(!state.by_ctx.contains_key(&y.ctx.inner_ptr()));
    }

    #[test]
    fn move_entry_reparents_and_carries_its_subgroup() {
        let tree = EntryTree::new(&Context::new());
        let g = new_entry(&tree, &root(&tree), "g");
        let a = new_entry(&tree, &root(&tree), "a");
        tree.state
            .commit(&[GroupOp::InsertEntry {
                entry: g.clone(),
                parent: None,
                position: 0,
            }])
            .unwrap();
        tree.state
            .commit(&[GroupOp::InsertEntry {
                entry: a.clone(),
                parent: None,
                position: 0,
            }])
            .unwrap();
        let subgroup_g = subgroup_of(&g);
        tree.state
            .commit(&[GroupOp::InsertSubgroup {
                entry: g.clone(),
                subgroup: subgroup_g.clone(),
            }])
            .unwrap();
        // `a` owns a subgroup with a child; the whole node must follow `a`.
        let subgroup_a = subgroup_of(&a);
        tree.state
            .commit(&[GroupOp::InsertSubgroup {
                entry: a.clone(),
                subgroup: subgroup_a.clone(),
            }])
            .unwrap();
        let z = Entry::new(tree.clone(), subgroup_a.clone(), options("z"));
        tree.state
            .commit(&[GroupOp::InsertEntry {
                entry: z.clone(),
                parent: Some("a"),
                position: 0,
            }])
            .unwrap();
        // Inserting `z` rebuilt `a`'s subgroup node; resolve the live one.
        let subgroup_a = tree.state.load_full().groups.get(&a.key).unwrap().clone();

        let outcome = tree
            .state
            .commit(&[GroupOp::MoveEntry {
                entry: a.clone(),
                parent: Some("g"),
            }])
            .unwrap();
        let CommitOutcome::Applied { target_group, .. } = outcome else {
            panic!("move must apply");
        };
        // The outcome carries the plan-time target (its ctx is stable across
        // rebuilds).
        assert!(Arc::ptr_eq(&target_group.expect("target"), &subgroup_g));

        let state = tree.state.load_full();
        assert_eq!(state.parent_of.get(&a.key), Some(&g.key));
        assert!(
            state
                .root
                .entries
                .iter()
                .all(|entry| !Arc::ptr_eq(entry, &a))
        );
        let live_target = state.groups.get(&g.key).expect("g subgroup");
        assert!(
            live_target
                .entries
                .iter()
                .any(|entry| Arc::ptr_eq(entry, &a))
        );
        let moved_subgroup = live_target
            .subgroups
            .iter()
            .find(|(owner, _)| Arc::ptr_eq(owner, &a))
            .map(|(_, subgroup)| subgroup.clone())
            .expect("a subgroup moved along");
        assert!(Arc::ptr_eq(&moved_subgroup, &subgroup_a));
        assert!(
            subgroup_a
                .entries
                .iter()
                .any(|entry| Arc::ptr_eq(entry, &z))
        );
        // The child's containing group is still `a`'s own subgroup.
        assert_eq!(state.parent_of.get(&z.key), Some(&a.key));
    }

    #[test]
    fn move_entry_same_group_is_noop() {
        let tree = EntryTree::new(&Context::new());
        let a = new_entry(&tree, &root(&tree), "a");
        tree.state
            .commit(&[GroupOp::InsertEntry {
                entry: a.clone(),
                parent: None,
                position: 0,
            }])
            .unwrap();
        let before = tree.state.load_full();
        let outcome = tree
            .state
            .commit(&[GroupOp::MoveEntry {
                entry: a.clone(),
                parent: None,
            }])
            .unwrap();
        assert!(matches!(outcome, CommitOutcome::Noop));
        let after = tree.state.load_full();
        assert!(Arc::ptr_eq(&before.root, &after.root));
    }

    #[test]
    fn move_entry_into_own_subtree_is_noop() {
        let tree = EntryTree::new(&Context::new());
        let g = new_entry(&tree, &root(&tree), "g");
        tree.state
            .commit(&[GroupOp::InsertEntry {
                entry: g.clone(),
                parent: None,
                position: 0,
            }])
            .unwrap();
        tree.state
            .commit(&[GroupOp::InsertSubgroup {
                entry: g.clone(),
                subgroup: subgroup_of(&g),
            }])
            .unwrap();
        let before = tree.state.load_full();
        let outcome = tree
            .state
            .commit(&[GroupOp::MoveEntry {
                entry: g.clone(),
                parent: Some("g"),
            }])
            .unwrap();
        assert!(matches!(outcome, CommitOutcome::Noop));
        let after = tree.state.load_full();
        assert!(Arc::ptr_eq(&before.root, &after.root));
    }

    #[test]
    fn missing_entry_errors_and_keeps_state() {
        let tree = EntryTree::new(&Context::new());
        let ghost = new_entry(&tree, &root(&tree), "ghost");
        let before = tree.state.load_full();
        let error = tree
            .state
            .commit(&[GroupOp::RemoveEntry {
                entry: ghost.clone(),
            }])
            .unwrap_err();
        assert!(matches!(error, CommitError::EntryMissing));
        let error = tree
            .state
            .commit(&[GroupOp::MoveEntry {
                entry: ghost.clone(),
                parent: None,
            }])
            .unwrap_err();
        assert!(matches!(error, CommitError::EntryMissing));
        let after = tree.state.load_full();
        assert!(Arc::ptr_eq(&before.root, &after.root));
    }

    #[test]
    fn unresolvable_parent_reports_message() {
        let tree = EntryTree::new(&Context::new());
        let a = new_entry(&tree, &root(&tree), "a");
        tree.state
            .commit(&[GroupOp::InsertEntry {
                entry: a.clone(),
                parent: None,
                position: 0,
            }])
            .unwrap();
        let error = tree
            .state
            .commit(&[GroupOp::MoveEntry {
                entry: a.clone(),
                parent: Some("nope"),
            }])
            .unwrap_err();
        assert!(matches!(
            error,
            CommitError::Message(message) if message.contains("cannot resolve parent group")
        ));
    }

    #[test]
    fn insert_subgroup_attaches_and_noops_on_duplicate() {
        let tree = EntryTree::new(&Context::new());
        let g = new_entry(&tree, &root(&tree), "g");
        tree.state
            .commit(&[GroupOp::InsertEntry {
                entry: g.clone(),
                parent: None,
                position: 0,
            }])
            .unwrap();
        let subgroup = subgroup_of(&g);
        let outcome = tree
            .state
            .commit(&[GroupOp::InsertSubgroup {
                entry: g.clone(),
                subgroup: subgroup.clone(),
            }])
            .unwrap();
        assert!(matches!(outcome, CommitOutcome::Applied { .. }));
        let state = tree.state.load_full();
        assert!(Arc::ptr_eq(
            state.groups.get(&g.key).expect("group node"),
            &subgroup,
        ));
        let before = tree.state.load_full();
        let outcome = tree
            .state
            .commit(&[GroupOp::InsertSubgroup {
                entry: g.clone(),
                subgroup: subgroup_of(&g),
            }])
            .unwrap();
        assert!(matches!(outcome, CommitOutcome::Noop));
        let after = tree.state.load_full();
        assert!(Arc::ptr_eq(&before.root, &after.root));
    }

    #[test]
    fn multi_op_commit_applies_all_ops() {
        let tree = EntryTree::new(&Context::new());
        let g = new_entry(&tree, &root(&tree), "g");
        let a = new_entry(&tree, &root(&tree), "a");
        let b = new_entry(&tree, &root(&tree), "b");
        tree.state
            .commit(&[GroupOp::InsertEntry {
                entry: g.clone(),
                parent: None,
                position: 0,
            }])
            .unwrap();
        tree.state
            .commit(&[GroupOp::InsertEntry {
                entry: a.clone(),
                parent: None,
                position: 0,
            }])
            .unwrap();
        tree.state
            .commit(&[GroupOp::InsertEntry {
                entry: b.clone(),
                parent: None,
                position: 0,
            }])
            .unwrap();
        tree.state
            .commit(&[GroupOp::InsertSubgroup {
                entry: g.clone(),
                subgroup: subgroup_of(&g),
            }])
            .unwrap();

        let outcome = tree
            .state
            .commit(&[
                GroupOp::RemoveEntry { entry: b.clone() },
                GroupOp::MoveEntry {
                    entry: a.clone(),
                    parent: Some("g"),
                },
            ])
            .unwrap();
        assert!(matches!(outcome, CommitOutcome::Applied { .. }));
        let state = tree.state.load_full();
        assert!(!state.short_ids.contains_key(&b.short_id));
        assert_eq!(state.parent_of.get(&a.key), Some(&g.key));
        let live_target = state.groups.get(&g.key).expect("g subgroup");
        assert!(
            live_target
                .entries
                .iter()
                .any(|entry| Arc::ptr_eq(entry, &a))
        );
    }

    #[test]
    fn indexes_stay_consistent_with_the_tree() {
        let tree = EntryTree::new(&Context::new());
        let g = new_entry(&tree, &root(&tree), "g");
        let a = new_entry(&tree, &root(&tree), "a");
        let x = new_entry(&tree, &root(&tree), "x");
        tree.state
            .commit(&[GroupOp::InsertEntry {
                entry: g.clone(),
                parent: None,
                position: 0,
            }])
            .unwrap();
        tree.state
            .commit(&[GroupOp::InsertEntry {
                entry: a.clone(),
                parent: None,
                position: 0,
            }])
            .unwrap();
        tree.state
            .commit(&[GroupOp::InsertSubgroup {
                entry: g.clone(),
                subgroup: subgroup_of(&g),
            }])
            .unwrap();
        tree.state
            .commit(&[GroupOp::InsertEntry {
                entry: x.clone(),
                parent: Some("g"),
                position: 0,
            }])
            .unwrap();
        tree.state
            .commit(&[GroupOp::MoveEntry {
                entry: a.clone(),
                parent: Some("g"),
            }])
            .unwrap();

        let state = tree.state.load_full();
        let mut parent_of = HashMap::new();
        let mut short_ids = Vec::new();
        let mut by_ctx = Vec::new();
        let mut groups = HashMap::new();
        fn walk(
            node: &Arc<EntryGroup>,
            parent_of: &mut HashMap<u64, u64>,
            short_ids: &mut Vec<Arc<Entry>>,
            by_ctx: &mut Vec<Arc<Entry>>,
            groups: &mut HashMap<u64, Arc<EntryGroup>>,
        ) {
            groups.insert(group_owner_key(node), node.clone());
            for entry in node.entries.iter() {
                parent_of.insert(entry.key, group_owner_key(node));
                short_ids.push(entry.clone());
                by_ctx.push(entry.clone());
                if let Some((_, subgroup)) = node
                    .subgroups
                    .iter()
                    .find(|(owner, _)| Arc::ptr_eq(owner, entry))
                {
                    walk(subgroup, parent_of, short_ids, by_ctx, groups);
                }
            }
        }
        walk(
            &state.root,
            &mut parent_of,
            &mut short_ids,
            &mut by_ctx,
            &mut groups,
        );

        assert_eq!(state.parent_of.len(), parent_of.len());
        for (key, owner) in &parent_of {
            assert_eq!(state.parent_of.get(key), Some(owner));
        }
        assert_eq!(state.groups.len(), groups.len());
        for (key, node) in &groups {
            assert!(Arc::ptr_eq(
                state.groups.get(key).expect("group node"),
                node,
            ));
        }
        assert_eq!(state.short_ids.len(), short_ids.len());
        for entry in &short_ids {
            assert!(Arc::ptr_eq(
                state.short_ids.get(&entry.short_id).expect("short id"),
                entry,
            ));
        }
        assert_eq!(state.by_ctx.len(), by_ctx.len());
        for entry in &by_ctx {
            assert!(Arc::ptr_eq(
                state.by_ctx.get(&entry.ctx.inner_ptr()).expect("by ctx"),
                entry,
            ));
        }
    }

    #[test]
    fn structural_sharing_keeps_untouched_subtrees() {
        let tree = EntryTree::new(&Context::new());
        let g = new_entry(&tree, &root(&tree), "g");
        let h = new_entry(&tree, &root(&tree), "h");
        tree.state
            .commit(&[GroupOp::InsertEntry {
                entry: g.clone(),
                parent: None,
                position: 0,
            }])
            .unwrap();
        tree.state
            .commit(&[GroupOp::InsertEntry {
                entry: h.clone(),
                parent: None,
                position: 0,
            }])
            .unwrap();
        let subgroup_g = subgroup_of(&g);
        let subgroup_h = subgroup_of(&h);
        tree.state
            .commit(&[GroupOp::InsertSubgroup {
                entry: g.clone(),
                subgroup: subgroup_g.clone(),
            }])
            .unwrap();
        tree.state
            .commit(&[GroupOp::InsertSubgroup {
                entry: h.clone(),
                subgroup: subgroup_h.clone(),
            }])
            .unwrap();

        // Mutate `g`'s branch; `h`'s subgroup node must keep its identity.
        let x = Entry::new(tree.clone(), subgroup_g.clone(), options("x"));
        tree.state
            .commit(&[GroupOp::InsertEntry {
                entry: x.clone(),
                parent: Some("g"),
                position: 0,
            }])
            .unwrap();
        let state = tree.state.load_full();
        assert!(Arc::ptr_eq(
            state.groups.get(&h.key).expect("h subgroup"),
            &subgroup_h,
        ));
    }

    #[test]
    fn commit_with_planner_noop_keeps_state() {
        let tree = EntryTree::new(&Context::new());
        let before = tree.state.load_full();
        let outcome = tree.state.commit_with(|_| Ok(None)).unwrap();
        assert!(matches!(outcome, CommitOutcome::Noop));
        let after = tree.state.load_full();
        assert!(Arc::ptr_eq(&before.root, &after.root));

        let error = tree
            .state
            .commit_with(|_| Err(CommitError::Message("boom".to_string())))
            .unwrap_err();
        assert!(matches!(error, CommitError::Message(message) if message == "boom"));
    }
}
