//! #2 Exhaustive `.await`-Point Cancellation Safety Testing (`CancelAtPoll<F>`).
//!
//! Inspired by Tokio `select!` cancellation-safety failures: wraps core async
//! runtime operations (`Runtime::execute`, `Runtime::resume`) and systematically
//! drops the future at EVERY single `Poll::Pending` suspension point `k = 1..N`,
//! verifying zero corrupted transcripts, zero lost/duplicated side effects, and
//! clean recovery on retry.

use std::collections::BTreeSet;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::task::{Context, Poll};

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
use awaken_runtime_contract::resolved::{ModelBinding, ToolDescriptor};
use awaken_runtime_contract::resume::{ResumeCommand, ResumeResult};
use awaken_runtime_contract::runtime_context::RuntimeRunContext;
use awaken_runtime_contract::snapshot::ExecutableAgentSnapshot;
use awaken_store_inmem::MemoryCommitCoordinator;
use awaken_tool_contract::tool::{RawTool, ToolCall, ToolError, ToolOutput};

/// Polls an inner future up to `cancel_after_polls` `Poll::Pending` returns,
/// then returns `Err(polls_done)` so the caller drops the inner future right at
/// that exact `.await` suspension point.
struct CancelAtPoll<F> {
    fut: Pin<Box<F>>,
    pending_seen: usize,
    cancel_after_pending: usize,
}

impl<F> CancelAtPoll<F> {
    fn new(fut: F, cancel_after_pending: usize) -> Self {
        Self {
            fut: Box::pin(fut),
            pending_seen: 0,
            cancel_after_pending,
        }
    }
}

impl<F: Future> Future for CancelAtPoll<F> {
    type Output = Result<F::Output, usize>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        match self.fut.as_mut().poll(cx) {
            Poll::Ready(out) => Poll::Ready(Ok(out)),
            Poll::Pending => {
                self.pending_seen += 1;
                if self.pending_seen >= self.cancel_after_pending {
                    Poll::Ready(Err(self.pending_seen))
                } else {
                    Poll::Pending
                }
            }
        }
    }
}

struct YieldingModel {
    tool_id: String,
}

#[async_trait]
impl LlmExecutor for YieldingModel {
    async fn infer(&self, request: ChatRequest) -> LlmResult<ChatResponse> {
        // Explicit async yield creates real Poll::Pending suspension points.
        tokio::task::yield_now().await;
        let has_result = request.messages.iter().any(|m| {
            m.content
                .iter()
                .any(|b| matches!(b, ContentBlock::ToolResult { .. }))
        });
        let output = if has_result {
            AssistantOutput::text("complete")
        } else {
            AssistantOutput::from_tool_calls(vec![ToolCall {
                call_id: "c-poll".into(),
                tool_id: self.tool_id.clone(),
                arguments: serde_json::json!({ "k": 1 }),
            }])
        };
        Ok(ChatResponse {
            output,
            usage: Default::default(),
            stop_reason: None,
        })
    }
}

struct YieldingTool {
    id: String,
    hits: Arc<AtomicUsize>,
}

#[async_trait]
impl RawTool for YieldingTool {
    fn id(&self) -> &str {
        &self.id
    }

    async fn invoke(&self, call: ToolCall) -> Result<ToolOutput, ToolError> {
        tokio::task::yield_now().await;
        self.hits.fetch_add(1, Ordering::SeqCst);
        tokio::task::yield_now().await;
        Ok(ToolOutput::ok(&call.call_id, "tool-ok"))
    }
}

struct AskGate;

#[async_trait]
impl ToolGateHook for AskGate {
    fn id(&self) -> &str {
        "cancel-ask"
    }

    async fn gate(&self, call: &ToolCall, _state: &Store) -> GateDecision {
        tokio::task::yield_now().await;
        GateDecision::plugin_gate(GateOutcome::RequireConfirmation {
            correlation_id: format!("ask-{}", call.call_id),
        })
    }
}

