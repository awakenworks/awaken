// @formal entrypoint tool_result.conflicting_delivery_operation_never_reuses_a_receipt
// @formal entrypoint tool_result.exact_delivery_retry_replays_one_receipt
//! Durable idempotency receipt recovery for Session Thread tool replies.
//!
//! The logical Thread's committed `ResumeApplied` remains the applied receipt
//! authority. Accepted input is observed from the original Dispatch stage;
//! this classifier owns no receipt store, cache, or alternate admission state.

use awaken_agent_contract::agent::awaiting::ToolCallAuthority;
use awaken_agent_contract::agent::awaiting::{AwaitTarget, ResumeTicket};
use awaken_agent_contract::agent::state::{StateKey as _, Store};
use awaken_agent_contract::agent::thread::Id as ThreadId;
use awaken_agent_contract::thread::read::recovery::RunRecoverySource as _;
use awaken_runtime_contract::runs::RunError;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SessionReplyReceipt {
    Absent,
    Exact,
    Conflict,
    Staged(awaken_session_contract::SessionThreadToolReplyActivity),
}

/// Validate one committed tool ticket against its explicitly named execution
/// authority. This is the only bridge between the neutral ResumeTicket and the
/// Runtime-owned ToolBatch cell; protocol handlers must not infer ownership
/// from a projected public event.
pub fn validate_awaiting_tool_authority(
    thread_id: &ThreadId,
    ticket: &ResumeTicket,
    state_commands: &[awaken_agent_contract::agent::state::Command],
) -> Result<(), RunError> {
    let AwaitTarget::ToolCall {
        reason, authority, ..
    } = ticket.target()
    else {
        return Err(RunError::internal(
            "tool authority validation requires a tool-call ticket",
        ));
    };
    let state = Store::rebuild(state_commands);
    let batch = awaken_tool_contract::ActiveToolBatch::load(&state)
        .map_err(|error| RunError::internal(error.to_string()))?;
    let validate_batch = |batch: &awaken_tool_contract::ToolBatch| {
        batch
            .validate_awaiting_ticket(thread_id, ticket)
            .map_err(|_| {
                RunError::bad_request(
                    "Session Thread awaiting ticket changed after Event admission",
                )
            })
    };
    match (authority, batch.as_ref()) {
        // Native/client tools remain owned by one durable ToolBatch; its
        // complete identity and payload are mandatory.
        (ToolCallAuthority::RuntimeToolBatch, Some(batch)) => validate_batch(batch),
        (ToolCallAuthority::RuntimeToolBatch, None) => Err(RunError::internal(
            "Runtime-owned awaiting tool Run has no ActiveToolBatch",
        )),
        // ACP and another opaque attempt executor commit the closed ticket
        // themselves. Their continuation validates the same ticket and result
        // kind; a stale Runtime batch is not their authority.
        (ToolCallAuthority::RunAttemptExecutor, _) => Ok(()),
        // Historical tickets did not encode their owner. An exact batch proves
        // Runtime ownership; otherwise only the historically emitted executor
        // permission shape is recoverable. New writers are always explicit.
        (ToolCallAuthority::LegacyUnspecified, Some(batch)) => validate_batch(batch),
        (ToolCallAuthority::LegacyUnspecified, None)
            if *reason == awaken_agent_contract::agent::awaiting::ToolAwaitReason::Permission =>
        {
            Ok(())
        }
        (ToolCallAuthority::LegacyUnspecified, None) => Err(RunError::internal(
            "legacy awaiting tool Run has no recoverable execution authority",
        )),
    }
}

/// Fold one committed ResumeApplied fact into the reply-recovery decision.
/// This is the sole classifier used by the history scan and its Kani proof:
/// unrelated facts stutter, a same-correlation/different-operation fact closes
/// the reply as conflicting, and an exact operation receipt is absorbing.
const fn advance_session_reply_receipt(
    current: SessionReplyReceipt,
    same_correlation: bool,
    same_operation: bool,
) -> SessionReplyReceipt {
    if matches!(current, SessionReplyReceipt::Exact) {
        return SessionReplyReceipt::Exact;
    }
    if same_correlation && same_operation {
        SessionReplyReceipt::Exact
    } else if same_correlation {
        SessionReplyReceipt::Conflict
    } else {
        current
    }
}

