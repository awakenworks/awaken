//! Durable operator boundary composition in the original real Native loop.
//! Reuse this test owner's two-step model, counting tool and activation. Root
//! and Inbox inputs are controlled read data; physical/HTTP/store authority is
//! NOT qualified by this SDK-only fixture.
use super::*;
use awaken_agent_contract::agent::awaiting::{AwaitTarget, PauseReason};
use awaken_agent_contract::agent::operator_input::{
    OperatorInput, OperatorInputEnvelope, OperatorInputPosition, OperatorInputPrefix,
    operator_input_prefix,
};
use awaken_agent_contract::thread::read::committed_thread_view::CommittedThreadView;
use awaken_agent_contract::thread::read::recovery::RunRecoverySource;
use awaken_runtime_contract::operator_input::{
    OperatorInputReadError, OperatorInputReader, operator_input_read_failure,
};
use awaken_runtime_contract::{AttemptOwnershipError, AttemptOwnershipVerifier};
use std::sync::atomic::AtomicBool;

struct Current;
#[async_trait::async_trait]
impl AttemptOwnershipVerifier for Current {
    async fn verify_current(&self) -> Result<(), AttemptOwnershipError> {
        Ok(())
    }
}

/// Only this fixture joins controlled original Root/Inbox data to actual atomic
/// Memory Thread commits; production uses the signed claim-bound read owner.
struct Source {
    store: Arc<MemoryCommitCoordinator>,
    accepted: Vec<OperatorInputEnvelope>,
    after_tool: bool,
    all_inbox: AtomicBool,
    failure: Option<OperatorInputReadError>,
}
#[async_trait::async_trait]
impl OperatorInputReader for Source {
    async fn read(
        &self,
        run: &RunId,
        thread: &ThreadId,
    ) -> Result<OperatorInputPrefix, OperatorInputReadError> {
        if let Some(error) = &self.failure {
            return Err(error.clone());
        }
        let snapshot = self
            .store
            .recovery_snapshot(thread, run)
            .await
            .map_err(|error| OperatorInputReadError::RecoveryReadFailed(error.to_string()))?;
        let accepted = if self.after_tool
            && !snapshot.messages.iter().any(|m| {
                m.content
                    .iter()
                    .any(|b| matches!(b, ContentBlock::ToolResult { .. }))
            }) {
            &[][..]
        } else {
            &self.accepted[..]
        };
        let inbox = if self.all_inbox.load(Ordering::SeqCst) {
            accepted
        } else {
            &accepted[..accepted.len().min(1)]
        };
        let applied = snapshot
            .applied_operator_inputs(run)
            .map_err(|error| OperatorInputReadError::PrefixObservationFailed(error.to_string()))?;
        operator_input_prefix(run, thread, accepted, &[], inbox, &applied)
            .map_err(OperatorInputReadError::InvalidPrefix)
    }
}

fn inputs(pause: bool) -> Vec<OperatorInputEnvelope> {
    let mut bodies = vec![OperatorInput::Guidance {
        text: "first guidance".into(),
    }];
    if pause {
        bodies.push(OperatorInput::Pause {});
    }
    bodies.push(OperatorInput::Guidance {
        text: "last guidance".into(),
    });
    bodies
        .into_iter()
        .enumerate()
        .map(|(i, input)| OperatorInputEnvelope {
            operation_id: format!("operator-{i}"),
            run_id: RunId("run-1".into()),
            thread_id: ThreadId("thread-1".into()),
            position: OperatorInputPosition {
                admitted_revision: if i == 0 { 2 } else { 9 },
                event_ordinal: u64::try_from(i * 3).unwrap(),
            },
            input,
        })
        .collect()
}

/// Observe actual durable application at the original provider-entry seam,
/// then delegate to the existing two-step model rather than build another loop.
struct Probe {
    inner: Arc<ToolThenTextLlm>,
    store: Arc<MemoryCommitCoordinator>,
    after_tool: bool,
    observations: AtomicUsize,
}
#[async_trait::async_trait]
impl LlmExecutor for Probe {
    async fn infer(
        &self,
        request: ChatRequest,
    ) -> awaken_runtime_contract::llm::Result<ChatResponse> {
        let before_tool = self.inner.calls.load(Ordering::SeqCst) == 0;
        let snapshot = self
            .store
            .recovery_snapshot(&ThreadId("thread-1".into()), &RunId("run-1".into()))
            .await
            .unwrap();
        let applied = snapshot
            .applied_operator_inputs(&RunId("run-1".into()))
            .unwrap();
        let expected = if self.after_tool && before_tool { 0 } else { 2 };
        assert_eq!(
            applied.len(),
            expected,
            "operator audit+messages durable before actual inference"
        );
        if expected > 0 {
            for text in ["first guidance", "last guidance"] {
                assert!(request.messages.iter().any(|m| {
                    m.content
                        .iter()
                        .any(|b| matches!(b, ContentBlock::Text { text:actual } if actual == text))
                }));
            }
        }
        self.observations.fetch_add(1, Ordering::SeqCst);
        self.inner.infer(request).await
    }
}

