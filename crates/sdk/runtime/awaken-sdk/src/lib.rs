// @formal surface exclude=sdk_facade
// @formal owner crates/sdk/extensions/awaken-ext-permission/src/lib.rs
// @formal reason: Pure re-export and builder wiring facade over awaken-runtime and awaken-ext-permission; decides no permission or commit authority of its own.
//! Single-dependency ergonomic facade for embedding Awaken Agents in Rust.
//!
//! Re-exports [`awaken_runtime`] core types, live streaming & committed folding
//! (`events`), and wall clock ([`WallClock`], [`system_clock`]). Enable
//! optional Cargo features as needed:
//! - `providers` — real LLM provider adapters (`awaken-provider-genai`)
//! - `coding-tools` — built-in `read/write/edit/glob/grep/bash` tools + rule-based approval preset
//! - `full` — enables both `providers` and `coding-tools`
//! - `test-support` — exposes `MemoryCommitCoordinator` for in-memory tests and prototypes

pub use awaken_runtime::{
    ApprovalError, ApprovalOptions, CancellationToken, CircuitBreakerConfig, ConfigurationError,
    Conversation, EndCause, Error, ExecutableAgentSnapshot, ModelBinding, PermissionGate,
    PromptCacheControl, ResponseFormat, ResumeResult, RetryPolicy, RunBudget, RunInput, RunOutcome,
    RunOutcomeError, RunState, Runtime, RuntimeErrorKind, RuntimeRunContext, events, model,
    permission, scope_run_budget, tools, validate_configuration,
};
#[cfg(feature = "test-support")]
pub use awaken_store_inmem::MemoryCommitCoordinator;
pub use awaken_time::{WallClock, system_clock};

#[cfg(feature = "providers")]
pub mod providers {
    pub use awaken_provider_genai::{AdapterKind, GenaiExecutor};
}

#[cfg(feature = "coding-tools")]
pub mod coding {
    use std::sync::Arc;

    pub use awaken_ext_builtin_tools::{CODING_HAND_TOOL_IDS, CodingToolset, HandToolContext};
    pub use awaken_ext_permission::{
        PermissionRule, PermissionRuleset, RuleBasedToolPermissionPolicy, ToolCallPattern,
        ToolPermissionBehavior, coding_read_allow_write_ask,
    };

    use crate::{PermissionGate, Runtime, WallClock, model::LlmExecutor};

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
    /// and runtime), with `coding_read_allow_write_ask()` permission gate and
    /// all 6 coding Hand tools installed.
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
                .with_gate(Arc::new(gate)),
            toolset,
        )
    }
}
