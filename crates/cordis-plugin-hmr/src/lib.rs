//! Cordis HMR plugin.
//!
//! File watching with debounce and ignored globs. Changes are routed to
//! config-file owners through the `hmr/config-change` event: the first
//! truthy `serial` listener claims the file (e.g. the include plugin
//! refreshes its tree), and only unclaimed files emit `hmr/change`.

pub mod build;
pub mod graph;
pub mod reload;

use parking_lot::Mutex;
use std::any::Any;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use globset::{Glob, GlobSet, GlobSetBuilder};

use cordis_core::{Context, Effect, Service, sync_disposer};
use notify::{RecommendedWatcher, RecursiveMode, Watcher};
use serde::Deserialize;

/// HMR config (mirrors `Hmr.Config` defaults).
#[derive(Clone, Debug, Deserialize, serde::Serialize)]
pub struct HmrConfig {
    /// Base directory for resolving `root` and ignored globs.
    #[serde(default)]
    pub base: Option<String>,
    /// Directories to watch.
    #[serde(default = "default_root")]
    pub root: Vec<String>,
    /// Debounce window in milliseconds.
    #[serde(default = "default_debounce")]
    pub debounce: u64,
    /// Glob patterns to ignore (relative to `base`).
    #[serde(default = "default_ignored")]
    pub ignored: Vec<String>,
}

fn default_root() -> Vec<String> {
    vec![".".to_string()]
}

fn default_debounce() -> u64 {
    100
}

fn default_ignored() -> Vec<String> {
    vec![
        "**/node_modules".to_string(),
        "**/.*".to_string(),
        "cache".to_string(),
        "data".to_string(),
    ]
}

impl Default for HmrConfig {
    fn default() -> Self {
        Self {
            base: None,
            root: default_root(),
            debounce: default_debounce(),
            ignored: default_ignored(),
        }
    }
}

/// The HMR service (mirrors the `Hmr` plugin in the TS reference).
pub struct HmrService {
    /// The HMR configuration.
    pub config: HmrConfig,
}

impl Service for HmrService {
    const NAME: &'static str = "hmr";
}

/// Registers the HMR plugin: watches `config.root` and routes changes.
pub fn hmr_plugin() -> cordis_core::Plugin {
    use cordis_core::Plugin;
    Plugin {
        is_group: false,
        name: Some("hmr".to_string()),
        inject: vec![],
        apply: Arc::new(|ctx: &Context, config: &Arc<dyn Any + Send + Sync>| {
            let config = config
                .downcast_ref::<serde_yaml_ng::Value>()
                .and_then(|value| serde_yaml_ng::from_value::<HmrConfig>(value.clone()).ok())
                .unwrap_or_default();
            let base_dir = config.base.as_deref().map_or_else(
                || std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
                PathBuf::from,
            );
            let watcher = FileWatcher::start(ctx.clone(), config, base_dir);
            Effect::Disposer(sync_disposer(move || {
                watcher.stop();
            }))
        }),
    }
}

/// The running file watcher.
pub struct FileWatcher {
    handle: Option<tokio::task::JoinHandle<()>>,
    watcher: Arc<Mutex<Option<RecommendedWatcher>>>,
    watched: Vec<PathBuf>,
}

impl FileWatcher {
    /// Starts watching; returns a handle that stops the watcher on drop.
    pub fn start(ctx: Context, config: HmrConfig, base_dir: PathBuf) -> Arc<Self> {
        let (tx, rx) = std::sync::mpsc::channel();
        let (event_tx, mut event_rx) = tokio::sync::mpsc::channel::<PathBuf>(64);
        let watcher = match RecommendedWatcher::new(
            tx,
            notify::Config::default().with_poll_interval(std::time::Duration::from_millis(500)),
        ) {
            Ok(watcher) => watcher,
            Err(error) => {
                ctx.logger().error(format!("cannot start watcher: {error}"));
                return Arc::new(Self {
                    handle: None,
                    watcher: Arc::new(Mutex::new(None)),
                    watched: Vec::new(),
                });
            }
        };
        let watcher = Arc::new(Mutex::new(Some(watcher)));
        let mut watched = Vec::new();
        for root in &config.root {
            let path = base_dir.join(root);
            if let Some(watcher) = watcher.lock().as_mut() {
                if let Err(error) = watcher.watch(&path, RecursiveMode::Recursive) {
                    ctx.logger()
                        .warn(format!("cannot watch {}: {error}", path.display()));
                } else {
                    watched.push(path);
                }
            }
        }

        let ignored = match IgnoreList::new(&config.ignored, base_dir.clone()) {
            Ok(ignored) => ignored,
            Err(error) => {
                ctx.logger()
                    .warn(format!("invalid ignore pattern: {error}"));
                IgnoreList::empty(base_dir)
            }
        };
        let debounce = config.debounce.max(1);
        // The notify channel is blocking; forward to a tokio channel on a
        // dedicated thread so the single-threaded runtime never blocks.
        std::thread::spawn(move || {
            while let Ok(Ok(notify::Event { paths, .. })) = rx.recv() {
                for path in paths {
                    let _ = event_tx.blocking_send(path);
                }
            }
        });
        let handle = tokio::task::spawn(async move {
            let mut pending: Option<PathBuf>;
            while let Some(path) = event_rx.recv().await {
                // Directory events are noise for HMR: notify reports the
                // parent directory when entries change, and routing a
                // directory as a change would clobber the debounce slot with
                // a path that can never be a config or source file.
                if path.is_dir() || ignored.is_ignored(&path) {
                    continue;
                }
                pending = Some(path);
                tokio::time::sleep(std::time::Duration::from_millis(debounce)).await;
                if let Some(path) = pending.take() {
                    route_change(&ctx, &path).await;
                }
            }
        });

        Arc::new(Self {
            handle: Some(handle),
            watcher,
            watched,
        })
    }

