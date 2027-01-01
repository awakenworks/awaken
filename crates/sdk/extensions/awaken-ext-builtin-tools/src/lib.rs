// @formal surface requirement=runtime.builtin_tools.tool_registration
// @formal reason: This source implements the repository-controlled builtin product boundary and is
// @formal reason: classified against its product requirement; this link is not a formal-proof claim.
//! Official builtin tools.
//!
//! Concrete model-callable tool ids live here, not in `awaken-runtime`. The
//! extension owns both the descriptors and their in-process implementations
//! (ADR-0007): typed [`Tool`]s erased into
//! the runtime's `RawTool` registry.

mod agent;
mod coordination;
mod erasure;
mod hand;
mod web;

pub use coordination::{
    AgentCoordinator, AgentListRequest, AgentMessageReceipt, AgentMessageRequest,
    AgentMessageTarget, AgentRosterEntry, LIST_AGENTS, ListAgentsArgs, ListAgentsTool,
    SEND_MESSAGE, SendMessageArgs, SendMessageTool, coordination_tools,
};
pub use erasure::{Erased, erase};
pub use hand::{
    BashArgs, BashLaunchPreparation, BashTool, EditArgs, EditTool, GlobArgs, GlobTool, GrepArgs,
    GrepTool, HandToolContext, ReadArgs, ReadOutput, ReadTool, WriteArgs, WriteTool,
};
pub use web::{
    ANTHROPIC_PROVIDER_ID, AUTO_PROVIDER_ID, AWAKEN_CLOUD_PROVIDER_ID, AWAKEN_DIRECT_PROVIDER_ID,
    ActiveModelRoute, AutoFetchProviderOverrides, AutoSearchProviderOverrides, AutoWebFetchOptions,
    AutoWebSearchOptions, AwakenDirectFetchProvider, BOCHA_PROVIDER_ID, BRAVE_PROVIDER_ID,
    BochaSearchProvider, BraveSearchProvider, ContentScreeningDecision,
    DEEPSEEK_ANTHROPIC_PROVIDER_ID, DEEPSEEK_RESPONSES_PROVIDER_ID, DUCKDUCKGO_PROVIDER_ID,
    DefaultWebContentScreener, DuckDuckGoProvider, ExtractedWebContent, GEMINI_PROVIDER_ID,
    ManagedGatewayWebProvider, ManagedWebGatewayEndpoint, ManagedWebRouteError,
    ManagedWebRouteResolver, NativeDomainEnforcement, NativeWebCapabilities, OPENAI_PROVIDER_ID,
    OPENROUTER_PROVIDER_ID, OpenAiWebSearchOverrides, SEARXNG_PROVIDER_ID, SERPER_PROVIDER_ID,
    SearxngSearchProvider, SerperSearchProvider, TAVILY_PROVIDER_ID, TavilySearchProvider,
    VERTEX_PROVIDER_ID, WEB_FETCH_PLUGIN_ID, WEB_FETCH_TOOL_ID, WEB_SEARCH_PLUGIN_ID,
    WEB_SEARCH_TOOL_ID, WebContentSafetyCategory, WebContentSafetyMode, WebContentSafetySeverity,
    WebContentSafetySignal, WebContentScreener, WebContentScreeningInput, WebDomainFilter,
    WebFallbackReason, WebFetchArgs, WebFetchConfig, WebFetchExecutionConfiguration,
    WebFetchExtractMode, WebFetchPlugin, WebFetchProvider, WebFetchProviderDescriptor,
    WebFetchRequest, WebProviderTarget, WebRoutingDecision, WebSearchArgs, WebSearchConfig,
    WebSearchCredentialRequirement, WebSearchCredentialResolver, WebSearchExecutionConfiguration,
    WebSearchPlugin, WebSearchProvider, WebSearchProviderDescriptor, WebSearchProviderRegistry,
    WebSearchRegistryError, WebSearchRequest, WebSearchResult, WebSearchUserLocation,
    WebToolConfigurationCompiler, decide_auto_fetch, decide_auto_search, extract_web_content,
    managed_web_route_ref, native_web_capabilities, web_fetch_descriptor,
    web_fetch_execution_configuration, web_search_descriptor, web_search_execution_configuration,
};

