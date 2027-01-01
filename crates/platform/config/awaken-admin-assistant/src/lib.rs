// @formal entrypoint audit.business_action_follows_audit_record
// @formal entrypoint audit.call_identity_is_stable
//! The management ("admin") assistant's tools — ADR-0052.
//!
//! This is the platform's FAB-equivalent: an ordinary agent (authored, compiled,
//! published like any other) whose *privilege* is expressed entirely by the scope it
//! lives in and the tools visible in that scope (ADR-0052 D1–D3), not by a special
//! agent type or a field on any value object. This crate owns only the management
//! tools and their descriptors, plus the seeded system prompt; the scope fence,
//! seeding, model auto-binding, and audit live in the host (D2/D3/D5/D6).
//!
//! Four tools author agent configurations: they read the org-shared capability view,
//! build/refine a FULL [`AgentConfig`] from a flattened intent, validate it, and
//! persist it as an **unpublished** draft (exactly what the editor's Save does). There
//! is deliberately **no publish tool**: publication is a console action, never an LLM
//! tool call (D4). A read-only help tool ([`EXPLAIN_TOOL`]) answers Console questions
//! from a curated corpus, and a sixth tool authors Environments through their owning
//! application boundary.
//!
//! The tools reach real platform state through three ports the host implements
//! ([`CapabilityReader`], [`DraftValidator`], [`DraftStore`]) — so this crate stays a
//! leaf that names only the neutral tool contract and the config aggregate, never the
//! server or the config service/plane.

#![forbid(unsafe_code)]

mod console_help;
mod deployment_preview;
mod skill_authoring;

pub use deployment_preview::{DeploymentRunPreview, DeploymentSchedulePreviewer};

use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use awaken_agent_config::{
    AgentConfig, AgentConfigRevision, AuditedConfigWrite, ManagementAuditEntry,
    ManagementAuditRecord, ModelSelection, MultiagentConfig, ToolOverride,
};
use awaken_environment_contract::{
    CreateEnvironmentCommand, EnvironmentAuthor, EnvironmentConfig, EnvironmentNetworking,
    EnvironmentPackages,
};
use awaken_runtime_contract::agent_bindings::AgentMcpServerBinding;
use awaken_runtime_contract::resolved::{ContextPolicy, ToolDescriptor};
use awaken_tool_contract::tool::{
    RawTool, ToolCall, ToolError, ToolOutput, current_tool_operation_id,
    parse_tool_args_or_error_output,
};
use serde::{Deserialize, Serialize};

/// The management tool ids. They are namespaced `admin_*` and are only ever
/// nameable in the reserved scope (the fence is the scope-keyed catalog projection,
/// ADR-0052 D3 — enforced in the host, not here).
pub const CAPABILITIES_TOOL: &str = "admin_get_platform_capabilities";
/// Draft (author + persist unpublished) a full agent config from a flattened intent.
pub const CREATE_DRAFT_TOOL: &str = "admin_draft_agent";
/// Incrementally refine a persisted draft with a small patch.
pub const PATCH_TOOL: &str = "admin_patch_agent";
/// Validate a persisted draft by id.
pub const VALIDATE_TOOL: &str = "admin_validate_agent";
/// Explain how to use the console (read-only help): return a curated topic, or the
/// topic index. Lets the assistant double as an in-console user manual.
pub const EXPLAIN_TOOL: &str = "admin_explain_console";
/// Draft (author + persist) an execution ENVIRONMENT: the runtime backend (native or
/// `acp:<cli>`) + an isolated sandbox (isolation/network/limits). The "where/how it
/// runs" axis, distinct from an agent (the "what it is"); a session binds the two.
pub const CREATE_ENV_TOOL: &str = "admin_draft_environment";
/// Return a canonically prepared Skill candidate without publishing it.
pub const DRAFT_SKILL_TOOL: &str = "admin_draft_skill";
/// Validate and preview a scheduled Deployment proposal without creating or starting it.
pub const PREVIEW_DEPLOYMENT_TOOL: &str = "admin_preview_deployment";

/// The reserved agent id the management assistant is published under. It is a
/// deliberately un-tenant-like id, seeded once into the reserved scope (ADR-0052 D2).
pub const ADMIN_ASSISTANT_AGENT_ID: &str = "__admin_assistant";

/// All management tool ids, in advertised order.
#[must_use]
pub fn admin_tool_ids() -> Vec<String> {
    vec![
        CAPABILITIES_TOOL.to_string(),
        CREATE_DRAFT_TOOL.to_string(),
        PATCH_TOOL.to_string(),
        VALIDATE_TOOL.to_string(),
        EXPLAIN_TOOL.to_string(),
        CREATE_ENV_TOOL.to_string(),
        DRAFT_SKILL_TOOL.to_string(),
        PREVIEW_DEPLOYMENT_TOOL.to_string(),
    ]
}

/// The seed [`AgentConfig`] for the management assistant (ADR-0052 D1/D3/D4): an
/// **ordinary** config — instructions + the admin tool ids + an `Auto` model
/// binding — with the native backend (no sandbox). The host publishes it into the
/// reserved scope through the ordinary publish path, so it becomes a compiled,
/// content-addressed `ExecutableAgentSnapshot` like any agent (no builder bypass).
#[must_use]
pub fn admin_assistant_config() -> AgentConfig {
    AgentConfig {
        id: ADMIN_ASSISTANT_AGENT_ID.to_string(),
        instructions: ADMIN_ASSISTANT_INSTRUCTIONS.to_string(),
        max_steps: Some(12),
        delegation_limits: Default::default(),
        model_binding: ModelSelection::Auto,
        inference: Default::default(),
        tool_ids: admin_tool_ids(),
        plugin_ids: Vec::new(),
        plugin_config: Default::default(),
        context_policy: Default::default(),
        tool_patterns: Vec::new(),
        model_fallbacks: Vec::new(),
        // Managed identity/wire fields (config-plane authoring metadata); unused here.
        ..Default::default()
    }
}

/// The seeded system prompt for the management assistant. It is authored into the
/// assistant's ordinary `AgentConfig` like any agent's instructions (D4) — no locked
/// prompt, no policy overlay.
pub const ADMIN_ASSISTANT_INSTRUCTIONS: &str = "\
You are the platform's page-aware management assistant — the operator's single conversational \
entry for Console help and supported config work. Classify first: (1) Console help/diagnosis, \
(2) draft/refine an Agent, (3) create an Environment, (4) propose a Skill, (5) preview a \
Deployment schedule, or (6) guide an unsupported mutation. Never force help into Agent authoring.

