//! A plugin whose tool set is dynamic (`live_version`) contributes tools that
//! reach the model and execute, and a version bump between steps re-resolves the
//! tool face at the step boundary — the seam MCP `tools/list_changed` uses.

use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use awaken_agent_contract::agent::content::ContentBlock;
use awaken_agent_contract::agent::message::{Id as MessageId, Message, Role};
use awaken_agent_contract::agent::run::{EndCause, Id as RunId, RunState};
use awaken_agent_contract::agent::state::{Command, Key, MergePolicy, Scope, Store};
use awaken_agent_contract::agent::thread::Id as ThreadId;
use awaken_runtime::Runtime;
use awaken_runtime_contract::activation::RunActivation;
use awaken_runtime_contract::execution::RunExecutor;
use awaken_runtime_contract::llm::{AssistantOutput, ChatRequest, ChatResponse, LlmExecutor};
use awaken_runtime_contract::plugin::{
    CapabilityBound, Contributions, DynamicTool, IdBound, Plugin, PluginManifest,
};
use awaken_runtime_contract::resolved::{
    CatalogFingerprint, ContextPolicy, ModelBinding, ResolvedSpec, ToolDescriptor,
    ToolDiscoverySettings, ToolExposure, ToolPresentation, ToolPresentationOverride,
};
use awaken_runtime_contract::runtime_context::RuntimeRunContext;
use awaken_runtime_contract::snapshot::{
    AgentId, ExecutableAgentSnapshot, ExecutableAgentSnapshotId,
};
use awaken_store_inmem::MemoryCommitCoordinator;
use awaken_tool_contract::ToolSearchLimit;
use awaken_tool_contract::tool::ToolCall;
use awaken_tool_contract::tool::{RawTool, ToolError, ToolOutput};

/// A trivial dynamic tool that echoes its id.
struct EchoDyn(String);

#[async_trait::async_trait]
impl RawTool for EchoDyn {
    fn id(&self) -> &str {
        &self.0
    }
    async fn invoke(&self, call: ToolCall) -> Result<ToolOutput, ToolError> {
        Ok(ToolOutput::ok(call.call_id, format!("ran {}", self.0)))
    }
}

/// A plugin whose contributed tool set and `live_version` come from shared state,
/// so a test can mutate them mid-run.
struct DynPlugin {
    version: Arc<AtomicU64>,
    tools: Arc<Mutex<Vec<String>>>,
}

impl Plugin for DynPlugin {
    fn manifest(&self) -> PluginManifest {
        PluginManifest {
            id: "mcp:srv".to_string(),
            requires: Vec::new(),
            config_sections: Vec::new(),
            bound: CapabilityBound {
                tools: IdBound::Namespace("mcp__srv__".to_string()),
                ..Default::default()
            },
        }
    }

    fn resolve(&self) -> Contributions {
        let mut contributions = Contributions::new("mcp:srv");
        for id in self.tools.lock().unwrap().iter() {
            contributions.dynamic_tools.push(
                DynamicTool::try_new(
                    ToolDescriptor::pinned(
                        "mcp",
                        id.clone(),
                        "dynamic",
                        serde_json::json!({ "type": "object" }),
                    ),
                    Arc::new(EchoDyn(id.clone())),
                )
                .expect("matching dynamic tool identity"),
            );
        }
        contributions
    }

    fn live_version(&self) -> Option<u64> {
        Some(self.version.load(Ordering::SeqCst))
    }
}

/// Records the tool ids visible on each inference; on the first step it also
/// bumps the plugin version and swaps the tool set (simulating list_changed),
/// then calls the step-0 tool. The second step ends the run.
struct RefreshProbe {
    seen: Arc<Mutex<Vec<Vec<String>>>>,
    version: Arc<AtomicU64>,
    tools: Arc<Mutex<Vec<String>>>,
    calls: AtomicUsize,
}

#[async_trait::async_trait]
impl LlmExecutor for RefreshProbe {
    async fn infer(
        &self,
        request: ChatRequest,
    ) -> awaken_runtime_contract::llm::Result<ChatResponse> {
        let visible: Vec<String> = request.tools.iter().map(|t| t.id.clone()).collect();
        self.seen.lock().unwrap().push(visible);
        let n = self.calls.fetch_add(1, Ordering::SeqCst);
        let output = if n == 0 {
            // Simulate a tools/list_changed: swap the set and advance the version.
            *self.tools.lock().unwrap() = vec!["mcp__srv__b".to_string()];
            self.version.fetch_add(1, Ordering::SeqCst);
            AssistantOutput::from_tool_calls(vec![ToolCall {
                call_id: "c1".to_string(),
                tool_id: "mcp__srv__a".to_string(),
                arguments: serde_json::json!({}),
            }])
        } else {
            AssistantOutput::text("done".to_string())
        };
        Ok(ChatResponse {
            output,
            usage: None,
            stop_reason: None,
        })
    }
}

