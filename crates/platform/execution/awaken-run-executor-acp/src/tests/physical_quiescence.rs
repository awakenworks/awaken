//! Physical-quiescence retention for opaque ACP turns.
//!
//! Local subprocess reaping proves only that the child process exited; it never
//! proves an opaque remote model/provider stopped. Supervisor-initiated
//! cancellation, interrupts, and turn deadlines must retain physical
//! uncertainty even when the local subprocess is cleanly reaped, while
//! protocol-confirmed terminal boundaries (`NaturalEnd`, `PermissionAwait`,
//! deterministic frame errors) still acknowledge quiescence after clean reap.

use super::*;
use awaken_runtime_contract::CancellationToken;
use awaken_runtime_contract::cancellation::{CancellationCause, CancellationCauseCell};
use awaken_runtime_contract::runtime_context::ModelCancellationObservation;
use tokio::sync::Notify;

/// Duplex ACP source that signals when the prompt line has been read and then
/// holds the channel open without emitting a `TurnEnd` frame. Its `FakeProcess`
/// reports an immediate clean exit when reaped.
struct BlockingPromptSource {
    prompt_received: Arc<Notify>,
}

#[async_trait]
impl AgentChannelSource for BlockingPromptSource {
    fn check_tool_narrowing(
        &self,
        narrowing: &awaken_runtime_contract::permission::ToolCapabilityNarrowing,
    ) -> std::result::Result<(), OpenError> {
        crate::opaque_tool_narrowing(narrowing)
    }

    async fn open(
        &self,
        _activation: &RunActivation,
        _context: &RuntimeRunContext,
        _door: ChannelOpenDoor,
    ) -> std::result::Result<AgentSession, OpenError> {
        let (ours, mut theirs) = tokio::io::duplex(4096);
        let prompt_received = self.prompt_received.clone();
        tokio::spawn(async move {
            let mut line = String::new();
            let mut reader = BufReader::new(&mut theirs);
            if matches!(reader.read_line(&mut line).await, Ok(n) if n > 0) {
                prompt_received.notify_one();
                std::future::pending::<()>().await;
            }
        });
        Ok(fixture_session(
            Box::new(ours),
            Arc::new(FakeProcess),
            awaken_protocol_acp::Codec::Newline,
            None,
        ))
    }
}

#[tokio::test]
async fn acp_cancelled_turn_with_reaped_process_retains_physical_uncertainty() {
    // Cause: C1=active ACP prompt under RetainClaimedUntilReceipt; C2=attempt
    // cancellation fires mid-prompt; C3=local subprocess is cleanly reaped and
    // ownership is revoked after the step returns.
    // Effect: E1=executor returns an abandoned/ownership error; E2=physical
    // quiescence remains uncertain (`!can_acknowledge_return()` and
    // `!close_and_wait()`) because reaping the local CLI never proves the
    // opaque provider stopped.
    struct ToggleOwnership(Arc<AtomicBool>);
    #[async_trait]
    impl AttemptOwnershipVerifier for ToggleOwnership {
        async fn verify_current(&self) -> std::result::Result<(), AttemptOwnershipError> {
            if self.0.load(Ordering::SeqCst) {
                Err(AttemptOwnershipError::Lost)
            } else {
                Ok(())
            }
        }
    }

    let prompt_received = Arc::new(Notify::new());
    let executor = AcpRunExecutor::new(Arc::new(BlockingPromptSource {
        prompt_received: prompt_received.clone(),
    }));
    let token = CancellationToken::new();
    let cause_cell = CancellationCauseCell::new();
    let ownership_lost = Arc::new(AtomicBool::new(false));
    let ownership = Arc::new(ToggleOwnership(ownership_lost.clone()));
    let context = RuntimeRunContext::new()
        .with_commit(Arc::new(RecordingCoordinator::default()))
        .with_cancellation(token.clone())
        .with_cancellation_cause(cause_cell.clone())
        .with_ownership(ownership)
        .with_model_cancellation_observation(
            ModelCancellationObservation::RetainClaimedUntilReceipt,
        );
    let quiescence = context.physical_quiescence.clone();

    let drive = tokio::spawn(async move {
        executor
            .execute(activation_without_session_home(), context)
            .await
    });

    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        prompt_received.notified(),
    )
    .await
    .expect("ACP fixture must receive the prompt before cancellation");
    ownership_lost.store(true, Ordering::SeqCst);
    cause_cell.cancel(&token, CancellationCause::ClaimLost);

    let result = tokio::time::timeout(std::time::Duration::from_secs(5), drive)
        .await
        .expect("cancelled ACP executor must return after reap")
        .expect("executor task joined");
    assert!(
        result.is_err(),
        "revoked ownership after cancelled ACP turn must not commit success: {result:?}"
    );
    assert!(
        !quiescence.can_acknowledge_return(),
        "cancelled ACP turn without a provider receipt must retain physical uncertainty even after clean local process reap"
    );
    assert!(
        !quiescence.close_and_wait().await,
        "close_and_wait must refuse to acknowledge physical quiescence for a cancelled opaque ACP turn"
    );
}

