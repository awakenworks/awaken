//! Adversarial LLM tool-dispatch, unprefixed MCP self-correction, and
//! cross-framework agent loop regression tests (Issue #327 + LangGraph /
//! Claude Code / PydanticAI / Google ADK / OpenAI Agents SDK / Mastra failure classes).

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use awaken_agent_contract::agent::awaiting::PermissionDecision;
use awaken_agent_contract::agent::content::ContentBlock;
use awaken_agent_contract::agent::message::{Id as MessageId, Message, Role};
use awaken_agent_contract::agent::run::{EndCause, Id as RunId, RunState};
use awaken_agent_contract::agent::state::Store;
use awaken_agent_contract::agent::thread::Id as ThreadId;
use awaken_agent_contract::thread::read::committed_thread_view::CommittedThreadView;
use awaken_runtime::Runtime;
use awaken_runtime_contract::activation::RunActivation;
use awaken_runtime_contract::execution::RunExecutor;
use awaken_runtime_contract::llm::{
    AssistantOutput, ChatRequest, ChatResponse, LlmExecutor, Result as LlmResult,
};
use awaken_runtime_contract::permission::{GateDecision, GateOutcome, ToolGateHook};
use awaken_runtime_contract::resolved::{ContextPolicy, ModelBinding, ToolDescriptor};
use awaken_runtime_contract::resume::{ResumeCommand, ResumeResult};
use awaken_runtime_contract::runtime_context::RuntimeRunContext;
use awaken_runtime_contract::snapshot::ExecutableAgentSnapshot;
use awaken_store_inmem::MemoryCommitCoordinator;
use awaken_tool_contract::tool::{RawTool, ToolCall, ToolConcurrency, ToolError, ToolOutput};

const MCP_SEARCH_ID: &str = "mcp__data-2dops__catalog-2esearch_assets";
const MCP_SERVER_A_SEARCH: &str = "mcp__data-2dops__search_assets";
const MCP_SERVER_B_SEARCH: &str = "mcp__analytics__search_assets";

fn model_binding() -> ModelBinding {
    ModelBinding::parse("test", "open-weights-qwen", "native").expect("valid model binding")
}

fn descriptor(id: &str) -> ToolDescriptor {
    ToolDescriptor::pinned(
        "",
        id,
        format!("tool {id}"),
        serde_json::json!({ "type": "object" }),
    )
}

fn activation(run_id: &str, thread_id: &str, descriptors: Vec<ToolDescriptor>) -> RunActivation {
    activation_with_max_steps(run_id, thread_id, descriptors, 8)
}

fn activation_with_max_steps(
    run_id: &str,
    thread_id: &str,
    descriptors: Vec<ToolDescriptor>,
    max_steps: usize,
) -> RunActivation {
    let mut builder = ExecutableAgentSnapshot::builder("adversarial-agent")
        .model(model_binding())
        .max_steps(max_steps);
    for desc in descriptors {
        builder = builder.tool(desc);
    }
    RunActivation::new(
        RunId(run_id.into()),
        ThreadId(thread_id.into()),
        builder.build(),
        vec![Message::text(
            MessageId("u1".into()),
            Role::User,
            "run task",
        )],
    )
}

/// Asserts the strict provider-history invariant across every committed
/// transcript: every `ToolUse(call_id)` in an assistant turn has an exact 1:1
/// matching `ToolResult(call_id)` (zero orphaned `tool_use` or `tool_result`
/// blocks, and zero duplicate `tool_use_id` replies).
fn assert_exact_tool_use_result_pairing(messages: &[Message]) {
    let mut tool_uses: Vec<String> = Vec::new();
    let mut tool_results: Vec<String> = Vec::new();
    for message in messages {
        for block in &message.content {
            match block {
                ContentBlock::ToolUse { id, .. } => tool_uses.push(id.clone()),
                ContentBlock::ToolResult { tool_use_id, .. } => {
                    tool_results.push(tool_use_id.clone());
                }
                _ => {}
            }
        }
    }
    let use_set: BTreeSet<&str> = tool_uses.iter().map(String::as_str).collect();
    let result_set: BTreeSet<&str> = tool_results.iter().map(String::as_str).collect();
    assert_eq!(
        tool_uses.len(),
        use_set.len(),
        "duplicate tool_use ids in transcript: {tool_uses:?}"
    );
    assert_eq!(
        tool_results.len(),
        result_set.len(),
        "duplicate tool_result ids in transcript: {tool_results:?}"
    );
    assert_eq!(
        use_set, result_set,
        "orphaned tool_use or tool_result detected: uses={tool_uses:?}, results={tool_results:?}"
    );
}