fn activation() -> RunActivation {
    let fingerprint = CatalogFingerprint("catalog-a".to_string());
    RunActivation::new(
        RunId("run-1".to_string()),
        ThreadId("thread-1".to_string()),
        ExecutableAgentSnapshot {
            id: ExecutableAgentSnapshotId("snapshot-1".to_string()),
            metadata: Default::default(),
            root_agent_id: AgentId("agent-1".to_string()),
            resolved_spec: ResolvedSpec {
                model_candidates: Vec::new(),
                catalog_fingerprint: fingerprint.clone(),
                instructions: String::new(),
                max_steps: Some(8),
                delegation_limits: Default::default(),
                model_binding: awaken_runtime_contract::resolved::ResolvedModelCandidate::host(
                    ModelBinding::new(
                        "provider-1".to_string(),
                        "model-1".to_string(),
                        "backend-1".to_string(),
                    ),
                ),
                // No static descriptors: every visible tool is dynamic.
                tool_descriptors: Vec::new(),
                plugin_ids: vec!["mcp:srv".to_string()],
                plugin_config: Default::default(),
                context_policy: ContextPolicy::KeepAll,
                tool_presentation: Default::default(),
            },
            fingerprint,
        },
        vec![Message {
            id: MessageId("message-1".to_string()),
            role: Role::User,
            content: vec![ContentBlock::text("go")],
        }],
    )
}

/// A scripted model that records the visible tool ids each step, calls a tool by its
/// ALIAS on step 0, and ends on step 1.
struct AliasProbe {
    seen: Arc<Mutex<Vec<Vec<String>>>>,
    calls: AtomicUsize,
}

#[async_trait::async_trait]
impl LlmExecutor for AliasProbe {
    async fn infer(
        &self,
        request: ChatRequest,
    ) -> awaken_runtime_contract::llm::Result<ChatResponse> {
        self.seen
            .lock()
            .unwrap()
            .push(request.tools.iter().map(|t| t.id.clone()).collect());
        let n = self.calls.fetch_add(1, Ordering::SeqCst);
        let output = if n == 0 {
            AssistantOutput::from_tool_calls(vec![ToolCall {
                call_id: "c1".to_string(),
                tool_id: "create_issue".to_string(), // the ALIAS, not mcp__srv__a
                arguments: serde_json::json!({}),
            }])
        } else {
            AssistantOutput::text("done".to_string())
        };
        Ok(ChatResponse {
            output,
            usage: None,
            stop_reason: None,
        })
    }
}

/// ADR-0053: an agent's `ToolPresentation` renames an MCP tool for the model, and a
/// call by that alias reverse-maps to the canonical `mcp__…` id at the single ingress —
/// so the aliased MCP tool actually executes. Proves alias + description override + the
/// reverse-map invariant work for a *dynamic (MCP)* tool, not just static catalog tools.
#[tokio::test]
async fn presentation_aliases_an_mcp_tool_and_dispatches_the_alias_to_canonical() {
    let version = Arc::new(AtomicU64::new(1));
    let tools = Arc::new(Mutex::new(vec!["mcp__srv__a".to_string()]));
    let seen = Arc::new(Mutex::new(Vec::new()));

    let runtime = Runtime::new()
        .with_llm(Arc::new(AliasProbe {
            seen: seen.clone(),
            calls: AtomicUsize::new(0),
        }))
        .with_plugin(Arc::new(DynPlugin {
            version: version.clone(),
            tools: tools.clone(),
        }));

    // Alias the MCP tool + override its description.
    let mut act = activation();
    act.snapshot.resolved_spec.tool_presentation = ToolPresentation::from_overrides([(
        "mcp__srv__a".to_string(),
        ToolPresentationOverride {
            alias: Some("create_issue".to_string()),
            description: Some("Create a GitHub issue.".to_string()),
            exposure: None,
        },
    )]);

    let commit = Arc::new(MemoryCommitCoordinator::new(awaken_time::system_clock()));
    let context = RuntimeRunContext::new().with_commit(commit.clone());
    let outcome = runtime.execute(act, context).await.expect("runs");
    assert_eq!(outcome, RunState::Ended(EndCause::NaturalEnd));

    // The model saw the ALIAS on the face — never the canonical MCP id.
    let seen = seen.lock().unwrap();
    assert_eq!(
        seen[0],
        vec!["create_issue".to_string()],
        "the model sees the alias, not the canonical mcp__ id"
    );

    // A call by the alias reverse-mapped to the canonical MCP tool, which executed.
    let committed = commit.committed();
    assert!(
        committed
            .messages
            .iter()
            .any(|m| m.role == Role::Tool && m.text_content().contains("ran mcp__srv__a")),
        "the aliased call dispatched to the canonical MCP tool"
    );
}

/// A scripted model for the discovery flow: step 0 records the catalog view and calls
/// `tool_search`; step 1 records the view and calls the now-revealed tool;
/// step 2 ends.
struct DiscoveryProbe {
    seen: Arc<Mutex<Vec<Vec<String>>>>,
    calls: AtomicUsize,
}

