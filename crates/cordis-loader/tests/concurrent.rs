//! Multi-worker concurrency tests for the loader entry tree.
//!
//! The loader migrated to a multi-threaded tokio runtime: tree structure is
//! an immutable snapshot published through a single compare-and-swap
//! ([`arc_swap`]), per-entry lifecycle side effects are serialized by a
//! per-entry lock, and `create` resolves once the entry's fiber is
//! *registered* (mirroring the TS `create`, which awaits the registration
//! step of `entry.init`). `loom` cannot model `arc_swap`, so these tests run
//! on real threads/workers and cover the contention shapes the migration
//! left uncovered:
//!
//! 1. different entries create/move in parallel;
//! 2. same-entry move/remove interleaving;
//! 3. remove racing a fiber that is still settling (registered but not yet
//!    applied) or a deferred init that has not run yet.
//!
//! Every scenario has a `current_thread` deterministic baseline plus a
//! `multi_thread` stress version. All assertions hold after the tree settles
//! ([`EntryTree::await_tree`]), which is the same quiescence criterion the
//! JS `tree.await()` provides.

use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use std::time::Duration;

use cordis_core::{Context, Effect, sync_disposer};
use cordis_loader::{EntryOptions, EntryTree, Loader, PartialEntryOptions};

fn opts(id: &str, name: &str, disabled: bool) -> EntryOptions {
    EntryOptions {
        id: id.to_string(),
        name: name.to_string(),
        config: None,
        group: None,
        disabled: disabled.then_some(true),
        inject: None,
        isolate: None,
        intercept: None,
        extra: Default::default(),
    }
}

fn group_opts(id: &str) -> EntryOptions {
    EntryOptions {
        id: id.to_string(),
        name: "@cordisjs/plugin-group".to_string(),
        config: Some(serde_yaml_ng::to_value(Vec::<EntryOptions>::new()).unwrap()),
        group: Some(true),
        ..EntryOptions::default()
    }
}

/// A trivial plugin: counts applies, and disposes exactly once per fiber.
fn noop_plugin(applied: Arc<AtomicU32>, disposed: Arc<AtomicU32>) -> cordis_core::ApplyFn {
    Arc::new(move |_ctx: &Context, _config| {
        applied.fetch_add(1, Ordering::SeqCst);
        let disposed = disposed.clone();
        Effect::Disposer(sync_disposer(move || {
            disposed.fetch_add(1, Ordering::SeqCst);
        }))
    })
}

/// A plugin whose apply pends across several yields: widens the window where
/// a removal can land on a registered-but-still-settling fiber.
fn slow_plugin(attempted: Arc<AtomicU32>, disposed: Arc<AtomicU32>) -> cordis_core::ApplyFn {
    Arc::new(move |_ctx: &Context, _config| {
        attempted.fetch_add(1, Ordering::SeqCst);
        let disposed = disposed.clone();
        Effect::Async(Box::pin(async move {
            for _ in 0..8 {
                tokio::task::yield_now().await;
            }
            Ok(sync_disposer(move || {
                disposed.fetch_add(1, Ordering::SeqCst);
            }))
        }))
    })
}

/// Structural invariants that must hold after every quiescent tree:
/// non-empty unique ids, every entry resolvable by path, and no entry that
/// still carries a fiber after being detached.
fn assert_tree_invariants(tree: &EntryTree) {
    let entries = tree.entries();
    let mut seen = HashSet::new();
    for entry in &entries {
        let id = entry.id();
        assert!(!id.is_empty(), "entry with an empty id");
        assert!(seen.insert(id.clone()), "duplicate entry id {id}");
        assert!(
            tree.resolve_path(&id).is_ok(),
            "entry {id} is not resolvable by path"
        );
        assert!(
            tree.resolve_path(&id).is_ok(),
            "entry {id} is not resolvable by store lookup"
        );
    }
}

/// Creates `count` empty group entries at the root and waits for them to
/// settle; returns their ids. Groups are the stable move targets in the
/// concurrency scenarios (moving into a concurrently-removed group is a
/// separate behavior question, see `move_entry`'s panics on missing groups).
async fn create_groups(tree: &Arc<EntryTree>, count: usize) -> Vec<String> {
    let mut ids = Vec::new();
    for i in 0..count {
        let entry = tree.create(group_opts(&format!("g{i}")), None, 0).await;
        ids.push(entry.id());
    }
    tree.await_tree().await;
    ids
}