#[tokio::test]
async fn acp_timed_out_turn_with_reaped_process_retains_physical_uncertainty() {
    // Cause: C1=active ACP prompt with a finite turn_deadline; C2=deadline
    // expires mid-prompt (source holds channel open and never emits TurnEnd);
    // C3=local subprocess is cleanly reaped.
    // Effect: E1=turn ends Stopped(deadline); E2=physical quiescence remains
    // uncertain because a supervisor wall-clock timeout reaped only the local
    // subprocess without a remote provider terminal receipt.
    let prompt_received = Arc::new(Notify::new());
    let mut executor = AcpRunExecutor::new(Arc::new(BlockingPromptSource {
        prompt_received: prompt_received.clone(),
    }));
    executor.policy.turn_deadline = Some(std::time::Duration::from_millis(5));
    let context = RuntimeRunContext::new()
        .with_commit(Arc::new(RecordingCoordinator::default()))
        .with_model_cancellation_observation(
            ModelCancellationObservation::RetainClaimedUntilReceipt,
        );
    let quiescence = context.physical_quiescence.clone();

    let state = executor
        .execute(activation_without_session_home(), context)
        .await
        .expect("timed-out turn commits its stopped disposition");
    assert!(
        matches!(state, RunState::Ended(EndCause::Stopped(_))),
        "expected Stopped(deadline), got {state:?}"
    );
    assert!(
        !quiescence.can_acknowledge_return(),
        "timed-out ACP turn without a provider receipt must retain physical uncertainty even after clean local process reap"
    );
    assert!(
        !quiescence.close_and_wait().await,
        "close_and_wait must refuse to acknowledge physical quiescence for a timed-out opaque ACP turn"
    );
}

#[tokio::test]
async fn acp_natural_end_and_permission_await_still_acknowledge_quiescence() {
    // Positive controls: protocol-confirmed boundaries + clean local process
    // reap must STILL allow physical quiescence acknowledgement so healthy
    // turns, HITL pauses, and deterministic adapter parse failures recover
    // cleanly on the same Session.
    //
    // Control 1: NaturalEnd + clean reap.
    {
        let executor = exec(vec![
            r#"{"type":"message","text":"ok"}"#.into(),
            r#"{"type":"turn_end","reason":"natural_end"}"#.into(),
        ]);
        let context = RuntimeRunContext::new()
            .with_commit(Arc::new(RecordingCoordinator::default()))
            .with_model_cancellation_observation(
                ModelCancellationObservation::RetainClaimedUntilReceipt,
            );
        let quiescence = context.physical_quiescence.clone();
        let state = executor
            .execute(activation_without_session_home(), context)
            .await
            .expect("NaturalEnd control succeeds");
        assert_eq!(state, RunState::Ended(EndCause::NaturalEnd));
        assert!(
            quiescence.can_acknowledge_return(),
            "NaturalEnd + clean reap must allow quiescence acknowledgement"
        );
        assert!(quiescence.close_and_wait().await);
    }

    // Control 2: Deterministic malformed frame (`matrix-error` contract) + clean reap.
    {
        let executor = exec(vec!["not-json".into()]);
        let context = RuntimeRunContext::new()
            .with_commit(Arc::new(RecordingCoordinator::default()))
            .with_model_cancellation_observation(
                ModelCancellationObservation::RetainClaimedUntilReceipt,
            );
        let quiescence = context.physical_quiescence.clone();
        let state = executor
            .execute(activation_without_session_home(), context)
            .await
            .expect("malformed frame classifies to deterministic Error");
        assert!(
            matches!(state, RunState::Ended(EndCause::Error(_))),
            "expected EndCause::Error, got {state:?}"
        );
        assert!(
            quiescence.can_acknowledge_return(),
            "deterministic malformed-frame failure + clean reap must preserve same-Session recovery"
        );
        assert!(quiescence.close_and_wait().await);
    }

    // Control 3: PermissionAwait + clean reap (official ACP JSON-RPC path).
    #[cfg(feature = "real-acp")]
    {
        use super::permission_narrowing::FixedPolicy;
        use super::permission_source::{PermissionPresentation, PermissionSource};

        let source = Arc::new(PermissionSource {
            presentation: PermissionPresentation::RawOnly,
            omit_notifications: true,
            changed: false,
            settling_sibling: false,
            tool_name: "bash",
            opens: AtomicUsize::new(0),
            permission_replies: Default::default(),
            resumed_prompts: Default::default(),
            permission_events: Arc::new(Notify::new()),
        });
        let executor = AcpRunExecutor::new(source).with_permission_policy(Arc::new(FixedPolicy(
            ToolPermissionVerdict::RequireConfirmation {
                correlation_id: "quiescence-control-await".into(),
            },
        )));
        let store = Arc::new(awaken_store_inmem::MemoryCommitCoordinator::new(
            awaken_time::system_clock(),
        ));
        let context = RuntimeRunContext::new()
            .with_commit(store.clone())
            .with_reader(store)
            .with_model_cancellation_observation(
                ModelCancellationObservation::RetainClaimedUntilReceipt,
            );
        let quiescence = context.physical_quiescence.clone();
        let state = executor
            .execute(activation_without_session_home(), context)
            .await
            .expect("PermissionAwait control succeeds");
        assert_eq!(state, RunState::Awaiting);
        assert!(
            quiescence.can_acknowledge_return(),
            "PermissionAwait + clean reap must allow quiescence acknowledgement"
        );
        assert!(quiescence.close_and_wait().await);
    }
}

