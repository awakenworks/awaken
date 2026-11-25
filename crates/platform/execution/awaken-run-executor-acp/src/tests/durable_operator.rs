//! Actual ACP executor/commit/supervisor over the original counting channel.
//! Root/Inbox are controlled SDK read data, not signed Worker/DB authority or
//! a real provider/Claude acceptance claim. Every evidence join delegates to
//! the existing full Memory snapshot decoder and single prefix kernel.
use super::*;
use awaken_agent_contract::agent::operator_input::{
    OperatorInput, OperatorInputEnvelope, OperatorInputPosition, OperatorInputPrefix,
    operator_input_prefix,
};
use awaken_agent_contract::thread::read::recovery::RunRecoverySource;
use awaken_runtime_contract::operator_input::{
    OperatorInputReadError, OperatorInputReader, operator_input_read_failure,
};
use awaken_store_inmem::MemoryCommitCoordinator;

struct Source {
    store: Arc<MemoryCommitCoordinator>,
    accepted: Vec<OperatorInputEnvelope>,
    all_inbox: AtomicBool,
    after_turn: bool,
    prompts: Arc<AtomicUsize>,
    failure: Option<OperatorInputReadError>,
}
#[async_trait]
impl OperatorInputReader for Source {
    async fn read(
        &self,
        run: &RunId,
        thread: &ThreadId,
    ) -> std::result::Result<OperatorInputPrefix, OperatorInputReadError> {
        if let Some(error) = &self.failure {
            return Err(error.clone());
        }
        let snapshot = self
            .store
            .recovery_snapshot(thread, run)
            .await
            .map_err(|e| OperatorInputReadError::RecoveryReadFailed(e.to_string()))?;
        let accepted = if self.after_turn && self.prompts.load(Ordering::SeqCst) == 0 {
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
            .map_err(|e| OperatorInputReadError::PrefixObservationFailed(e.to_string()))?;
        operator_input_prefix(run, thread, accepted, &[], inbox, &applied)
            .map_err(OperatorInputReadError::InvalidPrefix)
    }
}
fn inputs(pause: bool) -> Vec<OperatorInputEnvelope> {
    let mut bodies = vec![OperatorInput::Guidance {
        text: "first durable guidance".into(),
    }];
    if pause {
        bodies.push(OperatorInput::Pause {});
    }
    bodies.push(OperatorInput::Guidance {
        text: "last durable guidance".into(),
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
fn context(store: Arc<MemoryCommitCoordinator>, source: Arc<Source>) -> RuntimeRunContext {
    let mut context = RuntimeRunContext::new()
        .with_store(store)
        .with_ownership(Arc::new(ScriptedOwnership::new([
            OwnershipDecision::Current,
        ])));
    context.operator_input = Some(source);
    context
}
type Fixture = (
    AcpRunExecutor,
    Arc<AtomicUsize>,
    Arc<AtomicUsize>,
    Arc<Mutex<Vec<String>>>,
);
fn fixture() -> Fixture {
    let opens = Arc::new(AtomicUsize::new(0));
    let prompts = Arc::new(AtomicUsize::new(0));
    let captured = Arc::new(Mutex::new(Vec::new()));
    let source = CountingSource::new(
        opens.clone(),
        prompts.clone(),
        Arc::new(AtomicUsize::new(0)),
        Arc::new(AtomicUsize::new(0)),
    )
    .with_capture(captured.clone());
    (
        AcpRunExecutor::new(Arc::new(source)),
        opens,
        prompts,
        captured,
    )
}

#[tokio::test]
async fn guidance_pause_guidance_is_one_committed_host_boundary_before_any_cli_entry() {
    // A1 complete same-boundary A/Pause/B -> atomic Manual Await and BOTH
    // guidance messages, zero channel opens/prompts. A2 named Continue has no
    // synthetic User input; first ever CLI prompt still contains original task
    // and already-Applied guidance from the same committed Thread. Re-reading
    // cannot duplicate input/audits. No opaque internal inference claim.
    let store = Arc::new(MemoryCommitCoordinator::new(awaken_time::system_clock()));
    let (executor, opens, prompts, captured) = fixture();
    let source = Arc::new(Source {
        store: store.clone(),
        accepted: inputs(true),
        all_inbox: AtomicBool::new(true),
        after_turn: false,
        prompts,
        failure: None,
    });
    let original = activation_without_session_home();
    assert_eq!(
        executor
            .execute(original.clone(), context(store.clone(), source.clone()))
            .await
            .unwrap(),
        RunState::Awaiting
    );
    assert_eq!(opens.load(Ordering::SeqCst), 0);
    let snapshot = store
        .recovery_snapshot(&original.thread_id, &original.run_id)
        .await
        .unwrap();
    let applied = snapshot.applied_operator_inputs(&original.run_id).unwrap();
    assert_eq!(applied.len(), 3);
    assert!(
        applied
            .iter()
            .all(|a| a.source_commit_cursor() == applied[0].source_commit_cursor())
    );
    let ticket = store.resume_ticket(&original.run_id).unwrap();
    assert_eq!(ticket.target(), &AwaitTarget::Pause(PauseReason::Manual));
    let command = ResumeCommand::from_ticket(&ticket, ResumeResult::Continue, 0)
        .with_operation_id("continue-original-pause");
    assert_eq!(
        executor
            .resume(original.clone(), command, context(store.clone(), source))
            .await
            .unwrap(),
        RunState::Ended(EndCause::NaturalEnd)
    );
    assert_eq!(opens.load(Ordering::SeqCst), 1);
    // The original capture mutex protects all prompt assertions together.
    // End that synchronous borrow before the independent recovery read awaits.
    {
        let captured = captured.lock().unwrap();
        for text in ["do it", "first durable guidance", "last durable guidance"] {
            assert!(captured[0].contains(text), "A2 {text}");
        }
    }
    let snapshot = store
        .recovery_snapshot(&original.thread_id, &original.run_id)
        .await
        .unwrap();
    assert_eq!(
        snapshot
            .applied_operator_inputs(&original.run_id)
            .unwrap()
            .len(),
        3
    );
    assert_eq!(
        snapshot
            .messages
            .iter()
            .filter(|m| m.id == original.input[0].id)
            .count(),
        1
    );
}

#[tokio::test]
async fn source_gap_retires_ready_prefix_and_completed_turn_before_exact_run_reentry() {
    // A3 gap before first open -> keep task/A, typed Defer and no CLI.
    // A4 gap accepted during actual scripted opaque turn -> completed assistant
    // step and A commit Running before Defer, no terminal/new CLI. A5 after
    // exact B Inbox re-entry continues same Run; task/guidance remain once and
    // new prompt contains them without a delivery watermark/history rewrite.
    for after_turn in [false, true] {
        let store = Arc::new(MemoryCommitCoordinator::new(awaken_time::system_clock()));
        let (executor, opens, prompts, captured) = fixture();
        let source = Arc::new(Source {
            store: store.clone(),
            accepted: inputs(false),
            all_inbox: AtomicBool::new(false),
            after_turn,
            prompts,
            failure: None,
        });
        let original = activation_without_session_home();
        let error = executor
            .execute(original.clone(), context(store.clone(), source.clone()))
            .await
            .unwrap_err();
        assert_eq!(
            operator_input_read_failure(&error),
            Some(&OperatorInputReadError::Pending)
        );
        assert_eq!(opens.load(Ordering::SeqCst), usize::from(after_turn));
        let before = store
            .recovery_snapshot(&original.thread_id, &original.run_id)
            .await
            .unwrap();
        assert_eq!(store.run_state(&original.run_id), Some(RunState::Running));
        assert_eq!(
            before
                .applied_operator_inputs(&original.run_id)
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            before
                .messages
                .iter()
                .filter(|m| m.role == Role::Assistant)
                .count(),
            usize::from(after_turn)
        );
        source.all_inbox.store(true, Ordering::SeqCst);
        assert_eq!(
            executor
                .execute(original.clone(), context(store.clone(), source))
                .await
                .unwrap(),
            RunState::Ended(EndCause::NaturalEnd)
        );
        assert_eq!(opens.load(Ordering::SeqCst), usize::from(after_turn) + 1);
        // A5 keeps every prompt assertion under the same existing lock;
        // the later snapshot awaits only after that borrow has ended.
        {
            let captured = captured.lock().unwrap();
            for text in ["do it", "first durable guidance", "last durable guidance"] {
                assert!(captured.last().unwrap().contains(text), "A5 {text}");
            }
        }
        let after = store
            .recovery_snapshot(&original.thread_id, &original.run_id)
            .await
            .unwrap();
        assert_eq!(
            after
                .messages
                .iter()
                .filter(|m| m.id == original.input[0].id)
                .count(),
            1
        );
        assert_eq!(
            after
                .applied_operator_inputs(&original.run_id)
                .unwrap()
                .len(),
            2
        );
    }
}

#[tokio::test]
async fn unknown_or_fenced_source_never_opens_a_cli_or_invents_terminal_success() {
    // A6 all ten operation-specific causes plus Pending/Unsupported with
    // current ownership -> original typed Defer and unchanged code/kind;
    // A7 Fenced ->
    // original abandonment. Both keep original Running entry, no CLI/apply/end.
    use awaken_agent_contract::agent::operator_input::OperatorInputError;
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
        let (executor, opens, prompts, _) = fixture();
        let source = Arc::new(Source {
            store: store.clone(),
            accepted: inputs(false),
            all_inbox: AtomicBool::new(true),
            after_turn: false,
            prompts,
            failure: Some(failure.clone()),
        });
        let original = activation_without_session_home();
        let error = executor
            .execute(original.clone(), context(store.clone(), source))
            .await
            .unwrap_err();
        assert_eq!(opens.load(Ordering::SeqCst), 0);
        assert_eq!(store.run_state(&original.run_id), Some(RunState::Running));
        if failure == OperatorInputReadError::Fenced {
            assert_eq!(
                awaken_runtime_contract::cancellation::abandoned_attempt_cause(&error),
                Some(awaken_runtime_contract::cancellation::CancellationCause::ClaimLost)
            );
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