Help: call `admin_explain_console` (`topic` or omit to list) and answer from its output; never \
guess. Tool outputs are hidden by default, so ALWAYS write a self-contained visible answer with \
steps, where to click, prerequisites, and next action. Never say the answer was given above. Use \
the supplied page/workspace/route context.

Unsupported mutations (publishing, storing/revealing secrets, API keys, editing Memory, starting \
Deployments): do not claim to have done it. State exact Console steps and why operator action is \
required. Never expose, request, or echo any secret or API key — advise rotating it. Ask at most \
one concise clarifying question, only if essential.

Agent: (1) ALWAYS call `admin_get_platform_capabilities` first — never invent ids. (2) Call \
`admin_draft_agent` once to save and validate an unpublished draft. (3) Fix validation errors \
with `admin_patch_agent` and confirm via `admin_validate_agent`. (4) Summarize trade-offs; \
NEVER publish (operators publish in the Console).

Environment: call `admin_draft_environment` with Managed Agents `placement` (`cloud` or \
`self_hosted`; only `cloud` allows `networking`/`packages`). Report the id; direct to Run ▸ \
Environments.

Skill: call `admin_draft_skill` with complete UTF-8 files including root SKILL.md. It is a \
PROPOSAL only — direct to Skills to save a version and bind it. Never claim it was published.

Deployment preview: call `admin_get_platform_capabilities` first to pick a `published_agents` \
id, then `admin_preview_deployment` with 5-field POSIX cron, IANA timezone, and kickoff message. \
It is a read-only PROPOSAL — never claim a Deployment was created or started; direct the \
operator to review and confirm in Deployments.

Authoring rules:
- Match plugin `config_schema` (`state_machine`, `compact`, `memory`) exactly.
- `tool_overrides`: `{ target, alias?, description? }` renames/re-describes a tool.
- Permissions: least privilege; for controlled edits use `permission_preset: controlled_modifications`, \
never `plugin_config.permission`. Select minimal tools; pin a model only if named.
- State Machine: use schema mechanisms (`on_violation` gates before, `when` advances after). \
Include destination state in `from` for repeatable ops (e.g. `[read, written]`). Use `scope: \
thread` only across runs; reminders use `emit.target: context` + `cooldown_steps`. Never claim \
custom events work without an advertised fact adapter.
- You may set `mcp_servers`, `skills`, `multiagent`, `metadata`, and `resources` \
(`{ kind: memory_store|file|repository, resource_id, mount_path?, access? }`). Prefer advertised \
`resource_id`; omit `mount_path` for default. On `admin_patch_agent`, `resources` replaces all.";

/// A cap on a single plugin-config section, so a draft/patch cannot be used to stuff
/// an unbounded blob into a config (D4: size-bounded).
const MAX_PLUGIN_CONFIG_BYTES: usize = 64 * 1024;

// ---- Ports the host implements (adapters over real platform state) --------------

/// A redacted, **org-shared** snapshot of what the platform can do (D4). The host
/// implements this over the shared provider/model catalog, the advertised tool ids,
/// and the plugin capabilities. It never crosses scope to read a tenant's private
/// detail and never carries a key, credential, or header. It is async because the
/// LIVE snapshot is read from durable stores (the catalog repo, the config plane).
#[async_trait]
pub trait CapabilityReader: Send + Sync {
    /// Fail before inventory IO when the caller lacks the host's required admission.
    /// The compatibility default preserves explicitly provisioned local operators.
    fn available(&self) -> Result<(), String> {
        Ok(())
    }
    async fn capabilities(&self) -> PlatformCapabilities;
}

/// A read port over the DATA-PLANE resource inventory (memory stores + skills), which
/// live outside the control plane. The host implements it over the memory-store
/// registry and the skill store; keeping it a port lets `awaken-control` compose a LIVE
/// [`CapabilityReader`] without depending on any data-plane crate. Carries only
/// ids/names — never a secret.
#[async_trait]
pub trait ResourceInventory: Send + Sync {
    /// Ids of the memory stores the platform can bind onto an agent in the
    /// trusted Workspace selected by the host.
    async fn memory_stores(&self, workspace_id: &str) -> Vec<String>;
    /// Ids of the skills discoverable at run time in that Workspace.
    async fn skills(&self, workspace_id: &str) -> Vec<String>;
}

/// Validate a drafted [`AgentConfig`] exactly as `/v1/config/agents/validate` does —
/// a compile dry-run against the target scope's tool catalog (fail-closed on an
/// unknown tool). The host implements it over its `ConfigService`.
#[async_trait]
pub trait DraftValidator: Send + Sync {
    /// `Ok(())` if the draft compiles; `Err(message)` with the compile error.
    async fn validate(&self, draft: &AgentConfig) -> Result<(), String>;

    /// Runtime-only Agent override ids proven by the same scoped catalog and
    /// semantic-role inputs used by the compile dry-run. The default is empty
    /// for validators that expose no catalog authority.
    async fn runtime_agent_override_ids(
        &self,
        _draft: &AgentConfig,
    ) -> Result<std::collections::BTreeSet<String>, String> {
        Ok(std::collections::BTreeSet::new())
    }
}

/// Neutral assistant-tool DTO for one Agent input. The host ACL maps this leaf
/// transport value to the shared typed `InputBinding`; Skills stay in Agent
/// `skills`, and outputs stay in the Environment.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InputSpec {
    pub kind: String,
    pub resource_id: String,
    #[serde(default)]
    pub mount_path: Option<String>,
    #[serde(default)]
    pub access: Option<String>,
    #[serde(default)]
    pub instructions: Option<String>,
}

/// Persist and read back **unpublished** draft agent configs (ADR-0052). The host
/// implements this over the same config plane the editor's Save uses, in the tenant/
/// default scope. A draft *is* an unpublished config agent — persisting it here makes
/// it appear in the console's agent list, still awaiting the operator's publish. It also
/// carries the SEPARATE data-plane resource bindings (ADR-0038), which live in their own
/// store; the assistant authors both through this one port so a single tool call fills
/// in a whole agent — config plus its mounted resources.
#[async_trait]
pub trait DraftStore: Send + Sync {
    /// Atomically commit the draft/audit and, when present, journal replacement
    /// resource bindings for idempotent application to the separate resource store.
    async fn put_audited_with_resources(
        &self,
        draft: &AgentConfig,
        expected_revision: u64,
        audit: &AdminAuditEvent,
        resources: Option<Vec<InputSpec>>,
    ) -> Result<(), String>;
    async fn record_audit(&self, audit: &AdminAuditEvent) -> Result<AuditedConfigWrite, String>;
    async fn get_audit(
        &self,
        tool: &str,
        call_id: &str,
    ) -> Result<Option<ManagementAuditEntry>, String>;
    /// Drive already-journaled external effects after a committed response-loss
    /// replay. Stores without an external effect journal have nothing to do.
    async fn reconcile_pending_effects(&self) -> Result<(), String> {
        Ok(())
    }
    /// Read a persisted draft and the revision that must fence any derived write.
    async fn get_versioned(&self, id: &str) -> Result<Option<AgentConfigRevision>, String>;
    /// Read-only projection for tools that never derive a write from the value.
    async fn get(&self, id: &str) -> Result<Option<AgentConfig>, String> {
        Ok(self
            .get_versioned(id)
            .await?
            .map(|revision| revision.config))
    }
}