impl super::CoordinatedThreads {
    /// Observe historical acceptance before applying current-ticket fences.
    /// ResumeApplied shares the consuming ThreadCommit; a complete original
    /// stage proves acceptance while that commit is still pending.
    pub(super) async fn session_thread_tool_reply_receipt(
        &self,
        command: &awaken_session_contract::SessionThreadToolReplyCommand,
    ) -> Result<SessionReplyReceipt, RunError> {
        recover_committed_or_staged_reply(
            || self.committed_session_thread_tool_reply_receipt(command),
            |snapshot| self.staged_session_thread_tool_reply_receipt(command, snapshot),
        )
        .await
    }

    async fn staged_session_thread_tool_reply_receipt(
        &self,
        command: &awaken_session_contract::SessionThreadToolReplyCommand,
        snapshot: awaken_agent_contract::thread::read::recovery::RunRecoverySnapshot,
    ) -> Result<SessionReplyReceipt, RunError> {
        use awaken_dispatch_contract::SessionRunAdmissionReads as _;
        let observation = self
            .owner()?
            .observe_session_resume_input(
                &command.expected_run_id,
                &command.expected_correlation_id,
                &command.delivery_operation_id(),
            )
            .await
            .map_err(|error| match error {
                awaken_dispatch_contract::DispatchError::Conflict(message) => {
                    RunError::conflict(message)
                }
                awaken_dispatch_contract::DispatchError::Unavailable(message) => {
                    RunError::unavailable(message)
                }
                error => RunError::internal(error.to_string()),
            })?;
        if let Some(observed) = observation {
            let thread = command.target.thread_id(&command.session_id);
            let activity = awaken_session_contract::SessionThreadToolReplyActivity::from_dispatch(
                observed.request.thread_id(),
                observed.request.session_thread_id.as_ref(),
                observed.request.session_activity_epoch,
                &ThreadId(command.session_id.to_string()),
            )
            .ok_or_else(|| {
                RunError::internal("staged reply has invalid original Session affinity")
            })?;
            if observed.request.thread_id() != &thread {
                return Err(RunError::internal(
                    "staged reply has invalid original Session affinity",
                ));
            }
            let expected_operation = command.delivery_operation_id();
            for candidate in &observed.inputs {
                if candidate.message_id != expected_operation {
                    if snapshot
                        .applied_resume_operation(
                            &command.expected_run_id,
                            &candidate
                                .delivery()
                                .map_err(|error| RunError::internal(error.to_string()))?
                                .correlation_id,
                            &candidate.message_id,
                        )
                        .map_err(|error| RunError::unavailable(error.to_string()))?
                        .is_some()
                    {
                        // Only original epoch-fenced settlement may remove A.
                        // Its retained row still blocks the unchanged writer,
                        // so do not open B's Root activity under a false Fresh.
                        return Err(RunError::unavailable(
                            "previous applied reply is awaiting original dispatch settlement",
                        ));
                    }
                    return Err(RunError::conflict(
                        "awaiting occurrence already has another unconsumed reply",
                    ));
                }
            }
            let ticket = if matches!(
                command.reply,
                awaken_session_contract::SessionThreadToolReply::Custom { .. }
                    | awaken_session_contract::SessionThreadToolReply::Result { .. }
            ) {
                // Historical PendingInput did not retain the lowering target.
                // Only this identical Thread version proves that the current
                // ticket is still the original producer's source.
                if command.expected_thread_version != Some(snapshot.thread_version) {
                    return Err(RunError::unavailable(
                        "original client-result lowering target is unavailable after prefix advancement",
                    ));
                }
                snapshot
                    .answerable_ticket(&command.expected_run_id)
                    .map_err(|error| RunError::internal(error.to_string()))?
                    .filter(|ticket| {
                        ticket.correlation_id == command.expected_correlation_id
                            && ticket.call_id().unwrap_or_default() == command.tool_use_id
                    })
                    .cloned()
            } else {
                None
            };
            let expected = crate::session_inputs::session_thread_reply_pending_input(
                command,
                ticket.as_ref(),
            )?;
            if observed.inputs.iter().any(|input| input != &expected) {
                return Err(RunError::conflict(
                    "staged reply differs from its complete original command",
                ));
            }
            return Ok(SessionReplyReceipt::Staged(activity));
        }
        Ok(SessionReplyReceipt::Absent)
    }

