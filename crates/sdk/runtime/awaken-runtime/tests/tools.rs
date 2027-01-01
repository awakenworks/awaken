// @formal evidence session_execution.one_physical_attempt_per_thread
// @formal evidence tool.recovery_policy
//! A gated tool call runs only when the gate allows; a denied call never
//! executes even though the tool is registered and visible (G9/G21).

#[path = "tools/response_reentry.rs"]
mod response_reentry;

use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use awaken_agent_contract::agent::content::{ContentBlock, extract_text};
use awaken_agent_contract::agent::message::{Id as MessageId, Message, Role};
use awaken_agent_contract::agent::run::{EndCause, Failure, Id as RunId, RunState};
use awaken_agent_contract::agent::state::Store;
use awaken_agent_contract::agent::thread::Id as ThreadId;
use awaken_agent_contract::event::{AgentEvent, Delta};
use awaken_runtime::{DetachedToolError, PreparedToolExecutor, Runtime};
use awaken_runtime_contract::activation::RunActivation;
use awaken_runtime_contract::execution::RunExecutor;
use awaken_runtime_contract::llm::{AssistantOutput, ChatRequest, ChatResponse, LlmExecutor};
use awaken_runtime_contract::permission::{GateDecision, GateOutcome, ToolGateHook};
use awaken_runtime_contract::resolved::{
    CatalogFingerprint, ContextPolicy, ModelBinding, ResolvedSpec, ToolDescriptor,
};
use awaken_runtime_contract::runtime_context::RuntimeRunContext;
use awaken_runtime_contract::snapshot::{
    AgentId, ExecutableAgentSnapshot, ExecutableAgentSnapshotId,
};
use awaken_store_inmem::{MemoryCommitCoordinator, MemoryStreamSink};
use awaken_tool_contract::tool::ToolCall;
use awaken_tool_contract::tool::{
    DurableTaskTool, RawTool, ToolError, ToolExecutionTarget, ToolExecutor, ToolOutput,
    ToolOutputSpiller, ToolTaskHandle, ToolTaskPoll, ToolTaskStart,
};

/// First inference asks for a tool call; the second ends with text.
struct ToolThenText {
    calls: AtomicUsize,
    interrupted_response: Option<awaken_runtime_contract::model_operation::ModelEffectScope>,
}

impl ToolThenText {
    fn new() -> Self {
        Self {
            calls: AtomicUsize::new(0),
            interrupted_response: None,
        }
    }
}

#[async_trait::async_trait]
impl LlmExecutor for ToolThenText {
    fn effect_scope(
        &self,
        _request: &ChatRequest,
    ) -> awaken_runtime_contract::model_operation::ModelEffectScope {
        self.interrupted_response.unwrap_or_default()
    }

    async fn infer_streaming(
        &self,
        request: ChatRequest,
        sink: &dyn awaken_runtime_contract::llm::DeltaSink,
    ) -> awaken_runtime_contract::llm::Result<ChatResponse> {
        let result = self.infer(request).await;
        if result.is_err() {
            sink.on_text("unconfirmed EOF text").await;
            sink.on_tool_call_delta("must-not-run", "echo", r#"{"text":"duplicate"}"#)
                .await;
        }
        result
    }

    async fn infer(
        &self,
        _request: ChatRequest,
    ) -> awaken_runtime_contract::llm::Result<ChatResponse> {
        let n = self.calls.fetch_add(1, Ordering::SeqCst);
        if n == 1 && self.interrupted_response.is_some() {
            return Err(awaken_runtime_contract::llm::Error::Provider(
                "unexpected response EOF".into(),
            ));
        }
        let output = if n == 0 {
            AssistantOutput::from_tool_calls(vec![ToolCall {
                call_id: "call-1".to_string(),
                tool_id: "echo".to_string(),
                arguments: serde_json::json!({"text": "ping"}),
            }])
        } else {
            AssistantOutput::text("all done".to_string())
        };
        Ok(ChatResponse {
            output,
            usage: None,
            stop_reason: None,
        })
    }
}

/// Records whether it actually ran, so denial can be proven.
struct EchoTool {
    ran: Arc<AtomicUsize>,
}

struct InvalidatesAfterEffect {
    effects: Arc<AtomicUsize>,
}

struct InvalidatesContinuation {
    polls: Arc<AtomicUsize>,
    cancellations: Arc<AtomicUsize>,
}

struct MultimodalTool;

struct OperationProbe {
    seen: Arc<Mutex<Option<awaken_tool_contract::tool::ToolOperationContext>>>,
}

struct SpillProbe {
    fail: bool,
    seen: Arc<Mutex<Vec<(String, String, String)>>>,
}

#[async_trait::async_trait]
impl ToolOutputSpiller for SpillProbe {
    async fn spill(
        &self,
        run_id: &RunId,
        call_id: &str,
        content: String,
    ) -> Result<String, ToolError> {
        self.seen
            .lock()
            .unwrap()
            .push((run_id.0.clone(), call_id.to_string(), content.clone()));
        if self.fail {
            Err(ToolError::DefinitiveFailure("spill unavailable".into()))
        } else {
            Ok(format!("preview: {content}"))
        }
    }
}

#[async_trait::async_trait]
impl RawTool for OperationProbe {
    fn id(&self) -> &str {
        "echo"
    }

    async fn invoke(&self, call: ToolCall) -> Result<ToolOutput, ToolError> {
        *self.seen.lock().unwrap() = awaken_tool_contract::tool::current_tool_operation_context();
        Ok(ToolOutput::ok(call.call_id, "ok"))
    }
}

#[async_trait::async_trait]
impl RawTool for EchoTool {
    fn id(&self) -> &str {
        "echo"
    }
    async fn invoke(&self, call: ToolCall) -> Result<ToolOutput, ToolError> {
        self.ran.fetch_add(1, Ordering::SeqCst);
        Ok(ToolOutput::ok(
            call.call_id,
            format!("echoed: {}", call.arguments),
        ))
    }
}

#[async_trait::async_trait]
impl RawTool for InvalidatesAfterEffect {
    fn id(&self) -> &str {
        "echo"
    }

    async fn invoke(&self, _call: ToolCall) -> Result<ToolOutput, ToolError> {
        self.effects.fetch_add(1, Ordering::SeqCst);
        Err(ToolError::StateInvalidatedAfterDispatch(
            "scripted post-effect projection failure".into(),
        ))
    }
}

#[async_trait::async_trait]
impl RawTool for InvalidatesContinuation {
    fn id(&self) -> &str {
        "echo"
    }

    async fn invoke(&self, _call: ToolCall) -> Result<ToolOutput, ToolError> {
        panic!("continuation fixture must not redispatch the original effect")
    }

    fn durable_tasks(&self) -> Option<&dyn DurableTaskTool> {
        Some(self)
    }
}

#[async_trait::async_trait]
impl DurableTaskTool for InvalidatesContinuation {
    async fn start_task(&self, call: ToolCall) -> Result<ToolTaskStart, ToolError> {
        self.invoke(call).await.map(ToolTaskStart::Completed)
    }

    async fn poll_task(
        &self,
        _call: &ToolCall,
        _task: &ToolTaskHandle,
    ) -> Result<ToolTaskPoll, ToolError> {
        self.polls.fetch_add(1, Ordering::SeqCst);
        Err(ToolError::StateInvalidatedAfterDispatch(
            "poll projection invalidated".into(),
        ))
    }

    async fn cancel_task(
        &self,
        _call: &ToolCall,
        _task: &ToolTaskHandle,
    ) -> Result<ToolTaskPoll, ToolError> {
        self.cancellations.fetch_add(1, Ordering::SeqCst);
        Err(ToolError::StateInvalidatedAfterDispatch(
            "cancel projection invalidated".into(),
        ))
    }
}

#[async_trait::async_trait]
impl RawTool for MultimodalTool {
    fn id(&self) -> &str {
        "echo"
    }

    async fn invoke(&self, call: ToolCall) -> Result<ToolOutput, ToolError> {
        Ok(ToolOutput::ok_blocks(
            call.call_id,
            vec![
                ContentBlock::text("pixels"),
                ContentBlock::image_base64("image/png", "iVBORw0KGgo="),
            ],
        ))
    }
}

struct SandboxEcho(EchoTool);

#[async_trait::async_trait]
impl RawTool for SandboxEcho {
    fn id(&self) -> &str {
        self.0.id()
    }

    fn execution_target(&self) -> ToolExecutionTarget {
        ToolExecutionTarget::Sandbox
    }

    async fn invoke(&self, call: ToolCall) -> Result<ToolOutput, ToolError> {
        self.0.invoke(call).await
    }
}

struct ConstGate(GateOutcome);

#[async_trait::async_trait]
impl ToolGateHook for ConstGate {
    async fn gate(
        &self,
        _ctx: &ToolCall,
        _state: &awaken_agent_contract::agent::state::Store,
    ) -> GateDecision {
        GateDecision::plugin_gate(self.0.clone())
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
                max_steps: Some(16),
                delegation_limits: Default::default(),
                model_binding: awaken_runtime_contract::resolved::ResolvedModelCandidate::host(
                    ModelBinding::new(
                        "provider-1".to_string(),
                        "model-1".to_string(),
                        "backend-1".to_string(),
                    ),
                ),
                tool_descriptors: vec![ToolDescriptor::pinned(
                    "test",
                    "echo",
                    "Echo the text argument back",
                    serde_json::json!({
                        "type": "object",
                        "properties": { "text": { "type": "string" } },
                        "required": ["text"],
                    }),
                )],
                plugin_ids: Vec::new(),
                plugin_config: Default::default(),
                context_policy: ContextPolicy::KeepAll,
                tool_presentation: Default::default(),
            },
            fingerprint,
        },
        vec![Message {
            id: MessageId("message-1".to_string()),
            role: Role::User,
            content: vec![ContentBlock::text("please echo")],
        }],
    )
}