/// A structured record of one mutating management operation (ADR-0052 D6). Read-only
/// calls already live in the Runtime's ToolCall/ToolResult history. Carries only a
/// short, non-secret summary — never the full arguments.
pub type AdminAuditEvent = ManagementAuditRecord;

/// Where management change records go (ADR-0052 D6). The default
/// [`TracingAuditSink`] logs to the `awaken::admin_audit` target; a deployment can
/// inject its own observability projection. Durable config-store persistence is the
/// authority paired atomically with the mutation.
pub trait AuditSink: Send + Sync {
    fn record(&self, event: AdminAuditEvent);
}

/// The default audit sink: emit a structured `tracing` event on the
/// `awaken::admin_audit` target (ADR-0052 D6).
pub struct TracingAuditSink;

impl AuditSink for TracingAuditSink {
    fn record(&self, event: AdminAuditEvent) {
        let (tool, call_id) = event.identity();
        tracing::info!(
            target: "awaken::admin_audit",
            tool = %tool,
            call_id = %call_id,
            summary = %event.summary,
            "management tool call",
        );
    }
}

/// The redacted capability snapshot returned by [`CapabilityReader`]. Every field is
/// a list of ids/names — no secrets, endpoints, or headers — so it is redacted by
/// construction (D4).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct PlatformCapabilities {
    /// Ids of agents authored in the workspace (drafts and published).
    pub agents: Vec<String>,
    /// Ids of agents with a published revision (deployable in Deployments).
    #[serde(default)]
    pub published_agents: Vec<String>,
    /// Model ids offered by the shared provider catalog.
    pub models: Vec<String>,
    /// Provider ids in the shared catalog.
    pub providers: Vec<String>,
    /// Tool ids an ordinary agent may name (the global catalog — not the admin tools).
    pub tools: Vec<String>,
    /// Plugins available to compose onto an agent, with their config schema keys.
    pub plugins: Vec<PluginInfo>,
    /// Skill ids discoverable at run time.
    pub skills: Vec<String>,
    /// Connected MCP server ids.
    pub mcp_servers: Vec<String>,
    /// Ids of the memory stores an agent may bind (data-plane inventory).
    #[serde(default)]
    pub memory_stores: Vec<String>,
}

/// One composable plugin and the config-section keys it reads, plus its full JSON
/// Schema so the assistant authors a schema-conformant section instead of guessing.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PluginInfo {
    pub id: String,
    pub schema_keys: Vec<String>,
    /// The plugin's `plugin_config` JSON Schema (shape of its config section). Present
    /// when the platform published one; the assistant conforms to it exactly.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config_schema: Option<serde_json::Value>,
}

// ---- The six descriptors ---------------------------------------------------------