/// The one complete static Hand registry used by every SessionEnvironment.
/// `web_fetch` and `web_search` are deliberately absent because their configured
/// plugins are the sole execution owners; all other built-in Sandbox tools live
/// here.
pub fn all_hand_tools() -> Vec<std::sync::Arc<dyn awaken_tool_contract::tool::RawTool>> {
    all_hand_tools_in(HandToolContext::default())
}

pub fn all_hand_tools_in(
    context: HandToolContext,
) -> Vec<std::sync::Arc<dyn awaken_tool_contract::tool::RawTool>> {
    hand::hand_tools_in(context)
}

/// Canonical built-in coding hand tool IDs (`read`, `write`, `edit`, `glob`, `grep`, `bash`).
pub const CODING_HAND_TOOL_IDS: &[&str] = &["read", "write", "edit", "glob", "grep", "bash"];

/// Returns `true` when the built-in Hand tool `tool_id` deserializes `arguments`
/// cleanly (including documented serde aliases such as `path` for `file_path`
/// and `old`/`new` for `old_string`/`new_string`).
#[must_use]
pub fn hand_tool_accepts_arguments(tool_id: &str, arguments: &serde_json::Value) -> bool {
    use awaken_tool_contract::tool::parse_tool_args;
    match tool_id {
        "read" => parse_tool_args::<ReadArgs>(arguments.clone()).is_ok(),
        "write" => parse_tool_args::<WriteArgs>(arguments.clone()).is_ok(),
        "edit" => parse_tool_args::<EditArgs>(arguments.clone()).is_ok(),
        "glob" => parse_tool_args::<GlobArgs>(arguments.clone()).is_ok(),
        "grep" => parse_tool_args::<GrepArgs>(arguments.clone()).is_ok(),
        "bash" => parse_tool_args::<BashArgs>(arguments.clone()).is_ok(),
        _ => false,
    }
}

/// Paired model-visible descriptors and executable Hand tools confined to a
/// single workspace root, plus the [`awaken_tool_contract::tool::RawToolRegistry`]
/// required by `RuntimeRunContext::with_tool_executor`.
pub struct CodingToolset {
    workdir: std::path::PathBuf,
    descriptors: Vec<ToolDescriptor>,
    tools: Vec<std::sync::Arc<dyn awaken_tool_contract::tool::RawTool>>,
    tool_executor: std::sync::Arc<awaken_tool_contract::tool::RawToolRegistry>,
}

impl CodingToolset {
    /// Construct the 6 built-in coding tools (`read/write/edit/glob/grep/bash`)
    /// confined to `workdir`.
    #[must_use]
    pub fn in_workdir(workdir: impl Into<std::path::PathBuf>) -> Self {
        Self::with_context(HandToolContext::new(workdir))
    }

    /// Construct the 6 built-in coding tools using an explicit [`HandToolContext`].
    #[must_use]
    pub fn with_context(context: HandToolContext) -> Self {
        let workdir = context.workdir().to_path_buf();
        let descriptors: Vec<ToolDescriptor> = builtin_tools()
            .into_iter()
            .filter(|tool| {
                tool.toolset() == Toolset::Hand
                    && CODING_HAND_TOOL_IDS.contains(&tool.descriptor().id.as_str())
            })
            .map(BuiltinTool::into_descriptor)
            .collect();
        let tools: Vec<std::sync::Arc<dyn awaken_tool_contract::tool::RawTool>> =
            all_hand_tools_in(context)
                .into_iter()
                .filter(|tool| CODING_HAND_TOOL_IDS.contains(&tool.id()))
                .collect();
        let tool_executor = std::sync::Arc::new(awaken_tool_contract::tool::RawToolRegistry::new(
            tools.iter().cloned(),
        ));
        Self {
            workdir,
            descriptors,
            tools,
            tool_executor,
        }
    }