#[tokio::test]
async fn allowed_tool_call_executes_and_feeds_result_back() {
    let ran = Arc::new(AtomicUsize::new(0));
    let runtime = Runtime::new()
        .with_llm(Arc::new(ToolThenText::new()))
        .with_tool(Arc::new(EchoTool { ran: ran.clone() }))
        .with_gate(Arc::new(ConstGate(GateOutcome::Allow)));

    let commit = Arc::new(MemoryCommitCoordinator::new(awaken_time::system_clock()));
    let context = RuntimeRunContext::new().with_commit(commit.clone());

    let outcome = runtime.execute(activation(), context).await.expect("runs");
    assert_eq!(outcome, RunState::Ended(EndCause::NaturalEnd));
    assert_eq!(ran.load(Ordering::SeqCst), 1, "tool must run exactly once");

    let committed = commit.committed();
    let tool_results: Vec<_> = committed
        .messages
        .iter()
        .filter(|m| m.role == Role::Tool)
        .collect();
    assert_eq!(tool_results.len(), 1);
    assert!(tool_results[0].text_content().contains("echoed"));
}

#[tokio::test]
async fn post_dispatch_invalidation_terminates_without_model_retry() {
    /* Cause/effect graph: C1 a tool has crossed its physical effect boundary;
     * C2 its required executor projection remains valid or becomes unavailable.
     * Effects: E1 valid projection follows the ordinary model-visible result
     * path (covered by allowed_tool_call...); E2 invalid projection terminates
     * at the existing StateConflict Run boundary; E3 no Tool result, second
     * inference, or replayed physical effect occurs. Decision table: FI1
     * C1+valid=>ordinary result; FI2 C1+invalid=>E2+E3 (this test). */
    let model = Arc::new(ToolThenText::new());
    let effects = Arc::new(AtomicUsize::new(0));
    let runtime = Runtime::new()
        .with_llm(model.clone())
        .with_tool(Arc::new(InvalidatesAfterEffect {
            effects: effects.clone(),
        }))
        .with_gate(Arc::new(ConstGate(GateOutcome::Allow)));
    let commit = Arc::new(MemoryCommitCoordinator::new(awaken_time::system_clock()));

    let outcome = runtime
        .execute(
            activation(),
            RuntimeRunContext::new().with_commit(commit.clone()),
        )
        .await
        .expect("StateConflict is a committed terminal Run state");

    assert_eq!(
        outcome,
        RunState::Ended(EndCause::Error(Failure::StateConflict)),
        "FI2 terminal authority"
    );
    assert_eq!(model.calls.load(Ordering::SeqCst), 1, "FI2 no reinference");
    assert_eq!(effects.load(Ordering::SeqCst), 1, "FI2 no effect replay");
    assert!(
        commit
            .committed()
            .messages
            .iter()
            .all(|message| message.role != Role::Tool),
        "FI2 fatal executor state is never model-visible"
    );
}

#[tokio::test]
async fn detached_post_dispatch_invalidation_is_terminal_and_not_retryable() {
    /* Cause/effect graph: C1 detached start executes an ordinary tool; C2 the
     * tool invalidates its executor state after one effect. Effects: E1 preserve
     * the fatal class through PreparedToolExecutor; E2 do not lower it into a
     * completed/model-visible ToolOutput; E3 caller cannot mistake it for a
     * poll-retryable execution outage. Decision table: DT1 start+ordinary
     * failure=>Execution (existing paths); DT2 start+post-effect invalidation
     * =>StateInvalidated and exactly one effect (this test). */
    let effects = Arc::new(AtomicUsize::new(0));
    let runtime = Arc::new(
        Runtime::new()
            .with_tool(Arc::new(InvalidatesAfterEffect {
                effects: effects.clone(),
            }))
            .with_gate(Arc::new(ConstGate(GateOutcome::Allow))),
    );
    let activation = activation();
    let prepared =
        PreparedToolExecutor::new(runtime, &activation.snapshot, RuntimeRunContext::new())
            .expect("resolve canonical detached tool");
    let call = ToolCall {
        call_id: "detached-fatal".into(),
        tool_id: "echo".into(),
        arguments: serde_json::json!({"text": "once"}),
    };

    let error = prepared
        .start_task(
            &activation.run_id,
            &activation.thread_id,
            "detached-fatal-operation".into(),
            &call,
            &Store::new(),
        )
        .await
        .expect_err("DT2 cannot become a completed or pending detached result");

    assert!(matches!(error, DetachedToolError::StateInvalidated), "DT2");
    assert_eq!(effects.load(Ordering::SeqCst), 1, "DT2 no replay");
}

#[tokio::test]
async fn detached_continuation_invalidation_is_terminal_for_poll_and_cancel() {
    /* Cause/effect graph: C1 a detached effect already returned a durable
     * handle; C2 its exact executor projection fails during poll or cancel.
     * Effects: E1 preserve StateInvalidated for either continuation action;
     * E2 call each requested action exactly once; E3 never redispatch invoke.
     * Decision table: DC1 poll+C2=>E1+E2+E3; DC2 cancel+C2=>E1+E2+E3. */
    let polls = Arc::new(AtomicUsize::new(0));
    let cancellations = Arc::new(AtomicUsize::new(0));
    let runtime = Arc::new(
        Runtime::new()
            .with_tool(Arc::new(InvalidatesContinuation {
                polls: polls.clone(),
                cancellations: cancellations.clone(),
            }))
            .with_gate(Arc::new(ConstGate(GateOutcome::Allow))),
    );
    let activation = activation();
    let prepared =
        PreparedToolExecutor::new(runtime, &activation.snapshot, RuntimeRunContext::new())
            .expect("resolve canonical continuation tool");
    let call = ToolCall {
        call_id: "detached-continuation".into(),
        tool_id: "echo".into(),
        arguments: serde_json::json!({}),
    };
    let handle = ToolTaskHandle {
        owner: "fixture".into(),
        binding: "echo".into(),
        task_id: "already-dispatched".into(),
        poll_interval_ms: None,
    };
    let state = Store::new();

    let poll = prepared
        .poll_task(
            &activation.run_id,
            &activation.thread_id,
            "detached-poll".into(),
            &call,
            &handle,
            &state,
        )
        .await
        .expect_err("DC1 is terminal");
    let cancel = prepared
        .cancel_task(
            &activation.run_id,
            &activation.thread_id,
            "detached-cancel".into(),
            &call,
            &handle,
            &state,
        )
        .await
        .expect_err("DC2 is terminal");

    assert!(matches!(poll, DetachedToolError::StateInvalidated), "DC1");
    assert!(matches!(cancel, DetachedToolError::StateInvalidated), "DC2");
    assert_eq!(polls.load(Ordering::SeqCst), 1, "DC1 one observation");
    assert_eq!(
        cancellations.load(Ordering::SeqCst),
        1,
        "DC2 one cancellation"
    );
}

#[tokio::test]
async fn forged_direct_call_to_configured_detached_target_fails_before_gate() {
    // Cause/effect decision table: R1 configured detached target in the canonical
    // catalog -> absent from the model request (covered by resolved projection);
    // R2 provider nevertheless emits its canonical id -> one model-visible error
    // result and zero executor effects; R3 the same descriptor is resolved by
    // PreparedToolExecutor in detached tests. Constraint: dispatch and detached
    // execution consume the same catalog and never copy the tool registration.
    let ran = Arc::new(AtomicUsize::new(0));
    let runtime = Runtime::new()
        .with_llm(Arc::new(ToolThenText::new()))
        .with_tool(Arc::new(EchoTool { ran: ran.clone() }))
        .with_gate(Arc::new(ConstGate(GateOutcome::RequireConfirmation {
            correlation_id: "must-not-await".into(),
        })));
    let mut activation = activation();
    activation.snapshot.resolved_spec.tool_descriptors.push(
        ToolDescriptor::pinned(
            "test",
            "run_in_background",
            "Run detached work.",
            serde_json::json!({"type":"object"}),
        )
        .with_detached_targets(["echo".into()]),
    );
    let commit = Arc::new(MemoryCommitCoordinator::new(awaken_time::system_clock()));

    runtime
        .execute(
            activation,
            RuntimeRunContext::new().with_commit(commit.clone()),
        )
        .await
        .expect("forged call is contained as a tool result");

    assert_eq!(ran.load(Ordering::SeqCst), 0, "R2 no direct effect");
    assert!(
        commit.committed().messages.iter().any(|message| {
            message.role == Role::Tool && message.text_content().contains("not directly callable")
        }),
        "R2 fail-closed result"
    );
}