    pub(super) async fn committed_session_thread_tool_reply_receipt(
        &self,
        command: &awaken_session_contract::SessionThreadToolReplyCommand,
    ) -> Result<
        (
            SessionReplyReceipt,
            awaken_agent_contract::thread::read::recovery::RunRecoverySnapshot,
        ),
        RunError,
    > {
        if !command.has_complete_coordinates() {
            return Err(RunError::bad_request(
                "Session Thread tool reply is incomplete",
            ));
        }
        let thread_id = command.target.thread_id(&command.session_id);
        let commit = self
            .reads
            .commit_for_read(command.session_id.as_str())
            .await?;
        let snapshot = commit
            .recovery_snapshot(&thread_id, &command.expected_run_id)
            .await
            .map_err(|error| RunError::internal(error.to_string()))?;
        let receipt = classify_committed_session_reply(&snapshot, command)?;
        Ok((receipt, snapshot))
    }
}

// Only this finite observation order joins the two original stores. Queue
// mutation remains with Dispatch, and Applied truth remains the Thread audit.
async fn recover_committed_or_staged_reply<C, S, CF, SF>(
    mut committed: C,
    staged: S,
) -> Result<SessionReplyReceipt, RunError>
where
    C: FnMut() -> CF + Send,
    S: FnOnce(awaken_agent_contract::thread::read::recovery::RunRecoverySnapshot) -> SF + Send,
    CF: std::future::Future<
            Output = Result<
                (
                    SessionReplyReceipt,
                    awaken_agent_contract::thread::read::recovery::RunRecoverySnapshot,
                ),
                RunError,
            >,
        > + Send,
    SF: std::future::Future<Output = Result<SessionReplyReceipt, RunError>> + Send,
{
    let (first, snapshot) = committed().await?;
    if first == SessionReplyReceipt::Exact {
        return Ok(first);
    }
    // Earlier Await occurrences may legally reuse correlation/call bytes. An
    // older different-operation audit is not proof against this complete later
    // stage; the atomic original intent comparison must still be observed.
    let intake = staged(snapshot).await?;
    if intake != SessionReplyReceipt::Absent {
        return Ok(intake);
    }
    // Applied commit and original settlement may remove the queue row after
    // first observation. No loop, retry budget or cross-store transaction.
    committed().await.map(|(receipt, _)| receipt)
}

fn classify_committed_session_reply(
    snapshot: &awaken_agent_contract::thread::read::recovery::RunRecoverySnapshot,
    command: &awaken_session_contract::SessionThreadToolReplyCommand,
) -> Result<SessionReplyReceipt, RunError> {
    if snapshot.thread_id != command.target.thread_id(&command.session_id)
        || snapshot.claimed_run_id != command.expected_run_id
    {
        return Err(RunError::internal(
            "reply receipt snapshot differs from its exact target",
        ));
    }
    let exact = snapshot
        .applied_resume_operation(
            &command.expected_run_id,
            &command.expected_correlation_id,
            &command.delivery_operation_id(),
        )
        .map_err(|error| RunError::unavailable(error.to_string()))?;
    let same_correlation = exact.is_some()
        || snapshot.events.iter().any(|event| {
            event.run_id == command.expected_run_id
                && event.kind == awaken_agent_contract::audit::kind::Kind::ResumeApplied
                && event
                    .payload
                    .get("correlation_id")
                    .and_then(serde_json::Value::as_str)
                    == Some(command.expected_correlation_id.as_str())
        });
    Ok(advance_session_reply_receipt(
        SessionReplyReceipt::Absent,
        same_correlation,
        exact.is_some(),
    ))
}

