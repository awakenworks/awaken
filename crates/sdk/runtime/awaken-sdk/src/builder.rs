// @formal surface exclude=sdk_facade
// @formal owner crates/sdk/runtime/awaken-runtime/src/runtime.rs
// @formal reason: Pure composable builder facade over awaken-runtime, awaken-ext-permission, and awaken-ext-compact; decides no permission or commit authority of its own.
//! Freely composable runtime assembly with cloud-parity defaults.
//!
//! [`RuntimeBuilder`] starts from the same neutral behavioral defaults used by
//! hosted Awaken sessions (oversized tool-output spill protection matching
//! [`ToolOutputSpillPolicy::default`]), while letting SDK callers freely mix,
//! override, or disable every individual capability — tools, tool executors,
//! permission gates, spillers, plugins, micro-compaction, and resilience.

use std::path::PathBuf;
use std::sync::Arc;

use crate::model::LlmExecutor;
use crate::permission::ToolPermissionPolicy;
use crate::tools::{
    InlineTruncatingSpiller, RawTool, ToolExecutor, ToolOutputSpillPolicy, ToolOutputSpiller,
    WorkdirToolOutputSpiller,
};
use crate::{
    CircuitBreakerConfig, PermissionGate, Plugin, RetryPolicy, Runtime, RuntimeRunContext,
    WallClock,
};

enum SpillSelection {
    /// Cloud-parity default: inline truncation unless upgraded to a workspace
    /// spiller by a coding preset or an explicit caller choice.
    DefaultInline,
    /// Caller explicitly supplied a spiller or opted out (`None`).
    Explicit(Option<Arc<dyn ToolOutputSpiller>>),
}

enum GateSelection {
    /// Unset unless a preset supplies a default or the caller sets one.
    Unset,
    /// Caller explicitly set a gate or opted out (`None`).
    Explicit(Option<Arc<PermissionGate>>),
}

/// Freely composable builder for an embedded [`Runtime`] and its matching
/// default [`RuntimeRunContext`] template.
///
/// Order-independent overrides: an explicit choice (such as
/// [`Self::without_tool_output_spiller`], [`Self::with_tool_output_spiller`],
/// [`Self::with_gate`], or [`Self::without_gate`]) is never clobbered by a
/// preset helper like `with_coding_preset`, regardless of call order.
pub struct RuntimeBuilder {
    llm: Arc<dyn LlmExecutor>,
    clock: Arc<dyn WallClock>,
    tools: Vec<Arc<dyn RawTool>>,
    tool_executor: Option<Arc<dyn ToolExecutor>>,
    gate: GateSelection,
    spiller: SpillSelection,
    plugins: Vec<Arc<dyn Plugin>>,
    session_plugins: Vec<Arc<dyn Plugin>>,
    retry_policy: Option<RetryPolicy>,
    max_continuation_retries: Option<usize>,
    circuit_breaker: Option<CircuitBreakerConfig>,
    #[cfg(feature = "coding-tools")]
    preset_workdir: Option<PathBuf>,
    #[cfg(feature = "coding-tools")]
    preset_coding_gate: bool,
}

impl RuntimeBuilder {
    /// Start assembling a runtime with the required model executor and wall
    /// clock. By default, oversized tool outputs are bounded via
    /// [`InlineTruncatingSpiller::default`] (100k chars, head/tail preview).
    #[must_use]
    pub fn new(llm: Arc<dyn LlmExecutor>, clock: Arc<dyn WallClock>) -> Self {
        Self {
            llm,
            clock,
            tools: Vec::new(),
            tool_executor: None,
            gate: GateSelection::Unset,
            spiller: SpillSelection::DefaultInline,
            plugins: Vec::new(),
            session_plugins: Vec::new(),
            retry_policy: None,
            max_continuation_retries: None,
            circuit_breaker: None,
            #[cfg(feature = "coding-tools")]
            preset_workdir: None,
            #[cfg(feature = "coding-tools")]
            preset_coding_gate: false,
        }
    }