struct StubTool {
    id: String,
    parallel: bool,
    require_query_field: bool,
    hits: Arc<AtomicUsize>,
}

#[async_trait]
impl RawTool for StubTool {
    fn id(&self) -> &str {
        &self.id
    }

    fn concurrency(&self, _arguments: &serde_json::Value) -> ToolConcurrency {
        if self.parallel {
            ToolConcurrency::Parallel
        } else {
            ToolConcurrency::Serial
        }
    }

    async fn invoke(&self, call: ToolCall) -> Result<ToolOutput, ToolError> {
        self.hits.fetch_add(1, Ordering::SeqCst);
        if self.require_query_field {
            let query = call
                .arguments
                .as_object()
                .and_then(|obj| obj.get("query"))
                .and_then(serde_json::Value::as_str)
                .ok_or_else(|| ToolError::InvalidArguments("missing string `query`".into()))?;
            return Ok(ToolOutput::ok(&call.call_id, format!("found:{query}")));
        }
        Ok(ToolOutput::ok(&call.call_id, format!("ok:{}", self.id)))
    }
}

/// Mirrors Managed Agents' default fail-closed permission policy: explicitly
/// allow listed tools, ask for listed tools, and default EVERY unmatched name
/// to `RequireConfirmation` (`Ask`).
struct DefaultAskPolicyGate {
    allowed: BTreeSet<String>,
    asked: BTreeSet<String>,
    seen: Arc<std::sync::Mutex<Vec<String>>>,
}

#[async_trait]
impl ToolGateHook for DefaultAskPolicyGate {
    fn id(&self) -> &str {
        "default-ask-policy"
    }

    async fn gate(&self, call: &ToolCall, _state: &Store) -> GateDecision {
        self.seen.lock().unwrap().push(call.tool_id.clone());
        if self.allowed.contains(&call.tool_id) {
            GateDecision::plugin_gate(GateOutcome::Allow)
        } else if self.asked.contains(&call.tool_id) {
            GateDecision::plugin_gate(GateOutcome::RequireConfirmation {
                correlation_id: format!("ask-{}", call.call_id),
            })
        } else {
            GateDecision::plugin_gate(GateOutcome::RequireConfirmation {
                correlation_id: format!("default-ask-{}", call.call_id),
            })
        }
    }
}

struct ScriptedModel {
    steps: Vec<Vec<ToolCall>>,
    final_text: String,
    calls: AtomicUsize,
}

impl ScriptedModel {
    fn new(steps: Vec<Vec<ToolCall>>, final_text: &str) -> Self {
        Self {
            steps,
            final_text: final_text.into(),
            calls: AtomicUsize::new(0),
        }
    }
}

#[async_trait]
impl LlmExecutor for ScriptedModel {
    async fn infer(&self, _request: ChatRequest) -> LlmResult<ChatResponse> {
        let idx = self.calls.fetch_add(1, Ordering::SeqCst);
        let output = if let Some(tool_calls) = self.steps.get(idx) {
            AssistantOutput::from_tool_calls(tool_calls.clone())
        } else {
            AssistantOutput::text(self.final_text.clone())
        };
        Ok(ChatResponse {
            output,
            usage: Default::default(),
            stop_reason: None,
        })
    }
}