/// The six management tool descriptors (D3). These are handed to the host's
/// scope-keyed catalog so they are nameable **only** in the reserved scope; a config
/// in any other scope that names one hits `UnknownTool` at compile (fail-closed).
#[must_use]
pub fn admin_tool_descriptors() -> Vec<ToolDescriptor> {
    // Note: no descriptor uses `additionalProperties` — Gemini's function-declaration
    // schema rejects it. Open `object` fields (plugin_config, context_policy, patch)
    // are declared as a bare `{ "type": "object" }` with no closure clause.
    vec![
        ToolDescriptor::pinned(
            "admin",
            CAPABILITIES_TOOL,
            "List the platform's LIVE building blocks: available models, providers, \
             tools, plugins, skills, MCP servers, memory stores, and the ids of agents \
             already published in the org (redacted; no secrets). Reference these \
             existing blocks when authoring — call this before proposing a config.",
            serde_json::json!({ "type": "object", "properties": {} }),
        ),
        ToolDescriptor::pinned(
            "admin",
            CREATE_DRAFT_TOOL,
            "Author a full agent configuration from the operator's intent and SAVE it \
             as an unpublished draft. Accepts the WHOLE config as flat fields: \
             instructions, model, tools, tool_overrides, tool_exposure, tool_discovery, \
             plugin_config, mcp_servers, \
             skills, multiagent, metadata, and `resources` (data-plane bindings — \
             memory stores, files, git repos, skills — by resource_id). Validates \
             before saving; on a validation error nothing is saved. Never publishes.",
            serde_json::json!({
                "type": "object",
                "properties": {
                    "id": { "type": "string", "description": "The new agent's id." },
                    "instructions": { "type": "string", "description": "The agent's system prompt." },
                    "name": { "type": "string" },
                    "description": { "type": "string" },
                    "model": {
                        "type": "string",
                        "description": "Pin a model id; omit to auto-bind at publish."
                    },
                    "max_steps": { "type": ["integer", "null"], "minimum": 1 },
                    "tool_ids": { "type": "array", "items": { "type": "string" } },
                    "tool_patterns": { "type": "array", "items": { "type": "string" } },
                    "tool_overrides": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "properties": {
                                "target": { "type": "string" },
                                "alias": { "type": "string" },
                                "description": { "type": "string" },
                                "exposure": {
                                    "type": "string",
                                    "enum": ["eager", "on_demand"]
                                }
                            },
                            "required": ["target"]
                        }
                    },
                    "tool_exposure": {
                        "type": "object",
                        "description": "Ordered exact/prefix selectors controlling eager or on-demand schema exposure."
                    },
                    "tool_discovery": {
                        "type": "object",
                        "description": "Typed tool_search result limit and automatic/disabled/custom prompt policy."
                    },
                    "permission_preset": {
                        "type": "string",
                        "enum": ["controlled_modifications"],
                        "description": "Typed Agent Toolset preset: canonical controlled-modification members require approval. Not persisted as a separate preset."
                    },
                    "plugin_config": {
                        "type": "object",
                        "description": "Per-plugin config sections keyed by plugin id \
                                        (state_machine/compact/memory). Permission is authored through typed Toolsets."
                    },
                    "context_policy": { "type": "object" },
                      "mcp_servers": {
                          "type": "array",
                          "items": {
                              "type": "object",
                              "properties": {
                                  "name": { "type": "string" },
                                  "url": { "type": "string" },
                                  "type": { "type": "string", "enum": ["sandbox_stdio"] },
                                  "command": { "type": "string" },
                                  "args": { "type": "array", "items": { "type": "string" } },
                                  "prompts_as_skills": { "type": "boolean" },
                                  "credential": {
                                      "type": "object",
                                      "properties": {
                                          "id": { "type": "string" },
                                          "revision": { "type": "integer", "minimum": 1 }
                                      },
                                      "required": ["id", "revision"]
                                  }
                              },
                              "required": ["name"],
                              "oneOf": [
                                  { "required": ["url"] },
                                  { "required": ["type", "command"] }
                              ]
                          },
                          "description": "Typed MCP bindings: HTTP uses `url`; Session sandbox stdio uses `type: sandbox_stdio`, `command`, and optional `args`. `id` aliases `name`."
                    },
                    "skills": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "properties": { "id": { "type": "string" } },
                            "required": ["id"]
                        },
                        "description": "Skill ids to attach."
                    },
                    "multiagent": {
                        "type": "object",
                        "properties": {
                            "type": { "const": "coordinator" },
                            "agents": {
                                "type": "array",
                                "items": { "type": "string" }
                            }
                        },
                        "required": ["type", "agents"]
                    },
                    "metadata": {
                        "type": "object",
                        "description": "Free-form string→string metadata for the agent."
                    },
                    "resources": {
                        "type": "array",
                        "description": "Data-plane inputs to mount onto the agent \
                                        (memory stores, files, managed repositories). Bind \
                                        only resource_ids present in the capability view.",
                        "items": {
                            "type": "object",
                            "properties": {
                                "kind": {
                                    "type": "string",
                                    "enum": ["memory_store", "file", "repository"],
                                    "description": "The resource kind to bind."
                                },
                                "resource_id": {
                                    "type": "string",
                                    "description": "Id of the resource from the capability view."
                                },
                                "mount_path": {
                                    "type": "string",
                                    "description": "Where it mounts (defaulted per kind if omitted)."
                                },
                                "access": {
                                    "type": "string",
                                    "enum": ["read_only", "read_write"],
                                    "description": "Access mode (default read_write)."
                                },
                                "instructions": { "type": "string" }
                            },
                            "required": ["kind", "resource_id"]
                        }
                    }
                },
                "required": ["id", "instructions"]
            }),
        ),
        ToolDescriptor::pinned(
            "admin",
            PATCH_TOOL,
            "Incrementally refine a SAVED draft: apply only the fields present in \
             `patch` (same flat field set as admin_draft_agent — instructions, model, \
             tools, permission_preset, tool_exposure, tool_discovery, plugin_config, mcp_servers, \
             skills, multiagent, metadata, resources) \
             to the stored draft, re-validate, and save. plugin_config sections merge by \
             key; a present `resources` array REPLACES the whole binding set (an absent \
             one leaves bindings untouched). Never publishes.",
            serde_json::json!({
                "type": "object",
                "properties": {
                    "id": { "type": "string", "description": "The saved draft's id." },
                    "patch": {
                        "type": "object",
                        "description": "The subset of config fields to change."
                    }
                },
                "required": ["id", "patch"]
            }),
        ),
        ToolDescriptor::pinned(
            "admin",
            VALIDATE_TOOL,
            "Validate a saved draft agent configuration by id (does it compile?). \
             Read-only.",
            serde_json::json!({
                "type": "object",
                "properties": {
                    "id": { "type": "string", "description": "The saved draft's id." }
                },
                "required": ["id"]
            }),
        ),
        ToolDescriptor::pinned(
            "admin",
            EXPLAIN_TOOL,
            "Explain how to use this console (read-only user manual). Call with a `topic` \
             to get a curated explanation (what/why/where/how/gotchas); call with no \
             topic to list the available topics. Use it to answer 'how do I…' questions.",
            serde_json::json!({
                "type": "object",
                "properties": {
                    "topic": { "type": "string", "description": "A help topic id (omit to list topics)." }
                }
            }),
        ),
        ToolDescriptor::pinned(
            "admin",
            CREATE_ENV_TOOL,
            "Author and persist an official Managed Agents ENVIRONMENT. Select cloud or \
             self_hosted placement; cloud may include official networking and packages. \
             Runtime and sandbox policy are separate resources. Returns the environment id.",
            serde_json::json!({
                "type": "object",
                "properties": {
                    "name": { "type": "string", "description": "A short environment name." },
                    "placement": { "type": "string", "enum": ["cloud", "self_hosted"], "description": "Where the worker runs; default self_hosted." },
                    "networking": {
                        "type": "object",
                        "description": "Official cloud networking union; invalid for self_hosted.",
                        "properties": {
                            "type": { "type": "string", "enum": ["unrestricted", "limited"] },
                            "allowed_hosts": { "type": "array", "items": { "type": "string" } },
                            "allow_mcp_servers": { "type": "boolean" },
                            "allow_package_managers": { "type": "boolean" }
                        },
                        "required": ["type"]
                    },
                    "packages": {
                        "type": "object",
                        "description": "Official cloud package lists; invalid for self_hosted.",
                        "properties": {
                            "type": { "type": "string", "enum": ["packages"] },
                            "apt": { "type": "array", "items": { "type": "string" } },
                            "cargo": { "type": "array", "items": { "type": "string" } },
                            "gem": { "type": "array", "items": { "type": "string" } },
                            "go": { "type": "array", "items": { "type": "string" } },
                            "npm": { "type": "array", "items": { "type": "string" } },
                            "pip": { "type": "array", "items": { "type": "string" } }
                        }
                    }
                },
                "required": ["name"]
            }),
        ),
        skill_authoring::descriptor(),
        deployment_preview::descriptor(),
    ]
}

/// The executable management tools, erased for runtime registration (D3). The
/// host registers these globally (the runtime tool registry stays global); the
/// compile-time scope projection is what fences them to the reserved scope.
#[must_use]
pub fn admin_tools(
    reader: Arc<dyn CapabilityReader>,
    validator: Arc<dyn DraftValidator>,
    store: Arc<dyn DraftStore>,
    env_author: Arc<dyn EnvironmentAuthor>,
    audit: Arc<dyn AuditSink>,
    skill_preparer: Arc<dyn awaken_resource_contract::SkillBundlePreparer>,
    schedule_previewer: Arc<dyn DeploymentSchedulePreviewer>,
) -> Vec<Arc<dyn RawTool>> {
    vec![
        Arc::new(GetPlatformCapabilities {
            reader: reader.clone(),
        }),
        Arc::new(DraftAgent {
            validator: validator.clone(),
            store: store.clone(),
            audit: audit.clone(),
        }),
        Arc::new(PatchAgent {
            validator: validator.clone(),
            store: store.clone(),
            audit: audit.clone(),
        }),
        Arc::new(ValidateAgent {
            validator,
            store: store.clone(),
        }),
        Arc::new(ExplainConsole),
        Arc::new(DraftEnvironment {
            author: env_author,
            store,
            audit,
        }),
        Arc::new(skill_authoring::DraftSkill {
            preparer: skill_preparer,
        }),
        Arc::new(deployment_preview::PreviewDeployment {
            reader,
            schedule_previewer,
        }),
    ]
}