    /// Register one executable tool on the runtime.
    #[must_use]
    pub fn with_tool(mut self, tool: Arc<dyn RawTool>) -> Self {
        self.tools.push(tool);
        self
    }

    /// Register a batch of executable tools on the runtime.
    #[must_use]
    pub fn with_tools(mut self, tools: impl IntoIterator<Item = Arc<dyn RawTool>>) -> Self {
        self.tools.extend(tools);
        self
    }

    /// Attach an explicit [`ToolExecutor`] for sandbox/external tools on every
    /// [`RuntimeRunContext`] created from [`AssembledRuntime::run_context`].
    #[must_use]
    pub fn with_tool_executor(mut self, executor: Arc<dyn ToolExecutor>) -> Self {
        self.tool_executor = Some(executor);
        self
    }

    /// Install an explicit [`PermissionGate`].
    #[must_use]
    pub fn with_gate(mut self, gate: Arc<PermissionGate>) -> Self {
        self.gate = GateSelection::Explicit(Some(gate));
        self
    }

    /// Install a [`PermissionGate`] backed by any custom [`ToolPermissionPolicy`].
    #[must_use]
    pub fn with_permission_policy(mut self, policy: Arc<dyn ToolPermissionPolicy>) -> Self {
        self.gate = GateSelection::Explicit(Some(Arc::new(PermissionGate::new(policy))));
        self
    }

    /// Explicitly run without a permission gate (prevents presets from
    /// installing a default approval gate).
    #[must_use]
    pub fn without_gate(mut self) -> Self {
        self.gate = GateSelection::Explicit(None);
        self
    }

    /// Spill oversized tool outputs under `<workdir>/.awaken/tool-results/`
    /// using the default 100k [`ToolOutputSpillPolicy`] matching cloud sessions.
    #[must_use]
    pub fn with_workdir_spiller(mut self, workdir: impl Into<PathBuf>) -> Self {
        self.spiller =
            SpillSelection::Explicit(Some(Arc::new(WorkdirToolOutputSpiller::new(workdir))));
        self
    }

    /// Spill oversized tool outputs under `workdir` with a custom
    /// [`ToolOutputSpillPolicy`].
    #[must_use]
    pub fn with_workdir_spiller_with_policy(
        mut self,
        workdir: impl Into<PathBuf>,
        policy: ToolOutputSpillPolicy,
    ) -> Self {
        self.spiller = SpillSelection::Explicit(Some(Arc::new(
            WorkdirToolOutputSpiller::with_policy(workdir, policy),
        )));
        self
    }

    /// Enforce pure inline head/tail truncation with a custom
    /// [`ToolOutputSpillPolicy`] and no filesystem writes.
    #[must_use]
    pub fn with_inline_truncation_spiller(mut self, policy: ToolOutputSpillPolicy) -> Self {
        self.spiller =
            SpillSelection::Explicit(Some(Arc::new(InlineTruncatingSpiller::new(policy))));
        self
    }

    /// Attach any custom [`ToolOutputSpiller`] implementation.
    #[must_use]
    pub fn with_tool_output_spiller(mut self, spiller: Arc<dyn ToolOutputSpiller>) -> Self {
        self.spiller = SpillSelection::Explicit(Some(spiller));
        self
    }

    /// Opt out of oversized tool-output spilling/truncation entirely.
    #[must_use]
    pub fn without_tool_output_spiller(mut self) -> Self {
        self.spiller = SpillSelection::Explicit(None);
        self
    }

    /// Register a snapshot-activated plugin factory on the [`Runtime`] (active
    /// when a snapshot's `plugin_ids` selects its manifest id).
    #[must_use]
    pub fn with_plugin(mut self, plugin: Arc<dyn Plugin>) -> Self {
        self.plugins.push(plugin);
        self
    }

