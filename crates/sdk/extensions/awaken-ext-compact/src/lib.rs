//! `awaken-ext-compact` — within-session context compaction as a bounded context.
//!
//! Compaction summarizes the older part of a long conversation so future Runs
//! carry a short summary instead of the full history. This crate owns the
//! compactor [`agent`]'s config and prompts and the pure [`fold`] policy (which
//! prefix to summarize); the host wires them onto its aux-agent substrate and
//! activates a Run-scoped request window only after prefix coverage exists.
//!
//! Compaction is a *different* concern from memory (`awaken-ext-memory`): memory
//! is cross-session persistence, compaction is within-session window management.
//! They share only the aux-agent substrate.

pub mod agent;
pub mod backend;
pub mod config;
pub mod fold;
pub mod micro_compact;
pub mod plugin;
mod tokens;

pub use agent::{
    COMPACT_AGENT_ID, DEFAULT_COMPACT_INSTRUCTIONS, SUMMARIZE_PROMPT, default_compact_agent,
};
pub use backend::{CompactArtifact, CompactBackend, CompactRequest};
pub use config::CompactConfig;
pub use fold::fold_point;
pub use micro_compact::{MicroCompactConfig, MicroCompactPlan, plan_micro_compact};
pub use plugin::{
    COMPACT_PLUGIN_ID, CompactAuxiliaryAgents, CompactPlugin,
    config_schema as compact_config_schema,
};
