//! End-to-end benchmark of entry-tree operations (create / move / remove +
//! settle), mirroring `bench/tree-bench.ts` on the JS side.
//!
//! Workloads:
//!
//! - `serial_create`: issue N creates sequentially, settle once at the end.
//! - `parallel_create`: W workers issue N creates concurrently (the
//!   remainder is spread one extra create per worker).
//! - `mixed`: pre-create G groups, then W workers create / move / remove
//!   their own entries concurrently and settle once.
//! - `same_entry_contention`: W workers move one shared entry between
//!   groups concurrently (the lifecycle lock and CAS are the contended
//!   resources); the remainder is spread one extra move per worker.
//!
//! Every workload reports end-to-end wall time (first op issued -> tree
//! settled) and self-checks the apply counter (an entry must apply exactly
//! once per create and never after a remove).
//!
//! Usage: `cargo run -p cordis-loader --release --example tree_bench -- [workers] [size] [rounds]`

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
    let extra = n % workers;
    let start = Instant::now();
    let barrier = Arc::new(tokio::sync::Barrier::new(workers));
    let mut handles = Vec::new();
    for w in 0..workers {
        let tree = tree.clone();
        let barrier = barrier.clone();
        handles.push(tokio::task::spawn(async move {
            barrier.wait().await;
            for i in 0..per_worker + usize::from(w < extra) {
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
                tree.move_entry(&id, Some(group)).expect("move_entry");
            }
            for entry in mine.iter().take(removes) {
                let id = entry.id();
                tree.remove(&id).expect("remove");
            }
        }));
    }
    for handle in handles {
        handle.await.expect("worker must not panic");
    }
    settle(tree).await;
    start.elapsed()
}

/// Measures contention on the per-entry lifecycle lock and the structural
/// CAS: W workers move one shared entry between groups concurrently, by its
/// stable short id (so relocations never invalidate the id).
async fn same_entry_contention(tree: &Arc<EntryTree>, workers: usize, ops: usize) -> Duration {
    let groups = create_groups(tree, 4).await;
    tree.create(opts("victim", "noop"), None, 0).await;
    settle(tree).await;
    let per_worker = ops / workers;
    let extra = ops % workers;
    let errors = Arc::new(AtomicU32::new(0));
    let start = Instant::now();
    let barrier = Arc::new(tokio::sync::Barrier::new(workers));
    let mut handles = Vec::new();
    for w in 0..workers {
        let tree = tree.clone();
        let barrier = barrier.clone();
        let groups = groups.clone();
        let errors = errors.clone();
        handles.push(tokio::task::spawn(async move {
            barrier.wait().await;
            for round in 0..per_worker + usize::from(w < extra) {
                let group = &groups[(w + round) % groups.len()];
                if tree.move_entry("victim", Some(group)).is_err() {
                    errors.fetch_add(1, Ordering::SeqCst);
                }
            }
        }));
    }
    for handle in handles {
        handle.await.expect("worker must not panic");
    }
    settle(tree).await;
    assert_eq!(
        errors.load(Ordering::SeqCst),
        0,
        "contended moves must not report errors"
    );
    start.elapsed()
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
    if workers == 0 || size == 0 || rounds == 0 {
        eprintln!("workers, size and rounds must all be >= 1");
        std::process::exit(1);
    }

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
            // Live entries apply exactly once; an entry removed while its
            // apply is still pending may apply zero times, so the counter
            // ranges from the live count to the total creates issued.
            let total_creates = workers * creates_per_worker;
            let live = total_creates - (creates_per_worker / 4) * workers;
            let applied = applied.load(Ordering::SeqCst) as usize;
            assert!(
                (live..=total_creates).contains(&applied),
                "applied {applied} must be in [{live}, {total_creates}]"
            );
        }
        let removes = workers * (creates_per_worker / 4);
        report(
            "mixed",
            workers * creates_per_worker + workers * creates_per_worker * 2 + removes,
            mixed_samples,
        );

        let mut contention = Vec::new();
        for _ in 0..rounds {
            let (tree, applied) = new_tree();
            contention.push(same_entry_contention(&tree, workers, size).await);
            assert_eq!(applied.load(Ordering::SeqCst), 1);
        }
        report("same_entry_contention", size, contention);
    });
}