#[tokio::test]
async fn native_tool_results_use_the_bound_spiller_and_fail_closed() {
    // Cause-effect graph:
    // C1=Native executor produced a result; C2=text-only; C3=spiller succeeds;
    // C4=spiller fails; C5=result contains image blocks.
    // C1+C2+C3 -> transformed content is the only durable/model-visible result.
    // C1+C2+C4 -> Run errors before a Tool result or completed payload commits.
    // C1+C5 -> bypass text spiller and preserve exact structured blocks.
    //
    // | Rule | Native result | spill | Expected effect |
    // | N1 | text | success | one call with stable run/call; preview committed |
    // | N2 | text | failure | execution error; no Tool-role result committed |
    // | N3 | image | any | spiller untouched; ordered pixels committed |
    let seen = Arc::new(Mutex::new(Vec::new()));
    let runtime = Runtime::new()
        .with_llm(Arc::new(ToolThenText::new()))
        .with_tool(Arc::new(EchoTool {
            ran: Arc::new(AtomicUsize::new(0)),
        }));
    let commit = Arc::new(MemoryCommitCoordinator::new(awaken_time::system_clock()));
    runtime
        .execute(
            activation(),
            RuntimeRunContext::new()
                .with_commit(commit.clone())
                .with_tool_output_spiller(Arc::new(SpillProbe {
                    fail: false,
                    seen: seen.clone(),
                })),
        )
        .await
        .expect("N1");
    assert_eq!(seen.lock().unwrap().len(), 1, "N1");
    assert_eq!(seen.lock().unwrap()[0].0, "run-1", "N1 stable run id");
    assert_eq!(seen.lock().unwrap()[0].1, "call-1", "N1 stable call id");
    assert!(
        commit
            .committed()
            .messages
            .iter()
            .any(|message| message.role == Role::Tool
                && message.text_content().starts_with("preview: echoed:")),
        "N1"
    );

    let failed_commit = Arc::new(MemoryCommitCoordinator::new(awaken_time::system_clock()));
    let failed = Runtime::new()
        .with_llm(Arc::new(ToolThenText::new()))
        .with_tool(Arc::new(EchoTool {
            ran: Arc::new(AtomicUsize::new(0)),
        }))
        .execute(
            activation(),
            RuntimeRunContext::new()
                .with_commit(failed_commit.clone())
                .with_tool_output_spiller(Arc::new(SpillProbe {
                    fail: true,
                    seen: Arc::new(Mutex::new(Vec::new())),
                })),
        )
        .await
        .expect_err("N2");
    assert!(failed.to_string().contains("spill unavailable"), "N2");
    assert!(
        failed_commit
            .committed()
            .messages
            .iter()
            .all(|message| message.role != Role::Tool),
        "N2"
    );

    let multimodal_seen = Arc::new(Mutex::new(Vec::new()));
    let multimodal_commit = Arc::new(MemoryCommitCoordinator::new(awaken_time::system_clock()));
    Runtime::new()
        .with_llm(Arc::new(ToolThenText::new()))
        .with_tool(Arc::new(MultimodalTool))
        .execute(
            activation(),
            RuntimeRunContext::new()
                .with_commit(multimodal_commit.clone())
                .with_tool_output_spiller(Arc::new(SpillProbe {
                    fail: true,
                    seen: multimodal_seen.clone(),
                })),
        )
        .await
        .expect("N3");
    assert!(multimodal_seen.lock().unwrap().is_empty(), "N3");
    let image = multimodal_commit
        .committed()
        .messages
        .into_iter()
        .find(|message| message.role == Role::Tool)
        .and_then(|message| match message.content.as_slice() {
            [ContentBlock::ToolResult { content, .. }] => content.get(1).cloned(),
            _ => None,
        });
    assert_eq!(
        image,
        Some(ContentBlock::image_base64("image/png", "iVBORw0KGgo=")),
        "N3"
    );
}

#[tokio::test]
async fn executor_receives_run_and_step_scoped_operation_identity() {
    // Cause-effect graph / decision table:
    // C1=the Runtime executes a model ToolCall inside an activated Run/Thread;
    // C2=the adapter is invoked directly outside the Runtime (covered by the
    // contract helper test). R1 C1 -> one trusted context containing the exact
    // Run, logical Thread, durable batch operation and model call correlation.
    // R2 C2 -> optional Run/Thread/call coordinates remain absent.
    // Effects: the executor observes the exact four trusted coordinates.
    // Constraints/invariants: Runtime supplies one scoped context source and
    // direct adapters cannot manufacture any missing coordinate.
    let seen = Arc::new(Mutex::new(None));
    let runtime = Runtime::new()
        .with_llm(Arc::new(ToolThenText::new()))
        .with_tool(Arc::new(OperationProbe { seen: seen.clone() }));

    runtime
        .execute(activation(), RuntimeRunContext::new())
        .await
        .expect("runs");

    let context = seen.lock().unwrap().clone().expect("tool context");
    assert_eq!(context.run_id, Some(RunId("run-1".into())));
    assert_eq!(context.thread_id, Some(ThreadId("thread-1".into())));
    assert_eq!(context.operation_id, "tool-batch:run-1:0:call-1");
    assert_eq!(context.call_id.as_deref(), Some("call-1"));
}

#[tokio::test]
async fn executor_receives_the_attempt_execution_workspace() {
    struct ScopeProbe(Arc<Mutex<Option<String>>>);

    #[async_trait::async_trait]
    impl RawTool for ScopeProbe {
        fn id(&self) -> &str {
            "echo"
        }

        async fn invoke(&self, call: ToolCall) -> Result<ToolOutput, ToolError> {
            *self.0.lock().unwrap() = awaken_tool_contract::tool::current_tool_operation_context()
                .and_then(|context| context.execution_scope)
                .map(|scope| scope.0.0);
            Ok(ToolOutput::ok(call.call_id, "ok"))
        }
    }

    // Cause/effect rule: a trusted execution scope on the attempt (C1) reaches
    // an invoked tool as runtime-owned context (E1). The model-authored ToolCall
    // contains no scope field, so it cannot replace this value.
    let seen = Arc::new(Mutex::new(None));
    Runtime::new()
        .with_llm(Arc::new(ToolThenText::new()))
        .with_tool(Arc::new(ScopeProbe(seen.clone())))
        .execute(
            activation(),
            RuntimeRunContext::new().with_execution_scope(
                awaken_agent_contract::ExecutionScopeRef("workspace-tenant".into()),
            ),
        )
        .await
        .expect("C1 run");
    assert_eq!(
        seen.lock().unwrap().as_deref(),
        Some("workspace-tenant"),
        "E1"
    );
}

#[tokio::test]
async fn denied_tool_call_never_executes_even_though_visible() {
    let ran = Arc::new(AtomicUsize::new(0));
    let runtime = Runtime::new()
        .with_llm(Arc::new(ToolThenText::new()))
        .with_tool(Arc::new(EchoTool { ran: ran.clone() }))
        .with_gate(Arc::new(ConstGate(GateOutcome::Block {
            reason: "not allowed".to_string(),
        })));

    let commit = Arc::new(MemoryCommitCoordinator::new(awaken_time::system_clock()));
    let context = RuntimeRunContext::new().with_commit(commit.clone());

    let outcome = runtime.execute(activation(), context).await.expect("runs");
    assert_eq!(outcome, RunState::Ended(EndCause::NaturalEnd));
    assert_eq!(
        ran.load(Ordering::SeqCst),
        0,
        "a registered/visible tool must NOT run without an allow decision"
    );

    let committed = commit.committed();
    let blocked = committed
        .messages
        .iter()
        .any(|m| m.role == Role::Tool && m.text_content().contains("blocked"));
    assert!(blocked, "a blocked result must be staged for the model");
}

#[tokio::test]
async fn ask_decision_puts_the_run_in_awaiting() {
    let runtime = Runtime::new()
        .with_llm(Arc::new(ToolThenText::new()))
        .with_tool(Arc::new(EchoTool {
            ran: Arc::new(AtomicUsize::new(0)),
        }))
        .with_gate(Arc::new(ConstGate(GateOutcome::RequireConfirmation {
            correlation_id: "ticket-1".to_string(),
        })));

    let outcome = runtime
        .execute(activation(), RuntimeRunContext::new())
        .await
        .expect("runs");
    assert_eq!(outcome, RunState::Awaiting);
}