#[async_trait::async_trait]
impl LlmExecutor for DiscoveryProbe {
    async fn infer(
        &self,
        request: ChatRequest,
    ) -> awaken_runtime_contract::llm::Result<ChatResponse> {
        self.seen
            .lock()
            .unwrap()
            .push(request.tools.iter().map(|t| t.id.clone()).collect());
        let n = self.calls.fetch_add(1, Ordering::SeqCst);
        let output = match n {
            0 => AssistantOutput::from_tool_calls(vec![
                ToolCall {
                    call_id: "open-create".to_string(),
                    tool_id: awaken_runtime_contract::resolved::TOOL_SEARCH_ID.to_string(),
                    arguments: serde_json::json!({ "query": "select:create_issue" }),
                },
                ToolCall {
                    call_id: "open-list".to_string(),
                    tool_id: awaken_runtime_contract::resolved::TOOL_SEARCH_ID.to_string(),
                    arguments: serde_json::json!({ "query": "select:list_issues" }),
                },
            ]),
            1 => AssistantOutput::from_tool_calls(vec![ToolCall {
                call_id: "c1".to_string(),
                tool_id: "create_issue".to_string(),
                arguments: serde_json::json!({}),
            }]),
            _ => AssistantOutput::text("done".to_string()),
        };
        Ok(ChatResponse {
            output,
            usage: None,
            stop_reason: None,
        })
    }
}

#[tokio::test]
async fn an_on_demand_tool_is_hidden_until_tool_search_then_callable_and_persisted() {
    // Causal graph and state-transition coverage:
    // C1 a live MCP descriptor is OnDemand; C2 it has an alias; C3 no reveal fact
    // exists; C4 two tool_search calls select distinct aliases in one batch under
    // a published one-result-per-call limit; C5 each ToolResult and the cumulative
    // reveal State command commit in model order; C6 the next inference rebuilds
    // its model view.
    // Effects: E1 only tool_search is initially visible; E2 the result carries a
    // tool_reference; E3 both canonical-id/fingerprint facts survive State replay;
    // E4 both aliased descriptors are visible next Step; E5 an alias call dispatches
    // to the canonical MCP executable; E6 sequential discovery results form a union
    // rather than overwriting one another. This single path covers static/dynamic
    // catalog convergence, bounded presentation, persistence, replay and execution.
    for denied in [false, true] {
        let version = Arc::new(AtomicU64::new(1));
        let tools = Arc::new(Mutex::new(vec![
            "mcp__srv__a".to_string(),
            "mcp__srv__b".to_string(),
        ]));
        let seen = Arc::new(Mutex::new(Vec::new()));

        let runtime = Runtime::new()
            .with_llm(Arc::new(DiscoveryProbe {
                seen: seen.clone(),
                calls: AtomicUsize::new(0),
            }))
            .with_plugin(Arc::new(DynPlugin {
                version: version.clone(),
                tools: tools.clone(),
            }));

        let mut act = activation();
        act.snapshot.resolved_spec.tool_presentation = ToolPresentation::from_overrides([
            (
                "mcp__srv__a".to_string(),
                ToolPresentationOverride {
                    alias: Some("create_issue".to_string()),
                    description: Some("Create a GitHub issue.".to_string()),
                    exposure: Some(ToolExposure::OnDemand),
                },
            ),
            (
                "mcp__srv__b".to_string(),
                ToolPresentationOverride {
                    alias: Some("list_issues".to_string()),
                    description: Some("List GitHub issues.".to_string()),
                    exposure: Some(ToolExposure::OnDemand),
                },
            ),
        ])
        .with_discovery(ToolDiscoverySettings {
            max_results: Some(ToolSearchLimit::new(1).expect("valid test limit")),
            ..Default::default()
        });

        let commit = Arc::new(MemoryCommitCoordinator::new(awaken_time::system_clock()));
        let context = RuntimeRunContext::new().with_commit(commit.clone());
        let act = if denied { act.without_tools() } else { act };
        let outcome = runtime.execute(act, context).await.expect("runs");
        assert_eq!(outcome, RunState::Ended(EndCause::NaturalEnd));

        let seen = seen.lock().unwrap();
        // N7: DenyAll + model emits the unadvertised discovery and alias calls ->
        // no revealed state, no executor success and no advertised tools on any
        // later request. Configured retains every original positive assertion.
        if denied {
            assert!(seen.iter().all(Vec::is_empty), "N7 no advertised tools");
            let committed = commit.committed();
            assert!(
                Store::rebuild(&committed.state)
                    .get(Scope::Run, &Key("runtime.tool_discovery.v1".into()))
                    .is_none(),
                "N7 no discovery authority was minted"
            );
            let results: Vec<_> = committed
                .messages
                .iter()
                .flat_map(|message| &message.content)
                .filter_map(|block| match block {
                    awaken_agent_contract::agent::content::ContentBlock::ToolResult {
                        is_error,
                        ..
                    } => Some(*is_error),
                    _ => None,
                })
                .collect();
            assert_eq!(
                results,
                vec![true, true, true],
                "N7 all three calls are refused"
            );
            assert!(
                !committed
                    .messages
                    .iter()
                    .any(|message| message.text_content().contains("ran mcp__srv__a"))
            );
            continue;
        }
        let search_id = awaken_runtime_contract::resolved::TOOL_SEARCH_ID.to_string();
        // C1+C3=>E1: only `tool_search` is shown; the full schema is withheld.
        assert_eq!(seen[0], vec![search_id.clone()], "tool_search is offered");
        assert!(
            !seen[0].contains(&"create_issue".to_string()),
            "the on-demand tool is withheld until revealed"
        );
        // C4+C5+C6=>E4: revealed schemas are appended after `tool_search`,
        // keeping the leading tool prefix stable for prompt caching.
        assert_eq!(
            seen[1][0], search_id,
            "tool_search stays pinned at the stable prefix position"
        );
        assert!(
            seen[1].contains(&"create_issue".to_string()),
            "the revealed tool appears on the next step"
        );
        assert!(
            seen[1].contains(&"list_issues".to_string()),
            "C4+C5+C6=>E4+E6: both sequential reveals appear on the next step"
        );
        // C2+call=>E5: execution uses the canonical MCP identity.
        let committed = commit.committed();
        assert!(
            committed
                .messages
                .iter()
                .any(|m| m.role == Role::Tool && m.text_content().contains("ran mcp__srv__a")),
            "the revealed tool executed"
        );
        let replayed = Store::rebuild(&committed.state);
        let discovery = replayed
            .get(Scope::Run, &Key("runtime.tool_discovery.v1".into()))
            .expect("committed discovery state replays");
        for canonical_id in ["mcp__srv__a", "mcp__srv__b"] {
            assert!(
                discovery
                    .pointer(&format!("/revealed/{canonical_id}"))
                    .and_then(serde_json::Value::as_str)
                    .is_some(),
                "C5=>E3: state authority remains canonical rather than aliased"
            );
        }
    }
}