    /// Stops the watcher.
    pub fn stop(&self) {
        if let Some(handle) = &self.handle {
            handle.abort();
        }
        if let Some(watcher) = self.watcher.lock().as_mut() {
            for path in &self.watched {
                let _ = watcher.unwatch(path);
            }
        }
    }
}

/// Compiled `ignored` patterns matched against paths relative to `base`
/// (mirrors the JS `picomatch(ignored)` matcher over
/// `relative(baseDir, path)`).
pub struct IgnoreList {
    globs: GlobSet,
    base: PathBuf,
}

impl IgnoreList {
    /// Compiles the `ignored` patterns; fails on the first invalid pattern.
    pub fn new(patterns: &[String], base: PathBuf) -> Result<Self, String> {
        let mut builder = GlobSetBuilder::new();
        for pattern in patterns {
            let glob = Glob::new(pattern).map_err(|error| error.to_string())?;
            builder.add(glob);
        }
        let globs = builder.build().map_err(|error| error.to_string())?;
        Ok(Self { globs, base })
    }

    /// An ignore list that matches nothing.
    pub fn empty(base: PathBuf) -> Self {
        Self {
            globs: GlobSetBuilder::new().build().expect("empty glob set"),
            base,
        }
    }

    /// Whether `path` is ignored: the path itself or any ancestor directory
    /// matches a pattern. Checking ancestors mirrors chokidar pruning
    /// ignored directories, so files under `node_modules` are ignored even
    /// though the pattern only names the directory.
    pub fn is_ignored(&self, path: &Path) -> bool {
        let relative = path.strip_prefix(&self.base).unwrap_or(path);
        let mut current = Some(relative);
        while let Some(candidate) = current {
            if self.globs.is_match(candidate) {
                return true;
            }
            current = candidate.parent();
        }
        false
    }
}

async fn route_change(ctx: &Context, path: &Path) {
    // Ask config-file owners (e.g. the include plugin) to claim the change;
    // the first truthy `serial` listener short-circuits. Only files nobody
    // claims are broadcast as `hmr/change`.
    let claimed = ctx
        .serial("hmr/config-change", &[Arc::new(path.to_path_buf())], None)
        .await
        .map_or_else(
            |error| {
                ctx.logger()
                    .error(format!("hmr/config-change listener failed: {error}"));
                false
            },
            |result| result.is_some(),
        );
    if !claimed
        && let Err(error) = ctx.emit(
            "hmr/change",
            &[Arc::new(path.to_string_lossy().into_owned())],
        )
    {
        ctx.logger()
            .error(format!("hmr/change emit failed: {error}"));
    }
}

/// Validates an HMR config (defaults + field shape).
pub fn validate_config(config: &HmrConfig) -> Result<(), String> {
    if config.debounce == 0 {
        return Err(ConfigError::DebounceNotPositive.message("en-US"));
    }
    Ok(())
}

/// HMR config validation errors (en-US/zh-CN localized messages).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfigError {
    /// `debounce` must be a positive integer.
    DebounceNotPositive,
    /// `root` must be a non-empty array.
    RootNotArray,
}

impl ConfigError {
    /// The localized validation message for `locale`.
    pub fn message(self, locale: &str) -> String {
        match (locale, self) {
            ("en-US", Self::DebounceNotPositive) => {
                "hmr.config.debounce: must be a positive integer".to_string()
            }
            ("zh-CN", Self::DebounceNotPositive) => "hmr.config.debounce: 必须为正整数".to_string(),
            ("en-US", Self::RootNotArray) => {
                "hmr.config.root: must be a non-empty array".to_string()
            }
            ("zh-CN", Self::RootNotArray) => "hmr.config.root: 不能为空数组".to_string(),
            (_, error) => format!("hmr.config.{}: invalid value", error.field()),
        }
    }

    fn field(self) -> &'static str {
        match self {
            Self::DebounceNotPositive => "debounce",
            Self::RootNotArray => "root",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ignore_list_matches_ancestor_directories() {
        let base = PathBuf::from("/base");
        let list = IgnoreList::new(&["**/node_modules".to_string()], base.clone()).unwrap();
        assert!(list.is_ignored(&base.join("node_modules/pkg.js")));
        assert!(list.is_ignored(&base.join("a/node_modules/pkg.js")));
        assert!(!list.is_ignored(&base.join("src.js")));
    }

    #[test]
    fn ignore_list_matches_plain_directory_patterns() {
        let base = PathBuf::from("/base");
        let list = IgnoreList::new(&["cache".to_string()], base.clone()).unwrap();
        assert!(list.is_ignored(&base.join("cache/x")));
        assert!(!list.is_ignored(&base.join("src/cache")));
    }

    #[test]
    fn empty_ignore_list_matches_nothing() {
        let base = PathBuf::from("/base");
        let list = IgnoreList::empty(base.clone());
        assert!(!list.is_ignored(&base.join("anything")));
    }

    #[test]
    fn ignore_list_rejects_invalid_patterns() {
        assert!(IgnoreList::new(&["[".to_string()], PathBuf::from("/")).is_err());
    }
}
