//! Declarative YAML plugin system: `hassil` subset compiler, schema validator, and window-aware router.

pub mod hassil;
pub mod router;
pub mod schema;

pub use router::{
    ActionSpec, CompiledIntentRule, LoadedPlugin, PluginMatch, PluginRouter, WhenCondition,
    core_decision_for, discover_plugins, load_plugin, load_plugin_with_adapter, render_template,
};
pub use schema::{normalize_key, validate_plugin_dir};