#[cfg(feature = "real-acp")]
#[tokio::test]
async fn acp_cli_truncated_exit_after_session_new_acknowledges_quiescence() {
    // Anti-false-positive regression for `acp_projected_local_e2e.mjs` M2:
    // `initialize` and `session/new` succeed, then the CLI exits (`process.exit(1)`)
    // on `session/prompt`, yielding `AcpError::Truncated`. `AcpRunExecutor` must
    // commit `EndCause::Error` AND allow physical quiescence acknowledgement so
    // the reusable Session returns to `idle`.
    struct PostSessionNewExitSource;

    #[async_trait]
    impl AgentChannelSource for PostSessionNewExitSource {
        fn check_tool_narrowing(
            &self,
            narrowing: &awaken_runtime_contract::permission::ToolCapabilityNarrowing,
        ) -> std::result::Result<(), OpenError> {
            crate::opaque_tool_narrowing(narrowing)
        }

        async fn open(
            &self,
            _activation: &RunActivation,
            _context: &RuntimeRunContext,
            _door: ChannelOpenDoor,
        ) -> std::result::Result<AgentSession, OpenError> {
            let (ours, mut theirs) = tokio::io::duplex(8192);
            tokio::spawn(async move {
                use tokio::io::AsyncWriteExt;
                let mut reader = BufReader::new(&mut theirs);
                let mut line = String::new();
                while matches!(reader.read_line(&mut line).await, Ok(n) if n > 0) {
                    let req: serde_json::Value = serde_json::from_str(line.trim()).unwrap();
                    let id = req.get("id").cloned();
                    match req.get("method").and_then(|m| m.as_str()) {
                        Some("initialize") => {
                            let resp = serde_json::json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": { "protocolVersion": 1, "agentCapabilities": { "loadSession": true } }
                            });
                            reader
                                .get_mut()
                                .write_all(format!("{resp}\n").as_bytes())
                                .await
                                .unwrap();
                        }
                        Some("session/new") => {
                            let resp = serde_json::json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": { "sessionId": "projected-codex-session" }
                            });
                            reader
                                .get_mut()
                                .write_all(format!("{resp}\n").as_bytes())
                                .await
                                .unwrap();
                        }
                        Some("session/prompt") => break,
                        _ => {}
                    }
                    line.clear();
                }
            });
            Ok(fixture_session(
                Box::new(ours),
                Arc::new(FakeProcess),
                awaken_protocol_acp::Codec::Acp,
                None,
            ))
        }
    }

    let executor = AcpRunExecutor::new(Arc::new(PostSessionNewExitSource));
    let context = RuntimeRunContext::new()
        .with_commit(Arc::new(RecordingCoordinator::default()))
        .with_model_cancellation_observation(
            ModelCancellationObservation::RetainClaimedUntilReceipt,
        );
    let quiescence = context.physical_quiescence.clone();

    let state = executor
        .execute(activation_without_session_home(), context)
        .await
        .expect("CLI self-exit after session/new commits deterministic Error");
    assert!(
        matches!(state, RunState::Ended(EndCause::Error(_))),
        "expected EndCause::Error, got {state:?}"
    );
    assert!(
        quiescence.can_acknowledge_return(),
        "post-session/new CLI Truncated exit + clean reap must allow quiescence acknowledgement"
    );
    assert!(quiescence.close_and_wait().await);
}