fn context(store: Arc<MemoryCommitCoordinator>, source: Arc<Source>) -> RuntimeRunContext {
    let mut context = RuntimeRunContext::new()
        .with_store(store)
        .with_ownership(Arc::new(Current));
    context.operator_input = Some(source);
    context
}

#[tokio::test]
async fn accepted_guidance_is_atomic_before_actual_inference_and_never_replayed() {
    // N1 two non-dense accepted inputs + exact Inbox -> one original Running
    // commit before first inference; N2 later safe boundary/re-read -> canonical
    // Applied suppresses both. The original tool executes once and both model
    // entries see the same two messages; no queue receipt is an Applied proof.
    let store = Arc::new(MemoryCommitCoordinator::new(awaken_time::system_clock()));
    let source = Arc::new(Source {
        store: store.clone(),
        accepted: inputs(false),
        after_tool: false,
        all_inbox: AtomicBool::new(true),
        failure: None,
    });
    let inner = Arc::new(ToolThenTextLlm {
        calls: AtomicUsize::new(0),
    });
    let probe = Arc::new(Probe {
        inner,
        store: store.clone(),
        after_tool: false,
        observations: AtomicUsize::new(0),
    });
    let ran = Arc::new(AtomicUsize::new(0));
    let runtime = Runtime::new()
        .with_llm(probe.clone())
        .with_tool(Arc::new(CountingEcho { ran: ran.clone() }));
    assert_eq!(
        runtime
            .execute(activation(Vec::new()), context(store.clone(), source))
            .await
            .unwrap(),
        RunState::Ended(EndCause::NaturalEnd)
    );
    assert_eq!(ran.load(Ordering::SeqCst), 1);
    assert_eq!(probe.observations.load(Ordering::SeqCst), 2);
    let snapshot = store
        .recovery_snapshot(&ThreadId("thread-1".into()), &RunId("run-1".into()))
        .await
        .unwrap();
    assert_eq!(
        snapshot
            .applied_operator_inputs(&RunId("run-1".into()))
            .unwrap()
            .len(),
        2
    );
    for input in inputs(false) {
        assert_eq!(
            snapshot
                .messages
                .iter()
                .filter(|m| Some(*m) == input.guidance_message().as_ref())
                .count(),
            1
        );
    }
}

#[tokio::test]
async fn same_boundary_guidance_pause_guidance_commits_manual_await_without_inference() {
    // N3 A/Pause/B all exact Inbox -> one manual Await with BOTH User messages
    // and all three application facts. No model/tool invocation precedes it;
    // Pause never discards the later legal guidance in this same boundary.
    let store = Arc::new(MemoryCommitCoordinator::new(awaken_time::system_clock()));
    let source = Arc::new(Source {
        store: store.clone(),
        accepted: inputs(true),
        after_tool: false,
        all_inbox: AtomicBool::new(true),
        failure: None,
    });
    let llm = Arc::new(ToolThenTextLlm {
        calls: AtomicUsize::new(0),
    });
    let runtime = Runtime::new().with_llm(llm.clone());
    assert_eq!(
        runtime
            .execute(activation(Vec::new()), context(store.clone(), source))
            .await
            .unwrap(),
        RunState::Awaiting
    );
    assert_eq!(llm.calls.load(Ordering::SeqCst), 0);
    let ticket = store.resume_ticket(&RunId("run-1".into())).unwrap();
    assert_eq!(ticket.target(), &AwaitTarget::Pause(PauseReason::Manual));
    let snapshot = store
        .recovery_snapshot(&ThreadId("thread-1".into()), &RunId("run-1".into()))
        .await
        .unwrap();
    let applied = snapshot
        .applied_operator_inputs(&RunId("run-1".into()))
        .unwrap();
    assert_eq!(applied.len(), 3);
    assert!(
        applied
            .iter()
            .all(|row| row.source_commit_cursor() == applied[0].source_commit_cursor()),
        "one atomic application boundary"
    );
}