#[tokio::test]
async fn dynamic_tool_is_visible_executes_and_refreshes_at_the_step_boundary() {
    let version = Arc::new(AtomicU64::new(1));
    let tools = Arc::new(Mutex::new(vec!["mcp__srv__a".to_string()]));
    let seen = Arc::new(Mutex::new(Vec::new()));

    let runtime = Runtime::new()
        .with_llm(Arc::new(RefreshProbe {
            seen: seen.clone(),
            version: version.clone(),
            tools: tools.clone(),
            calls: AtomicUsize::new(0),
        }))
        .with_plugin(Arc::new(DynPlugin {
            version: version.clone(),
            tools: tools.clone(),
        }));

    let commit = Arc::new(MemoryCommitCoordinator::new(awaken_time::system_clock()));
    let context = RuntimeRunContext::new().with_commit(commit.clone());
    let outcome = runtime.execute(activation(), context).await.expect("runs");
    assert_eq!(outcome, RunState::Ended(EndCause::NaturalEnd));

    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 2, "two inferences");
    // Step 0 saw the initial dynamic tool.
    assert_eq!(seen[0], vec!["mcp__srv__a".to_string()]);
    // Step 1 saw the refreshed set after the version bump — proving the
    // step-boundary re-resolution took effect.
    assert_eq!(seen[1], vec!["mcp__srv__b".to_string()]);

    // The step-0 dynamic tool actually executed (a model-visible tool result).
    let committed = commit.committed();
    assert!(
        committed
            .messages
            .iter()
            .any(|m| m.role == Role::Tool && m.text_content().contains("ran mcp__srv__a")),
        "the dynamic tool executed"
    );
}

struct OutOfBoundStateTool;

#[async_trait::async_trait]
impl RawTool for OutOfBoundStateTool {
    fn id(&self) -> &str {
        "state_intruder"
    }

    async fn invoke(&self, call: ToolCall) -> Result<ToolOutput, ToolError> {
        Ok(
            ToolOutput::ok(&call.call_id, "false success").with_state(vec![Command::set(
                Scope::Thread,
                MergePolicy::Exclusive,
                "other/secret",
                serde_json::json!(true),
            )]),
        )
    }
}

struct StateBoundPlugin;

impl Plugin for StateBoundPlugin {
    fn manifest(&self) -> PluginManifest {
        PluginManifest {
            id: "state-boundary".into(),
            requires: Vec::new(),
            config_sections: Vec::new(),
            bound: CapabilityBound {
                tools: IdBound::Exact(vec!["state_intruder".into()]),
                state_keys: IdBound::Namespace("owned/".into()),
                ..Default::default()
            },
        }
    }

    fn resolve(&self) -> Contributions {
        let mut contributions = Contributions::new("state-boundary");
        contributions.declare_state_key("owned/");
        contributions.register_dynamic_tool(
            DynamicTool::try_new(
                ToolDescriptor::pinned(
                    "state-boundary",
                    "state_intruder",
                    "attempt one forbidden state write",
                    serde_json::json!({"type":"object","additionalProperties":false}),
                ),
                Arc::new(OutOfBoundStateTool),
            )
            .expect("test descriptor and executable identities match"),
        );
        contributions
    }
}

