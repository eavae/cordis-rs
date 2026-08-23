//! End-to-end benchmark of entry-tree operations (create / move / remove +
//! settle), mirroring `bench/tree-bench.ts` on the JS side.
//!
//! Workloads:
//!
//! - `serial_create`: issue N creates sequentially, settle once at the end.
//! - `parallel_create`: W workers each create N/W entries concurrently.
//! - `mixed`: pre-create G groups, then W workers create / move / remove
//!   their own entries concurrently and settle once.
//! - `same_entry_contention`: W workers move one shared entry between
//!   groups concurrently (the lifecycle lock and CAS are the contended
//!   resources).
//!
//! Every workload reports end-to-end wall time (first op issued -> tree
//! settled) and self-checks the apply counter (an entry must apply exactly
//! once per create and never after a remove).
//!
//! Usage: `cargo run -p cordis-loader --release --example tree_bench -- [workers] [size] [rounds]`

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use cordis_core::{Context, Effect};
use cordis_loader::{EntryOptions, EntryTree, Loader};
use tokio::runtime::Builder;

fn opts(id: &str, name: &str) -> EntryOptions {
    EntryOptions {
        id: id.to_string(),
        name: name.to_string(),
        config: None,
        group: None,
        disabled: None,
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

fn noop_plugin(applied: Arc<AtomicU32>) -> cordis_core::ApplyFn {
    Arc::new(move |_ctx: &Context, _config| {
        applied.fetch_add(1, Ordering::SeqCst);
        Effect::None
    })
}

/// A fresh tree with a no-op plugin registered; the returned counter is
/// incremented exactly once per fiber apply.
fn new_tree() -> (Arc<EntryTree>, Arc<AtomicU32>) {
    let root = Context::new();
    let loader = Loader::new(&root);
    let applied = Arc::new(AtomicU32::new(0));
    loader.mock("noop", noop_plugin(applied.clone()));
    (loader.tree_handle(), applied)
}

async fn create_groups(tree: &Arc<EntryTree>, count: usize) -> Vec<String> {
    let mut ids = Vec::new();
    for i in 0..count {
        let entry = tree.create(group_opts(&format!("g{i}")), None, 0).await;
        ids.push(entry.id());
    }
    tree.await_tree().await;
    ids
}

async fn settle(tree: &Arc<EntryTree>) {
    tokio::time::timeout(Duration::from_secs(60), tree.await_tree())
        .await
        .expect("tree must settle");
}

async fn serial_create(tree: &Arc<EntryTree>, n: usize) -> Duration {
    let start = Instant::now();
    for i in 0..n {
        tree.create(opts(&format!("e{i}"), "noop"), None, 0).await;
    }
    settle(tree).await;
    start.elapsed()
}

async fn parallel_create(tree: &Arc<EntryTree>, workers: usize, n: usize) -> Duration {
    let per_worker = n / workers;
    let start = Instant::now();
    let barrier = Arc::new(tokio::sync::Barrier::new(workers));
    let mut handles = Vec::new();
    for w in 0..workers {
        let tree = tree.clone();
        let barrier = barrier.clone();
        handles.push(tokio::task::spawn(async move {
            barrier.wait().await;
            for i in 0..per_worker {
                tree.create(opts(&format!("w{w}-{i}"), "noop"), None, 0)
                    .await;
            }
        }));
    }
    for handle in handles {
        handle.await.expect("worker must not panic");
    }
    settle(tree).await;
    start.elapsed()
}

#[allow(clippy::too_many_arguments)]
async fn mixed(
    tree: &Arc<EntryTree>,
    workers: usize,
    groups: usize,
    creates: usize,
    moves: usize,
    removes: usize,
) -> Duration {
    let groups = create_groups(tree, groups).await;
    let start = Instant::now();
    let barrier = Arc::new(tokio::sync::Barrier::new(workers));
    let mut handles = Vec::new();
    for w in 0..workers {
        let tree = tree.clone();
        let barrier = barrier.clone();
        let groups = groups.clone();
        handles.push(tokio::task::spawn(async move {
            barrier.wait().await;
            let mut mine = Vec::new();
            for i in 0..creates {
                mine.push(
                    tree.create(opts(&format!("w{w}-{i}"), "noop"), None, 0)
                        .await,
                );
            }
            for round in 0..moves {
                let id = mine[round % creates].id();
                let group = &groups[(w + round) % groups.len()];
                tree.move_entry(&id, Some(group));
            }
            for entry in mine.iter().take(removes) {
                let id = entry.id();
                tree.remove(&id);
            }
        }));
    }
    for handle in handles {
        handle.await.expect("worker must not panic");
    }
    settle(tree).await;
    start.elapsed()
}

/// Returns the elapsed time and the number of moves that panicked because
/// the entry was relocated (by another worker) between reading its id and
/// committing the move. The current id-based API re-resolves the path inside
/// the CAS, so a stale path panics; the JS `update()` resolves the entry
/// once and operates on the object, so it never does. Both sides are
/// reported so the contention cost stays comparable.
async fn same_entry_contention(
    tree: &Arc<EntryTree>,
    workers: usize,
    ops: usize,
) -> (Duration, usize) {
    let groups = create_groups(tree, 4).await;
    let victim = tree.create(opts("victim", "noop"), None, 0).await;
    settle(tree).await;
    let per_worker = ops / workers;
    let start = Instant::now();
    let barrier = Arc::new(tokio::sync::Barrier::new(workers));
    let mut handles = Vec::new();
    for w in 0..workers {
        let tree = tree.clone();
        let barrier = barrier.clone();
        let groups = groups.clone();
        let victim = victim.clone();
        handles.push(tokio::task::spawn(async move {
            barrier.wait().await;
            let mut panics = 0usize;
            for round in 0..per_worker {
                let id = victim.id();
                let group = &groups[(w + round) % groups.len()];
                let result = catch_unwind(AssertUnwindSafe(|| tree.move_entry(&id, Some(group))));
                if result.is_err() {
                    panics += 1;
                }
            }
            panics
        }));
    }
    let mut panics = 0usize;
    for handle in handles {
        panics += handle.await.expect("worker must not panic");
    }
    settle(tree).await;
    (start.elapsed(), panics)
}

fn median(mut samples: Vec<Duration>) -> Duration {
    samples.sort();
    samples[samples.len() / 2]
}

fn report(name: &str, ops: usize, samples: Vec<Duration>) {
    let best = median(samples);
    let ops_per_sec = ops as f64 / best.as_secs_f64();
    println!(
        "{name}_ms={:.3} {name}_ops={ops} {name}_ops_s={ops_per_sec:.0}",
        best.as_secs_f64() * 1000.0
    );
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let workers: usize = args.get(1).and_then(|s| s.parse().ok()).unwrap_or(4);
    let size: usize = args.get(2).and_then(|s| s.parse().ok()).unwrap_or(1_000);
    let rounds: usize = args.get(3).and_then(|s| s.parse().ok()).unwrap_or(5);

    // The contention workload deliberately races id reads against concurrent
    // relocations; the resulting "cannot resolve entry" panics are caught and
    // counted (see `same_entry_contention`), so keep them out of the report.
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let message = info
            .payload()
            .downcast_ref::<&str>()
            .copied()
            .or_else(|| {
                info.payload()
                    .downcast_ref::<String>()
                    .map(|message| message.as_str())
            })
            .unwrap_or("");
        if !message.contains("cannot resolve entry") {
            default_hook(info);
        }
    }));

    let runtime = Builder::new_multi_thread()
        .worker_threads(workers)
        .enable_all()
        .build()
        .expect("failed to build tokio runtime");

    runtime.block_on(async {
        println!("workers={workers} size={size} rounds={rounds}");

        // Warm-up: a fresh tree for each workload so counters stay exact.
        {
            let (tree, _) = new_tree();
            serial_create(&tree, size.min(100)).await;
        }
        {
            let (tree, _) = new_tree();
            parallel_create(&tree, workers, size.min(100)).await;
        }
        {
            let (tree, _) = new_tree();
            mixed(&tree, workers, 4, 10, 10, 2).await;
        }
        {
            let (tree, _) = new_tree();
            same_entry_contention(&tree, workers, 20).await;
        }

        let mut serial = Vec::new();
        for _ in 0..rounds {
            let (tree, applied) = new_tree();
            serial.push(serial_create(&tree, size).await);
            assert_eq!(applied.load(Ordering::SeqCst), size as u32);
        }
        report("serial_create", size, serial);

        let mut parallel = Vec::new();
        for _ in 0..rounds {
            let (tree, applied) = new_tree();
            parallel.push(parallel_create(&tree, workers, size).await);
            assert_eq!(applied.load(Ordering::SeqCst), size as u32);
        }
        report("parallel_create", size, parallel);

        let creates_per_worker = (size / workers).max(1);
        let mut mixed_samples = Vec::new();
        for _ in 0..rounds {
            let (tree, applied) = new_tree();
            mixed_samples.push(
                mixed(
                    &tree,
                    workers,
                    8,
                    creates_per_worker,
                    creates_per_worker * 2,
                    creates_per_worker / 4,
                )
                .await,
            );
            // Live entries apply exactly once; entries removed before their
            // init ran apply zero times, the rest apply once before removal.
            let live = size - (creates_per_worker / 4) * workers;
            let applied = applied.load(Ordering::SeqCst) as usize;
            assert!(
                (live..=size).contains(&applied),
                "applied {applied} must be in [{live}, {size}]"
            );
        }
        report(
            "mixed",
            size + workers * creates_per_worker * 2,
            mixed_samples,
        );

        let mut contention = Vec::new();
        let mut contention_panics = Vec::new();
        for _ in 0..rounds {
            let (tree, applied) = new_tree();
            let (elapsed, panics) = same_entry_contention(&tree, workers, size).await;
            contention.push(elapsed);
            contention_panics.push(panics);
            assert_eq!(applied.load(Ordering::SeqCst), 1);
        }
        let panics = contention_panics.iter().copied().max().unwrap_or(0);
        report("same_entry_contention", size, contention);
        println!("same_entry_contention_stale_path_panics={panics}");
    });
}