#[cfg(test)]
mod recovery_tests {
    use super::*;
    use awaken_agent_contract::agent::awaiting::{PauseReason, ResumeTicket};
    use awaken_agent_contract::agent::run::{EndCause, Id as RunId};
    use awaken_agent_contract::thread::commit::coordinator::Coordinator as _;
    use awaken_agent_contract::thread::commit::staged::{RunDisposition, ThreadCommit};
    use awaken_dispatch_contract::{
        DispatchClaims as _, DispatchEnqueue as _, DispatchSettlement as _, Outbox as _,
        SessionContinuationOutbox as _, SessionRunAdmissionReads as _,
    };
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    fn original_command(
        run: &RunId,
        thread: &ThreadId,
        correlation: &str,
    ) -> awaken_session_contract::SessionThreadToolReplyCommand {
        awaken_session_contract::SessionThreadToolReplyCommand {
            session_id: thread.0.as_str().into(),
            tool_request_event_id: Some("original-operation".into()),
            expected_thread_version: Some(1),
            target: awaken_session_contract::SessionThreadTarget::Primary,
            expected_run_id: run.clone(),
            expected_correlation_id: correlation.into(),
            tool_use_id: String::new(),
            reply: awaken_session_contract::SessionThreadToolReply::Input("answer".into()),
            accompanying_system: None,
        }
    }