#[tokio::test]
async fn unprefixed_mcp_tool_never_deadlocks_in_ask_and_self_corrects_with_hint() {
    // Issue #327 Bug 1 (Plan A): open-weights model drops `mcp__data-2dops__`
    // prefix (emitting either encoded `catalog-2esearch_assets` or decoded
    // `catalog.search_assets`). Must NEVER enter the default-Ask permission
    // gate or pause in `requires_action`; instead returns an immediate
    // `unknown tool` error naming the exact canonical MCP tool so the model
    // self-corrects on the next turn.
    for dropped_name in ["catalog-2esearch_assets", "catalog.search_assets"] {
        let hits = Arc::new(AtomicUsize::new(0));
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let model = Arc::new(ScriptedModel::new(
            vec![
                vec![ToolCall {
                    call_id: "c1".into(),
                    tool_id: dropped_name.into(),
                    arguments: serde_json::json!({ "query": "sample_table" }),
                }],
                vec![ToolCall {
                    call_id: "c2".into(),
                    tool_id: MCP_SEARCH_ID.into(),
                    arguments: serde_json::json!({ "query": "sample_table" }),
                }],
            ],
            "recovered and completed",
        ));
        let runtime = Runtime::new()
            .with_llm(model)
            .with_tool(Arc::new(StubTool {
                id: MCP_SEARCH_ID.into(),
                parallel: false,
                require_query_field: true,
                hits: hits.clone(),
            }))
            .with_gate(Arc::new(DefaultAskPolicyGate {
                allowed: BTreeSet::from([MCP_SEARCH_ID.into()]),
                asked: BTreeSet::new(),
                seen: seen.clone(),
            }));

        let commit = Arc::new(MemoryCommitCoordinator::new(awaken_time::system_clock()));
        let outcome = runtime
            .execute(
                activation(
                    &format!("unprefixed-{dropped_name}"),
                    "thread-unprefixed",
                    vec![descriptor(MCP_SEARCH_ID)],
                ),
                RuntimeRunContext::new().with_commit(commit.clone()),
            )
            .await
            .expect("run must complete without requires_action deadlock");

        assert_eq!(
            outcome,
            RunState::Ended(EndCause::NaturalEnd),
            "{dropped_name}: must self-correct to NaturalEnd"
        );
        assert_eq!(
            hits.load(Ordering::SeqCst),
            1,
            "{dropped_name}: only the canonical step-2 call may execute"
        );
        assert_eq!(
            *seen.lock().unwrap(),
            vec![MCP_SEARCH_ID.to_string()],
            "{dropped_name}: unprefixed tool must never enter gate_decision"
        );
        let committed = commit.committed();
        assert_exact_tool_use_result_pairing(&committed.messages);
        let first_error = committed
            .messages
            .iter()
            .flat_map(|msg| &msg.content)
            .find_map(|block| match block {
                ContentBlock::ToolResult {
                    tool_use_id,
                    content,
                    is_error,
                } if tool_use_id == "c1" => Some((
                    *is_error,
                    awaken_agent_contract::agent::content::extract_text(content),
                )),
                _ => None,
            })
            .expect("step-1 tool_result for c1");
        assert!(
            first_error.0,
            "{dropped_name}: c1 result must be is_error=true"
        );
        assert!(
            first_error.1.contains("unknown tool") && first_error.1.contains(MCP_SEARCH_ID),
            "{dropped_name}: error must carry canonical closest-match hint: {}",
            first_error.1
        );
    }
}

#[tokio::test]
async fn ambiguous_unprefixed_mcp_tool_across_servers_never_guesses_or_asks() {
    // Two enabled MCP servers both expose `search_assets`. Bare `search_assets`
    // must NOT guess either server, must NOT execute either tool, and must NOT
    // pause in `Ask` — it lists both canonical candidates in `unknown tool`.
    let hits_a = Arc::new(AtomicUsize::new(0));
    let hits_b = Arc::new(AtomicUsize::new(0));
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let runtime = Runtime::new()
        .with_llm(Arc::new(ScriptedModel::new(
            vec![vec![ToolCall {
                call_id: "amb-1".into(),
                tool_id: "search_assets".into(),
                arguments: serde_json::json!({}),
            }]],
            "acknowledged ambiguity",
        )))
        .with_tool(Arc::new(StubTool {
            id: MCP_SERVER_A_SEARCH.into(),
            parallel: false,
            require_query_field: false,
            hits: hits_a.clone(),
        }))
        .with_tool(Arc::new(StubTool {
            id: MCP_SERVER_B_SEARCH.into(),
            parallel: false,
            require_query_field: false,
            hits: hits_b.clone(),
        }))
        .with_gate(Arc::new(DefaultAskPolicyGate {
            allowed: BTreeSet::from([MCP_SERVER_A_SEARCH.into(), MCP_SERVER_B_SEARCH.into()]),
            asked: BTreeSet::new(),
            seen: seen.clone(),
        }));

    let commit = Arc::new(MemoryCommitCoordinator::new(awaken_time::system_clock()));
    let outcome = runtime
        .execute(
            activation(
                "ambiguous-mcp",
                "thread-ambiguous",
                vec![
                    descriptor(MCP_SERVER_A_SEARCH),
                    descriptor(MCP_SERVER_B_SEARCH),
                ],
            ),
            RuntimeRunContext::new().with_commit(commit.clone()),
        )
        .await
        .expect("runs cleanly");

    assert_eq!(outcome, RunState::Ended(EndCause::NaturalEnd));
    assert_eq!(
        hits_a.load(Ordering::SeqCst),
        0,
        "must never guess server A"
    );
    assert_eq!(
        hits_b.load(Ordering::SeqCst),
        0,
        "must never guess server B"
    );
    assert!(seen.lock().unwrap().is_empty(), "must never enter gate");

    let committed = commit.committed();
    assert_exact_tool_use_result_pairing(&committed.messages);
    let text = committed
        .messages
        .iter()
        .find(|m| m.role == Role::Tool)
        .expect("tool result")
        .text_content();
    assert!(
        text.contains("unknown tool")
            && text.contains(MCP_SERVER_A_SEARCH)
            && text.contains(MCP_SERVER_B_SEARCH),
        "must report both candidates without guessing: {text}"
    );
}

