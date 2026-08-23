//! Cordis plugin loader (Rust port).
//!
//! Replaces the TS `@cordisjs/plugin-loader` package: entry tree management,
//! group/include semantics, and `!expr` config evaluation via minijinja.
#![recursion_limit = "256"]

pub mod config;
pub mod context_bridge;
pub mod entry;
pub mod evaluator;
mod group_tree;
pub mod host_runtime;
pub mod loader;
pub mod plugin_meta;
pub mod so;

pub use config::{atomic_write, parse_config, serialize_config, to_sorted_value};
pub use entry::{Entry, EntryOptions, EntryTree, IsolateValue, PartialEntryOptions};
pub use evaluator::{
    ConfigEvaluator, EvalEnv, EvalError, MinijinjaEvaluator, MinijinjaFunction, evaluate_config,
    reject_exprs,
};
pub use group_tree::EntryGroup;
pub use host_runtime::{HostRuntime, host_spawn};
pub use loader::{Loader, LoaderIntercept, group_plugin};
pub use plugin_meta::PluginMeta;
pub use so::{
    LoadError, NativePluginLoader, PluginArtifact, PluginLoader, SoPlugin, host_vtable,
    is_plugin_path,
};