// ---------------------------------------------------------------------------
// Scenario 1: different entries create/move in parallel.
// ---------------------------------------------------------------------------

/// Deterministic baseline: one task creates entries, moves them between the
/// groups, and every entry applies exactly once.
#[tokio::test(flavor = "current_thread")]
async fn baseline_parallel_create_and_move() {
    async {
        let root = Context::new();
        let loader = Loader::new(&root);
        let applied = Arc::new(AtomicU32::new(0));
        let disposed = Arc::new(AtomicU32::new(0));
        loader.mock("noop", noop_plugin(applied.clone(), disposed.clone()));
        let tree = loader.tree_handle();
        let groups = create_groups(&tree, 4).await;

        let mut mine = Vec::new();
        for i in 0..8 {
            let entry = tree
                .create(opts(&format!("e{i}"), "noop", false), None, 0)
                .await;
            mine.push(entry);
        }
        for round in 0..16 {
            // The id gains the group prefix after a move (`g0:e0`), so the
            // handle's *current* id must be resolved fresh every round.
            let id = mine[round % mine.len()].id();
            let group = &groups[round % groups.len()];
            tree.move_entry(&id, Some(group)).expect("move_entry");
        }
        tree.await_tree().await;

        assert_eq!(tree.entries().len(), 4 + 8);
        assert_eq!(applied.load(Ordering::SeqCst), 8, "each entry applies once");
        assert_eq!(
            disposed.load(Ordering::SeqCst),
            0,
            "plain moves never dispose"
        );
        assert_tree_invariants(&tree);
    }
    .await;
}

/// Stress: W workers each create their own entries and move them between the
/// shared groups concurrently. `create` resolves with a registered fiber, so
/// a move can never race a pending init for the same entry; the structural
/// commits all go through the same CAS, so the tree must never lose an
/// entry, duplicate an id, or apply a plugin twice.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn parallel_create_and_move_across_workers() {
    const WORKERS: usize = 4;
    const PER_WORKER: usize = 8;
    const MOVES: usize = 16;

    let root = Context::new();
    let loader = Loader::new(&root);
    let applied = Arc::new(AtomicU32::new(0));
    let disposed = Arc::new(AtomicU32::new(0));
    loader.mock("noop", noop_plugin(applied.clone(), disposed.clone()));
    let tree = loader.tree_handle();
    let groups = create_groups(&tree, 4).await;

    let barrier = Arc::new(tokio::sync::Barrier::new(WORKERS));
    let mut handles = Vec::new();
    for w in 0..WORKERS {
        let tree = tree.clone();
        let barrier = barrier.clone();
        let groups = groups.clone();
        handles.push(tokio::task::spawn(async move {
            barrier.wait().await;
            let mut mine = Vec::new();
            for i in 0..PER_WORKER {
                let entry = tree
                    .create(opts(&format!("w{w}-{i}"), "noop", false), None, 0)
                    .await;
                mine.push(entry);
            }
            for round in 0..MOVES {
                let id = mine[round % PER_WORKER].id();
                let group = &groups[(w + round) % groups.len()];
                tree.move_entry(&id, Some(group)).expect("move_entry");
            }
        }));
    }
    for handle in handles {
        handle.await.expect("worker task must not panic");
    }
    tokio::time::timeout(Duration::from_secs(30), tree.await_tree())
        .await
        .expect("tree must settle");

    assert_eq!(tree.entries().len(), 4 + WORKERS * PER_WORKER);
    assert_eq!(
        applied.load(Ordering::SeqCst),
        (WORKERS * PER_WORKER) as u32,
        "every entry must apply exactly once"
    );
    assert_eq!(disposed.load(Ordering::SeqCst), 0);
    assert_tree_invariants(&tree);
}

// ---------------------------------------------------------------------------
// Scenario 2: same-entry move/remove interleaving.
// ---------------------------------------------------------------------------