#[tokio::test]
async fn parallel_wave_with_valid_and_unknown_tools_completes_without_ask_or_orphans() {
    // Concurrent wave path (`run_concurrent_tool_calls`): 2 valid parallel MCP
    // tools + 1 unprefixed/hallucinated tool in the same turn. Valid calls run,
    // unknown call returns `unknown tool` without entering `gate_decision`, and
    // 1:1 ToolUse/ToolResult pairing holds.
    let hits = Arc::new(AtomicUsize::new(0));
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let runtime = Runtime::new()
        .with_llm(Arc::new(ScriptedModel::new(
            vec![vec![
                ToolCall {
                    call_id: "p1".into(),
                    tool_id: MCP_SEARCH_ID.into(),
                    arguments: serde_json::json!({ "query": "alpha" }),
                },
                ToolCall {
                    call_id: "p2".into(),
                    tool_id: MCP_SEARCH_ID.into(),
                    arguments: serde_json::json!({ "query": "beta" }),
                },
                ToolCall {
                    call_id: "p3".into(),
                    tool_id: "catalog-2esearch_assets".into(),
                    arguments: serde_json::json!({ "query": "gamma" }),
                },
            ]],
            "wave complete",
        )))
        .with_tool(Arc::new(StubTool {
            id: MCP_SEARCH_ID.into(),
            parallel: true,
            require_query_field: true,
            hits: hits.clone(),
        }))
        .with_gate(Arc::new(DefaultAskPolicyGate {
            allowed: BTreeSet::from([MCP_SEARCH_ID.into()]),
            asked: BTreeSet::new(),
            seen: seen.clone(),
        }));

    let commit = Arc::new(MemoryCommitCoordinator::new(awaken_time::system_clock()));
    let outcome = runtime
        .execute(
            activation(
                "parallel-mixed-unknown",
                "thread-parallel-mixed",
                vec![descriptor(MCP_SEARCH_ID)],
            ),
            RuntimeRunContext::new().with_commit(commit.clone()),
        )
        .await
        .expect("parallel wave runs");

    assert_eq!(outcome, RunState::Ended(EndCause::NaturalEnd));
    assert_eq!(
        hits.load(Ordering::SeqCst),
        2,
        "both valid parallel calls run"
    );
    assert_eq!(
        *seen.lock().unwrap(),
        vec![MCP_SEARCH_ID.to_string(), MCP_SEARCH_ID.to_string()],
        "unknown call p3 must never enter gate_decision"
    );

    let committed = commit.committed();
    assert_exact_tool_use_result_pairing(&committed.messages);
    let results: BTreeMap<String, (bool, String)> = committed
        .messages
        .iter()
        .flat_map(|m| &m.content)
        .filter_map(|b| match b {
            ContentBlock::ToolResult {
                tool_use_id,
                content,
                is_error,
            } => Some((
                tool_use_id.clone(),
                (
                    *is_error,
                    awaken_agent_contract::agent::content::extract_text(content),
                ),
            )),
            _ => None,
        })
        .collect();
    assert_eq!(results["p1"], (false, "found:alpha".into()));
    assert_eq!(results["p2"], (false, "found:beta".into()));
    assert!(results["p3"].0, "p3 must preserve is_error=true");
    assert!(results["p3"].1.contains("unknown tool"));
    assert!(results["p3"].1.contains(MCP_SEARCH_ID));
}