    #[tokio::test]
    async fn applied_commit_and_queue_settlement_between_reads_require_the_final_audit() {
        // RR1 first real Thread prefix has no ResumeApplied. A barrier holds
        // the read before atomic stage observation while another future commits
        // the actual receipt and original epoch-fenced settle deletes pending.
        // RR2 stage then proves None, but the final actual audit read is Exact.
        // Removing that final read loses this reply: no cross-store transaction
        // can replace the two owners. No mock Applied fact, test state machine,
        // deadline extension, retry loop or extra receipt store participates.
        let clock = awaken_time::system_clock();
        let dispatch = awaken_dispatch_store::SqliteDispatchStore::open_in_memory(clock.clone())
            .await
            .unwrap();
        let commit = awaken_store_inmem::MemoryCommitCoordinator::new(clock);
        let run = RunId("receipt-race-run".into());
        let thread = ThreadId("receipt-race-session".into());
        let ticket = ResumeTicket::new(
            "receipt-correlation",
            run.clone(),
            thread.clone(),
            "snapshot",
            "catalog",
            AwaitTarget::Pause(PauseReason::Manual),
        );
        commit
            .commit(ThreadCommit::assemble(
                thread.clone(),
                RunDisposition::awaiting(ticket.clone()),
                true,
                Vec::new(),
                Vec::new(),
                Vec::new(),
            ))
            .await
            .unwrap();
        dispatch
            .enqueue(
                awaken_dispatch_contract::RunDispatch::new(
                    awaken_runtime_contract::RunActivation::new(
                        run.clone(),
                        thread.clone(),
                        crate::test_support::publication("receipt-race"),
                        Vec::new(),
                    ),
                )
                .for_session(thread.clone())
                .with_session_activity_epoch(1),
            )
            .await
            .unwrap();
        let command = original_command(&run, &thread, &ticket.correlation_id);
        let input =
            crate::session_inputs::session_thread_reply_pending_input(&command, Some(&ticket))
                .unwrap();
        dispatch
            .stage_session_resume(input.clone(), &thread, Some(1), Some(2))
            .await
            .unwrap();
        dispatch.relay().await.unwrap();
        let claimed = dispatch
            .claim_run(&run, "receipt-worker", 60_000, &Default::default())
            .await
            .unwrap()
            .unwrap();
        let before_stage = tokio::sync::Notify::new();
        let release_stage = tokio::sync::Notify::new();
        let audit_reads = AtomicUsize::new(0);
        let recovery = recover_committed_or_staged_reply(
            || async {
                let snapshot = commit.recovery_snapshot(&thread, &run).await.unwrap();
                let receipt = classify_committed_session_reply(&snapshot, &command)?;
                if audit_reads.fetch_add(1, Ordering::SeqCst) == 0 {
                    assert_eq!(
                        receipt,
                        SessionReplyReceipt::Absent,
                        "RR1 actual first prefix"
                    );
                }
                Ok((receipt, snapshot))
            },
            |_snapshot| async {
                before_stage.notify_one();
                tokio::time::timeout(std::time::Duration::from_secs(5), release_stage.notified())
                    .await
                    .expect("RR1 consumer must release the actual stage read");
                let observed = dispatch
                    .observe_session_resume_input(
                        &run,
                        &input.delivery().unwrap().correlation_id,
                        &input.message_id,
                    )
                    .await
                    .unwrap();
                assert!(
                    observed.is_none(),
                    "RR2 original settlement removed the queue fact"
                );
                Ok(SessionReplyReceipt::Absent)
            },
        );
        let consume = async {
            tokio::time::timeout(std::time::Duration::from_secs(5), before_stage.notified())
                .await
                .expect("RR1 first actual audit must reach the stage-read barrier");
            commit
                .commit(ThreadCommit::assemble(
                    thread.clone(),
                    RunDisposition::ended(run.clone(), EndCause::NaturalEnd),
                    true,
                    Vec::new(),
                    Vec::new(),
                    vec![
                        awaken_agent_contract::audit::run_event::RunEvent::ResumeApplied {
                            operation_id: command.delivery_operation_id(),
                            correlation_id: command.expected_correlation_id.clone(),
                        }
                        .into(),
                    ],
                ))
                .await
                .unwrap();
            assert_eq!(
                dispatch
                    .settle(
                        &run,
                        claimed.lease.epoch(),
                        awaken_dispatch_contract::DispatchOutcome::Done,
                        std::slice::from_ref(&input.message_id)
                    )
                    .await
                    .unwrap(),
                awaken_dispatch_contract::SettleOutcome::Applied
            );
            release_stage.notify_one();
        };
        let (result, ()) = tokio::join!(recovery, consume);
        assert_eq!(
            result.unwrap(),
            SessionReplyReceipt::Exact,
            "RR2 final audit is indispensable"
        );
        assert_eq!(audit_reads.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn stage_error_remains_error_without_an_absence_or_retry() {
        // RR3 first audit absent + source read unavailable -> same typed error;
        // the source fault is not None, so no second read/claimed fresh activity.
        let reads = Arc::new(AtomicUsize::new(0));
        let commit = awaken_store_inmem::MemoryCommitCoordinator::new(awaken_time::system_clock());
        let run = RunId("stage-error-run".into());
        let thread = ThreadId("stage-error-thread".into());
        let command = original_command(&run, &thread, "stage-error-correlation");
        let result = recover_committed_or_staged_reply(
            || async {
                reads.fetch_add(1, Ordering::SeqCst);
                let snapshot = commit.recovery_snapshot(&thread, &run).await.unwrap();
                let receipt = classify_committed_session_reply(&snapshot, &command)?;
                Ok((receipt, snapshot))
            },
            |_snapshot| async { Err(RunError::unavailable("stage source unavailable")) },
        )
        .await
        .unwrap_err();
        assert_eq!(
            result.kind,
            awaken_runtime_contract::runs::RunErrorKind::Unavailable
        );
        assert_eq!(reads.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn applied_receipt_distinguishes_original_active_await_from_later_reuse() {
        // RR4 original A stays active while the same occurrence claims Applied
        // -> inconsistent, never acknowledge. RR5 actual consumption removes
        // A's ticket -> Exact. RR6 a later genuine Await reuses corr/call bytes
        // -> old complete A replays Exact, without answering or mutating B.
        let commit = awaken_store_inmem::MemoryCommitCoordinator::new(awaken_time::system_clock());
        let run = RunId("receipt-occurrence-run".into());
        let thread = ThreadId("receipt-occurrence-session".into());
        let ticket = ResumeTicket::new(
            "same-correlation",
            run.clone(),
            thread.clone(),
            "snapshot",
            "catalog",
            AwaitTarget::Pause(PauseReason::Manual),
        );
        let command = original_command(&run, &thread, &ticket.correlation_id);
        commit
            .commit(ThreadCommit::assemble(
                thread.clone(),
                RunDisposition::awaiting(ticket.clone()),
                true,
                Vec::new(),
                Vec::new(),
                Vec::new(),
            ))
            .await
            .unwrap();
        let applied = || {
            awaken_agent_contract::audit::run_event::RunEvent::ResumeApplied {
                operation_id: command.delivery_operation_id(),
                correlation_id: command.expected_correlation_id.clone(),
            }
            .into()
        };
        let mut inconsistent =
            ThreadCommit::rescheduled(thread.clone(), RunDisposition::awaiting(ticket.clone()), 2);
        inconsistent.events.push(applied());
        commit.commit(inconsistent).await.unwrap();
        assert!(
            classify_committed_session_reply(
                &commit.recovery_snapshot(&thread, &run).await.unwrap(),
                &command
            )
            .is_err(),
            "RR4 same original occurrence"
        );
        // RR4's intentionally contradictory history is not repaired by appending
        // another identical Applied. The valid-consumption rows use a separate
        // original Store; duplicate exact facts must remain explicit ambiguity.
        let commit = awaken_store_inmem::MemoryCommitCoordinator::new(awaken_time::system_clock());
        commit
            .commit(ThreadCommit::assemble(
                thread.clone(),
                RunDisposition::awaiting(ticket.clone()),
                true,
                Vec::new(),
                Vec::new(),
                Vec::new(),
            ))
            .await
            .unwrap();
        commit
            .commit(ThreadCommit::assemble(
                thread.clone(),
                RunDisposition::running(run.clone()),
                true,
                Vec::new(),
                Vec::new(),
                vec![applied()],
            ))
            .await
            .unwrap();
        assert_eq!(
            classify_committed_session_reply(
                &commit.recovery_snapshot(&thread, &run).await.unwrap(),
                &command
            )
            .unwrap(),
            SessionReplyReceipt::Exact,
            "RR5"
        );
        commit
            .commit(ThreadCommit::assemble(
                thread.clone(),
                RunDisposition::awaiting(ticket.clone()),
                true,
                Vec::new(),
                Vec::new(),
                Vec::new(),
            ))
            .await
            .unwrap();
        let before = commit.recovery_snapshot(&thread, &run).await.unwrap();
        assert_eq!(
            classify_committed_session_reply(&before, &command).unwrap(),
            SessionReplyReceipt::Exact,
            "RR6 later occurrence"
        );
        assert_eq!(
            commit.recovery_snapshot(&thread, &run).await.unwrap(),
            before,
            "RR6 read only"
        );
    }
}

#[cfg(test)]
mod exhaustive {
    use super::*;

    const EVERY_RECEIPT: [SessionReplyReceipt; 4] = [
        SessionReplyReceipt::Absent,
        SessionReplyReceipt::Conflict,
        SessionReplyReceipt::Exact,
        SessionReplyReceipt::Staged(
            awaken_session_contract::SessionThreadToolReplyActivity::ThreadExtension,
        ),
    ];

    const fn listed_receipt(receipt: SessionReplyReceipt) -> usize {
        match receipt {
            SessionReplyReceipt::Absent => 0,
            SessionReplyReceipt::Conflict => 1,
            SessionReplyReceipt::Exact => 2,
            SessionReplyReceipt::Staged(_) => 3,
        }
    }

    #[test]
    fn every_reply_receipt_is_listed() {
        for (index, receipt) in EVERY_RECEIPT.into_iter().enumerate() {
            assert_eq!(listed_receipt(receipt), index);
        }
    }

    /// @exhaustive SessionReplyReceipt(4) x bool(2) x bool(2) = 16
    /// @obligation tool_result.conflicting_delivery_operation_never_reuses_a_receipt
    /// @obligation tool_result.exact_delivery_retry_replays_one_receipt
    #[test]
    fn resume_receipt_classification_is_exact_and_conflict_absorbing() {
        // K1=C1+C2=>Exact, K2=C1+!C2+!C3=>Conflict, K3=!C1=>unchanged,
        // K4=C3=>Exact.
        let mut cases = 0;
        for current in EVERY_RECEIPT {
            for same_correlation in [false, true] {
                for same_operation in [false, true] {
                    let next =
                        advance_session_reply_receipt(current, same_correlation, same_operation);
                    if current == SessionReplyReceipt::Exact || (same_correlation && same_operation)
                    {
                        assert!(next == SessionReplyReceipt::Exact, "K1/K4");
                    } else if same_correlation {
                        assert!(next == SessionReplyReceipt::Conflict, "K2");
                    } else {
                        assert!(next == current, "K3");
                    }
                    cases += 1;
                }
            }
        }
        assert_eq!(cases, 16);
    }
}