    /// Root workspace directory confining this toolset.
    #[must_use]
    pub fn workdir(&self) -> &std::path::Path {
        &self.workdir
    }

    /// Derive a narrowed toolset containing only the requested canonical tool
    /// IDs (for example `["read", "grep", "glob"]` for a read-only agent), with
    /// matching descriptors and `RawToolRegistry`.
    #[must_use]
    pub fn subset(&self, tool_ids: &[&str]) -> Self {
        let descriptors = self
            .descriptors
            .iter()
            .filter(|descriptor| tool_ids.contains(&descriptor.id.as_str()))
            .cloned()
            .collect();
        let tools: Vec<std::sync::Arc<dyn awaken_tool_contract::tool::RawTool>> = self
            .tools
            .iter()
            .filter(|tool| tool_ids.contains(&tool.id()))
            .cloned()
            .collect();
        let tool_executor = std::sync::Arc::new(awaken_tool_contract::tool::RawToolRegistry::new(
            tools.iter().cloned(),
        ));
        Self {
            workdir: self.workdir.clone(),
            descriptors,
            tools,
            tool_executor,
        }
    }

    /// Model-visible tool descriptors to attach via `ExecutableAgentSnapshot::builder(...).tools(...)`.
    #[must_use]
    pub fn descriptors(&self) -> Vec<ToolDescriptor> {
        self.descriptors.clone()
    }

    /// Executable [`awaken_tool_contract::tool::RawTool`] instances to register on `Runtime::with_tool`.
    #[must_use]
    pub fn tools(&self) -> &[std::sync::Arc<dyn awaken_tool_contract::tool::RawTool>] {
        &self.tools
    }

    /// Registry executor to attach via `RuntimeRunContext::new().with_tool_executor(...)`.
    #[must_use]
    pub fn tool_executor(&self) -> std::sync::Arc<awaken_tool_contract::tool::RawToolRegistry> {
        std::sync::Arc::clone(&self.tool_executor)
    }
}

use awaken_runtime_contract::resolved::{ToolDescriptor, ToolKind};
use awaken_tool_contract::tool::{Tool, ToolRecoveryPolicy};
use serde::Deserialize;

/// The delegation tool id. The model-visible descriptor and the runtime resolver
/// that backs it (`RunDelegationService::tool_id`) must agree on this one value.
pub const AGENT_RUN: &str = "agent_run";
/// Internal ordinary-tool identity for housekeeping Agent capabilities. It is
/// deliberately distinct from the model-visible delegation contract.
pub const AUXILIARY_AGENT: &str = "auxiliary_agent";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Toolset {
    Hand,
    Delegation,
    Coordination,
}

/// One catalog-owned built-in descriptor and its execution family.
///
/// The fields are deliberately private: Delegation descriptors and ordinary
/// Hand/Coordination descriptors have different runtime semantics and cannot be
/// paired arbitrarily.
///
/// ```compile_fail
/// use awaken_ext_builtin_tools::{AgentRunArgs, BuiltinTool, Toolset};
/// use awaken_runtime_contract::resolved::ToolDescriptor;
///
/// let descriptor = ToolDescriptor::for_args::<AgentRunArgs>(
///     "invalid", "tool", "tool",
/// );
/// let _ = BuiltinTool { toolset: Toolset::Delegation, descriptor };
/// ```
#[derive(Debug, Clone, PartialEq)]
pub struct BuiltinTool {
    toolset: Toolset,
    descriptor: ToolDescriptor,
}

impl BuiltinTool {
    fn hand(descriptor: ToolDescriptor) -> Self {
        Self {
            toolset: Toolset::Hand,
            descriptor,
        }
    }

    fn delegation(descriptor: ToolDescriptor) -> Self {
        Self {
            toolset: Toolset::Delegation,
            descriptor,
        }
    }