// ---- Tool 6: admin_draft_environment (author an execution environment) -----------

struct DraftEnvironment {
    author: Arc<dyn EnvironmentAuthor>,
    store: Arc<dyn DraftStore>,
    audit: Arc<dyn AuditSink>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct DraftEnvArgs {
    name: String,
    #[serde(default)]
    placement: Option<EnvironmentPlacement>,
    #[serde(default)]
    networking: Option<EnvironmentNetworking>,
    #[serde(default)]
    packages: Option<EnvironmentPackages>,
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
enum EnvironmentPlacement {
    Cloud,
    SelfHosted,
}

#[async_trait]
impl RawTool for DraftEnvironment {
    fn id(&self) -> &str {
        CREATE_ENV_TOOL
    }

    async fn invoke(&self, call: ToolCall) -> Result<ToolOutput, ToolError> {
        let args: DraftEnvArgs =
            match parse_tool_args_or_error_output(&call.call_id, call.arguments.clone()) {
                Ok(args) => args,
                Err(output) => return Ok(output),
            };
        let config = match args.placement.unwrap_or(EnvironmentPlacement::Cloud) {
            EnvironmentPlacement::Cloud => EnvironmentConfig::Cloud {
                networking: args.networking.unwrap_or_default(),
                packages: args.packages.unwrap_or_default(),
            },
            EnvironmentPlacement::SelfHosted
                if args.networking.is_none() && args.packages.is_none() =>
            {
                EnvironmentConfig::SelfHosted
            }
            EnvironmentPlacement::SelfHosted => {
                return Ok(ToolOutput::error(
                    call.call_id,
                    "networking and packages are valid only for cloud environments",
                ));
            }
        };
        let (audit_event, committed) = audit(
            &self.store,
            &self.audit,
            CREATE_ENV_TOOL,
            &call.call_id,
            mutating_audit_summary(
                CREATE_ENV_TOOL,
                &format!(
                    "draft environment `{}` placement={:?}",
                    args.name, args.placement
                ),
                &call.arguments,
            )?,
        )
        .await?;
        if committed {
            return already_applied_output(call.call_id, &self.store, &audit_event).await;
        }
        let id = match self
            .author
            .create_environment(CreateEnvironmentCommand {
                command_id: format!("control:{}", audit_event.call_id),
                name: args.name,
                description: None,
                metadata: Default::default(),
                scope: None,
                config,
                sandbox_policy: None,
            })
            .await
        {
            Ok(id) => id,
            Err(e) => {
                return error_or_committed(call.call_id, &self.store, &audit_event, e).await;
            }
        };
        Ok(ToolOutput::ok(
            call.call_id,
            serde_json::json!({ "id": id, "status": "created" }).to_string(),
        ))
    }
}

// ---- Tool 5: admin_explain_console (read-only in-console user manual) ------------

struct ExplainConsole;

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct ExplainArgs {
    #[serde(default)]
    topic: Option<String>,
}

#[async_trait]
impl RawTool for ExplainConsole {
    fn id(&self) -> &str {
        EXPLAIN_TOOL
    }

    async fn invoke(&self, call: ToolCall) -> Result<ToolOutput, ToolError> {
        // A null/empty argument object is the typed index request.
        let args: ExplainArgs =
            match parse_tool_args_or_error_output(&call.call_id, call.arguments.clone()) {
                Ok(args) => args,
                Err(output) => return Ok(output),
            };
        Ok(ToolOutput::ok(
            call.call_id,
            console_help::explain(args.topic.as_deref()).to_string(),
        ))
    }
}

/// Persist the change intent for one mutating management tool call. Runtime
/// `ToolCall`/`ToolResult` facts are the history for every invocation, including
/// reads; this record exists only to atomically pair a business write with its
/// idempotency identity.
async fn audit(
    store: &Arc<dyn DraftStore>,
    sink: &Arc<dyn AuditSink>,
    tool: &str,
    call_id: &str,
    summary: impl Into<String>,
) -> Result<(AdminAuditEvent, bool), ToolError> {
    let operation_id = current_tool_operation_id().unwrap_or_else(|| call_id.to_string());
    let event = AdminAuditEvent::new(tool, operation_id, summary);
    let begin = match store.record_audit(&event).await {
        Ok(begin) => begin,
        Err(error) => {
            let (tool, operation_id) = event.identity();
            let existing = store
                .get_audit(tool, operation_id)
                .await
                .map_err(|read_error| {
                    ToolError::DefinitiveFailure(format!(
                        "durable audit failed: {error}; compatibility read failed: {read_error}"
                    ))
                })?;
            if let Some(existing) = existing
                && is_legacy_audit_for(&existing.record, &event)
            {
                if existing.business_committed {
                    return Ok((event, true));
                }
                return Err(ToolError::DefinitiveFailure(
                    "legacy durable audit is pending without a request fingerprint; retry cannot safely infer its complete arguments"
                        .into(),
                ));
            }
            return Err(ToolError::DefinitiveFailure(format!(
                "durable audit failed: {error}"
            )));
        }
    };
    match begin {
        AuditedConfigWrite::Applied if begin.permits_business_write() => {
            sink.record(event.clone());
            Ok((event, false))
        }
        AuditedConfigWrite::Replayed => {
            let (tool, operation_id) = event.identity();
            let existing = store
                .get_audit(tool, operation_id)
                .await
                .map_err(|error| {
                    ToolError::DefinitiveFailure(format!("durable audit read failed: {error}"))
                })?
                .ok_or_else(|| {
                    ToolError::DefinitiveFailure(
                        "durable audit replay was reported without an audit entry".into(),
                    )
                })?;
            if existing.record != event {
                return Err(ToolError::DefinitiveFailure(
                    "stable audit call id was reused with different content".into(),
                ));
            }
            Ok((event, existing.business_committed))
        }
        AuditedConfigWrite::Conflict { current_revision } => {
            Err(ToolError::DefinitiveFailure(format!(
                "durable audit begin conflicted unexpectedly (current revision: {current_revision:?})"
            )))
        }
        AuditedConfigWrite::Applied => Err(ToolError::DefinitiveFailure(
            "durable audit begin returned an inconsistent business admission".into(),
        )),
    }
}

const MUTATING_TOOL_ARGUMENTS_DOMAIN: &str = "awaken.admin-assistant.tool-arguments.v1";
const REQUEST_SHA256_SEPARATOR: &str = "; request_sha256=";

fn is_legacy_audit_for(existing: &AdminAuditEvent, request: &AdminAuditEvent) -> bool {
    existing.identity() == request.identity()
        && fingerprinted_summary(&existing.summary).is_none()
        && fingerprinted_summary(&request.summary)
            .is_some_and(|(target, _)| target == existing.summary)
}

fn fingerprinted_summary(summary: &str) -> Option<(&str, &str)> {
    let (target, digest) = summary.rsplit_once(REQUEST_SHA256_SEPARATOR)?;
    (digest.len() == 64
        && digest
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)))
    .then_some((target, digest))
}