    /// Attach an always-active session plugin onto every [`RuntimeRunContext`]
    /// produced by [`AssembledRuntime::run_context`].
    #[must_use]
    pub fn with_session_plugin(mut self, plugin: Arc<dyn Plugin>) -> Self {
        self.session_plugins.push(plugin);
        self
    }

    /// Configure retry pacing for retryable model errors.
    #[must_use]
    pub fn with_retry_policy(mut self, policy: RetryPolicy) -> Self {
        self.retry_policy = Some(policy);
        self
    }

    /// Configure maximum continuation rounds after `MaxTokens` truncation.
    #[must_use]
    pub fn with_max_continuation_retries(mut self, retries: usize) -> Self {
        self.max_continuation_retries = Some(retries);
        self
    }

    /// Configure the per-model circuit breaker shared across runs.
    #[must_use]
    pub fn with_circuit_breaker(mut self, config: CircuitBreakerConfig) -> Self {
        self.circuit_breaker = Some(config);
        self
    }

    /// Register all tools and the `tool_executor` from `toolset` without
    /// altering the caller's gate or spiller selections.
    #[cfg(feature = "coding-tools")]
    #[must_use]
    pub fn with_coding_tools(mut self, toolset: &crate::coding::CodingToolset) -> Self {
        self.tools.extend(toolset.tools().iter().cloned());
        self.tool_executor = Some(toolset.tool_executor());
        self
    }

    /// Register a narrowed subset of coding tools (for example
    /// `&["read", "grep", "glob"]`) and its matching `tool_executor`.
    #[cfg(feature = "coding-tools")]
    #[must_use]
    pub fn with_coding_tool_subset(
        self,
        toolset: &crate::coding::CodingToolset,
        tool_ids: &[&str],
    ) -> Self {
        let narrowed = toolset.subset(tool_ids);
        self.with_coding_tools(&narrowed)
    }

    /// Apply the cloud-parity coding preset: installs `toolset`'s tools and
    /// executor, defaults the spiller to [`WorkdirToolOutputSpiller`] rooted at
    /// `toolset.workdir()` (unless explicitly overridden or disabled), and
    /// defaults the gate to `coding_read_allow_write_ask()` (unless explicitly
    /// overridden or disabled).
    #[cfg(feature = "coding-tools")]
    #[must_use]
    pub fn with_coding_preset(mut self, toolset: &crate::coding::CodingToolset) -> Self {
        self.tools.extend(toolset.tools().iter().cloned());
        self.tool_executor = Some(toolset.tool_executor());
        self.preset_workdir = Some(toolset.workdir().to_path_buf());
        self.preset_coding_gate = true;
        self
    }

    /// Enable zero-LLM-token micro-compaction as an always-active session
    /// plugin with an explicit [`crate::compact::MicroCompactConfig`].
    #[cfg(feature = "compact")]
    #[must_use]
    pub fn with_micro_compact(
        self,
        config: crate::compact::MicroCompactConfig,
        max_tokens: Option<u32>,
    ) -> Self {
        self.with_session_plugin(Arc::new(crate::compact::micro_compact_plugin(
            config, max_tokens,
        )))
    }

    /// Enable zero-LLM-token micro-compaction with cloud-parity defaults
    /// ([`crate::compact::MicroCompactConfig::default`]).
    #[cfg(feature = "compact")]
    #[must_use]
    pub fn with_micro_compact_defaults(self, max_tokens: Option<u32>) -> Self {
        self.with_micro_compact(crate::compact::MicroCompactConfig::default(), max_tokens)
    }

    /// Attach a caller-configured [`crate::compact::CompactPlugin`] (for full
    /// LLM compaction and/or micro-compaction) as a session plugin.
    #[cfg(feature = "compact")]
    #[must_use]
    pub fn with_compact(self, plugin: crate::compact::CompactPlugin) -> Self {
        self.with_session_plugin(Arc::new(plugin))
    }