#[tokio::test]
async fn acp_ownership_loss_during_session_open_retains_physical_uncertainty() {
    // Regression caught by `managed_native_acp_runtime_matrix_e2e.mjs` with
    // `holdMs: 2500`: if `user.interrupt` revokes claim ownership WHILE
    // `open_agent_session` is launching the external ACP process (before
    // `supervise_with_config` starts), the subsequent `verify_attempt_ownership`
    // fails with an abandoned error. Dropping `OpaqueTurnGuard` entered at
    // session open must retain physical uncertainty so a third Worker cannot
    // settle the successor's `Indeterminate` commit into `session.status_idle`.
    struct RevokeDuringOpenSource {
        owned: Arc<std::sync::atomic::AtomicBool>,
    }

    #[async_trait]
    impl AgentChannelSource for RevokeDuringOpenSource {
        fn check_tool_narrowing(
            &self,
            narrowing: &awaken_runtime_contract::permission::ToolCapabilityNarrowing,
        ) -> std::result::Result<(), OpenError> {
            crate::opaque_tool_narrowing(narrowing)
        }

        async fn open(
            &self,
            _activation: &RunActivation,
            _context: &RuntimeRunContext,
            _door: ChannelOpenDoor,
        ) -> std::result::Result<AgentSession, OpenError> {
            // Simulate durable cancel revoking the lease during external CLI launch.
            self.owned.store(false, Ordering::SeqCst);
            let (ours, _theirs) = tokio::io::duplex(4096);
            Ok(fixture_session(
                Box::new(ours),
                Arc::new(FakeProcess),
                awaken_protocol_acp::Codec::Newline,
                None,
            ))
        }
    }

    struct ToggleOwnership(Arc<std::sync::atomic::AtomicBool>);

    #[async_trait]
    impl AttemptOwnershipVerifier for ToggleOwnership {
        async fn verify_current(&self) -> std::result::Result<(), AttemptOwnershipError> {
            if self.0.load(Ordering::SeqCst) {
                Ok(())
            } else {
                Err(AttemptOwnershipError::Lost)
            }
        }
    }

    let owned = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let executor = AcpRunExecutor::new(Arc::new(RevokeDuringOpenSource {
        owned: owned.clone(),
    }));
    let context = RuntimeRunContext::new()
        .with_commit(Arc::new(RecordingCoordinator::default()))
        .with_ownership(Arc::new(ToggleOwnership(owned)))
        .with_model_cancellation_observation(
            ModelCancellationObservation::RetainClaimedUntilReceipt,
        );
    let quiescence = context.physical_quiescence.clone();

    let result = executor
        .execute(activation_without_session_home(), context)
        .await;
    assert!(
        result.is_err(),
        "revoked ownership after open_agent_session must fail with abandonment error"
    );
    assert!(
        !quiescence.can_acknowledge_return(),
        "ownership loss after open_agent_session must retain physical uncertainty"
    );
    assert!(!quiescence.close_and_wait().await);
}