#[tokio::test]
async fn adversarial_llm_tool_names_never_trigger_permission_deadlock_or_execution() {
    // Negative-space universal invariant across arbitrary uncontrollable LLM
    // tool-name strings: none of these unregistered names may EVER pause a run
    // in `RunState::Awaiting`, invoke `gate_decision`, or execute any tool.
    let long_name = "x".repeat(512);
    let adversarial_names = [
        "",
        " ",
        "\n\t",
        "mcp__",
        "mcp__data-2dops__",
        "mcp__data-2dops",
        "mcp__other__catalog-2esearch_assets",
        "MCP__data-2dops__catalog-2esearch_assets",
        "data-ops.catalog.search_assets",
        "functions.catalog-2esearch_assets",
        "catalog-2esearch_assets ",
        " catalog-2esearch_assets",
        "catalog_search_assets",
        "../etc/passwd",
        "bash; rm -rf /",
        "<tool_call>catalog</tool_call>",
        "工具名称",
        "null",
        "undefined",
        "__proto__",
        long_name.as_str(),
    ];

    for (idx, bad_name) in adversarial_names.iter().enumerate() {
        let hits = Arc::new(AtomicUsize::new(0));
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let runtime = Runtime::new()
            .with_llm(Arc::new(ScriptedModel::new(
                vec![vec![ToolCall {
                    call_id: format!("adv-{idx}"),
                    tool_id: (*bad_name).to_string(),
                    arguments: serde_json::json!({}),
                }]],
                "handled",
            )))
            .with_tool(Arc::new(StubTool {
                id: MCP_SEARCH_ID.into(),
                parallel: false,
                require_query_field: false,
                hits: hits.clone(),
            }))
            .with_gate(Arc::new(DefaultAskPolicyGate {
                allowed: BTreeSet::from([MCP_SEARCH_ID.into()]),
                asked: BTreeSet::new(),
                seen: seen.clone(),
            }));

        let commit = Arc::new(MemoryCommitCoordinator::new(awaken_time::system_clock()));
        let outcome = runtime
            .execute(
                activation(
                    &format!("adv-run-{idx}"),
                    &format!("adv-thread-{idx}"),
                    vec![descriptor(MCP_SEARCH_ID)],
                ),
                RuntimeRunContext::new().with_commit(commit.clone()),
            )
            .await
            .expect("adversarial name must not fail runtime");

        assert_eq!(
            outcome,
            RunState::Ended(EndCause::NaturalEnd),
            "adversarial tool name {bad_name:?} must never pause in Awaiting"
        );
        assert_eq!(
            hits.load(Ordering::SeqCst),
            0,
            "no execution for {bad_name:?}"
        );
        assert!(
            seen.lock().unwrap().is_empty(),
            "gate must never be called for {bad_name:?}"
        );
        assert_exact_tool_use_result_pairing(&commit.committed().messages);
    }
}