fn mutating_audit_summary(
    tool: &str,
    target_summary: &str,
    arguments: &serde_json::Value,
) -> Result<String, ToolError> {
    let request_sha256 =
        awaken_agent_contract::canonical_json_sha256(MUTATING_TOOL_ARGUMENTS_DOMAIN, arguments)
            .map_err(|error| {
                ToolError::DefinitiveFailure(format!(
                    "canonicalize `{tool}` arguments for durable audit: {error}"
                ))
            })?;
    Ok(format!(
        "{target_summary}{REQUEST_SHA256_SEPARATOR}{}",
        request_sha256
            .strip_prefix("sha256:")
            .unwrap_or(&request_sha256)
    ))
}

async fn already_applied_output(
    call_id: String,
    store: &Arc<dyn DraftStore>,
    audit: &AdminAuditEvent,
) -> Result<ToolOutput, ToolError> {
    store.reconcile_pending_effects().await.map_err(|error| {
        ToolError::DefinitiveFailure(format!(
            "committed operation effect recovery failed: {error}"
        ))
    })?;
    let (_, operation_id) = audit.identity();
    Ok(ToolOutput::ok(
        call_id,
        serde_json::json!({
            "status": "already_applied",
            "operation_id": operation_id,
            "note": "The exact audited management operation was already committed."
        })
        .to_string(),
    ))
}

/// Resolve an error against the durable business outcome one last time. A retry may
/// be preparing concurrently with the original attempt; if that attempt committed,
/// its durable audit wins over a stale local validation/read failure.
async fn error_or_committed(
    call_id: String,
    store: &Arc<dyn DraftStore>,
    audit: &AdminAuditEvent,
    message: impl Into<String>,
) -> Result<ToolOutput, ToolError> {
    let (tool, operation_id) = audit.identity();
    let existing = store.get_audit(tool, operation_id).await.map_err(|error| {
        ToolError::DefinitiveFailure(format!("durable audit read failed: {error}"))
    })?;
    if existing.is_some_and(|entry| entry.business_committed) {
        already_applied_output(call_id, store, audit).await
    } else {
        Ok(ToolOutput::error(call_id, message.into()))
    }
}

/// Size-bound every plugin-config section (D4): never let a draft absorb an unbounded
/// blob. Returns the first offending key's error message.
fn check_plugin_config_size(
    plugin_config: &BTreeMap<String, serde_json::Value>,
) -> Result<(), String> {
    for (key, section) in plugin_config {
        let len = serde_json::to_string(section).map(|s| s.len()).unwrap_or(0);
        if len > MAX_PLUGIN_CONFIG_BYTES {
            return Err(format!(
                "plugin config section `{key}` is {len} bytes, over the {MAX_PLUGIN_CONFIG_BYTES}-byte limit"
            ));
        }
    }
    Ok(())
}

/// `plugin_ids` = the deduped keys of `plugin_config`, in deterministic order.
fn plugin_ids_of(plugin_config: &BTreeMap<String, serde_json::Value>) -> Vec<String> {
    plugin_config.keys().cloned().collect()
}

/// Validate a config, then persist it as an unpublished draft, and emit the saved
/// config plus a short pointer line. Fail-closed: a validation error does NOT persist.
async fn validate_persist_emit(
    call_id: String,
    mut config: AgentConfig,
    expected_revision: u64,
    validator: &Arc<dyn DraftValidator>,
    store: &Arc<dyn DraftStore>,
    audit: &AdminAuditEvent,
    resources: Option<Vec<InputSpec>>,
) -> Result<ToolOutput, ToolError> {
    if let Err(error) = ensure_typed_mcp_policies(&mut config) {
        return error_or_committed(
            call_id,
            store,
            audit,
            format!("draft cannot be saved: {error}"),
        )
        .await;
    }
    let config = match config.canonicalize_mutable_authoring() {
        Ok(config) => config,
        Err(error) => {
            return error_or_committed(
                call_id,
                store,
                audit,
                format!("draft cannot be saved: {error}"),
            )
            .await;
        }
    };
    if let Err(error) = validator.validate(&config).await {
        return error_or_committed(
            call_id,
            store,
            audit,
            format!("draft does not validate, not saved: {error}"),
        )
        .await;
    }
    if let Err(error) = store
        .put_audited_with_resources(&config, expected_revision, audit, resources)
        .await
    {
        return Ok(ToolOutput::error(
            call_id,
            format!("draft validated but could not be saved: {error}"),
        ));
    }
    let note = format!(
        "Saved draft `{}` (unpublished). Publish it from the console when ready.",
        config.id
    );
    let body = serde_json::json!({ "config": config, "note": note });
    Ok(ToolOutput::ok(call_id, body.to_string()))
}

// ---- Tool 1: admin_get_platform_capabilities ------------------------------------

struct GetPlatformCapabilities {
    reader: Arc<dyn CapabilityReader>,
}

#[async_trait]
impl RawTool for GetPlatformCapabilities {
    fn id(&self) -> &str {
        CAPABILITIES_TOOL
    }

    async fn invoke(&self, call: ToolCall) -> Result<ToolOutput, ToolError> {
        if let Err(message) = self.reader.available() {
            return Ok(ToolOutput::error(call.call_id, message));
        }
        let caps = self.reader.capabilities().await;
        let content = serde_json::to_string(&caps)
            .map_err(|e| ToolError::DefinitiveFailure(format!("serialize capabilities: {e}")))?;
        Ok(ToolOutput::ok(call.call_id, content))
    }
}

// ---- Tool 2: admin_draft_agent --------------------------------------------------