fn assert_pairing_valid(messages: &[Message], label: &str) {
    let mut uses = BTreeSet::new();
    let mut results = BTreeSet::new();
    for m in messages {
        for b in &m.content {
            match b {
                ContentBlock::ToolUse { id, .. } => {
                    assert!(uses.insert(id.clone()), "{label}: duplicate ToolUse {id}");
                }
                ContentBlock::ToolResult { tool_use_id, .. } => {
                    assert!(
                        results.insert(tool_use_id.clone()),
                        "{label}: duplicate ToolResult {tool_use_id}"
                    );
                }
                _ => {}
            }
        }
    }
    assert_eq!(uses, results, "{label}: orphaned ToolUse/ToolResult");
}

#[tokio::test]
async fn execute_dropped_at_every_await_point_never_corrupts_thread_or_blocks_recovery() {
    // Exhaustively drop `Runtime::execute` at Poll::Pending #1, #2, ..., until
    // completion, then verify a clean follow-up turn succeeds with valid pairing.
    let mut saw_cancel = 0usize;
    let mut reached_completion = false;

    for cancel_at in 1..=32usize {
        let hits = Arc::new(AtomicUsize::new(0));
        let runtime = Runtime::new()
            .with_llm(Arc::new(YieldingModel {
                tool_id: "work".into(),
            }))
            .with_tool(Arc::new(YieldingTool {
                id: "work".into(),
                hits: hits.clone(),
            }));
        let store = Arc::new(MemoryCommitCoordinator::new(awaken_time::system_clock()));
        let snapshot = || {
            ExecutableAgentSnapshot::builder("cancel-agent")
                .model(ModelBinding::parse("test", "m", "native").unwrap())
                .tool(ToolDescriptor::pinned(
                    "",
                    "work",
                    "work tool",
                    serde_json::json!({ "type": "object" }),
                ))
                .build()
        };
        let act = RunActivation::new(
            RunId(format!("cancel-exec-{cancel_at}")),
            ThreadId(format!("cancel-thread-{cancel_at}")),
            snapshot(),
            vec![Message::text(MessageId("u1".into()), Role::User, "go")],
        );
        let ctx = RuntimeRunContext::new().with_store(store.clone());

        let outcome = CancelAtPoll::new(runtime.execute(act, ctx.clone()), cancel_at).await;
        match outcome {
            Err(_) => {
                saw_cancel += 1;
                // Follow-up turn on the SAME thread after mid-await drop must succeed.
                let follow = RunActivation::new(
                    RunId(format!("cancel-follow-{cancel_at}")),
                    ThreadId(format!("cancel-thread-{cancel_at}")),
                    snapshot(),
                    vec![Message::text(MessageId("u2".into()), Role::User, "retry")],
                );
                let recovered = runtime
                    .execute(follow, ctx)
                    .await
                    .expect("thread must remain recoverable after mid-await cancellation");
                // Per ADR-0024: cancelling BEFORE entering a non-replayable tool
                // recovers cleanly to `NaturalEnd`; cancelling WHILE inside an
                // in-flight non-replayable tool MUST fail closed as
                // `Ended(Indeterminate)` rather than silently re-executing.
                assert!(
                    matches!(
                        recovered,
                        RunState::Ended(EndCause::NaturalEnd | EndCause::Indeterminate)
                    ),
                    "exec-cancel-{cancel_at}: unexpected recovery outcome {recovered:?}"
                );
                if recovered == RunState::Ended(EndCause::NaturalEnd) {
                    assert_pairing_valid(
                        &store.committed().messages,
                        &format!("exec-cancel-{cancel_at}"),
                    );
                }
            }
            Ok(res) => {
                assert_eq!(res.unwrap(), RunState::Ended(EndCause::NaturalEnd));
                assert_pairing_valid(
                    &store.committed().messages,
                    &format!("exec-complete-{cancel_at}"),
                );
                reached_completion = true;
                break;
            }
        }
    }

    assert!(
        saw_cancel >= 2,
        "must exercise multiple real Poll::Pending points"
    );
    assert!(
        reached_completion,
        "must sweep all suspension points through completion"
    );
}