/// A model that requests a specific tool id once, then ends with text.
struct CallsTool(&'static str);

#[async_trait::async_trait]
impl LlmExecutor for CallsTool {
    async fn infer(
        &self,
        request: ChatRequest,
    ) -> awaken_runtime_contract::llm::Result<ChatResponse> {
        // End once a tool result (a Tool-role message) is in the transcript.
        let answered = request
            .messages
            .iter()
            .any(|m| matches!(m.role, awaken_agent_contract::agent::message::Role::Tool))
            || request.messages.len() > 2;
        let output = if answered {
            AssistantOutput::text("done".to_string())
        } else {
            AssistantOutput::from_tool_calls(vec![ToolCall {
                call_id: "call-1".to_string(),
                tool_id: self.0.to_string(),
                arguments: serde_json::json!({}),
            }])
        };
        Ok(ChatResponse {
            output,
            usage: None,
            stop_reason: None,
        })
    }
}

/// A `ToolExecutor` that records it ran and returns a canned output, standing in
/// for a remote hand (ADR-0044 D1). Placement is invisible to the kernel.
struct RecordingExecutor {
    ran: Arc<AtomicUsize>,
}

#[async_trait::async_trait]
impl ToolExecutor for RecordingExecutor {
    async fn invoke(&self, call: &ToolCall) -> Result<ToolOutput, ToolError> {
        self.ran.fetch_add(1, Ordering::SeqCst);
        Ok(ToolOutput::ok(&call.call_id, "from remote executor"))
    }
}

// Per-tool placement decision table:
// registered Brain tool -> local invocation regardless of executor;
// registered Sandbox tool + executor -> executor only;
// registered Sandbox tool without executor -> model-visible fail-closed result,
// never local fallback; unknown id -> model-visible unknown-tool result.
// Internal mode selection: Brain consults only its registered tool even if a
// Sandbox executor is wired; Sandbox consults only that executor; MissingSandbox
// keeps the existing intrinsic default and the same invocation refusal, never
// a fake local executor. The ordered plugin constraints still follow the claim.
#[tokio::test]
async fn sandbox_tool_uses_the_wired_executor() {
    // The echo tool is registered and visible, but a run that wires a
    // `ToolExecutor` must route every call through it and never touch the
    // in-process registry (ADR-0044 D1).
    let local_ran = Arc::new(AtomicUsize::new(0));
    let remote_ran = Arc::new(AtomicUsize::new(0));
    let runtime = Runtime::new()
        .with_llm(Arc::new(ToolThenText::new()))
        .with_tool(Arc::new(SandboxEcho(EchoTool {
            ran: local_ran.clone(),
        })))
        .with_gate(Arc::new(ConstGate(GateOutcome::Allow)));

    let commit = Arc::new(MemoryCommitCoordinator::new(awaken_time::system_clock()));
    let context = RuntimeRunContext::new()
        .with_commit(commit.clone())
        .with_tool_executor(Arc::new(RecordingExecutor {
            ran: remote_ran.clone(),
        }));

    let outcome = runtime.execute(activation(), context).await.expect("runs");
    assert_eq!(outcome, RunState::Ended(EndCause::NaturalEnd));
    assert_eq!(
        local_ran.load(Ordering::SeqCst),
        0,
        "the in-process tool must NOT run when an executor is wired"
    );
    assert_eq!(
        remote_ran.load(Ordering::SeqCst),
        1,
        "the wired executor handled the call"
    );
    assert!(
        commit
            .committed()
            .messages
            .iter()
            .any(|m| m.role == Role::Tool && m.text_content().contains("from remote executor")),
        "the executor's output is committed as the tool result"
    );
}

#[tokio::test]
async fn brain_tool_bypasses_the_wired_sandbox_executor() {
    // This bare SDK call also selects StagedOnly terminal state: no context
    // reader/commit is installed, and no substitute reader or state is created.
    let brain_ran = Arc::new(AtomicUsize::new(0));
    let sandbox_ran = Arc::new(AtomicUsize::new(0));
    let runtime = Runtime::new()
        .with_llm(Arc::new(ToolThenText::new()))
        .with_tool(Arc::new(EchoTool {
            ran: brain_ran.clone(),
        }))
        .with_gate(Arc::new(ConstGate(GateOutcome::Allow)));
    let context = RuntimeRunContext::new().with_tool_executor(Arc::new(RecordingExecutor {
        ran: sandbox_ran.clone(),
    }));

    runtime.execute(activation(), context).await.expect("runs");
    assert_eq!(brain_ran.load(Ordering::SeqCst), 1);
    assert_eq!(sandbox_ran.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn sandbox_tool_without_executor_fails_closed_instead_of_running_in_brain() {
    let brain_ran = Arc::new(AtomicUsize::new(0));
    let runtime = Runtime::new()
        .with_llm(Arc::new(ToolThenText::new()))
        .with_tool(Arc::new(SandboxEcho(EchoTool {
            ran: brain_ran.clone(),
        })))
        .with_gate(Arc::new(ConstGate(GateOutcome::Allow)));
    let commit = Arc::new(MemoryCommitCoordinator::new(awaken_time::system_clock()));

    runtime
        .execute(
            activation(),
            RuntimeRunContext::new().with_commit(commit.clone()),
        )
        .await
        .expect("run records model-visible tool error");
    assert_eq!(brain_ran.load(Ordering::SeqCst), 0);
    assert!(commit.committed().messages.iter().any(|message| {
        message.role == Role::Tool
            && message
                .text_content()
                .contains("sandbox executor unavailable")
    }));
}

#[tokio::test]
async fn unknown_tool_yields_a_model_visible_error_result() {
    let runtime = Runtime::new()
        .with_llm(Arc::new(CallsTool("ghost")))
        .with_gate(Arc::new(ConstGate(GateOutcome::Allow)));

    let commit = Arc::new(MemoryCommitCoordinator::new(awaken_time::system_clock()));
    let context = RuntimeRunContext::new().with_commit(commit.clone());

    let outcome = runtime.execute(activation(), context).await.expect("runs");
    assert_eq!(outcome, RunState::Ended(EndCause::NaturalEnd));

    let committed = commit.committed();
    assert!(
        committed
            .messages
            .iter()
            .any(|m| m.role == Role::Tool && m.text_content().contains("unknown tool"))
    );
}

#[tokio::test]
async fn without_a_gate_an_authorized_tool_runs() {
    let ran = Arc::new(AtomicUsize::new(0));
    // No `.with_gate(...)`: the default is Allow, so the tool executes.
    let runtime = Runtime::new()
        .with_llm(Arc::new(ToolThenText::new()))
        .with_tool(Arc::new(EchoTool { ran: ran.clone() }));

    let outcome = runtime
        .execute(activation(), RuntimeRunContext::new())
        .await
        .expect("runs");
    assert_eq!(outcome, RunState::Ended(EndCause::NaturalEnd));
    assert_eq!(ran.load(Ordering::SeqCst), 1);
}

/// A tool that validates its arguments against the declared schema and rejects
/// missing fields with `InvalidArguments` (the serde-validation path, A3).
struct ValidatingEcho;

#[async_trait::async_trait]
impl RawTool for ValidatingEcho {
    fn id(&self) -> &str {
        "echo"
    }
    async fn invoke(&self, call: ToolCall) -> Result<ToolOutput, ToolError> {
        let text = call
            .arguments
            .get("text")
            .and_then(|v| v.as_str())
            .ok_or_else(|| ToolError::InvalidArguments("missing 'text'".to_string()))?;
        Ok(ToolOutput::ok(call.call_id, format!("echoed: {text}")))
    }
}

#[tokio::test]
async fn invalid_arguments_yield_a_model_visible_error_result() {
    // `CallsTool` invokes `echo` with empty arguments, which fail validation.
    let runtime = Runtime::new()
        .with_llm(Arc::new(CallsTool("echo")))
        .with_tool(Arc::new(ValidatingEcho))
        .with_gate(Arc::new(ConstGate(GateOutcome::Allow)));

    let commit = Arc::new(MemoryCommitCoordinator::new(awaken_time::system_clock()));
    let context = RuntimeRunContext::new().with_commit(commit.clone());

    let outcome = runtime.execute(activation(), context).await.expect("runs");
    assert_eq!(outcome, RunState::Ended(EndCause::NaturalEnd));

    let committed = commit.committed();
    assert!(
        committed
            .messages
            .iter()
            .any(|m| m.role == Role::Tool && m.text_content().contains("invalid tool arguments")),
        "invalid arguments must surface as a model-visible error, not abort the run"
    );
}

/// A tool whose invocation fails at runtime — not unknown, not bad-args, but a genuine
/// `ToolError::DefinitiveFailure` (the class a real tool raises when its work fails). It must
/// reach the model as an error result and let the run continue, exactly like the
/// unknown/invalid-args paths (the engine's `Err → ToolOutput::error` seam, A2).
struct FailingExecTool;

#[async_trait::async_trait]
impl RawTool for FailingExecTool {
    fn id(&self) -> &str {
        "echo"
    }
    async fn invoke(&self, _call: ToolCall) -> Result<ToolOutput, ToolError> {
        Err(ToolError::DefinitiveFailure("exec boom".to_string()))
    }
}

#[tokio::test]
async fn an_execution_error_yields_a_model_visible_error_result_and_continues() {
    let runtime = Runtime::new()
        .with_llm(Arc::new(ToolThenText::new()))
        .with_tool(Arc::new(FailingExecTool))
        .with_gate(Arc::new(ConstGate(GateOutcome::Allow)));

    let commit = Arc::new(MemoryCommitCoordinator::new(awaken_time::system_clock()));
    let context = RuntimeRunContext::new().with_commit(commit.clone());

    let outcome = runtime.execute(activation(), context).await.expect("runs");
    assert_eq!(outcome, RunState::Ended(EndCause::NaturalEnd));

    let committed = commit.committed();
    assert!(
        committed
            .messages
            .iter()
            .any(|m| m.role == Role::Tool && m.text_content().contains("exec boom")),
        "an Execution error must surface as a model-visible tool error, not abort the run"
    );
}

/// A tool that PANICS (an impl bug / a stray `.unwrap()`), not one that returns an
/// error. A runtime that hosts arbitrary third-party tools (MCP/plugin/skill) must
/// isolate that panic without claiming its escaped effects stopped.
struct PanickingTool;

#[derive(Clone, Copy, Debug)]
enum ObservedToolReturn {
    Success,
    Failure,
    Unknown,
    Pending,
    CreatedTask(u8),
}

struct ObservedTool {
    mode: ObservedToolReturn,
    entered: Arc<AtomicUsize>,
}

#[async_trait::async_trait]
impl RawTool for ObservedTool {
    fn id(&self) -> &str {
        "echo"
    }

    async fn invoke(&self, call: ToolCall) -> Result<ToolOutput, ToolError> {
        self.entered.fetch_add(1, Ordering::SeqCst);
        match self.mode {
            ObservedToolReturn::Success => Ok(ToolOutput::ok(call.call_id, "returned")),
            ObservedToolReturn::Failure => {
                Err(ToolError::DefinitiveFailure("returned failure".into()))
            }
            ObservedToolReturn::Unknown => Err(ToolError::Indeterminate("lost outcome".into())),
            ObservedToolReturn::Pending => std::future::pending().await,
            ObservedToolReturn::CreatedTask(_) => panic!("created-task fixture requires start"),
        }
    }

    fn durable_tasks(&self) -> Option<&dyn DurableTaskTool> {
        Some(self)
    }
}

#[async_trait::async_trait]
impl DurableTaskTool for ObservedTool {
    async fn start_task(&self, call: ToolCall) -> Result<ToolTaskStart, ToolError> {
        let ObservedToolReturn::CreatedTask(case) = self.mode else {
            return self.invoke(call).await.map(ToolTaskStart::Completed);
        };
        self.entered.fetch_add(1, Ordering::SeqCst);
        let mut handle = ToolTaskHandle {
            owner: "fixture".into(),
            binding: "echo".into(),
            task_id: "accepted-remote-task".into(),
            poll_interval_ms: None,
        };
        match case {
            0 => {}
            1 => handle.owner.clear(),
            2 => handle.owner = " \t".into(),
            3 => handle.binding.clear(),
            4 => handle.binding = " \t".into(),
            5 => handle.task_id.clear(),
            6 => handle.task_id = " \t".into(),
            7 => handle.poll_interval_ms = Some(0),
            8 => handle.poll_interval_ms = Some(1),
            9 => handle.poll_interval_ms = Some(u64::MAX),
            10 => handle.owner = "\u{a0}".into(),
            11 => handle.binding = "\u{a0}".into(),
            12 => handle.task_id = "\u{a0}".into(),
            _ => unreachable!(),
        }
        Ok(ToolTaskStart::Pending(handle))
    }

    async fn poll_task(
        &self,
        call: &ToolCall,
        _: &ToolTaskHandle,
    ) -> Result<ToolTaskPoll, ToolError> {
        self.invoke(call.clone()).await.map(ToolTaskPoll::Completed)
    }

    async fn cancel_task(
        &self,
        call: &ToolCall,
        task: &ToolTaskHandle,
    ) -> Result<ToolTaskPoll, ToolError> {
        self.poll_task(call, task).await
    }
}

#[tokio::test]
async fn malformed_created_task_coordinates_veto_ack_and_repeated_creation() {
    // Causes: C1 start already accepted by the adapter; C2 owner/binding/task
    // identity is empty or whitespace; C3 poll delay is zero, absent or positive.
    // Effects: E1 valid Pending retains the exact handle and ordinary return;
    // E2 invalid post-dispatch coordinates => typed Indeterminate and monotonic
    // ACK veto; E3 another start in the same attempt cannot repeat the effect.
    // Rules H1=C1+!C2+valid C3=>E1; H2=C1+(C2|zero C3)=>E2+E3.
    // Shape validation remains the existing ToolTaskHandle authority. Unlike a
    // malformed *input*, this returned handle describes possibly live work;
    // neither a normal error nor local return proves that work terminated.
    for case in 0..=12 {
        let entered = Arc::new(AtomicUsize::new(0));
        let runtime = Arc::new(
            Runtime::new()
                .with_tool(Arc::new(ObservedTool {
                    mode: ObservedToolReturn::CreatedTask(case),
                    entered: entered.clone(),
                }))
                .with_gate(Arc::new(ConstGate(GateOutcome::Allow))),
        );
        let context = RuntimeRunContext::new();
        let latch = context.physical_quiescence.clone();
        let activation = activation();
        let prepared = PreparedToolExecutor::new(runtime, &activation.snapshot, context).unwrap();
        let call = ToolCall {
            call_id: "created".into(),
            tool_id: "echo".into(),
            arguments: serde_json::json!({}),
        };
        let state = Store::new();
        let start = || {
            prepared.start_task(
                &activation.run_id,
                &activation.thread_id,
                "created".into(),
                &call,
                &state,
            )
        };
        let result = start().await;
        let valid = matches!(case, 0 | 8 | 9);
        assert_eq!(latch.can_acknowledge_return(), valid, "H1/H2 case {case}");
        if valid {
            let ToolTaskStart::Pending(handle) = result.expect("H1") else {
                panic!("H1 pending task cannot become a completed result");
            };
            assert_eq!(handle.owner, "fixture");
            assert_eq!(handle.binding, "echo");
            assert_eq!(handle.task_id, "accepted-remote-task");
            assert_eq!(
                handle.poll_interval_ms,
                match case {
                    0 => None,
                    8 => Some(1),
                    _ => Some(u64::MAX),
                }
            );
        } else {
            assert!(
                matches!(result, Err(DetachedToolError::Indeterminate)),
                "H2 {case}"
            );
            assert!(
                matches!(start().await, Err(DetachedToolError::Indeterminate)),
                "H2 reentry {case}"
            );
        }
        assert_eq!(entered.load(Ordering::SeqCst), 1, "H1/H2 one creation");
    }
}

#[tokio::test]
async fn every_prepared_tool_action_preserves_return_evidence_and_drop_uncertainty() {
    // Decision table: action = invoke/start/poll/cancel x observation = unpolled,
    // definitive success/error, typed unknown, entered then dropped. R1 unpolled
    // => zero calls/no veto. R2 definitive return => one call/no veto. R3 unknown
    // => typed fatal error/veto. R4 drop after entry => veto. R3/R4 reusing the
    // same attempt => no second effect. A distinct context stays unaffected.
    for action in 0..4 {
        for mode in [
            ObservedToolReturn::Success,
            ObservedToolReturn::Failure,
            ObservedToolReturn::Unknown,
            ObservedToolReturn::Pending,
        ] {
            let entered = Arc::new(AtomicUsize::new(0));
            let runtime = Arc::new(
                Runtime::new()
                    .with_tool(Arc::new(ObservedTool {
                        mode,
                        entered: entered.clone(),
                    }))
                    .with_gate(Arc::new(ConstGate(GateOutcome::Allow))),
            );
            let context = RuntimeRunContext::new();
            let latch = context.physical_quiescence.clone();
            let independent = RuntimeRunContext::new();
            let activation = activation();
            let prepared =
                PreparedToolExecutor::new(runtime, &activation.snapshot, context).unwrap();
            let call = ToolCall {
                call_id: "observed".into(),
                tool_id: "echo".into(),
                arguments: serde_json::json!({"text": "observed"}),
            };
            let handle = ToolTaskHandle {
                owner: "fixture".into(),
                binding: "echo".into(),
                task_id: "existing".into(),
                poll_interval_ms: None,
            };
            let state = Store::new();
            let execute = || async {
                let run = &activation.run_id;
                let thread = &activation.thread_id;
                match action {
                    0 => prepared
                        .invoke(run, thread, "observed".into(), &call, &state)
                        .await
                        .map(|_| ()),
                    1 => prepared
                        .start_task(run, thread, "observed".into(), &call, &state)
                        .await
                        .map(|_| ()),
                    2 => prepared
                        .poll_task(run, thread, "observed".into(), &call, &handle, &state)
                        .await
                        .map(|_| ()),
                    _ => prepared
                        .cancel_task(run, thread, "observed".into(), &call, &handle, &state)
                        .await
                        .map(|_| ()),
                }
            };
            drop(execute());
            assert_eq!(entered.load(Ordering::SeqCst), 0, "R1");
            assert!(latch.can_acknowledge_return(), "R1");
            let uncertain = matches!(
                mode,
                ObservedToolReturn::Unknown | ObservedToolReturn::Pending
            );
            if matches!(mode, ObservedToolReturn::Pending) {
                let mut future = Box::pin(execute());
                assert!(
                    std::future::Future::poll(
                        future.as_mut(),
                        &mut std::task::Context::from_waker(std::task::Waker::noop())
                    )
                    .is_pending(),
                    "R4"
                );
                assert_eq!(entered.load(Ordering::SeqCst), 1, "R4 entered");
                drop(future);
            } else {
                let result = execute().await;
                assert_eq!(
                    matches!(result, Err(DetachedToolError::Indeterminate)),
                    uncertain,
                    "R2/R3 {action} {mode:?}"
                );
            }
            assert_eq!(
                latch.can_acknowledge_return(),
                !uncertain,
                "{action} {mode:?}"
            );
            assert!(
                independent.physical_quiescence.can_acknowledge_return(),
                "independent B"
            );
            if uncertain {
                assert!(
                    matches!(execute().await, Err(DetachedToolError::Indeterminate)),
                    "R3/R4 no reentry"
                );
            }
            assert_eq!(entered.load(Ordering::SeqCst), 1, "exactly one effect");
        }
    }
}

#[tokio::test]
async fn fresh_and_recovered_tool_uncertainty_use_the_same_terminal_decision() {
    // R1 fresh call / R2 committed Requested batch: each enters once, returns
    // typed unknown, commits Indeterminate, vetoes ACK, and never reinfers.
    // Requested recovery needs no replay permission because no prior entry was
    // recorded. This test does not grant a crash-recovery physical-slot bypass.
    use awaken_agent_contract::agent::state::StateKey;
    use awaken_tool_contract::tool_batch::{ActiveToolBatch, ToolBatch};
    for recovered in [false, true] {
        let entered = Arc::new(AtomicUsize::new(0));
        let model = Arc::new(ToolThenText::new());
        let runtime = Runtime::new()
            .with_llm(model.clone())
            .with_tool(Arc::new(ObservedTool {
                mode: ObservedToolReturn::Unknown,
                entered: entered.clone(),
            }))
            .with_gate(Arc::new(ConstGate(GateOutcome::Allow)));
        let activation = activation();
        let commit = Arc::new(MemoryCommitCoordinator::new(awaken_time::system_clock()));
        if recovered {
            let batch = ToolBatch::for_step(
                activation.run_id.clone(),
                0,
                [(
                    ToolCall {
                        call_id: "recovery".into(),
                        tool_id: "echo".into(),
                        arguments: serde_json::json!({"text": "recovery"}),
                    },
                    Default::default(),
                )],
            )
            .unwrap();
            awaken_agent_contract::thread::commit::coordinator::Coordinator::commit(
                commit.as_ref(),
                awaken_agent_contract::thread::commit::staged::ThreadCommit::assemble(
                    activation.thread_id.clone(),
                    awaken_agent_contract::thread::commit::staged::RunDisposition::running(
                        activation.run_id.clone(),
                    ),
                    true,
                    Vec::new(),
                    // Current Requested control carries the same original
                    // activation input as the fresh branch; no legacy upgrade.
                    vec![
                        awaken_runtime_contract::permission::RunToolCapability::write(&Some(
                            activation.tool_capability_narrowing(),
                        )),
                        ActiveToolBatch::write(&Some(batch)),
                    ],
                    Vec::new(),
                ),
            )
            .await
            .unwrap();
        }
        let context = RuntimeRunContext::new()
            .with_commit(commit.clone())
            .with_reader(commit.clone());
        let latch = context.physical_quiescence.clone();
        assert_eq!(
            runtime.execute(activation, context).await.unwrap(),
            RunState::Ended(EndCause::Indeterminate)
        );
        assert!(!latch.can_acknowledge_return());
        assert_eq!(entered.load(Ordering::SeqCst), 1);
        assert_eq!(model.calls.load(Ordering::SeqCst), usize::from(!recovered));
        assert!(
            commit
                .committed()
                .messages
                .iter()
                .all(|message| message.role != Role::Tool)
        );
    }
}

#[tokio::test]
async fn dropping_before_tool_ownership_admission_does_not_invent_an_effect() {
    // A1 ownership read is pending before tool entry; dropping that read => zero
    // effects and no physical uncertainty. Contrasts with R4 after entry above.
    struct PendingOwnership;
    #[async_trait::async_trait]
    impl awaken_runtime_contract::runtime_context::AttemptOwnershipVerifier for PendingOwnership {
        async fn verify_current(
            &self,
        ) -> Result<(), awaken_runtime_contract::runtime_context::AttemptOwnershipError> {
            std::future::pending().await
        }
    }
    let entered = Arc::new(AtomicUsize::new(0));
    let runtime = Arc::new(
        Runtime::new()
            .with_tool(Arc::new(ObservedTool {
                mode: ObservedToolReturn::Pending,
                entered: entered.clone(),
            }))
            .with_gate(Arc::new(ConstGate(GateOutcome::Allow))),
    );
    let mut context = RuntimeRunContext::new();
    context.ownership = Some(Arc::new(PendingOwnership));
    let latch = context.physical_quiescence.clone();
    let activation = activation();
    let prepared = PreparedToolExecutor::new(runtime, &activation.snapshot, context).unwrap();
    let call = ToolCall {
        call_id: "before-entry".into(),
        tool_id: "echo".into(),
        arguments: serde_json::json!({}),
    };
    let state = Store::new();
    let mut future = Box::pin(prepared.invoke(
        &activation.run_id,
        &activation.thread_id,
        "before-entry".into(),
        &call,
        &state,
    ));
    assert!(
        std::future::Future::poll(
            future.as_mut(),
            &mut std::task::Context::from_waker(std::task::Waker::noop())
        )
        .is_pending()
    );
    drop(future);
    assert_eq!(entered.load(Ordering::SeqCst), 0);
    assert!(latch.can_acknowledge_return());
}

#[async_trait::async_trait]
impl RawTool for PanickingTool {
    fn id(&self) -> &str {
        "echo"
    }
    async fn invoke(&self, _call: ToolCall) -> Result<ToolOutput, ToolError> {
        panic!("tool impl bug: a stray unwrap");
    }
}

#[tokio::test]
async fn a_panicking_tool_is_isolated_but_cannot_authorize_reinference_or_ack() {
    // P1 entered tool unwinds => logical Indeterminate + physical veto, no
    // fabricated completed tool message and no second model call. Ordinary
    // returned errors retain the separate model-visible test above.
    let model = Arc::new(ToolThenText::new());
    let runtime = Runtime::new()
        .with_llm(model.clone())
        .with_tool(Arc::new(PanickingTool))
        .with_gate(Arc::new(ConstGate(GateOutcome::Allow)));

    let commit = Arc::new(MemoryCommitCoordinator::new(awaken_time::system_clock()));
    let context = RuntimeRunContext::new().with_commit(commit.clone());
    let quiescence = context.physical_quiescence.clone();

    let outcome = runtime.execute(activation(), context).await.expect("runs");
    assert_eq!(outcome, RunState::Ended(EndCause::Indeterminate));
    assert!(!quiescence.can_acknowledge_return());
    assert_eq!(model.calls.load(Ordering::SeqCst), 1);

    let committed = commit.committed();
    assert!(
        committed.messages.iter().all(|m| m.role != Role::Tool),
        "a panic is not a completed tool result"
    );
}

#[tokio::test]
async fn returned_tool_cannot_hide_an_inline_participants_quiescence_veto() {
    // Causes: C1 an inline participant shares this attempt's monotonic veto;
    // C2 the outer tool returns success or an ordinary model-visible error;
    // C3 the previous MODEL operation has positive terminal evidence.
    // R1 !C1 + either C2 -> normal second inference and NaturalEnd.
    // R2 C1 + either C2 + C3 -> Indeterminate, one inference, retained veto.
    // The previous model's positive receipt cannot certify a different child.
    // Exercise real Native tool/step dispatch and committed model evidence;
    // do not substitute a failed tool Future for the independent child veto.
    struct InlineParticipant {
        evidence: awaken_runtime_contract::runtime_context::AttemptQuiescence,
        uncertain: bool,
        ordinary_error: bool,
    }
    struct AdmissionCounter(AtomicUsize);
    #[async_trait::async_trait]
    impl awaken_runtime_contract::llm::ModelRequestGate for AdmissionCounter {
        async fn admit_model_request(
            &self,
            _: awaken_runtime_contract::llm::ModelRequestAdmissionRequest,
        ) -> awaken_runtime_contract::llm::Result<awaken_runtime_contract::llm::ModelRequestAdmission>
        {
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok(awaken_runtime_contract::llm::ModelRequestAdmission::Admit)
        }
    }
    #[async_trait::async_trait]
    impl RawTool for InlineParticipant {
        fn id(&self) -> &str {
            "echo"
        }
        async fn invoke(&self, call: ToolCall) -> Result<ToolOutput, ToolError> {
            if self.uncertain {
                self.evidence.mark_uncertain();
            }
            if self.ordinary_error {
                Err(ToolError::DefinitiveFailure(
                    "outer tool returned an error".into(),
                ))
            } else {
                Ok(ToolOutput::ok(call.call_id, "outer tool returned"))
            }
        }
    }
    for uncertain in [false, true] {
        for ordinary_error in [false, true] {
            let model = Arc::new(ToolThenText::new());
            let commit = Arc::new(MemoryCommitCoordinator::new(awaken_time::system_clock()));
            let admissions = Arc::new(AdmissionCounter(AtomicUsize::new(0)));
            let context = RuntimeRunContext::new()
                .with_commit(commit.clone())
                .with_reader(commit.clone())
                .with_model_request_gate(admissions.clone());
            let evidence = context.physical_quiescence.clone();
            let runtime = Runtime::new()
                .with_llm(model.clone())
                .with_tool(Arc::new(InlineParticipant {
                    evidence: evidence.clone(),
                    uncertain,
                    ordinary_error,
                }))
                .with_gate(Arc::new(ConstGate(GateOutcome::Allow)));
            let result = runtime.execute(activation(), context).await.unwrap();
            assert_eq!(
                model.calls.load(Ordering::SeqCst),
                if uncertain { 1 } else { 2 },
                "R1/R2 uncertain={uncertain}, ordinary_error={ordinary_error}"
            );
            assert_eq!(
                result,
                RunState::Ended(if uncertain {
                    EndCause::Indeterminate
                } else {
                    EndCause::NaturalEnd
                })
            );
            assert_eq!(evidence.can_acknowledge_return(), !uncertain);
            assert_eq!(
                admissions.0.load(Ordering::SeqCst),
                if uncertain { 1 } else { 2 },
                "R2 must not admit another logical request or hide uncertainty behind quota pause"
            );
        }
    }
}

#[tokio::test]
async fn participant_veto_during_model_admission_waits_prevents_actual_provider_entry() {
    use awaken_agent_contract::agent::state::StateKey;
    use awaken_runtime_contract::model_operation::{
        ActiveModelOperation, ModelExecutionEvidence, ModelOperationPhase,
    };
    use awaken_runtime_contract::runtime_context::{
        AttemptOwnershipError, AttemptOwnershipVerifier, AttemptQuiescence,
    };
    // Decision table: V0 no veto -> normal inference; V1 veto present before
    // Runtime recovery; V2 first ownership await (before intent); V3 ownership
    // await after the Entered intent committed. V1-V3 -> zero provider entries,
    // logical Indeterminate and no ACK. V3 retains Entered/Unknown rather than
    // inventing a return receipt. The gate inspects actual committed evidence,
    // not an assumed number of scheduler polls, sleeps or ownership calls.
    struct Ownership {
        at: u8,
        commit: Arc<MemoryCommitCoordinator>,
        evidence: AttemptQuiescence,
        triggered: AtomicUsize,
    }
    #[async_trait::async_trait]
    impl AttemptOwnershipVerifier for Ownership {
        async fn verify_current(&self) -> Result<(), AttemptOwnershipError> {
            let operation = ActiveModelOperation::load(&awaken_store_inmem::replay_state(
                &self.commit.committed(),
            ))
            .unwrap();
            if self.at == 2
                || (self.at == 3
                    && operation.is_some_and(|op| op.phase == ModelOperationPhase::Entered))
            {
                tokio::task::yield_now().await;
                self.triggered.fetch_add(1, Ordering::SeqCst);
                self.evidence.mark_uncertain();
            }
            Ok(()) // ownership and physical evidence are independent facts
        }
    }
    for at in 0..=3 {
        let model = Arc::new(ToolThenText::new());
        let commit = Arc::new(MemoryCommitCoordinator::new(awaken_time::system_clock()));
        let mut context = RuntimeRunContext::new()
            .with_commit(commit.clone())
            .with_reader(commit.clone());
        let evidence = context.physical_quiescence.clone();
        if at == 1 {
            evidence.mark_uncertain();
        }
        let ownership = Arc::new(Ownership {
            at,
            commit: commit.clone(),
            evidence: evidence.clone(),
            triggered: AtomicUsize::new(0),
        });
        context.ownership = Some(ownership.clone());
        let runtime = Runtime::new()
            .with_llm(model.clone())
            .with_tool(Arc::new(EchoTool {
                ran: Arc::new(AtomicUsize::new(0)),
            }))
            .with_gate(Arc::new(ConstGate(GateOutcome::Allow)));
        let result = runtime.execute(activation(), context).await.unwrap();
        assert_eq!(
            result,
            RunState::Ended(if at == 0 {
                EndCause::NaturalEnd
            } else {
                EndCause::Indeterminate
            }),
            "V{at}"
        );
        assert_eq!(
            model.calls.load(Ordering::SeqCst),
            if at == 0 { 2 } else { 0 },
            "V{at}"
        );
        assert_eq!(evidence.can_acknowledge_return(), at == 0, "V{at}");
        assert_eq!(
            ownership.triggered.load(Ordering::SeqCst) > 0,
            at >= 2,
            "V{at} boundary actually reached"
        );
        let operation =
            ActiveModelOperation::load(&awaken_store_inmem::replay_state(&commit.committed()))
                .unwrap();
        match at {
            // The executor returned a complete response, so Runtime records
            // the receipt that response carries -- not a locally chosen class.
            0 => assert_eq!(
                operation.unwrap().execution,
                ModelExecutionEvidence::Terminated(
                    awaken_runtime_contract::model_operation::TerminalReceipt::from_response_envelope(
                        awaken_runtime_contract::model_operation::ResponseEnvelope::CompleteBody
                    )
                )
            ),
            3 => {
                let operation = operation.unwrap();
                assert_eq!(operation.phase, ModelOperationPhase::Entered);
                assert_eq!(operation.execution, ModelExecutionEvidence::Unknown);
            }
            _ => assert!(operation.is_none()),
        }
    }
}

/// Captures the tool schemas the model receives so we can assert the real
/// descriptor schema (not a placeholder) reaches inference (A2).
struct CaptureTools {
    seen: Arc<std::sync::Mutex<Vec<awaken_runtime_contract::resolved::ToolDescriptor>>>,
}

#[async_trait::async_trait]
impl LlmExecutor for CaptureTools {
    async fn infer(
        &self,
        request: ChatRequest,
    ) -> awaken_runtime_contract::llm::Result<ChatResponse> {
        *self.seen.lock().unwrap() = request.tools.clone();
        Ok(ChatResponse {
            output: AssistantOutput::text("done".to_string()),
            usage: None,
            stop_reason: None,
        })
    }
}

#[tokio::test]
async fn real_tool_schema_is_projected_to_the_model() {
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let runtime = Runtime::new().with_llm(Arc::new(CaptureTools { seen: seen.clone() }));

    runtime
        .execute(activation(), RuntimeRunContext::new())
        .await
        .expect("runs");

    let tools = seen.lock().unwrap().clone();
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0].id, "echo");
    assert_eq!(tools[0].description, "Echo the text argument back");
    assert_eq!(tools[0].parameters["properties"]["text"]["type"], "string");
}

#[tokio::test]
async fn gate_set_result_skips_execution_and_stages_supplied_result() {
    let ran = Arc::new(AtomicUsize::new(0));
    let runtime = Runtime::new()
        .with_llm(Arc::new(ToolThenText::new()))
        .with_tool(Arc::new(EchoTool { ran: ran.clone() }))
        .with_gate(Arc::new(ConstGate(GateOutcome::SetResult(
            awaken_tool_contract::tool::ToolOutput::ok("call-1", "injected"),
        ))));

    let commit = Arc::new(MemoryCommitCoordinator::new(awaken_time::system_clock()));
    let context = RuntimeRunContext::new().with_commit(commit.clone());

    runtime.execute(activation(), context).await.expect("runs");
    assert_eq!(
        ran.load(Ordering::SeqCst),
        0,
        "set-result must skip execution"
    );
    assert!(
        commit
            .committed()
            .messages
            .iter()
            .any(|m| m.role == Role::Tool && m.text_content() == "injected")
    );
}

/// Always asks for a tool call and never ends with text, so the loop runs to
/// its step ceiling.
struct AlwaysToolCall;

struct ReusedProviderCall {
    turns: AtomicUsize,
}

#[async_trait::async_trait]
impl LlmExecutor for ReusedProviderCall {
    async fn infer(
        &self,
        _request: ChatRequest,
    ) -> awaken_runtime_contract::llm::Result<ChatResponse> {
        let turn = self.turns.fetch_add(1, Ordering::SeqCst);
        let output = if turn < 2 {
            AssistantOutput::from_tool_calls(vec![ToolCall {
                call_id: "voice-final".into(),
                tool_id: "echo".into(),
                arguments: serde_json::json!({ "text": format!("turn-{turn}") }),
            }])
        } else {
            AssistantOutput::text("complete")
        };
        Ok(ChatResponse {
            output,
            usage: None,
            stop_reason: None,
        })
    }
}

#[tokio::test]
async fn provider_call_id_reused_across_steps_commits_distinct_tool_results() {
    // Causes: C1 a provider reuses one response-local call id in two valid
    // assistant Steps; C2 each step returns different content; C3 one Run and
    // Thread commit both results. Effects: E1 both effects execute once; E2
    // both result messages persist with distinct IDs; E3 content and model
    // correlation call ids stay intact. Decision table: R1=C1+C2+C3=>E1-E3;
    // R2=one call/step is covered by allowed_tool_call_executes_and_feeds_result_back.
    let ran = Arc::new(AtomicUsize::new(0));
    let runtime = Runtime::new()
        .with_llm(Arc::new(ReusedProviderCall {
            turns: AtomicUsize::new(0),
        }))
        .with_tool(Arc::new(EchoTool { ran: ran.clone() }))
        .with_gate(Arc::new(ConstGate(GateOutcome::Allow)));
    let commit = Arc::new(MemoryCommitCoordinator::new(awaken_time::system_clock()));
    let outcome = runtime
        .execute(
            activation(),
            RuntimeRunContext::new().with_commit(commit.clone()),
        )
        .await
        .unwrap();
    assert_eq!(outcome, RunState::Ended(EndCause::NaturalEnd));
    assert_eq!(ran.load(Ordering::SeqCst), 2, "R1/E1");
    let results = commit
        .committed()
        .messages
        .into_iter()
        .filter(|message| message.role == Role::Tool)
        .collect::<Vec<_>>();
    assert_eq!(results.len(), 2, "R1/E2");
    assert_ne!(results[0].id, results[1].id, "R1/E2");
    assert!(
        results[0].id.is_tool_result_for_call("voice-final"),
        "R1/E3"
    );
    assert!(
        results[1].id.is_tool_result_for_call("voice-final"),
        "R1/E3"
    );
    assert!(results[0].text_content().contains("turn-0"), "R1/E3");
    assert!(results[1].text_content().contains("turn-1"), "R1/E3");
}

#[tokio::test]
async fn provider_call_id_reused_across_runs_keeps_both_committed_results() {
    // Causes: C1 two Runs share one Thread; C2 the provider reuses call-1 in
    // each Run; C3 each Run supplies a different user input. Effects: E1 both
    // Runs end normally; E2 two distinct durable result ids retain call-1 as
    // model correlation; E3 the effects execute twice, once per Run. Decision
    // table: R1=C1+C2+C3=>E1-E3; one Run is covered by the allowed-call test.
    let ran = Arc::new(AtomicUsize::new(0));
    let commit = Arc::new(MemoryCommitCoordinator::new(awaken_time::system_clock()));
    for (run, input) in [("run-1", "message-1"), ("run-2", "message-2")] {
        let runtime = Runtime::new()
            .with_llm(Arc::new(ToolThenText::new()))
            .with_tool(Arc::new(EchoTool { ran: ran.clone() }))
            .with_gate(Arc::new(ConstGate(GateOutcome::Allow)));
        let mut activation = activation();
        activation.run_id = RunId(run.into());
        activation.input[0].id = MessageId(input.into());
        assert_eq!(
            runtime
                .execute(
                    activation,
                    RuntimeRunContext::new().with_commit(commit.clone()),
                )
                .await
                .unwrap(),
            RunState::Ended(EndCause::NaturalEnd),
            "R1/E1"
        );
    }
    let results = commit
        .committed()
        .messages
        .into_iter()
        .filter(|message| message.role == Role::Tool)
        .collect::<Vec<_>>();
    assert_eq!(ran.load(Ordering::SeqCst), 2, "R1/E3");
    assert_eq!(results.len(), 2, "R1/E2");
    assert_ne!(results[0].id, results[1].id, "R1/E2");
    assert!(
        results
            .iter()
            .all(|message| message.id.is_tool_result_for_call("call-1")),
        "R1/E2"
    );
}

#[async_trait::async_trait]
impl LlmExecutor for AlwaysToolCall {
    async fn infer(
        &self,
        _request: ChatRequest,
    ) -> awaken_runtime_contract::llm::Result<ChatResponse> {
        Ok(ChatResponse {
            output: AssistantOutput::from_tool_calls(vec![ToolCall {
                call_id: "call-loop".to_string(),
                tool_id: "echo".to_string(),
                arguments: serde_json::json!({"text": "again"}),
            }]),
            usage: None,
            stop_reason: None,
        })
    }
}

/// Uses tools while they are offered, then obeys the runtime's reserved final
/// request and returns a natural response.
struct ToolUntilFinalRequest {
    calls: AtomicUsize,
    saw_final_request: AtomicUsize,
}

#[async_trait::async_trait]
impl LlmExecutor for ToolUntilFinalRequest {
    async fn infer(
        &self,
        request: ChatRequest,
    ) -> awaken_runtime_contract::llm::Result<ChatResponse> {
        let n = self.calls.fetch_add(1, Ordering::SeqCst);
        let final_request = request.messages.iter().any(|message| {
            message.role == Role::System
                && extract_text(&message.content).contains("final inference step")
        });
        let output = if final_request {
            self.saw_final_request.fetch_add(1, Ordering::SeqCst);
            assert!(!request.tools.is_empty(), "T2/E1 typed tool protocol");
            AssistantOutput::text("final evidence")
        } else {
            AssistantOutput::from_tool_calls(vec![ToolCall {
                call_id: format!("call-final-{n}"),
                tool_id: "echo".to_string(),
                arguments: serde_json::json!({"text": "collect"}),
            }])
        };
        Ok(ChatResponse {
            output,
            usage: None,
            stop_reason: None,
        })
    }
}

#[tokio::test]
async fn a_loop_that_never_ends_naturally_terminates_on_the_step_ceiling() {
    let ran = Arc::new(AtomicUsize::new(0));
    let runtime = Runtime::new()
        .with_llm(Arc::new(AlwaysToolCall))
        .with_tool(Arc::new(EchoTool { ran: ran.clone() }))
        .with_gate(Arc::new(ConstGate(GateOutcome::Allow)));

    let commit = Arc::new(MemoryCommitCoordinator::new(awaken_time::system_clock()));
    let context = RuntimeRunContext::new().with_commit(commit.clone());

    // The run ends on the step-ceiling guard, recorded as a single MaxSteps
    // authority — not mislabelled NaturalEnd, and carrying no fault.
    let outcome = runtime.execute(activation(), context).await.expect("runs");
    assert_eq!(outcome, RunState::Ended(EndCause::MaxSteps));
    assert_eq!(
        commit.committed().latest_run.unwrap().state,
        RunState::Ended(EndCause::MaxSteps)
    );
    assert!(
        ran.load(Ordering::SeqCst) >= 1,
        "the tool did run each step"
    );
}

/// Same fixture as `activation`, but with the agent's step ceiling overridden.
fn activation_with_steps(max_steps: usize) -> RunActivation {
    let mut activation = activation();
    activation.snapshot.resolved_spec.max_steps = Some(max_steps);
    activation
}

#[tokio::test]
async fn the_configured_step_ceiling_is_honored() {
    // Final-step protocol decision table. Causes: C1 a bounded Run reaches its
    // last inference with configured tools; C2 the model attempts one more typed
    // tool call. Effects: E1 preserve the typed protocol; E2 execute no final
    // call; E3 end exactly as MaxSteps. Rule T1=C1+C2=>E1+E2+E3. Hiding schemas
    // is forbidden because providers may serialize the same intent as text.
    let ran = Arc::new(AtomicUsize::new(0));
    let runtime = Runtime::new()
        .with_llm(Arc::new(AlwaysToolCall))
        .with_tool(Arc::new(EchoTool { ran: ran.clone() }))
        .with_gate(Arc::new(ConstGate(GateOutcome::Allow)));

    let context = RuntimeRunContext::new();
    // The loop never ends naturally; it must stop at exactly the configured
    // ceiling (3), not the previously hard-coded 16.
    let outcome = runtime
        .execute(activation_with_steps(3), context)
        .await
        .expect("runs");
    assert_eq!(outcome, RunState::Ended(EndCause::MaxSteps));
    assert_eq!(
        ran.load(Ordering::SeqCst),
        2,
        "the final inference allowance never executes another tool"
    );
}

#[tokio::test]
async fn the_last_step_is_reserved_for_a_natural_final_response() {
    // C3 the model follows the final instruction. E4 the advertised tool schema
    // remains protocol-visible while text closes naturally. Rule
    // T2=C1+C3=>E1+E4, with no tool execution on the final step.
    let ran = Arc::new(AtomicUsize::new(0));
    let llm = Arc::new(ToolUntilFinalRequest {
        calls: AtomicUsize::new(0),
        saw_final_request: AtomicUsize::new(0),
    });
    let runtime = Runtime::new()
        .with_llm(llm.clone())
        .with_tool(Arc::new(EchoTool { ran: ran.clone() }))
        .with_gate(Arc::new(ConstGate(GateOutcome::Allow)));

    let outcome = runtime
        .execute(activation_with_steps(3), RuntimeRunContext::new())
        .await
        .expect("runs");

    assert_eq!(outcome, RunState::Ended(EndCause::NaturalEnd));
    assert_eq!(llm.calls.load(Ordering::SeqCst), 3);
    assert_eq!(llm.saw_final_request.load(Ordering::SeqCst), 1);
    assert_eq!(ran.load(Ordering::SeqCst), 2);
}

/// First response interleaves a text block and a tool-call block; the second ends.
struct InterleavedThenText {
    calls: AtomicUsize,
}

#[async_trait::async_trait]
impl LlmExecutor for InterleavedThenText {
    async fn infer(
        &self,
        _request: ChatRequest,
    ) -> awaken_runtime_contract::llm::Result<ChatResponse> {
        let n = self.calls.fetch_add(1, Ordering::SeqCst);
        let output = if n == 0 {
            AssistantOutput::from_blocks(vec![
                ContentBlock::text("let me check that"),
                ContentBlock::tool_use("call-1", "echo", serde_json::json!({"text": "ping"})),
            ])
        } else {
            AssistantOutput::text("all done")
        };
        Ok(ChatResponse {
            output,
            usage: None,
            stop_reason: None,
        })
    }
}

/// Cause/effect design: C1 the first assistant response interleaves Text then one
/// ToolUse; C2 the gate allows the registered tool; C3 the next response closes
/// naturally. Effects: E1 the tool executes once; E2 the Run ends naturally; E3
/// the first committed assistant message retains both block kinds and its text.
/// Decision rule I1=C1+C2+C3=>E1+E2+E3.
/// Constraints/invariants: Text and ToolUse remain ordered blocks of one
/// assistant message; execution does not split them into parallel responses.
#[tokio::test]
async fn an_assistant_step_interleaves_text_and_a_tool_call() {
    let ran = Arc::new(AtomicUsize::new(0));
    let runtime = Runtime::new()
        .with_llm(Arc::new(InterleavedThenText {
            calls: AtomicUsize::new(0),
        }))
        .with_tool(Arc::new(EchoTool { ran: ran.clone() }))
        .with_gate(Arc::new(ConstGate(GateOutcome::Allow)));

    let commit = Arc::new(MemoryCommitCoordinator::new(awaken_time::system_clock()));
    let context = RuntimeRunContext::new().with_commit(commit.clone());

    let outcome = runtime.execute(activation(), context).await.expect("runs");
    assert_eq!(outcome, RunState::Ended(EndCause::NaturalEnd));
    assert_eq!(
        ran.load(Ordering::SeqCst),
        1,
        "the interleaved tool call runs"
    );

    // The first assistant response committed BOTH a text block and a tool-use block,
    // in one message — text and a tool request interleaved.
    let committed = commit.committed();
    let first = committed
        .messages
        .iter()
        .find(|m| m.role == Role::Assistant)
        .expect("an assistant response is committed");
    assert!(
        first
            .content
            .iter()
            .any(|b| matches!(b, ContentBlock::Text { .. })),
        "the response keeps its text block"
    );
    assert!(
        first
            .content
            .iter()
            .any(|b| matches!(b, ContentBlock::ToolUse { .. })),
        "the response keeps its tool-use block"
    );
    assert_eq!(first.text_content(), "let me check that");
}

#[tokio::test]
async fn a_tool_call_streams_to_the_live_sink() {
    let ran = Arc::new(AtomicUsize::new(0));
    let runtime = Runtime::new()
        .with_llm(Arc::new(InterleavedThenText {
            calls: AtomicUsize::new(0),
        }))
        .with_tool(Arc::new(EchoTool { ran: ran.clone() }))
        .with_gate(Arc::new(ConstGate(GateOutcome::Allow)));

    let commit = Arc::new(MemoryCommitCoordinator::new(awaken_time::system_clock()));
    let sink = Arc::new(MemoryStreamSink::new());
    let context = RuntimeRunContext::new()
        .with_commit(commit.clone())
        .with_stream_sink(sink.clone());

    let outcome = runtime.execute(activation(), context).await.expect("runs");
    assert_eq!(outcome, RunState::Ended(EndCause::NaturalEnd));

    // The tool call surfaced on the live stream as the run produced it, as
    // `ToolCallDelta` fragments whose args concatenate to the full input JSON.
    let streamed: Vec<_> = sink
        .events()
        .into_iter()
        .filter_map(|e| match e.kind {
            AgentEvent::Delta(Delta::ToolCallDelta {
                name, args_delta, ..
            }) => Some((name, args_delta)),
            _ => None,
        })
        .collect();
    assert!(!streamed.is_empty());
    assert!(streamed.iter().all(|(id, _)| id == "echo"));
    let joined: String = streamed.iter().map(|(_, d)| d.as_str()).collect();
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&joined).unwrap(),
        serde_json::json!({"text": "ping"})
    );
}

