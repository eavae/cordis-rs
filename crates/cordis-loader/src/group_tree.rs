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
    /// Removes `entry` and its subtree from the tree, dropping its group
    /// node and flat indexes. The committed snapshot's removed subtree is
    /// reported in the outcome.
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
#[derive(Default, Clone)]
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
        GroupOp::RemoveEntry { entry } => {
            let containing = containing_group(state, entry)?;
            let chain = chain_to_group(state, &containing).ok_or(CommitError::EntryMissing)?;
            let removed = collect_subtree_entries(&containing, entry);
            Ok(Some(PlannedChange {
                changes: vec![remove_entry_change(chain, entry.clone())],
                index: IndexDeltas {
                    parent_of: vec![(entry.key, None)],
                    short_ids: vec![(entry.short_id.clone(), None)],
                    by_ctx: vec![(entry.ctx.inner_ptr(), None)],
                    groups: vec![(entry.key, None)],
                },
                outcome: CommitOutcome::Applied {
                    target_group: None,
                    removed,
                },
            }))
        }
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