#[tokio::test]
async fn repeated_bad_tool_or_malformed_args_terminate_at_max_steps_without_orphans() {
    // Cross-framework regression (Google ADK #137/#4179, PydanticAI #1292,
    // OpenAI Agents SDK empty/null args, Mastra error classification):
    // When a model repeatedly emits unknown tools or malformed/null/non-object
    // tool arguments, the loop must bound cleanly at MaxSteps with `is_error=true`
    // preserved and zero orphaned ToolUse/ToolResult blocks.
    let hits = Arc::new(AtomicUsize::new(0));
    let model = Arc::new(ScriptedModel::new(
        vec![
            vec![ToolCall {
                call_id: "bad-1".into(),
                tool_id: MCP_SEARCH_ID.into(),
                arguments: serde_json::Value::Null,
            }],
            vec![ToolCall {
                call_id: "bad-2".into(),
                tool_id: MCP_SEARCH_ID.into(),
                arguments: serde_json::json!([]),
            }],
            vec![ToolCall {
                call_id: "bad-3".into(),
                tool_id: "nonexistent_tool".into(),
                arguments: serde_json::json!("not-an-object"),
            }],
            vec![ToolCall {
                call_id: "bad-4".into(),
                tool_id: MCP_SEARCH_ID.into(),
                arguments: serde_json::json!({}),
            }],
        ],
        "unreachable",
    ));
    let runtime = Runtime::new()
        .with_llm(model)
        .with_tool(Arc::new(StubTool {
            id: MCP_SEARCH_ID.into(),
            parallel: false,
            require_query_field: true,
            hits: hits.clone(),
        }))
        .with_gate(Arc::new(DefaultAskPolicyGate {
            allowed: BTreeSet::from([MCP_SEARCH_ID.into()]),
            asked: BTreeSet::new(),
            seen: Arc::new(std::sync::Mutex::new(Vec::new())),
        }));

    let commit = Arc::new(MemoryCommitCoordinator::new(awaken_time::system_clock()));
    let outcome = runtime
        .execute(
            activation_with_max_steps(
                "bounded-bad-loop",
                "thread-bounded-bad",
                vec![descriptor(MCP_SEARCH_ID)],
                3,
            ),
            RuntimeRunContext::new().with_commit(commit.clone()),
        )
        .await
        .expect("bounded termination");

    assert_eq!(outcome, RunState::Ended(EndCause::MaxSteps));
    let committed = commit.committed();
    // Every ToolResult committed before the MaxSteps cutoff must retain is_error=true.
    let tool_results: Vec<bool> = committed
        .messages
        .iter()
        .flat_map(|m| &m.content)
        .filter_map(|b| match b {
            ContentBlock::ToolResult { is_error, .. } => Some(*is_error),
            _ => None,
        })
        .collect();
    assert!(!tool_results.is_empty());
    assert!(
        tool_results.iter().all(|is_error| *is_error),
        "every malformed/unknown tool failure must preserve is_error=true: {tool_results:?}"
    );
}

#[tokio::test]
async fn batch_with_permission_ask_and_unknown_preserves_exact_pairing_on_resume() {
    // Cross-framework regression (LangGraph parallel interrupt & resume 400):
    // Turn emits [c1: AlwaysAsk registered tool, c2: unknown tool]. Must await
    // ONLY on c1; resuming c1 (Allow or Deny) must also complete c2 with
    // `unknown tool` (no second Ask) and end with exact 1:1 ToolUse/ToolResult.
    for approve in [false, true] {
        let hits = Arc::new(AtomicUsize::new(0));
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let runtime = Runtime::new()
            .with_llm(Arc::new(ScriptedModel::new(
                vec![vec![
                    ToolCall {
                        call_id: "c1".into(),
                        tool_id: MCP_SEARCH_ID.into(),
                        arguments: serde_json::json!({ "query": "ok" }),
                    },
                    ToolCall {
                        call_id: "c2".into(),
                        tool_id: "catalog-2esearch_assets".into(),
                        arguments: serde_json::json!({ "query": "dropped" }),
                    },
                ]],
                "resumed cleanly",
            )))
            .with_tool(Arc::new(StubTool {
                id: MCP_SEARCH_ID.into(),
                parallel: false,
                require_query_field: true,
                hits: hits.clone(),
            }))
            .with_gate(Arc::new(DefaultAskPolicyGate {
                allowed: BTreeSet::new(),
                asked: BTreeSet::from([MCP_SEARCH_ID.into()]),
                seen: seen.clone(),
            }));

        let store = Arc::new(MemoryCommitCoordinator::new(awaken_time::system_clock()));
        let act = activation(
            &format!("mixed-ask-unknown-{approve}"),
            &format!("thread-mixed-ask-{approve}"),
            vec![descriptor(MCP_SEARCH_ID)],
        );
        let ctx = RuntimeRunContext::new().with_store(store.clone());

        let paused = runtime
            .execute(act.clone(), ctx.clone())
            .await
            .expect("pauses on c1");
        assert_eq!(paused, RunState::Awaiting);

        let ticket = store
            .resume_ticket(&act.run_id)
            .expect("pending ticket for c1");
        assert_eq!(ticket.call_id(), Some("c1"));

        let decision = if approve {
            PermissionDecision::Allow { note: None }
        } else {
            PermissionDecision::Deny {
                reason: Some("rejected".into()),
            }
        };
        let command = ResumeCommand::from_ticket(&ticket, ResumeResult::Permission(decision), 1);
        let final_state = runtime
            .resume(command, store.as_ref(), ctx)
            .await
            .expect("resumes cleanly without second Ask on c2");
        assert_eq!(final_state, RunState::Ended(EndCause::NaturalEnd));
        assert_eq!(hits.load(Ordering::SeqCst), usize::from(approve));
        assert_eq!(
            *seen.lock().unwrap(),
            vec![MCP_SEARCH_ID.to_string()],
            "c2 must never enter gate_decision on resume recovery either"
        );
        assert_exact_tool_use_result_pairing(&store.committed().messages);
    }
}