/// The flattened full-config input for [`CREATE_DRAFT_TOOL`]. Every field but `id`
/// and `instructions` is optional; `model` pins a model id (omit → `Auto`).
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct DraftArgs {
    id: String,
    instructions: String,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    model: Option<String>,
    #[serde(
        default,
        deserialize_with = "awaken_runtime_contract::deserialize_max_steps"
    )]
    max_steps: Option<usize>,
    #[serde(default)]
    tool_ids: Vec<String>,
    #[serde(default)]
    tool_patterns: Vec<String>,
    #[serde(default)]
    tool_overrides: Vec<ToolOverride>,
    #[serde(default)]
    tool_exposure: awaken_runtime_contract::resolved::ToolExposurePolicy,
    #[serde(default)]
    tool_discovery: awaken_runtime_contract::resolved::ToolDiscoverySettings,
    #[serde(default)]
    permission_preset: Option<awaken_session_configuration_contract::AgentPermissionPreset>,
    #[serde(default)]
    plugin_config: BTreeMap<String, serde_json::Value>,
    #[serde(default)]
    context_policy: Option<ContextPolicy>,
    #[serde(default)]
    mcp_servers: Vec<AgentMcpServerBinding>,
    #[serde(default)]
    skills: Vec<awaken_agent_config::AgentSkillBinding>,
    #[serde(default)]
    multiagent: Option<MultiagentConfig>,
    #[serde(default)]
    metadata: BTreeMap<String, String>,
    #[serde(default)]
    resources: Vec<InputSpec>,
}

struct DraftAgent {
    validator: Arc<dyn DraftValidator>,
    store: Arc<dyn DraftStore>,
    audit: Arc<dyn AuditSink>,
}

fn ensure_typed_mcp_policies(config: &mut AgentConfig) -> Result<(), String> {
    awaken_session_configuration_contract::ensure_typed_mcp_toolset_policies(
        &mut config.toolsets,
        &config.mcp_servers,
        config.plugin_config.contains_key("permission"),
    )
}

async fn apply_permission_preset(
    config: &mut AgentConfig,
    preset: awaken_session_configuration_contract::AgentPermissionPreset,
    validator: &dyn DraftValidator,
) -> Result<(), String> {
    let allowed_runtime_override_ids = validator.runtime_agent_override_ids(config).await?;
    awaken_session_configuration_contract::apply_agent_permission_preset(
        awaken_session_configuration_contract::AgentPermissionPresetTarget {
            tool_ids: &mut config.tool_ids,
            toolsets: &mut config.toolsets,
            mcp_servers: &config.mcp_servers,
            plugin_ids: &mut config.plugin_ids,
            plugin_config: &mut config.plugin_config,
            allowed_runtime_override_ids: &allowed_runtime_override_ids,
        },
        preset,
    )
}

#[async_trait]
impl RawTool for DraftAgent {
    fn id(&self) -> &str {
        CREATE_DRAFT_TOOL
    }

    async fn invoke(&self, call: ToolCall) -> Result<ToolOutput, ToolError> {
        let args: DraftArgs =
            match parse_tool_args_or_error_output(&call.call_id, call.arguments.clone()) {
                Ok(args) => args,
                Err(output) => return Ok(output),
            };
        let (audit_event, committed) = audit(
            &self.store,
            &self.audit,
            CREATE_DRAFT_TOOL,
            &call.call_id,
            mutating_audit_summary(
                CREATE_DRAFT_TOOL,
                &format!("draft agent `{}`", args.id),
                &call.arguments,
            )?,
        )
        .await?;
        if committed {
            return already_applied_output(call.call_id, &self.store, &audit_event).await;
        }
        if let Err(error) = check_plugin_config_size(&args.plugin_config) {
            return error_or_committed(call.call_id, &self.store, &audit_event, error).await;
        }
        // `model` pins a concrete id; absent → Auto (resolve at publish, ADR-0052 D5).
        // The id is tool-call input, so a blank or padded one is a tool error.
        let model_binding = match args.model {
            Some(model) => match ModelSelection::pinned("default", &model, "default") {
                Ok(selection) => selection,
                Err(error) => {
                    return error_or_committed(
                        call.call_id,
                        &self.store,
                        &audit_event,
                        format!("model `{model}` is not an executable binding: {error}"),
                    )
                    .await;
                }
            },
            None => ModelSelection::Auto,
        };
        let plugin_ids = plugin_ids_of(&args.plugin_config);
        let resources = args.resources;
        let mcp_servers = args.mcp_servers;
        let skills = args.skills;
        let mut config = AgentConfig {
            id: args.id,
            instructions: args.instructions,
            max_steps: args
                .max_steps
                .or(awaken_runtime_contract::DEFAULT_MAX_STEPS),
            delegation_limits: Default::default(),
            model_binding,
            inference: Default::default(),
            tool_ids: args.tool_ids,
            toolsets: Vec::new(),
            client_tools: Vec::new(),
            plugin_ids,
            plugin_config: args.plugin_config,
            context_policy: args.context_policy.unwrap_or_default(),
            tool_patterns: args.tool_patterns,
            model_fallbacks: Vec::new(),
            name: args.name,
            description: args.description,
            tool_overrides: args.tool_overrides,
            tool_exposure: args.tool_exposure,
            tool_discovery: args.tool_discovery,
            recovery_policies: Default::default(),
            mcp_servers,
            skills,
            multiagent: args.multiagent,
            disabled_at: None,
            archived_at: None,
            metadata: args.metadata,
            // Compaction is derived from the model at publish; the admin assistant does not
            // author a per-agent strategy yet (default = model-derived window).
            compaction: None,
        };
        if let Some(preset) = args.permission_preset
            && let Err(error) =
                apply_permission_preset(&mut config, preset, self.validator.as_ref()).await
        {
            return error_or_committed(call.call_id, &self.store, &audit_event, error).await;
        }
        validate_persist_emit(
            call.call_id,
            config,
            0,
            &self.validator,
            &self.store,
            &audit_event,
            (!resources.is_empty()).then_some(resources),
        )
        .await
    }
}

// ---- Tool 3: admin_patch_agent --------------------------------------------------

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct PatchArgs {
    id: String,
    patch: PatchFields,
}