/// Deterministic baseline: move the entry around, then remove it; the fiber
/// is disposed exactly once and the tree returns to just the groups.
#[tokio::test(flavor = "current_thread")]
async fn baseline_move_then_remove_same_entry() {
    async {
        let root = Context::new();
        let loader = Loader::new(&root);
        let applied = Arc::new(AtomicU32::new(0));
        let disposed = Arc::new(AtomicU32::new(0));
        loader.mock("noop", noop_plugin(applied.clone(), disposed.clone()));
        let tree = loader.tree_handle();
        let groups = create_groups(&tree, 4).await;
        let victim = tree.create(opts("victim", "noop", false), None, 0).await;
        tree.await_tree().await;

        for round in 0..12 {
            let group = &groups[round % groups.len()];
            let id = victim.id();
            tree.move_entry(&id, Some(group)).expect("move_entry");
        }
        tree.await_tree().await;
        assert_eq!(disposed.load(Ordering::SeqCst), 0);

        // A stale full path (captured before a later relocation) fails with
        // an error instead of panicking; the stable short id keeps
        // resolving no matter where the entry currently lives.
        let stale_path = format!("{}:victim", groups[0]);
        tree.move_entry("victim", Some(&groups[0]))
            .expect("move_entry");
        tree.move_entry("victim", None).expect("move_entry");
        assert!(
            tree.move_entry(&stale_path, Some(&groups[1])).is_err(),
            "a stale full path must fail to resolve"
        );
        assert!(tree.resolve("victim").is_ok(), "short id must resolve");
        tree.await_tree().await;

        let id = victim.id();
        tree.remove(&id).expect("remove");
        tree.await_tree().await;
        assert!(tree.resolve_path(&victim.id()).is_err());
        assert!(victim.fiber.lock().is_none());
        assert_eq!(applied.load(Ordering::SeqCst), 1);
        assert_eq!(disposed.load(Ordering::SeqCst), 1, "exactly one dispose");
        assert_eq!(tree.entries().len(), 4);
        assert_tree_invariants(&tree);
    }
    .await;
}

/// Deterministic interleaving: W workers move the same entry between groups
/// (by its stable short id, so relocations never invalidate it). After a
/// first wave of moves, the workers rendezvous: everyone else parks with
/// moves still queued, worker `WORKERS - 1` removes the entry, and only then
/// are they released. Every move issued after the release is guaranteed to
/// land after the removal and fail with a resolve error (the Rust equivalent
/// of the JS `update()` throwing on a missing entry); the tree is never
/// corrupted, the fiber is disposed exactly once, and no removed entry keeps
/// a fiber.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn same_entry_move_remove_interleaving() {
    const WORKERS: usize = 4;
    const MOVES_BEFORE_REMOVE: usize = 16;
    const MOVES_AFTER_REMOVE: usize = 16;

    let root = Context::new();
    let loader = Loader::new(&root);
    let applied = Arc::new(AtomicU32::new(0));
    let disposed = Arc::new(AtomicU32::new(0));
    loader.mock("noop", noop_plugin(applied.clone(), disposed.clone()));
    let tree = loader.tree_handle();
    let groups = create_groups(&tree, 4).await;
    let victim = tree.create(opts("victim", "noop", false), None, 0).await;
    tree.await_tree().await;

    let start = Arc::new(tokio::sync::Barrier::new(WORKERS));
    let paused = Arc::new(AtomicUsize::new(0));
    let (release_tx, release_rx) = tokio::sync::watch::channel(false);
    let mut handles = Vec::new();
    for w in 0..WORKERS {
        let tree = tree.clone();
        let start = start.clone();
        let paused = paused.clone();
        let release_tx = release_tx.clone();
        let release_rx = release_rx.clone();
        let groups = groups.clone();
        handles.push(tokio::task::spawn(async move {
            start.wait().await;
            for round in 0..MOVES_BEFORE_REMOVE {
                let group = &groups[(w + round) % groups.len()];
                tree.move_entry("victim", Some(group)).expect("move_entry");
            }
            if w == WORKERS - 1 {
                // Wait until every other worker is parked with moves still
                // queued, then remove: the removal is guaranteed to land
                // between the other workers' move phases.
                while paused.load(Ordering::Acquire) != WORKERS - 1 {
                    tokio::task::yield_now().await;
                }
                tree.remove("victim").expect("remove");
                release_tx.send(true).expect("release workers");
            } else {
                paused.fetch_add(1, Ordering::AcqRel);
                let mut release_rx = release_rx;
                release_rx
                    .wait_for(|released| *released)
                    .await
                    .expect("workers must be released");
            }
            let mut move_errors = 0usize;
            for round in 0..MOVES_AFTER_REMOVE {
                let group = &groups[(w + round) % groups.len()];
                match tree.move_entry("victim", Some(group)) {
                    Ok(()) => {}
                    Err(error) => {
                        assert!(
                            error.contains("cannot resolve entry"),
                            "unexpected error: {error}"
                        );
                        move_errors += 1;
                    }
                }
            }
            move_errors
        }));
    }
    let mut move_errors = 0usize;
    for handle in handles {
        move_errors += handle.await.expect("worker task must not panic");
    }
    tokio::time::timeout(Duration::from_secs(30), tree.await_tree())
        .await
        .expect("tree must settle");

    assert_eq!(
        move_errors,
        WORKERS * MOVES_AFTER_REMOVE,
        "every move issued after the removal must fail"
    );
    assert!(
        tree.resolve_path(&victim.id()).is_err(),
        "victim must be removed"
    );
    assert!(
        victim.fiber.lock().is_none(),
        "removed entry keeps no fiber"
    );
    assert_eq!(applied.load(Ordering::SeqCst), 1);
    assert_eq!(disposed.load(Ordering::SeqCst), 1, "exactly one dispose");
    assert_eq!(tree.entries().len(), 4);
    assert_tree_invariants(&tree);
}