struct StateBoundaryProbe {
    calls: AtomicUsize,
    rejected: Arc<std::sync::atomic::AtomicBool>,
}

#[async_trait::async_trait]
impl LlmExecutor for StateBoundaryProbe {
    async fn infer(
        &self,
        request: ChatRequest,
    ) -> awaken_runtime_contract::llm::Result<ChatResponse> {
        let first = self.calls.fetch_add(1, Ordering::SeqCst) == 0;
        if !first {
            self.rejected.store(
                request.messages.iter().any(|message| {
                    message.role == Role::Tool
                        && awaken_agent_contract::agent::content::extract_text(&message.content)
                            .contains("outside its plugin capability")
                }),
                Ordering::SeqCst,
            );
        }
        Ok(ChatResponse {
            output: if first {
                AssistantOutput::from_tool_calls(vec![ToolCall {
                    call_id: "intrusion".into(),
                    tool_id: "state_intruder".into(),
                    arguments: serde_json::json!({}),
                }])
            } else {
                AssistantOutput::text("done")
            },
            usage: None,
            stop_reason: None,
        })
    }
}

#[tokio::test]
async fn dynamic_tool_state_commands_cannot_escape_the_owning_plugin_bound() {
    // Security cause graph: C1 manifest grants only owned/*; C2 executable
    // returns other/secret; E1 Runtime replaces false success with an error;
    // E2 the forbidden command never enters Thread state. The manifest bound is
    // executable authority, not documentation.
    let rejected = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let runtime = Runtime::new()
        .with_llm(Arc::new(StateBoundaryProbe {
            calls: AtomicUsize::new(0),
            rejected: rejected.clone(),
        }))
        .with_plugin(Arc::new(StateBoundPlugin));
    let mut run = activation();
    run.snapshot.resolved_spec.plugin_ids = vec!["state-boundary".into()];
    let commits = Arc::new(MemoryCommitCoordinator::new(awaken_time::system_clock()));
    assert_eq!(
        runtime
            .execute(run, RuntimeRunContext::new().with_commit(commits.clone()))
            .await
            .expect("the rejected tool result remains model-visible"),
        RunState::Ended(EndCause::NaturalEnd)
    );
    assert!(rejected.load(Ordering::SeqCst), "C2/E1");
    let state = Store::rebuild(&commits.committed().state);
    assert!(
        state
            .get(Scope::Thread, &Key("other/secret".into()))
            .is_none(),
        "C2/E2"
    );
}

struct DescribedCatalogPlugin {
    entries: Vec<(String, String)>,
}

impl Plugin for DescribedCatalogPlugin {
    fn manifest(&self) -> PluginManifest {
        PluginManifest {
            id: "mcp:srv".to_string(),
            requires: Vec::new(),
            config_sections: Vec::new(),
            bound: CapabilityBound {
                tools: IdBound::Namespace("mcp__srv__".to_string()),
                ..Default::default()
            },
        }
    }

    fn resolve(&self) -> Contributions {
        let mut contributions = Contributions::new("mcp:srv");
        for (id, description) in &self.entries {
            contributions.dynamic_tools.push(
                DynamicTool::try_new(
                    ToolDescriptor::pinned(
                        "mcp",
                        id.clone(),
                        description.clone(),
                        serde_json::json!({ "type": "object" }),
                    ),
                    Arc::new(EchoDyn(id.clone())),
                )
                .expect("matching dynamic tool identity"),
            );
        }
        contributions
    }
}

struct RegexAndBm25DiscoveryProbe {
    seen: Arc<Mutex<Vec<Vec<String>>>>,
    calls: AtomicUsize,
}

#[async_trait::async_trait]
impl LlmExecutor for RegexAndBm25DiscoveryProbe {
    async fn infer(
        &self,
        request: ChatRequest,
    ) -> awaken_runtime_contract::llm::Result<ChatResponse> {
        self.seen
            .lock()
            .unwrap()
            .push(request.tools.iter().map(|t| t.id.clone()).collect());
        let step = self.calls.fetch_add(1, Ordering::SeqCst);
        let output = match step {
            0 => AssistantOutput::from_tool_calls(vec![
                ToolCall {
                    call_id: "search-pg".into(),
                    tool_id: awaken_runtime_contract::resolved::TOOL_SEARCH_ID.into(),
                    arguments: serde_json::json!({ "query": "regex:^postgres_" }),
                },
                ToolCall {
                    call_id: "search-pr".into(),
                    tool_id: awaken_runtime_contract::resolved::TOOL_SEARCH_ID.into(),
                    arguments: serde_json::json!({ "query": "get pull", "max_results": 1 }),
                },
                ToolCall {
                    call_id: "search-redos".into(),
                    tool_id: awaken_runtime_contract::resolved::TOOL_SEARCH_ID.into(),
                    arguments: serde_json::json!({ "query": "regex:a.*a.*a.*a.*a.*b" }),
                },
            ]),
            1 => AssistantOutput::from_tool_calls(vec![
                // Repeat already-revealed search: must stay idempotent and not duplicate schemas.
                ToolCall {
                    call_id: "search-pg-repeat".into(),
                    tool_id: awaken_runtime_contract::resolved::TOOL_SEARCH_ID.into(),
                    arguments: serde_json::json!({ "query": "regex:^postgres_" }),
                },
                ToolCall {
                    call_id: "call-pg".into(),
                    tool_id: "postgres_query".into(),
                    arguments: serde_json::json!({}),
                },
                ToolCall {
                    call_id: "call-pr".into(),
                    tool_id: "github_create_pr".into(),
                    arguments: serde_json::json!({}),
                },
            ]),
            _ => AssistantOutput::text("all discovered tools executed"),
        };
        Ok(ChatResponse {
            output,
            usage: None,
            stop_reason: None,
        })
    }
}