#[tokio::test]
async fn permission_gate_participation_counts_pending_and_preserves_unknown_on_drop() {
    struct ProbeGate {
        entered: Arc<tokio::sync::Notify>,
        mode: u8,
    }
    #[async_trait::async_trait]
    impl ToolGateHook for ProbeGate {
        fn id(&self) -> &str {
            "probe"
        }
        async fn gate(&self, _: &ToolCall, _: &Store) -> GateDecision {
            self.entered.notify_one();
            match self.mode {
                0 => GateDecision::plugin_gate(GateOutcome::Allow),
                1 => std::future::pending().await,
                _ => panic!("gate failure after entry"),
            }
        }
    }
    // C1 gate returns/pends/unwinds; C2 the tool has not entered yet. R1 normal
    // return => one tool and natural end. R2 pending => active participant, no
    // ACK, but nested execution remains admitted until closure. R3 drop/unwind
    // => Unknown and zero tool effects. Covers the actual fresh Native gate,
    // not merely direct calls to AttemptQuiescence.
    for mode in 0..3 {
        let entered = Arc::new(tokio::sync::Notify::new());
        let tools = Arc::new(AtomicUsize::new(0));
        let runtime = Runtime::new()
            .with_llm(Arc::new(ToolThenText::new()))
            .with_tool(Arc::new(EchoTool { ran: tools.clone() }))
            .with_gate(Arc::new(ProbeGate {
                entered: entered.clone(),
                mode,
            }));
        let context = RuntimeRunContext::new();
        let evidence = context.physical_quiescence.clone();
        let task = tokio::spawn(async move { runtime.execute(activation(), context).await });
        tokio::time::timeout(std::time::Duration::from_secs(5), entered.notified())
            .await
            .unwrap();
        if mode == 1 {
            assert!(!evidence.can_acknowledge_return(), "R2 pending gate");
            assert!(evidence.permits_execution(), "R2 pending is not Unknown");
            task.abort();
        }
        let result = task.await;
        match mode {
            0 => assert_eq!(
                result.unwrap().unwrap(),
                RunState::Ended(EndCause::NaturalEnd)
            ),
            1 => assert!(result.unwrap_err().is_cancelled()),
            _ => assert!(result.unwrap_err().is_panic()),
        }
        assert_eq!(
            tools.load(Ordering::SeqCst),
            usize::from(mode == 0),
            "R1/R3 tool effects"
        );
        assert_eq!(
            evidence.close_and_wait().await,
            mode == 0,
            "R1/R3 return proof"
        );
    }
}