#[tokio::test]
async fn duplicate_tool_call_ids_fail_closed_without_poisoning_thread_history() {
    // Cross-framework regression (OpenAI Agents SDK #4727 / Gemini duplicate
    // call_id): if a model emits two ToolCalls with the exact same `call_id`
    // in one step, the runtime must fail closed BEFORE committing the malformed
    // assistant message, leaving the thread clean so a subsequent turn succeeds.
    let hits = Arc::new(AtomicUsize::new(0));
    let model = Arc::new(ScriptedModel::new(
        vec![vec![
            ToolCall {
                call_id: "dup_1".into(),
                tool_id: MCP_SEARCH_ID.into(),
                arguments: serde_json::json!({ "query": "first" }),
            },
            ToolCall {
                call_id: "dup_1".into(),
                tool_id: MCP_SEARCH_ID.into(),
                arguments: serde_json::json!({ "query": "second" }),
            },
        ]],
        "recovered on follow-up turn",
    ));
    let runtime = Runtime::new()
        .with_llm(model)
        .with_tool(Arc::new(StubTool {
            id: MCP_SEARCH_ID.into(),
            parallel: false,
            require_query_field: true,
            hits: hits.clone(),
        }))
        .with_gate(Arc::new(DefaultAskPolicyGate {
            allowed: BTreeSet::from([MCP_SEARCH_ID.into()]),
            asked: BTreeSet::new(),
            seen: Arc::new(std::sync::Mutex::new(Vec::new())),
        }));

    let store = Arc::new(MemoryCommitCoordinator::new(awaken_time::system_clock()));
    let ctx = RuntimeRunContext::new().with_store(store.clone());

    let err = runtime
        .execute(
            activation(
                "dup-run-1",
                "thread-dup-id",
                vec![descriptor(MCP_SEARCH_ID)],
            ),
            ctx.clone(),
        )
        .await
        .expect_err("duplicate call_id batch must fail closed");
    assert!(
        err.to_string().contains("duplicate tool call id"),
        "expected duplicate tool call id error, got: {err}"
    );
    assert_eq!(hits.load(Ordering::SeqCst), 0, "no tool may execute");
    assert_exact_tool_use_result_pairing(&store.committed().messages);

    // Follow-up turn on the SAME thread must proceed cleanly without poisoned history.
    let follow_up = RunActivation::new(
        RunId("dup-run-2".into()),
        ThreadId("thread-dup-id".into()),
        ExecutableAgentSnapshot::builder("adversarial-agent")
            .model(model_binding())
            .tool(descriptor(MCP_SEARCH_ID))
            .build(),
        vec![Message::text(
            MessageId("u2".into()),
            Role::User,
            "try again",
        )],
    );
    let outcome = runtime
        .execute(follow_up, ctx)
        .await
        .expect("subsequent turn on same thread succeeds");
    assert_eq!(outcome, RunState::Ended(EndCause::NaturalEnd));
    assert_exact_tool_use_result_pairing(&store.committed().messages);
}