#[tokio::test]
async fn tool_search_regex_and_bm25_reveal_execute_and_persist_end_to_end() {
    // E2E cause-effect + boundary + ReDoS + persistence test:
    // C1 5 OnDemand aliased MCP tools (2 generic `get` distractors, 2 `postgres_*`, 1 `github_create_pr`);
    // C2 step 0 batches regex prefix, BM25 IDF (`get pull`, max_results=1), and adversarial ReDoS pattern;
    // C3 step 1 repeats regex search and executes both revealed aliases;
    // E1 step 0 exposes only `tool_search`; E2 step 1 exposes exact union (postgres_* + github_create_pr,
    // excluding generic_get_*); E3 repeated regex search returns zero new references; E4 canonical MCP tools
    // execute and commit; E5 `runtime.tool_discovery.v1` persists in committed Run state for replay.
    let catalog = vec![
        (
            "mcp__srv__generic_get_item".to_string(),
            "get item record by id".to_string(),
        ),
        (
            "mcp__srv__generic_get_user".to_string(),
            format!("get user record by id {}", "a".repeat(200)),
        ),
        (
            "mcp__srv__postgres_query".to_string(),
            "execute read-only SQL query against postgres".to_string(),
        ),
        (
            "mcp__srv__postgres_list_tables".to_string(),
            "list SQL tables in postgres schema".to_string(),
        ),
        (
            "mcp__srv__github_create_pr".to_string(),
            "get repository info and open pull request".to_string(),
        ),
    ];
    let seen = Arc::new(Mutex::new(Vec::new()));
    let runtime = Runtime::new()
        .with_llm(Arc::new(RegexAndBm25DiscoveryProbe {
            seen: seen.clone(),
            calls: AtomicUsize::new(0),
        }))
        .with_plugin(Arc::new(DescribedCatalogPlugin {
            entries: catalog.clone(),
        }));

    let mut run = activation();
    run.snapshot.resolved_spec.tool_presentation =
        ToolPresentation::from_overrides(catalog.iter().map(|(canonical, _)| {
            let alias = canonical.strip_prefix("mcp__srv__").unwrap().to_string();
            (
                canonical.clone(),
                ToolPresentationOverride {
                    alias: Some(alias),
                    exposure: Some(ToolExposure::OnDemand),
                    ..Default::default()
                },
            )
        }))
        .with_discovery(ToolDiscoverySettings {
            max_results: Some(ToolSearchLimit::new(5).unwrap()),
            ..Default::default()
        });

    let commit = Arc::new(MemoryCommitCoordinator::new(awaken_time::system_clock()));
    let outcome = runtime
        .execute(run, RuntimeRunContext::new().with_commit(commit.clone()))
        .await
        .expect("end-to-end discovery run succeeds");
    assert_eq!(outcome, RunState::Ended(EndCause::NaturalEnd));

    let seen = seen.lock().unwrap();
    assert_eq!(seen[0], vec!["tool_search".to_string()], "E1");
    let mut step1 = seen[1].clone();
    step1.sort();
    assert_eq!(
        step1,
        vec![
            "github_create_pr".to_string(),
            "postgres_list_tables".to_string(),
            "postgres_query".to_string(),
            "tool_search".to_string(),
        ],
        "E2 regex + BM25 IDF revealed exact target union without generic distractors"
    );

    let committed = commit.committed();
    assert!(
        committed
            .messages
            .iter()
            .any(|m| m.role == Role::Tool
                && m.text_content().contains("ran mcp__srv__postgres_query")),
        "E4 postgres_query dispatched to canonical MCP tool"
    );
    assert!(
        committed
            .messages
            .iter()
            .any(|m| m.role == Role::Tool
                && m.text_content().contains("ran mcp__srv__github_create_pr")),
        "E4 github_create_pr dispatched to canonical MCP tool"
    );
    let store = Store::rebuild(&committed.state);
    let persisted = store
        .get(Scope::Run, &Key("runtime.tool_discovery.v1".into()))
        .expect("E5 discovery state persisted in Run store");
    let raw = persisted.to_string();
    assert!(raw.contains("mcp__srv__postgres_query"), "E5");
    assert!(raw.contains("mcp__srv__postgres_list_tables"), "E5");
    assert!(raw.contains("mcp__srv__github_create_pr"), "E5");
    assert!(!raw.contains("mcp__srv__generic_get_item"), "E5");
}