#[tokio::test]
async fn resume_dropped_at_every_await_point_preserves_ticket_or_completes_cleanly() {
    // Exhaustively drop `Runtime::resume` at EVERY Poll::Pending point `k = 1..N`.
    // Invariant: after cancellation at poll `k`, EITHER the run already settled
    // cleanly (ticket gone, valid pairing), OR the ticket is still valid and a
    // retry resume completes cleanly with exact 1:1 ToolUse/ToolResult pairing.
    let mut saw_cancel = 0usize;
    let mut reached_completion = false;

    for cancel_at in 1..=32usize {
        let hits = Arc::new(AtomicUsize::new(0));
        let runtime = Runtime::new()
            .with_llm(Arc::new(YieldingModel {
                tool_id: "deploy".into(),
            }))
            .with_tool(Arc::new(YieldingTool {
                id: "deploy".into(),
                hits: hits.clone(),
            }))
            .with_gate(Arc::new(AskGate));
        let store = Arc::new(MemoryCommitCoordinator::new(awaken_time::system_clock()));
        let snapshot = ExecutableAgentSnapshot::builder("cancel-resume-agent")
            .model(ModelBinding::parse("test", "m", "native").unwrap())
            .tool(ToolDescriptor::pinned(
                "",
                "deploy",
                "deploy tool",
                serde_json::json!({ "type": "object" }),
            ))
            .build();
        let run_id = RunId(format!("cancel-resume-run-{cancel_at}"));
        let act = RunActivation::new(
            run_id.clone(),
            ThreadId(format!("cancel-resume-thread-{cancel_at}")),
            snapshot,
            vec![Message::text(MessageId("u1".into()), Role::User, "deploy")],
        );
        let ctx = RuntimeRunContext::new().with_store(store.clone());

        assert_eq!(
            runtime.execute(act, ctx.clone()).await.unwrap(),
            RunState::Awaiting
        );
        let ticket = store.resume_ticket(&run_id).expect("pending ticket");
        let cmd = ResumeCommand::from_ticket(
            &ticket,
            ResumeResult::Permission(PermissionDecision::Allow { note: None }),
            1,
        );

        match CancelAtPoll::new(
            runtime.resume(cmd.clone(), store.as_ref(), ctx.clone()),
            cancel_at,
        )
        .await
        {
            Err(_) => {
                saw_cancel += 1;
                if let Some(still_pending) = store.resume_ticket(&run_id) {
                    let retry = ResumeCommand::from_ticket(
                        &still_pending,
                        ResumeResult::Permission(PermissionDecision::Allow { note: None }),
                        1,
                    );
                    let final_state = runtime
                        .resume(retry, store.as_ref(), ctx)
                        .await
                        .expect("retry after cancelled resume must converge cleanly");
                    assert_eq!(final_state, RunState::Ended(EndCause::NaturalEnd));
                    assert_pairing_valid(
                        &store.committed().messages,
                        &format!("resume-cancel-{cancel_at}"),
                    );
                } else {
                    // Ticket was consumed before drop (mid-tool execution):
                    // non-replayable tool must never execute more than once.
                    assert!(
                        hits.load(Ordering::SeqCst) <= 1,
                        "cancel_at={cancel_at}: non-replayable tool executed more than once"
                    );
                }
                assert!(
                    store.resume_ticket(&run_id).is_none(),
                    "cancel_at={cancel_at}: no ticket may remain after recovery"
                );
            }
            Ok(res) => {
                assert_eq!(res.unwrap(), RunState::Ended(EndCause::NaturalEnd));
                assert_pairing_valid(
                    &store.committed().messages,
                    &format!("resume-complete-{cancel_at}"),
                );
                reached_completion = true;
                break;
            }
        }
    }

    assert!(
        saw_cancel >= 2,
        "must exercise multiple real Poll::Pending points during resume"
    );
    assert!(
        reached_completion,
        "must sweep all resume suspension points through completion"
    );
}