    fn coordination(descriptor: ToolDescriptor) -> Self {
        Self {
            toolset: Toolset::Coordination,
            descriptor,
        }
    }

    #[must_use]
    pub const fn toolset(&self) -> Toolset {
        self.toolset
    }

    #[must_use]
    pub const fn descriptor(&self) -> &ToolDescriptor {
        &self.descriptor
    }

    #[must_use]
    pub fn into_descriptor(self) -> ToolDescriptor {
        self.descriptor
    }
}

pub fn builtin_tools() -> Vec<BuiltinTool> {
    vec![
        hand_tool::<BashTool>(),
        hand_tool::<ReadTool>(),
        hand_tool::<WriteTool>(),
        hand_tool::<EditTool>(),
        hand_tool::<GlobTool>(),
        hand_tool::<GrepTool>(),
        BuiltinTool::delegation(
            ToolDescriptor::for_args::<AgentRunArgs>(
                "builtin:delegation",
                AGENT_RUN,
                "Delegate a bounded subtask synchronously to one configured target Agent (`agent_id`). Make `input` self-contained (context, paths, exact output needs)—the delegate cannot see this thread. Never delegate prohibited actions. In your reply, quote exact IDs, tokens, and error codes returned by delegates verbatim rather than paraphrasing them away, and report partial failures honestly.",
            )
            .with_kind(ToolKind::AgentDelegation)
            .with_recovery(ToolRecoveryPolicy::durable_request()),
        ),
        coordination_tool::<ListAgentsTool>(),
        coordination_tool_with_recovery::<SendMessageTool>(ToolRecoveryPolicy::durable_request()),
    ]
}

fn hand_tool<T: Tool>() -> BuiltinTool {
    BuiltinTool::hand(ToolDescriptor::for_tool::<T>("builtin:hand"))
}

fn coordination_tool<T: Tool>() -> BuiltinTool {
    BuiltinTool::coordination(ToolDescriptor::for_tool::<T>("builtin:coordination"))
}

fn coordination_tool_with_recovery<T: Tool>(recovery: ToolRecoveryPolicy) -> BuiltinTool {
    BuiltinTool::coordination(
        ToolDescriptor::for_tool::<T>("builtin:coordination").with_recovery(recovery),
    )
}

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AgentRunArgs {
    /// Target Agent ID from the roster.
    pub agent_id: String,
    /// Task for the target Agent.
    pub input: String,
}

pub use agent::{AuxiliaryAgentInput, invoke_auxiliary_agent};

#[cfg(test)]
mod tests {
    use super::{Toolset, all_hand_tools, builtin_tools};

    #[test]
    fn delegation_uses_one_stable_agent_run_tool_id() {
        let delegation_tools: Vec<_> = builtin_tools()
            .into_iter()
            .filter(|tool| tool.toolset() == Toolset::Delegation)
            .collect();

        assert_eq!(delegation_tools.len(), 1);
        assert_eq!(delegation_tools[0].descriptor().id, "agent_run");
    }

    #[test]
    fn every_builtin_carries_a_schema_and_a_schema_derived_hash() {
        for tool in builtin_tools() {
            let d = tool.descriptor();
            assert!(!d.description.is_empty(), "{} needs a description", d.id);
            assert_eq!(
                d.parameters["type"], "object",
                "{} needs an object schema",
                d.id
            );
            assert_eq!(
                d.parameters["additionalProperties"], false,
                "{} must reject undeclared arguments",
                d.id
            );
            assert!(
                d.parameters.get("$schema").is_none()
                    && d.parameters.get("$defs").is_none()
                    && d.parameters.get("definitions").is_none(),
                "{} must use the portable, inline model-tool dialect",
                d.id
            );
            // The hash is derived from the schema surface, so it ends in a hex digest.
            assert!(
                d.content_hash().contains(&d.id),
                "{} hash names the id",
                d.id
            );
            assert_ne!(d.content_hash(), format!("builtin:hand:{}:v1", d.id));
        }
    }