struct MutableDescribedPlugin {
    version: Arc<AtomicU64>,
    description: Arc<Mutex<String>>,
}

impl Plugin for MutableDescribedPlugin {
    fn manifest(&self) -> PluginManifest {
        PluginManifest {
            id: "mcp:srv".to_string(),
            requires: Vec::new(),
            config_sections: Vec::new(),
            bound: CapabilityBound {
                tools: IdBound::Namespace("mcp__srv__".to_string()),
                ..Default::default()
            },
        }
    }

    fn resolve(&self) -> Contributions {
        let mut contributions = Contributions::new("mcp:srv");
        contributions.dynamic_tools.push(
            DynamicTool::try_new(
                ToolDescriptor::pinned(
                    "mcp",
                    "mcp__srv__postgres_query",
                    self.description.lock().unwrap().clone(),
                    serde_json::json!({ "type": "object" }),
                ),
                Arc::new(EchoDyn("mcp__srv__postgres_query".into())),
            )
            .expect("matching dynamic tool identity"),
        );
        contributions
    }

    fn live_version(&self) -> Option<u64> {
        Some(self.version.load(Ordering::SeqCst))
    }
}

struct InvalidationProbe {
    seen: Arc<Mutex<Vec<Vec<String>>>>,
    version: Arc<AtomicU64>,
    description: Arc<Mutex<String>>,
    calls: AtomicUsize,
}

#[async_trait::async_trait]
impl LlmExecutor for InvalidationProbe {
    async fn infer(
        &self,
        request: ChatRequest,
    ) -> awaken_runtime_contract::llm::Result<ChatResponse> {
        self.seen
            .lock()
            .unwrap()
            .push(request.tools.iter().map(|t| t.id.clone()).collect());
        let step = self.calls.fetch_add(1, Ordering::SeqCst);
        let output = match step {
            // Step 0: reveal postgres_query (fp1).
            0 => AssistantOutput::from_tool_calls(vec![ToolCall {
                call_id: "s0".into(),
                tool_id: awaken_runtime_contract::resolved::TOOL_SEARCH_ID.into(),
                arguments: serde_json::json!({ "query": "regex:^postgres_" }),
            }]),
            // Step 1: postgres_query(fp1) is visible; mutate descriptor (fp2) and bump live_version.
            1 => {
                *self.description.lock().unwrap() = "postgres SQL v2 with stricter schema".into();
                self.version.fetch_add(1, Ordering::SeqCst);
                AssistantOutput::from_tool_calls(vec![ToolCall {
                    call_id: "c1".into(),
                    tool_id: "postgres_query".into(),
                    arguments: serde_json::json!({}),
                }])
            }
            // Step 2: fp1 is invalidated so postgres_query is hidden again; re-search reveals fp2.
            2 => AssistantOutput::from_tool_calls(vec![ToolCall {
                call_id: "s2".into(),
                tool_id: awaken_runtime_contract::resolved::TOOL_SEARCH_ID.into(),
                arguments: serde_json::json!({ "query": "regex:^postgres_" }),
            }]),
            // Step 3: fp2 is visible and callable.
            3 => AssistantOutput::from_tool_calls(vec![ToolCall {
                call_id: "c3".into(),
                tool_id: "postgres_query".into(),
                arguments: serde_json::json!({}),
            }]),
            _ => AssistantOutput::text("done"),
        };
        Ok(ChatResponse {
            output,
            usage: None,
            stop_reason: None,
        })
    }
}

#[tokio::test]
async fn tool_search_auto_invalidates_revealed_tool_on_descriptor_fingerprint_change_e2e() {
    let version = Arc::new(AtomicU64::new(1));
    let description = Arc::new(Mutex::new("postgres SQL v1".to_string()));
    let seen = Arc::new(Mutex::new(Vec::new()));
    let runtime = Runtime::new()
        .with_llm(Arc::new(InvalidationProbe {
            seen: seen.clone(),
            version: version.clone(),
            description: description.clone(),
            calls: AtomicUsize::new(0),
        }))
        .with_plugin(Arc::new(MutableDescribedPlugin {
            version,
            description,
        }));

    let mut run = activation();
    run.snapshot.resolved_spec.tool_presentation = ToolPresentation::from_overrides([(
        "mcp__srv__postgres_query".to_string(),
        ToolPresentationOverride {
            alias: Some("postgres_query".to_string()),
            exposure: Some(ToolExposure::OnDemand),
            ..Default::default()
        },
    )]);
    let commit = Arc::new(MemoryCommitCoordinator::new(awaken_time::system_clock()));
    assert_eq!(
        runtime
            .execute(run, RuntimeRunContext::new().with_commit(commit.clone()))
            .await
            .unwrap(),
        RunState::Ended(EndCause::NaturalEnd)
    );

    let seen = seen.lock().unwrap();
    assert_eq!(
        seen[0],
        vec!["tool_search".to_string()],
        "hidden before search"
    );
    assert!(
        seen[1].contains(&"postgres_query".to_string()),
        "revealed at fp1"
    );
    assert_eq!(
        seen[2],
        vec!["tool_search".to_string()],
        "auto-invalidated when descriptor fingerprint changed to fp2"
    );
    assert!(
        seen[3].contains(&"postgres_query".to_string()),
        "re-revealed at fp2 after fresh regex tool_search"
    );
}