#[tokio::test]
async fn materialization_gap_defers_after_committing_the_completed_tool_and_ready_prefix() {
    // N4 real original tool completed, then accepted A ready/B missing ->
    // Running+actual Applied(A), typed Pending, no next inference/terminal.
    // N5 original Inbox later materializes B + exact same activation re-entry
    // -> apply B once, complete next inference, never re-run the completed tool.
    // The Root/Inbox timing here is a controlled input source, not claimed
    // database/Worker authority. Actual SDK tool/commit/re-entry paths are real.
    // N8 a one-step ceiling still reads the final durable boundary; a gap
    // cannot pretend MaxSteps, and materialization never grants another step.
    for ceiling in [None, Some(1)] {
        let store = Arc::new(MemoryCommitCoordinator::new(awaken_time::system_clock()));
        let source = Arc::new(Source {
            store: store.clone(),
            accepted: inputs(false),
            after_tool: true,
            all_inbox: AtomicBool::new(false),
            failure: None,
        });
        let inner = Arc::new(ToolThenTextLlm {
            calls: AtomicUsize::new(0),
        });
        let probe = Arc::new(Probe {
            inner,
            store: store.clone(),
            after_tool: true,
            observations: AtomicUsize::new(0),
        });
        let ran = Arc::new(AtomicUsize::new(0));
        let runtime = Runtime::new()
            .with_llm(probe.clone())
            .with_tool(Arc::new(CountingEcho { ran: ran.clone() }));
        let mut original = activation(Vec::new());
        if let Some(ceiling) = ceiling {
            original.snapshot.resolved_spec.max_steps = Some(ceiling);
        }
        let error = runtime
            .execute(original.clone(), context(store.clone(), source.clone()))
            .await
            .unwrap_err();
        assert_eq!(
            operator_input_read_failure(&error),
            Some(&OperatorInputReadError::Pending)
        );
        assert_eq!(store.run_state(&original.run_id), Some(RunState::Running));
        assert_eq!(ran.load(Ordering::SeqCst), 1);
        assert_eq!(probe.observations.load(Ordering::SeqCst), 1);
        assert_eq!(
            store
                .recovery_snapshot(&original.thread_id, &original.run_id)
                .await
                .unwrap()
                .applied_operator_inputs(&original.run_id)
                .unwrap()
                .len(),
            1
        );
        source.all_inbox.store(true, Ordering::SeqCst);
        assert_eq!(
            runtime
                .execute(original.clone(), context(store.clone(), source))
                .await
                .unwrap(),
            RunState::Ended(if ceiling.is_some() {
                EndCause::MaxSteps
            } else {
                EndCause::NaturalEnd
            })
        );
        assert_eq!(
            ran.load(Ordering::SeqCst),
            1,
            "N5/N8 completed tool is not replayed"
        );
        assert_eq!(
            probe.observations.load(Ordering::SeqCst),
            if ceiling.is_some() { 1 } else { 2 },
            "N8 no next inference beyond the original ceiling"
        );
        assert_eq!(
            store
                .recovery_snapshot(&original.thread_id, &original.run_id)
                .await
                .unwrap()
                .applied_operator_inputs(&original.run_id)
                .unwrap()
                .len(),
            2
        );
    }
}

#[tokio::test]
async fn failed_or_fenced_operator_reads_never_enter_the_model_or_fabricate_terminal_truth() {
    // N6 all ten operation-specific causes plus Pending/Unsupported with
    // current authority -> typed deferral and unchanged diagnostic code/kind;
    // N7 exact
    // source fenced -> original ClaimLost abandonment. Both preserve Running
    // initial progress, no OperatorApplied, no model/tool/terminal write.
    use awaken_agent_contract::agent::operator_input::OperatorInputError;
    use awaken_runtime_contract::cancellation::{CancellationCause, abandoned_attempt_cause};
    for failure in [
        OperatorInputReadError::Pending,
        OperatorInputReadError::Unsupported,
        OperatorInputReadError::InvalidPrefix(OperatorInputError::WrongTarget),
        OperatorInputReadError::MissingWorkAuthority,
        OperatorInputReadError::UnknownWorkTenure,
        OperatorInputReadError::ClaimReadFailed("claim".into()),
        OperatorInputReadError::SessionSourceFailed("source".into()),
        OperatorInputReadError::WorkAuthorityFailed("work".into()),
        OperatorInputReadError::RootReadFailed("root".into()),
        OperatorInputReadError::RecoveryReadFailed("recovery".into()),
        OperatorInputReadError::GuardReleaseFailed("release".into()),
        OperatorInputReadError::PrefixObservationFailed("prefix".into()),
        OperatorInputReadError::Fenced,
    ] {
        let store = Arc::new(MemoryCommitCoordinator::new(awaken_time::system_clock()));
        let source = Arc::new(Source {
            store: store.clone(),
            accepted: inputs(false),
            after_tool: false,
            all_inbox: AtomicBool::new(true),
            failure: Some(failure.clone()),
        });
        let llm = Arc::new(ToolThenTextLlm {
            calls: AtomicUsize::new(0),
        });
        let runtime = Runtime::new().with_llm(llm.clone());
        let original = activation(Vec::new());
        let error = runtime
            .execute(original.clone(), context(store.clone(), source))
            .await
            .unwrap_err();
        if failure == OperatorInputReadError::Fenced {
            assert_eq!(
                abandoned_attempt_cause(&error),
                Some(CancellationCause::ClaimLost)
            );
            assert!(operator_input_read_failure(&error).is_none());
        } else {
            assert_eq!(operator_input_read_failure(&error), Some(&failure));
            assert_eq!(
                error.kind(),
                awaken_runtime_contract::diagnostic::RuntimeErrorKind::Unavailable
            );
            assert_eq!(
                error.code(),
                match failure {
                    OperatorInputReadError::Pending => "operator_input_pending",
                    OperatorInputReadError::Unsupported => "operator_input_unsupported",
                    _ => "operator_input_unavailable",
                }
            );
        }
        assert_eq!(store.run_state(&original.run_id), Some(RunState::Running));
        assert_eq!(llm.calls.load(Ordering::SeqCst), 0);
        assert!(
            store
                .recovery_snapshot(&original.thread_id, &original.run_id)
                .await
                .unwrap()
                .applied_operator_inputs(&original.run_id)
                .unwrap()
                .is_empty()
        );
    }
}