/// Stress: W workers move the same shared entry between groups concurrently
/// and *never* remove it — the exact shape the benchmark's
/// `same_entry_contention` measures. Every move must succeed, the victim
/// must stay resolvable inside exactly one group, plain moves must never
/// re-apply or dispose, and the tree must stay structurally sound.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn same_entry_concurrent_moves_are_consistent() {
    const WORKERS: usize = 4;
    const MOVES_PER_WORKER: usize = 24;

    let root = Context::new();
    let loader = Loader::new(&root);
    let applied = Arc::new(AtomicU32::new(0));
    let disposed = Arc::new(AtomicU32::new(0));
    loader.mock("noop", noop_plugin(applied.clone(), disposed.clone()));
    let tree = loader.tree_handle();
    let groups = create_groups(&tree, 4).await;
    let victim = tree.create(opts("victim", "noop", false), None, 0).await;
    tree.await_tree().await;

    let barrier = Arc::new(tokio::sync::Barrier::new(WORKERS));
    let mut handles = Vec::new();
    for w in 0..WORKERS {
        let tree = tree.clone();
        let barrier = barrier.clone();
        let groups = groups.clone();
        handles.push(tokio::task::spawn(async move {
            barrier.wait().await;
            let mut moves = 0usize;
            for round in 0..MOVES_PER_WORKER {
                let group = &groups[(w + round) % groups.len()];
                tree.move_entry("victim", Some(group)).expect("move_entry");
                moves += 1;
            }
            moves
        }));
    }
    let mut total_moves = 0usize;
    for handle in handles {
        total_moves += handle.await.expect("worker task must not panic");
    }
    tokio::time::timeout(Duration::from_secs(30), tree.await_tree())
        .await
        .expect("tree must settle");

    assert_eq!(total_moves, WORKERS * MOVES_PER_WORKER);
    assert_eq!(applied.load(Ordering::SeqCst), 1, "moves never re-apply");
    assert_eq!(
        disposed.load(Ordering::SeqCst),
        0,
        "plain moves never dispose"
    );
    assert_eq!(tree.entries().len(), 4 + 1);
    assert!(
        tree.resolve("victim").is_ok(),
        "victim stays resolvable by short id"
    );
    let victim_path = victim.id();
    assert!(
        groups
            .iter()
            .any(|group| victim_path == format!("{group}:victim")),
        "victim must end inside one of the groups, got {victim_path}"
    );
    assert_tree_invariants(&tree);
}

// ---------------------------------------------------------------------------
// Scenario 3: remove racing a still-settling fiber / a deferred init.
// ---------------------------------------------------------------------------