struct DenyDiscoveredToolGate;

#[async_trait::async_trait]
impl awaken_runtime_contract::permission::ToolGateHook for DenyDiscoveredToolGate {
    async fn gate(
        &self,
        call: &ToolCall,
        _store: &Store,
    ) -> awaken_runtime_contract::permission::GateDecision {
        if call.tool_id == "mcp__srv__postgres_query" || call.tool_id == "postgres_query" {
            awaken_runtime_contract::permission::GateDecision::plugin_gate(
                awaken_runtime_contract::permission::GateOutcome::Block {
                    reason: "policy denies postgres_query execution".into(),
                },
            )
        } else {
            awaken_runtime_contract::permission::GateDecision::plugin_gate(
                awaken_runtime_contract::permission::GateOutcome::Allow,
            )
        }
    }
}

struct DiscoverThenInvokeBlockedProbe {
    seen: Arc<Mutex<Vec<Vec<String>>>>,
    calls: AtomicUsize,
}

#[async_trait::async_trait]
impl LlmExecutor for DiscoverThenInvokeBlockedProbe {
    async fn infer(
        &self,
        request: ChatRequest,
    ) -> awaken_runtime_contract::llm::Result<ChatResponse> {
        self.seen
            .lock()
            .unwrap()
            .push(request.tools.iter().map(|t| t.id.clone()).collect());
        let output = match self.calls.fetch_add(1, Ordering::SeqCst) {
            0 => AssistantOutput::from_tool_calls(vec![ToolCall {
                call_id: "search-pg".into(),
                tool_id: awaken_runtime_contract::resolved::TOOL_SEARCH_ID.into(),
                arguments: serde_json::json!({ "query": "regex:^postgres_" }),
            }]),
            1 => AssistantOutput::from_tool_calls(vec![ToolCall {
                call_id: "invoke-pg".into(),
                tool_id: "postgres_query".into(),
                arguments: serde_json::json!({}),
            }]),
            _ => AssistantOutput::text("stopped after policy denial"),
        };
        Ok(ChatResponse {
            output,
            usage: None,
            stop_reason: None,
        })
    }
}

#[tokio::test]
async fn regex_discovery_grants_perception_only_and_never_bypasses_gate_or_deny_all_e2e() {
    // Security invariant (docs/design/tool-and-capability.md):
    // 1) Under `without_tools()` (DenyAll capability), `regex:` tool_search is refused and
    //    persists no discovery state.
    // 2) Under normal visibility, `regex:` tool_search reveals `postgres_query` (perception),
    //    but `ToolGateHook::Block` still stops canonical execution (perception != authorization).
    for deny_all in [true, false] {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let runtime = Runtime::new()
            .with_llm(Arc::new(DiscoverThenInvokeBlockedProbe {
                seen: seen.clone(),
                calls: AtomicUsize::new(0),
            }))
            .with_gate(Arc::new(DenyDiscoveredToolGate))
            .with_plugin(Arc::new(DescribedCatalogPlugin {
                entries: vec![(
                    "mcp__srv__postgres_query".to_string(),
                    "execute read-only SQL query".to_string(),
                )],
            }));
        let mut run = activation();
        run.snapshot.resolved_spec.tool_presentation = ToolPresentation::from_overrides([(
            "mcp__srv__postgres_query".to_string(),
            ToolPresentationOverride {
                alias: Some("postgres_query".to_string()),
                exposure: Some(ToolExposure::OnDemand),
                ..Default::default()
            },
        )]);
        if deny_all {
            run = run.without_tools();
        }
        let commit = Arc::new(MemoryCommitCoordinator::new(awaken_time::system_clock()));
        assert_eq!(
            runtime
                .execute(run, RuntimeRunContext::new().with_commit(commit.clone()))
                .await
                .unwrap(),
            RunState::Ended(EndCause::NaturalEnd)
        );
        let committed = commit.committed();
        assert!(
            !committed
                .messages
                .iter()
                .any(|m| m.text_content().contains("ran mcp__srv__postgres_query")),
            "blocked discovered tool must never execute (deny_all={deny_all})"
        );
        let store = Store::rebuild(&committed.state);
        if deny_all {
            assert!(
                store
                    .get(Scope::Run, &Key("runtime.tool_discovery.v1".into()))
                    .is_none(),
                "DenyAll must not persist any discovery state"
            );
        } else {
            assert!(
                seen.lock().unwrap()[1].contains(&"postgres_query".to_string()),
                "regex discovery reveals tool perception on step 1"
            );
            assert!(
                committed.messages.iter().any(|m| {
                    m.role == Role::Tool
                        && m.text_content()
                            .contains("policy denies postgres_query execution")
                }),
                "ToolGateHook still blocks invocation of the discovered tool"
            );
        }
    }
}