    #[test]
    fn unique_tool_ids() {
        let ids: Vec<_> = builtin_tools()
            .into_iter()
            .map(|tool| tool.into_descriptor().id)
            .collect();
        let mut deduped = ids.clone();
        deduped.sort();
        deduped.dedup();
        assert_eq!(ids.len(), deduped.len(), "builtin tool ids must be unique");
    }

    #[test]
    fn hand_surface_has_one_exact_non_overlapping_command_owner() {
        // Cause/effect graph: C1 the canonical descriptor catalog and C2 the
        // executable Hand registry are assembled. E1 both expose the same six
        // official execution owners; E2 no parallel move/delete or Git-specific
        // tool can remain model-visible or executable beside Bash.
        // Decision rule H1=C1+C2 => exact equal sets; any extra/missing id fails.
        let descriptor_ids = builtin_tools()
            .into_iter()
            .filter(|tool| tool.toolset() == Toolset::Hand)
            .map(|tool| tool.into_descriptor().id)
            .collect::<std::collections::BTreeSet<_>>();
        let executable_ids = all_hand_tools()
            .into_iter()
            .map(|tool| tool.id().to_string())
            .collect::<std::collections::BTreeSet<_>>();
        let expected = ["bash", "edit", "glob", "grep", "read", "write"]
            .into_iter()
            .map(str::to_owned)
            .collect::<std::collections::BTreeSet<_>>();
        assert_eq!(descriptor_ids, expected, "H1/E1-E2 descriptors");
        assert_eq!(executable_ids, expected, "H1/E1-E2 executors");
    }

    #[test]
    fn builtin_optional_and_tuple_parameters_use_portable_scalar_json_schema() {
        // Cause/effect check for P0-2:
        // OpenAI-compatible gateways & MoE function-call templates mis-serialize
        // optional `["array", "null"]` / `["integer", "null"]` and tuple `items: [S, S]`
        // as strings. Every built-in Hand optional parameter must expose scalar types
        // and single-schema `items`.
        let tools = builtin_tools();
        let read = tools
            .iter()
            .find(|t| t.descriptor().id == "read")
            .expect("read descriptor")
            .descriptor()
            .model_parameters();
        let view_range = &read["properties"]["view_range"];
        assert_eq!(
            view_range["type"], "array",
            "read.view_range scalar array type"
        );
        assert!(
            view_range["items"].is_object(),
            "read.view_range items must be a single schema object, not a tuple array: {view_range}"
        );
        assert_eq!(view_range["items"]["type"], "integer");
        assert_eq!(view_range["minItems"], 2);
        assert_eq!(view_range["maxItems"], 2);

        let bash = tools
            .iter()
            .find(|t| t.descriptor().id == "bash")
            .expect("bash descriptor")
            .descriptor()
            .model_parameters();
        assert_eq!(
            bash["properties"]["timeout_ms"]["type"], "integer",
            "bash.timeout_ms scalar integer type"
        );
    }

    #[test]
    fn hand_tool_accepts_arguments_honors_documented_aliases_and_rejects_invalid() {
        assert!(super::hand_tool_accepts_arguments(
            "read",
            &serde_json::json!({"path": "README.md", "view_range": [1, 10]})
        ));
        assert!(super::hand_tool_accepts_arguments(
            "write",
            &serde_json::json!({"path": "out.txt", "content": "ok"})
        ));
        assert!(super::hand_tool_accepts_arguments(
            "edit",
            &serde_json::json!({"path": "a.rs", "old": "foo", "new": "bar"})
        ));
        assert!(!super::hand_tool_accepts_arguments(
            "read",
            &serde_json::json!({"unknown_field": "x"})
        ));
        assert!(!super::hand_tool_accepts_arguments(
            "web_fetch",
            &serde_json::json!({"url": "https://example.com"})
        ));
    }
}