#[tokio::test]
async fn acp_closed_owned_tool_continuation_channel_does_not_spuriously_cancel_step() {
    // Regression caught by `managed_delegation_e2e.mjs`:
    // After Step 1's exported tool handoff (`send_message`), Step 2 of an
    // ACP coordinator resumes with an `OwnedToolContinuation` whose per-step
    // tool-arrival channel has already closed (`next_tool_execution()` returns
    // `None`). `wait_for_tool_execution` must NOT treat `None` as a turn
    // cancellation signal: Step 2 must complete `NaturalEnd`, commit its
    // assistant message, and acknowledge physical quiescence so subsequent
    // Runs on the same Session can proceed.
    struct ClosedToolContinuation;

    #[async_trait]
    impl awaken_runtime_contract::resume::OwnedToolContinuation for ClosedToolContinuation {
        fn tool_review(
            &self,
            _: &ToolCall,
        ) -> Option<awaken_agent_contract::agent::awaiting::ToolApprovalReview> {
            None
        }

        fn tool_await_reason(&self, _tool_id: &str) -> Option<ToolAwaitReason> {
            None
        }

        async fn resume(
            &self,
            _activation: RunActivation,
            _command: ResumeCommand,
            _context: RuntimeRunContext,
        ) -> Result<RunState> {
            unreachable!("closed continuation must not be resumed in this test")
        }

        async fn recover(
            &self,
            _activation: RunActivation,
            _context: RuntimeRunContext,
        ) -> Result<RunState> {
            unreachable!("closed continuation must not be recovered in this test")
        }

        async fn next_tool_execution(&self) -> Option<ToolCall> {
            None
        }
    }

    struct DelayedNaturalEndSource;

    #[async_trait]
    impl AgentChannelSource for DelayedNaturalEndSource {
        fn check_tool_narrowing(
            &self,
            narrowing: &awaken_runtime_contract::permission::ToolCapabilityNarrowing,
        ) -> std::result::Result<(), OpenError> {
            crate::opaque_tool_narrowing(narrowing)
        }

        async fn open(
            &self,
            _activation: &RunActivation,
            _context: &RuntimeRunContext,
            _door: ChannelOpenDoor,
        ) -> std::result::Result<AgentSession, OpenError> {
            let (ours, mut theirs) = tokio::io::duplex(4096);
            tokio::spawn(async move {
                use tokio::io::AsyncWriteExt;
                let mut reader = BufReader::new(&mut theirs);
                let mut line = String::new();
                if matches!(reader.read_line(&mut line).await, Ok(n) if n > 0) {
                    // Delay briefly so the supervisor's `wait_for_tool_execution`
                    // cancellation future polls `next_tool_execution() -> None`
                    // while the ACP step is actively awaiting model output.
                    tokio::time::sleep(std::time::Duration::from_millis(25)).await;
                    let msg = concat!(
                        r#"{"type":"message","text":"ACP accepted the Native child"}"#,
                        "\n",
                        r#"{"type":"turn_end","reason":"natural_end"}"#,
                        "\n"
                    );
                    let _ = reader.get_mut().write_all(msg.as_bytes()).await;
                    let _ = reader.get_mut().shutdown().await;
                }
            });
            Ok(fixture_session(
                Box::new(ours),
                Arc::new(FakeProcess),
                awaken_protocol_acp::Codec::Newline,
                None,
            ))
        }
    }

    let coordinator = Arc::new(RecordingCoordinator::default());
    let executor = AcpRunExecutor::new(Arc::new(DelayedNaturalEndSource))
        .with_owned_tool_continuation(Some(Arc::new(ClosedToolContinuation)));
    let context = RuntimeRunContext::new()
        .with_commit(coordinator.clone())
        .with_reader(coordinator.clone())
        .with_model_cancellation_observation(
            ModelCancellationObservation::RetainClaimedUntilReceipt,
        );
    let quiescence = context.physical_quiescence.clone();

    let activation = activation_without_session_home();
    let thread_id = activation.thread_id.clone();
    let state = executor
        .execute(activation, context)
        .await
        .expect("closed tool continuation channel must not abort ACP step");
    assert_eq!(
        state,
        RunState::Ended(EndCause::NaturalEnd),
        "closed next_tool_execution() channel must not cancel the active ACP step"
    );
    let committed_text: String = coordinator
        .committed_messages(&thread_id)
        .into_iter()
        .flat_map(|m| m.content)
        .filter_map(|block| match block {
            ContentBlock::Text { text } => Some(text),
            _ => None,
        })
        .collect();
    assert!(
        committed_text.contains("ACP accepted the Native child"),
        "expected assistant message to commit after closed tool continuation, got: {committed_text:?}"
    );
    assert!(
        quiescence.can_acknowledge_return(),
        "completed ACP step after closed continuation must acknowledge physical quiescence"
    );
    assert!(quiescence.close_and_wait().await);
}