#[tokio::test]
async fn context_window_keep_last_never_sends_orphan_tool_use_or_tool_result() {
    // Cross-framework regression (Claude Code / LangGraph HTTP 400 after
    // compaction or sliding-window truncation): when `ContextPolicy::KeepLast`
    // slices right through an earlier Assistant(ToolUse) + Tool(ToolResult)
    // pair, the outbound ChatRequest must never contain an orphaned ToolUse or
    // orphaned ToolResult, while committed transcript truth remains untouched.
    struct RecordingModel {
        requests: Arc<std::sync::Mutex<Vec<ChatRequest>>>,
        calls: AtomicUsize,
    }

    #[async_trait]
    impl LlmExecutor for RecordingModel {
        async fn infer(&self, request: ChatRequest) -> LlmResult<ChatResponse> {
            self.requests.lock().unwrap().push(request);
            let idx = self.calls.fetch_add(1, Ordering::SeqCst);
            let output = if idx == 0 {
                AssistantOutput::from_tool_calls(vec![ToolCall {
                    call_id: "w1".into(),
                    tool_id: MCP_SEARCH_ID.into(),
                    arguments: serde_json::json!({ "query": "assets" }),
                }])
            } else {
                AssistantOutput::text(format!("reply-{idx}"))
            };
            Ok(ChatResponse {
                output,
                usage: Default::default(),
                stop_reason: None,
            })
        }
    }

    let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
    let hits = Arc::new(AtomicUsize::new(0));
    let runtime = Runtime::new()
        .with_llm(Arc::new(RecordingModel {
            requests: requests.clone(),
            calls: AtomicUsize::new(0),
        }))
        .with_tool(Arc::new(StubTool {
            id: MCP_SEARCH_ID.into(),
            parallel: false,
            require_query_field: true,
            hits: hits.clone(),
        }))
        .with_gate(Arc::new(DefaultAskPolicyGate {
            allowed: BTreeSet::from([MCP_SEARCH_ID.into()]),
            asked: BTreeSet::new(),
            seen: Arc::new(std::sync::Mutex::new(Vec::new())),
        }));

    let store = Arc::new(MemoryCommitCoordinator::new(awaken_time::system_clock()));
    let ctx = RuntimeRunContext::new().with_store(store.clone());

    let snapshot = || {
        ExecutableAgentSnapshot::builder("windowed-agent")
            .model(model_binding())
            .context_policy(ContextPolicy::KeepLast { keep_last: 3 })
            .tool(descriptor(MCP_SEARCH_ID))
            .build()
    };

    // Turn 1 commits: User(u1), Assistant(ToolUse w1), Tool(ToolResult w1), Assistant(reply-1).
    let turn1 = runtime
        .execute(
            RunActivation::new(
                RunId("win-run-1".into()),
                ThreadId("thread-window-slice".into()),
                snapshot(),
                vec![Message::text(MessageId("u1".into()), Role::User, "first")],
            ),
            ctx.clone(),
        )
        .await
        .expect("turn 1 succeeds");
    assert_eq!(turn1, RunState::Ended(EndCause::NaturalEnd));
    assert_eq!(hits.load(Ordering::SeqCst), 1);

    // Turn 2 adds User(u2) -> total 5 conversational messages. `KeepLast { keep_last: 3 }`
    // slices RIGHT BETWEEN Assistant(ToolUse w1) and Tool(ToolResult w1), exposing
    // [Tool(ToolResult w1), Assistant(reply-1), User(u2)] before round repair!
    let turn2 = runtime
        .execute(
            RunActivation::new(
                RunId("win-run-2".into()),
                ThreadId("thread-window-slice".into()),
                snapshot(),
                vec![Message::text(MessageId("u2".into()), Role::User, "second")],
            ),
            ctx,
        )
        .await
        .expect("turn 2 succeeds");
    assert_eq!(turn2, RunState::Ended(EndCause::NaturalEnd));

    let recorded = requests.lock().unwrap();
    let turn2_request = recorded.last().expect("turn 2 request captured");
    let mut seen_uses = BTreeSet::new();
    let mut seen_results = BTreeSet::new();
    for msg in &turn2_request.messages {
        for block in &msg.content {
            match block {
                ContentBlock::ToolUse { id, .. } => {
                    seen_uses.insert(id.clone());
                }
                ContentBlock::ToolResult { tool_use_id, .. } => {
                    assert!(
                        seen_uses.contains(tool_use_id),
                        "outbound request must never send orphan ToolResult `{tool_use_id}`: {:?}",
                        turn2_request.messages
                    );
                    seen_results.insert(tool_use_id.clone());
                }
                _ => {}
            }
        }
    }
    assert_eq!(
        seen_uses, seen_results,
        "outbound request must never send orphan ToolUse: {:?}",
        turn2_request.messages
    );

    // Committed transcript truth must remain intact (G13) with full 1:1 pairing.
    assert_exact_tool_use_result_pairing(&store.committed().messages);
}