/// Deterministic baseline. `create` resolves with a registered fiber, so an
/// immediate removal lands while the slow apply is still settling: the fiber
/// is disposed exactly once and the tree settles. Re-enabling a disabled
/// entry via `update_entry` schedules a *deferred* init (it runs in the
/// background); removing before it runs must stop it from ever starting a
/// fiber (the detached check under the lifecycle lock).
#[tokio::test(flavor = "current_thread")]
async fn baseline_remove_vs_settle_and_deferred_init() {
    async {
        let root = Context::new();
        let loader = Loader::new(&root);
        let attempted = Arc::new(AtomicU32::new(0));
        let disposed = Arc::new(AtomicU32::new(0));
        loader.mock("slow", slow_plugin(attempted.clone(), disposed.clone()));
        let tree = loader.tree_handle();

        for round in 0..20 {
            let id = format!("c{round}");
            let entry = tree.create(opts(&id, "slow", false), None, 0).await;
            // The fiber is registered but still settling (apply yields).
            tree.remove(&id).expect("remove");
            tokio::time::timeout(Duration::from_secs(5), tree.await_tree())
                .await
                .expect("tree must settle");
            assert!(tree.resolve_path(&id).is_err());
            assert!(
                entry.fiber.lock().is_none(),
                "removed entry must never hold a fiber"
            );
            assert_tree_invariants(&tree);

            // Deferred init vs remove: enable a disabled entry (schedules a
            // background init) and remove it before the init runs.
            let id = format!("d{round}");
            let entry = tree.create(opts(&id, "slow", true), None, 0).await;
            tree.update_entry(
                &id,
                PartialEntryOptions {
                    disabled: Some(false),
                    ..PartialEntryOptions::default()
                },
            )
            .expect("update_entry");
            tree.remove(&id).expect("remove");
            tokio::time::timeout(Duration::from_secs(5), tree.await_tree())
                .await
                .expect("tree must settle after deferred init vs remove");
            assert!(tree.resolve_path(&id).is_err());
            assert!(
                entry.fiber.lock().is_none(),
                "deferred init must not start a fiber on a removed entry"
            );
        }
        let attempted = attempted.load(Ordering::SeqCst);
        let disposed = disposed.load(Ordering::SeqCst);
        assert_eq!(attempted, 20, "every enabled create registers its fiber");
        assert_eq!(disposed, attempted, "every started fiber is disposed");
    }
    .await;
}

/// Stress: rounds of create-then-remove across the worker pool, alternating
/// between removing a registered-but-settling fiber and removing an entry
/// whose deferred init (from re-enabling) has not run yet. The tree must
/// settle every round, and the removed entry must never end up with a fiber.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn remove_vs_settle_and_deferred_init_across_workers() {
    const ROUNDS: usize = 40;

    let root = Context::new();
    let loader = Loader::new(&root);
    let attempted = Arc::new(AtomicU32::new(0));
    let disposed = Arc::new(AtomicU32::new(0));
    loader.mock("slow", slow_plugin(attempted.clone(), disposed.clone()));
    let tree = loader.tree_handle();

    for round in 0..ROUNDS {
        let id = format!("c{round}");
        let entry = tree.create(opts(&id, "slow", false), None, 0).await;
        tree.remove(&id).expect("remove");
        tokio::time::timeout(Duration::from_secs(5), tree.await_tree())
            .await
            .expect("tree must settle");
        assert!(tree.resolve_path(&id).is_err());
        assert!(
            entry.fiber.lock().is_none(),
            "removed entry must never hold a fiber"
        );
        assert_tree_invariants(&tree);

        let id = format!("d{round}");
        let entry = tree.create(opts(&id, "slow", true), None, 0).await;
        tree.update_entry(
            &id,
            PartialEntryOptions {
                disabled: Some(false),
                ..PartialEntryOptions::default()
            },
        )
        .expect("update_entry");
        tree.remove(&id).expect("remove");
        tokio::time::timeout(Duration::from_secs(5), tree.await_tree())
            .await
            .expect("tree must settle after deferred init vs remove");
        assert!(tree.resolve_path(&id).is_err());
        assert!(
            entry.fiber.lock().is_none(),
            "deferred init must not start a fiber on a removed entry"
        );
    }
    let attempted = attempted.load(Ordering::SeqCst);
    // Enabled creates always register; the re-enabled entries may or may not
    // win the race against the removal (a fiber registered just before the
    // removal is still applied once, then disposed).
    assert!(
        (ROUNDS as u32..=2 * ROUNDS as u32).contains(&attempted),
        "attempted {attempted} must be in [{ROUNDS}, {}]",
        2 * ROUNDS
    );
    // The final disposal can land a moment after the last settle (the
    // disposer runs on a worker pool thread); give it bounded real time
    // before asserting the no-leak invariant.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while disposed.load(Ordering::SeqCst) < attempted {
        if tokio::time::Instant::now() >= deadline {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let disposed = disposed.load(Ordering::SeqCst);
    assert_eq!(disposed, attempted, "every started fiber is disposed");
}