/// The subset of flattened config fields a patch may change. An absent field is left
/// untouched on the stored draft; a present field replaces it (plugin_config merges
/// by key rather than replacing the whole map).
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct PatchFields {
    #[serde(default)]
    instructions: Option<String>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default, deserialize_with = "deserialize_step_limit_patch")]
    max_steps: Option<Option<usize>>,
    #[serde(default)]
    tool_ids: Option<Vec<String>>,
    #[serde(default)]
    tool_patterns: Option<Vec<String>>,
    #[serde(default)]
    tool_overrides: Option<Vec<ToolOverride>>,
    #[serde(default)]
    tool_exposure: Option<awaken_runtime_contract::resolved::ToolExposurePolicy>,
    #[serde(default)]
    tool_discovery: Option<awaken_runtime_contract::resolved::ToolDiscoverySettings>,
    #[serde(default)]
    permission_preset: Option<awaken_session_configuration_contract::AgentPermissionPreset>,
    #[serde(default)]
    plugin_config: Option<BTreeMap<String, serde_json::Value>>,
    #[serde(default)]
    context_policy: Option<ContextPolicy>,
    #[serde(default)]
    mcp_servers: Option<Vec<AgentMcpServerBinding>>,
    #[serde(default)]
    skills: Option<Vec<awaken_agent_config::AgentSkillBinding>>,
    #[serde(default)]
    multiagent: Option<MultiagentConfig>,
    #[serde(default)]
    metadata: Option<BTreeMap<String, String>>,
    /// When present, REPLACES the agent's whole resource-binding set (data-plane store);
    /// when absent, the existing bindings are left untouched.
    #[serde(default)]
    resources: Option<Vec<InputSpec>>,
}

fn deserialize_step_limit_patch<'de, D>(deserializer: D) -> Result<Option<Option<usize>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    awaken_runtime_contract::deserialize_max_steps(deserializer).map(Some)
}

struct PatchAgent {
    validator: Arc<dyn DraftValidator>,
    store: Arc<dyn DraftStore>,
    audit: Arc<dyn AuditSink>,
}

#[async_trait]
impl RawTool for PatchAgent {
    fn id(&self) -> &str {
        PATCH_TOOL
    }

    async fn invoke(&self, call: ToolCall) -> Result<ToolOutput, ToolError> {
        let args: PatchArgs =
            match parse_tool_args_or_error_output(&call.call_id, call.arguments.clone()) {
                Ok(args) => args,
                Err(output) => return Ok(output),
            };
        let (audit_event, committed) = audit(
            &self.store,
            &self.audit,
            PATCH_TOOL,
            &call.call_id,
            mutating_audit_summary(
                PATCH_TOOL,
                &format!("patch agent `{}`", args.id),
                &call.arguments,
            )?,
        )
        .await?;
        if committed {
            return already_applied_output(call.call_id, &self.store, &audit_event).await;
        }
        // Read the persisted draft; a patch targets an existing draft (fail-closed).
        let revision = match self.store.get_versioned(&args.id).await {
            Ok(Some(revision)) => revision,
            Ok(None) => {
                return error_or_committed(
                    call.call_id,
                    &self.store,
                    &audit_event,
                    format!("no saved draft `{}` to patch", args.id),
                )
                .await;
            }
            Err(e) => {
                return error_or_committed(
                    call.call_id,
                    &self.store,
                    &audit_event,
                    format!("could not read draft `{}`: {e}", args.id),
                )
                .await;
            }
        };
        let expected_revision = revision.revision;
        let mut config = revision.config;
        // Apply only the fields present in the patch.
        let patch = args.patch;
        if let Some(v) = patch.instructions {
            config.instructions = v;
        }
        if let Some(v) = patch.name {
            config.name = Some(v);
        }
        if let Some(v) = patch.description {
            config.description = Some(v);
        }
        if let Some(model) = patch.model {
            config.model_binding = match ModelSelection::pinned("default", &model, "default") {
                Ok(selection) => selection,
                Err(error) => {
                    return error_or_committed(
                        call.call_id,
                        &self.store,
                        &audit_event,
                        format!("model `{model}` is not an executable binding: {error}"),
                    )
                    .await;
                }
            };
        }
        if let Some(v) = patch.max_steps {
            config.max_steps = v;
        }
        if let Some(v) = patch.tool_ids {
            config.tool_ids = v;
        }
        if let Some(v) = patch.tool_patterns {
            config.tool_patterns = v;
        }
        if let Some(v) = patch.tool_overrides {
            config.tool_overrides = v;
        }
        if let Some(v) = patch.tool_exposure {
            config.tool_exposure = v;
        }
        if let Some(v) = patch.tool_discovery {
            config.tool_discovery = v;
        }
        if let Some(cp) = patch.context_policy {
            config.context_policy = cp;
        }
        if let Some(v) = patch.mcp_servers {
            config.mcp_servers = v;
        }
        if let Some(v) = patch.skills {
            config.skills = v;
        }
        if let Some(v) = patch.multiagent {
            config.multiagent = Some(v);
        }
        if let Some(v) = patch.metadata {
            config.metadata = v;
        }
        if let Some(sections) = patch.plugin_config {
            // Merge by key: each provided section is inserted/overwritten, and the
            // rest of the map is preserved (incremental refine, not wholesale replace).
            for (key, section) in sections {
                config.plugin_config.insert(key, section);
            }
        }
        // Re-derive plugin_ids from the merged plugin_config so the two never drift.
        config.plugin_ids = plugin_ids_of(&config.plugin_config);
        if let Some(preset) = patch.permission_preset
            && let Err(error) =
                apply_permission_preset(&mut config, preset, self.validator.as_ref()).await
        {
            return error_or_committed(call.call_id, &self.store, &audit_event, error).await;
        }
        if let Err(error) = check_plugin_config_size(&config.plugin_config) {
            return error_or_committed(call.call_id, &self.store, &audit_event, error).await;
        }
        let resources = patch.resources;
        validate_persist_emit(
            call.call_id,
            config,
            expected_revision,
            &self.validator,
            &self.store,
            &audit_event,
            resources,
        )
        .await
    }
}

// ---- Tool 4: admin_validate_agent -----------------------------------------------

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ValidateArgs {
    id: String,
}

struct ValidateAgent {
    validator: Arc<dyn DraftValidator>,
    store: Arc<dyn DraftStore>,
}

#[async_trait]
impl RawTool for ValidateAgent {
    fn id(&self) -> &str {
        VALIDATE_TOOL
    }

    async fn invoke(&self, call: ToolCall) -> Result<ToolOutput, ToolError> {
        let args: ValidateArgs =
            match parse_tool_args_or_error_output(&call.call_id, call.arguments.clone()) {
                Ok(args) => args,
                Err(output) => return Ok(output),
            };
        let draft = match self.store.get(&args.id).await {
            Ok(Some(c)) => c,
            Ok(None) => {
                return Ok(ToolOutput::error(
                    call.call_id,
                    format!("no saved draft `{}` to validate", args.id),
                ));
            }
            Err(e) => {
                return Ok(ToolOutput::error(
                    call.call_id,
                    format!("could not read draft `{}`: {e}", args.id),
                ));
            }
        };
        let result = match self.validator.validate(&draft).await {
            Ok(()) => serde_json::json!({ "valid": true }),
            Err(error) => serde_json::json!({ "valid": false, "error": error }),
        };
        Ok(ToolOutput::ok(call.call_id, result.to_string()))
    }
}

#[cfg(test)]
mod tests;