    /// Finalize the [`Runtime`] and its pre-wired [`RuntimeRunContext`] template.
    #[must_use]
    pub fn build(self) -> AssembledRuntime {
        let mut runtime = Runtime::new().with_clock(self.clock).with_llm(self.llm);
        if let Some(policy) = self.retry_policy {
            runtime = runtime.with_retry_policy(policy);
        }
        if let Some(retries) = self.max_continuation_retries {
            runtime = runtime.with_max_continuation_retries(retries);
        }
        if let Some(breaker) = self.circuit_breaker {
            runtime = runtime.with_circuit_breaker(breaker);
        }
        match self.gate {
            GateSelection::Explicit(Some(gate)) => {
                runtime = runtime.with_gate(gate);
            }
            GateSelection::Explicit(None) => {}
            GateSelection::Unset =>
            {
                #[cfg(feature = "coding-tools")]
                if self.preset_coding_gate {
                    let gate =
                        PermissionGate::new(Arc::new(crate::coding::coding_read_allow_write_ask()));
                    runtime = runtime.with_gate(Arc::new(gate));
                }
            }
        }
        for tool in self.tools {
            runtime = runtime.with_tool(tool);
        }
        for plugin in self.plugins {
            runtime = runtime.with_plugin(plugin);
        }

        let spiller: Option<Arc<dyn ToolOutputSpiller>> = match self.spiller {
            SpillSelection::Explicit(spiller) => spiller,
            SpillSelection::DefaultInline => {
                #[cfg(feature = "coding-tools")]
                if let Some(workdir) = self.preset_workdir {
                    Some(Arc::new(WorkdirToolOutputSpiller::new(workdir)))
                } else {
                    Some(Arc::new(InlineTruncatingSpiller::default()))
                }
                #[cfg(not(feature = "coding-tools"))]
                {
                    Some(Arc::new(InlineTruncatingSpiller::default()))
                }
            }
        };
        runtime = match &spiller {
            Some(spiller) => runtime.with_tool_output_spiller(Arc::clone(spiller)),
            None => runtime.without_tool_output_spiller(),
        };

        AssembledRuntime {
            runtime,
            tool_executor: self.tool_executor,
            tool_output_spiller: spiller,
            session_plugins: self.session_plugins,
        }
    }
}

/// Output of [`RuntimeBuilder::build`]: one configured [`Runtime`] paired with
/// a reusable [`RuntimeRunContext`] template carrying its tool executor,
/// tool-output spiller, and session plugins.
pub struct AssembledRuntime {
    runtime: Runtime,
    tool_executor: Option<Arc<dyn ToolExecutor>>,
    tool_output_spiller: Option<Arc<dyn ToolOutputSpiller>>,
    session_plugins: Vec<Arc<dyn Plugin>>,
}

impl AssembledRuntime {
    /// Borrow the assembled [`Runtime`].
    #[must_use]
    pub fn runtime(&self) -> &Runtime {
        &self.runtime
    }

    /// Build a fresh [`RuntimeRunContext`] pre-wired with the assembled tool
    /// executor, tool-output spiller, and session plugins. Callers may freely
    /// attach per-run stores, stream sinks, cancellation tokens, or overrides.
    #[must_use]
    pub fn run_context(&self) -> RuntimeRunContext {
        let mut ctx = RuntimeRunContext::new();
        if let Some(executor) = &self.tool_executor {
            ctx = ctx.with_tool_executor(Arc::clone(executor));
        }
        if let Some(spiller) = &self.tool_output_spiller {
            ctx = ctx.with_tool_output_spiller(Arc::clone(spiller));
        }
        for plugin in &self.session_plugins {
            ctx = ctx.with_session_plugin(Arc::clone(plugin));
        }
        ctx
    }

    /// Consume this assembly into its owned `(`[`Runtime`]`, `[`RuntimeRunContext`]`)`.
    #[must_use]
    pub fn into_parts(self) -> (Runtime, RuntimeRunContext) {
        let ctx = self.run_context();
        (self.runtime, ctx)
    }
}
