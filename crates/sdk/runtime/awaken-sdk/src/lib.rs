// @formal surface exclude=sdk_facade
// @formal owner crates/sdk/extensions/awaken-ext-permission/src/lib.rs
// @formal reason: Pure re-export and builder wiring facade over awaken-runtime and awaken-ext-permission; decides no permission or commit authority of its own.
//! Single-dependency ergonomic facade for embedding Awaken Agents in Rust.
//!
//! Re-exports [`awaken_runtime`] core types, live streaming & committed folding
//! (`events`), oversized tool-output spill policies (`tools`), freely
//! composable [`RuntimeBuilder`] assembly, and wall clock ([`WallClock`],
//! [`system_clock`]). Enable optional Cargo features as needed:
//! - `providers` — real LLM provider adapters (`awaken-provider-genai`)
//! - `coding-tools` — built-in `read/write/edit/glob/grep/bash` tools + rule-based approval preset
//! - `compact` — context compaction & zero-LLM-token micro-compaction plugin (`awaken-ext-compact`)
//! - `full` — enables `providers`, `coding-tools`, and `compact`
//! - `test-support` — exposes `MemoryCommitCoordinator` for in-memory tests and prototypes

mod builder;

pub use awaken_runtime::{
    ApprovalError, ApprovalOptions, CancellationToken, CircuitBreakerConfig, ConfigurationError,
    Conversation, EndCause, Error, ExecutableAgentSnapshot, ModelBinding, PermissionGate, Plugin,
    PromptCacheControl, ResponseFormat, ResumeResult, RetryPolicy, RunBudget, RunInput, RunOutcome,
    RunOutcomeError, RunState, Runtime, RuntimeErrorKind, RuntimeRunContext, events, model,
    permission, scope_run_budget, tools, validate_configuration,
};
#[cfg(feature = "test-support")]
pub use awaken_store_inmem::MemoryCommitCoordinator;
pub use awaken_time::{WallClock, system_clock};
pub use builder::{AssembledRuntime, RuntimeBuilder};

#[cfg(feature = "providers")]
pub mod providers {
    pub use awaken_provider_genai::{AdapterKind, GenaiExecutor};
}

#[cfg(feature = "compact")]
pub mod compact {
    pub use awaken_ext_compact::{
        COMPACT_PLUGIN_ID, CompactArtifact, CompactBackend, CompactConfig, CompactPlugin,
        CompactRequest, MicroCompactConfig, MicroCompactPlan, plan_micro_compact,
    };

    /// Construct a [`CompactPlugin`] configured for zero-LLM-token
    /// micro-compaction of bulky stale tool results (no LLM summarizer backend
    /// required).
    #[must_use]
    pub fn micro_compact_plugin(
        config: MicroCompactConfig,
        max_tokens: Option<u32>,
    ) -> CompactPlugin {
        CompactPlugin::new(CompactConfig {
            max_tokens,
            micro_compact: Some(config),
            ..CompactConfig::default()
        })
    }
}

#[cfg(feature = "coding-tools")]
pub mod coding {
    use std::sync::Arc;

    pub use awaken_ext_builtin_tools::{CODING_HAND_TOOL_IDS, CodingToolset, HandToolContext};
    pub use awaken_ext_permission::{
        PermissionRule, PermissionRuleset, RuleBasedToolPermissionPolicy, ToolCallPattern,
        ToolPermissionBehavior, coding_read_allow_write_ask,
    };

    use crate::{
        PermissionGate, Runtime, RuntimeRunContext, WallClock, model::LlmExecutor,
        tools::WorkdirToolOutputSpiller,
    };

    /// Register every executable Hand tool from `toolset` onto `runtime`.
    #[must_use]
    pub fn install_coding_tools(mut runtime: Runtime, toolset: &CodingToolset) -> Runtime {
        for tool in toolset.tools() {
            runtime = runtime.with_tool(Arc::clone(tool));
        }
        runtime
    }

    /// Assemble a ready-to-run coding [`Runtime`] sharing the caller's single
    /// [`WallClock`] authority (e.g. `system_clock()` passed to both the store
    /// and runtime), with `coding_read_allow_write_ask()` permission gate, the
    /// cloud-parity [`WorkdirToolOutputSpiller`] rooted at `toolset.workdir()`,
    /// and all 6 coding Hand tools installed.
    #[must_use]
    pub fn coding_runtime(
        llm: Arc<dyn LlmExecutor>,
        toolset: &CodingToolset,
        clock: Arc<dyn WallClock>,
    ) -> Runtime {
        let gate = PermissionGate::new(Arc::new(coding_read_allow_write_ask()));
        install_coding_tools(
            Runtime::new()
                .with_clock(clock)
                .with_llm(llm)
                .with_gate(Arc::new(gate))
                .with_tool_output_spiller(Arc::new(WorkdirToolOutputSpiller::new(
                    toolset.workdir(),
                ))),
            toolset,
        )
    }

    /// Build a [`RuntimeRunContext`] pre-wired with `toolset`'s tool executor
    /// and the cloud-parity [`WorkdirToolOutputSpiller`] rooted at
    /// `toolset.workdir()`.
    #[must_use]
    pub fn coding_run_context(toolset: &CodingToolset) -> RuntimeRunContext {
        RuntimeRunContext::new()
            .with_tool_executor(toolset.tool_executor())
            .with_tool_output_spiller(Arc::new(WorkdirToolOutputSpiller::new(toolset.workdir())))
    }
}
