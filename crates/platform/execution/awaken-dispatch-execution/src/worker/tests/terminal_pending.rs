use super::*;
use awaken_dispatch_contract::{
    DispatchSettlementError, DispatchSettlementObserver, SessionChildAdmission,
};
use std::sync::atomic::{AtomicUsize, Ordering};

#[derive(Default)]
struct PendingOnce(AtomicUsize);

#[async_trait::async_trait]
impl DispatchSettlementObserver for PendingOnce {
    async fn before_settle(
        &self,
        _dispatch: &crate::RunDispatch,
        _claim: &RunClaim,
        _committed_state: &RunState,
        _cancellation_requested: bool,
        _prefix: Option<
            std::sync::Arc<awaken_agent_contract::thread::read::recovery::RunRecoverySnapshot>,
        >,
    ) -> Result<(), DispatchSettlementError> {
        if self.0.fetch_add(1, Ordering::SeqCst) == 0 {
            Err(DispatchSettlementError(
                "committed lifecycle boundary is not yet visible".into(),
            ))
        } else {
            Ok(())
        }
    }
}

#[tokio::test]
async fn terminal_observation_pending_defers_only_the_exact_claim() {
    // Causes: C1 an Awaiting dispatch has an exact committed terminal and
    // scanner claim A; C2 the Session observer is pending once, then ready; C3 the retry
    // deadline is before/after expiry; C4 A tries to settle after B recovers.
    // Effects: E1 pending writes no Done receipt and releases only A's claim;
    // E2 neither scanner nor B can claim before the deadline; E3 B gets a higher epoch and
    // settles the same terminal exactly once; E4 A is fenced. Rules:
    // P1=C1+pending=>E1+E2; P2=C1+ready+expired=>E3; P3=C4=>E4.
    // The observer returns before any physical effect; other error classes
    // retain the existing claim-fenced failure behavior.
    let clock = Arc::new(awaken_lease_testkit::ManualClock::new(0));
    let store = Arc::new(MemoryDispatchStore::new(clock.clone()));
    let run_id = RunId("terminal-pending-run".into());
    let thread_id = ThreadId("terminal-pending-thread".into());
    let terminal = RunState::Ended(EndCause::NaturalEnd);
    let activation = RunActivation::new(
        run_id.clone(),
        thread_id.clone(),
        ExecutableAgentSnapshot::builder("terminal-pending-snapshot")
            .model(
                awaken_runtime_contract::resolved::ModelBinding::parse("test", "test", "native")
                    .expect("P1 complete model binding"),
            )
            .build(),
        Vec::new(),
    );
    store
        .enqueue_session_child(
            crate::RunDispatch::new(activation)
                .for_session(ThreadId("terminal-pending-session".into()))
                .with_session_activity_epoch(1),
            SessionChildAdmission::new(25, Vec::new()),
        )
        .await
        .expect("P1 admit the exact Session child");
    let parked = store
        .claim("worker-a", 1_000, &Default::default())
        .await
        .expect("P1 initial claim")
        .expect("P1 runnable dispatch");
    assert_eq!(
        store
            .settle(
                &run_id,
                parked.lease.epoch(),
                DispatchOutcome::Awaiting,
                &[]
            )
            .await
            .expect("P1 park for terminal recovery"),
        crate::SettleOutcome::Applied,
    );
    let first = store
        .claim_for_terminal_recovery(&run_id, "scanner-a", 1_000)
        .await
        .expect("P1 terminal recovery claim")
        .expect("P1 scanner claims Awaiting dispatch");
    let first_epoch = first.lease.epoch();
    let reader: Arc<dyn CommittedThreadView> = Arc::new(TerminalView(RunRecord {
        id: run_id.clone(),
        thread_id,
        state: terminal.clone(),
    }));
    let observer = Arc::new(PendingOnce::default());
    let worker = |owner| {
        DispatchWorker::from_parts(
            Arc::new(Runtime::new()),
            store.clone(),
            Arc::new(MemoryCommitCoordinator::new(awaken_time::system_clock())),
            reader.clone(),
            owner,
        )
        .with_settlement_observer(observer.clone())
    };

    let pending = worker("scanner-a")
        .settle_claimed_terminal(first)
        .await
        .expect_err("P1 pending observation cannot publish Done");
    assert!(pending.is_settlement_observation_pending(), "P1/E1");
    assert_eq!(
        store
            .dispatch_summary(&run_id)
            .await
            .unwrap()
            .unwrap()
            .state,
        crate::DispatchState::Pending,
        "P1/E1 exact claim released"
    );
    assert!(
        store
            .completion_events_after(0, 10)
            .await
            .unwrap()
            .is_empty(),
        "P1/E1 pending observation cannot publish Done"
    );
    assert!(
        store
            .claim_for_terminal_recovery(&run_id, "scanner-a", 1_000)
            .await
            .unwrap()
            .is_none(),
        "P1/E2 terminal scanner observes retry deadline"
    );
    assert!(
        store
            .claim("worker-b", 1_000, &Default::default())
            .await
            .unwrap()
            .is_none(),
        "P1/E2 ordinary Worker observes retry deadline"
    );

    let retry_after_ms = crate::pool::claim_failure_backoff(first_epoch).as_millis() as u64;
    clock.advance(retry_after_ms + 1);
    let second = store
        .claim("worker-b", 1_000, &Default::default())
        .await
        .expect("P2 claim B")
        .expect("P2 retry became eligible");
    assert!(second.lease.epoch() > first_epoch, "P2/E3 higher epoch");
    assert_eq!(
        worker("worker-b")
            .settle_claimed_terminal(second)
            .await
            .expect("P2 exact terminal settlement"),
        Some((run_id.clone(), terminal)),
        "P2/E3 one committed terminal"
    );
    assert_eq!(
        observer.0.load(Ordering::SeqCst),
        2,
        "P2/E3 observer retried once"
    );
    assert_eq!(
        store.completion_events_after(0, 10).await.unwrap().len(),
        1,
        "P2/E3 one completion tombstone"
    );
    assert_eq!(
        store
            .settle(&run_id, first_epoch, DispatchOutcome::Done, &[])
            .await
            .unwrap(),
        crate::SettleOutcome::Fenced,
        "P3/E4 old owner fenced"
    );
}

#[derive(Default)]
struct RecordingObserver {
    calls: tokio::sync::Mutex<Vec<(RunId, RunState, bool)>>,
}

#[async_trait::async_trait]
impl DispatchSettlementObserver for RecordingObserver {
    async fn before_settle(
        &self,
        dispatch: &crate::RunDispatch,
        _claim: &RunClaim,
        committed_state: &RunState,
        cancellation_requested: bool,
        _prefix: Option<
            std::sync::Arc<awaken_agent_contract::thread::read::recovery::RunRecoverySnapshot>,
        >,
    ) -> Result<(), DispatchSettlementError> {
        self.calls.lock().await.push((
            dispatch.run_id().clone(),
            committed_state.clone(),
            cancellation_requested,
        ));
        Ok(())
    }
}

fn test_activation(run_id: &RunId, thread_id: &ThreadId) -> RunActivation {
    RunActivation::new(
        run_id.clone(),
        thread_id.clone(),
        ExecutableAgentSnapshot::builder("cancelled-quiescent-snapshot")
            .model(
                awaken_runtime_contract::resolved::ModelBinding::parse("test", "test", "native")
                    .expect("complete model binding"),
            )
            .build(),
        Vec::new(),
    )
}

fn dead_worker_snapshot(worker_id: &str) -> awaken_worker_contract::WorkerSnapshot {
    let mut manifest = awaken_worker_contract::WorkerManifest::default();
    manifest.runtime_protocol.min = 1;
    manifest.runtime_protocol.max = awaken_worker_contract::CURRENT_RUNTIME_PROTOCOL_VERSION;
    manifest.capabilities.extend([
        awaken_worker_contract::PREPARED_SESSION_DISPATCH_CAPABILITY.to_owned(),
        awaken_worker_contract::TOOL_RESULT_JOURNAL_CAPABILITY.to_owned(),
    ]);
    manifest.capacity.max_concurrent = 4;
    let fingerprint = manifest.fingerprint().expect("manifest fingerprint");
    awaken_worker_contract::WorkerSnapshot {
        identity: awaken_worker_contract::WorkerIdentity {
            worker_id: worker_id.to_string(),
            incarnation_id: "inc-dead".to_string(),
            generation: 1,
        },
        state: awaken_worker_contract::WorkerState::Ready,
        manifest,
        capability_fingerprint: fingerprint,
        in_flight: 0,
        warm_environment_shapes: Default::default(),
        credential_observations: Default::default(),
        acp_capability_observations: Default::default(),
        expires_at_ms: 100_000,
    }
}

fn pinned_sandbox_dispatch(
    run_id: &RunId,
    thread_id: &ThreadId,
    session_id: &ThreadId,
) -> crate::RunDispatch {
    let mut dispatch = crate::RunDispatch::new(test_activation(run_id, thread_id))
        .for_session(session_id.clone())
        .with_session_activity_epoch(1);
    dispatch.placement.location = awaken_worker_contract::ExecutionLocation::RemoteRequired;
    dispatch.placement.runtime_protocol_version =
        awaken_worker_contract::CURRENT_RUNTIME_PROTOCOL_VERSION;
    dispatch.placement.required_capabilities.extend([
        awaken_worker_contract::PREPARED_SESSION_DISPATCH_CAPABILITY.to_owned(),
        awaken_worker_contract::TOOL_RESULT_JOURNAL_CAPABILITY.to_owned(),
    ]);
    dispatch.placement.recovery =
        awaken_worker_contract::WorkerRecoveryMode::RequireSandboxContinuity;
    dispatch
}

#[tokio::test]
async fn cancelled_quiescent_pending_and_awaiting_decision_table() {
    // FMECA cause/effect decision table for quiescent cancelled terminal recovery:
    //   C1 committed Thread view: Nonterminal | Exact(NaturalEnd) | IdentityConflict
    //   C2 dispatch state: Pending | Awaiting | Leased
    //   C3 cancellation_requested: true | false
    //   C4 physical_attempt_active: false | true
    //   C5 worker_assignment: pinned to a deleted Worker (RequireSandboxContinuity)
    //   C6 settlement observer: Ok | PendingOnce
    //
    //   R1:  IdentityConflict + Pending + cancel=true + quiescent => fail closed Err, no settle
    //   R2:  Exact(NaturalEnd) + Pending + cancel=true + quiescent + dead worker => settle NaturalEnd (never Cancelled)
    //   R3a: Nonterminal + Pending + cancel=true + quiescent + dead worker => commit Ended(Cancelled) & settle Done
    //   R3b: Nonterminal + Awaiting + cancel=true + quiescent => commit Ended(Cancelled) & settle Done
    //   R3c: Follow-up ordinary Run on same Thread after R3a => commits & settles cleanly
    //   R3d: Nonterminal + Pending + cancel=true + quiescent + PendingOnce => commit Cancelled, defer claim, retry settles once
    //   R4a: Nonterminal + Leased + cancel=true + physical_attempt_active=true => untouched (Ok(None))
    //   R5:  Nonterminal + Pending + cancel=false + quiescent + dead worker => untouched (Ok(None)), remains Pending

    // --- R1: IdentityConflict fails closed even when cancellation_requested=true ---
    {
        let clock = Arc::new(awaken_lease_testkit::ManualClock::new(10));
        let store = Arc::new(MemoryDispatchStore::new(clock));
        let run_id = RunId("r1-conflict-run".into());
        let thread_id = ThreadId("r1-thread".into());
        store
            .enqueue(crate::RunDispatch::new(test_activation(
                &run_id, &thread_id,
            )))
            .await
            .unwrap();
        store.cancel(&run_id).await.unwrap();
        let conflict_reader: Arc<dyn CommittedThreadView> = Arc::new(TerminalView(RunRecord {
            id: run_id.clone(),
            thread_id: ThreadId("r1-wrong-thread".into()),
            state: RunState::Ended(EndCause::NaturalEnd),
        }));
        let worker = DispatchWorker::from_parts(
            Arc::new(Runtime::new()),
            store.clone(),
            Arc::new(MemoryCommitCoordinator::new(awaken_time::system_clock())),
            conflict_reader,
            "boundary-r1",
        );
        let err = worker
            .reconcile_committed_terminal(&run_id, store.as_ref())
            .await
            .expect_err("R1: identity conflict must fail closed even when cancelled");
        assert!(
            matches!(err, Error::Dispatch(crate::DispatchError::Rejected(_))),
            "R1: expected Rejected, got {err:?}"
        );
        assert_eq!(
            store
                .dispatch_summary(&run_id)
                .await
                .unwrap()
                .unwrap()
                .state,
            crate::DispatchState::Pending,
            "R1: dispatch must remain Pending"
        );
    }

    // --- R2: Exact(NaturalEnd) + cancel=true + dead worker preserves NaturalEnd ---
    {
        let clock = Arc::new(awaken_lease_testkit::ManualClock::new(10));
        let store = Arc::new(MemoryDispatchStore::new(clock));
        let run_id = RunId("r2-natural-wins".into());
        let thread_id = ThreadId("r2-thread".into());
        let session_id = ThreadId("r2-session".into());
        let dead = dead_worker_snapshot("awaken-worker-deleted-r2");
        store
            .enqueue_session_child(
                pinned_sandbox_dispatch(&run_id, &thread_id, &session_id),
                SessionChildAdmission::new(25, Vec::new()),
            )
            .await
            .unwrap();
        let first = store
            .claim_placed(
                &dead,
                vec![dead.clone()],
                Arc::new(awaken_worker_contract::LeastLoadedPolicy),
                1_000,
            )
            .await
            .unwrap()
            .expect("R2 initial claim pins dead worker");
        store
            .defer_claim(&RunClaim::from(&first.lease), 0)
            .await
            .unwrap();
        store.cancel(&run_id).await.unwrap();
        let reader: Arc<dyn CommittedThreadView> = Arc::new(TerminalView(RunRecord {
            id: run_id.clone(),
            thread_id: thread_id.clone(),
            state: RunState::Ended(EndCause::NaturalEnd),
        }));
        let observer = Arc::new(RecordingObserver::default());
        let worker = DispatchWorker::from_parts(
            Arc::new(Runtime::new()),
            store.clone(),
            Arc::new(MemoryCommitCoordinator::new(awaken_time::system_clock())),
            reader,
            "boundary-r2",
        )
        .with_settlement_observer(observer.clone());
        let settled = worker
            .reconcile_committed_terminal(&run_id, store.as_ref())
            .await
            .expect("R2 reconcile succeeds");
        assert_eq!(
            settled,
            Some((run_id.clone(), RunState::Ended(EndCause::NaturalEnd))),
            "R2: exact committed NaturalEnd must never be overwritten with Cancelled"
        );
        assert_eq!(
            *observer.calls.lock().await,
            vec![(run_id.clone(), RunState::Ended(EndCause::NaturalEnd), true)],
            "R2: observer saw NaturalEnd with cancellation_requested=true"
        );
        assert!(
            store
                .list_dispatches_for_session(&session_id)
                .await
                .unwrap()
                .is_empty(),
            "R2: dispatch settled Done"
        );
    }

    // --- R3a & R3c: Nonterminal + Pending + cancel=true + quiescent + dead worker => Ended(Cancelled) + follow-up Run unblocked ---
    {
        let clock = Arc::new(awaken_lease_testkit::ManualClock::new(10));
        let store = Arc::new(MemoryDispatchStore::new(clock));
        let run_id = RunId("r3a-cancelled-pending".into());
        let thread_id = ThreadId("r3a-thread".into());
        let session_id = ThreadId("r3a-session".into());
        store
            .enqueue_session_child(
                pinned_sandbox_dispatch(&run_id, &thread_id, &session_id),
                SessionChildAdmission::new(25, Vec::new()),
            )
            .await
            .unwrap();
        // Pin assignment to a Worker Pod that is subsequently deleted, then release back to Pending and cancel.
        let dead = dead_worker_snapshot("awaken-worker-deleted-r3a");
        let first = store
            .claim_placed(
                &dead,
                vec![dead.clone()],
                Arc::new(awaken_worker_contract::LeastLoadedPolicy),
                1_000,
            )
            .await
            .unwrap()
            .expect("R3a pin assignment to worker that will vanish");
        store
            .defer_claim(&RunClaim::from(&first.lease), 0)
            .await
            .unwrap();
        store.cancel(&run_id).await.unwrap();

        let summary = store.dispatch_summary(&run_id).await.unwrap().unwrap();
        assert_eq!(summary.state, crate::DispatchState::Pending);
        assert!(summary.cancellation_requested);
        assert!(!summary.physical_attempt_active);

        let commit = Arc::new(MemoryCommitCoordinator::new(awaken_time::system_clock()));
        let observer = Arc::new(RecordingObserver::default());
        let worker = DispatchWorker::from_parts(
            Arc::new(Runtime::new()),
            store.clone(),
            commit.clone(),
            commit.clone(),
            "boundary-r3a",
        )
        .with_settlement_observer(observer.clone());
        let settled = worker
            .reconcile_committed_terminals(8, store.as_ref())
            .await
            .expect("R3a reconcile scan succeeds");
        assert_eq!(
            settled,
            vec![(run_id.clone(), RunState::Ended(EndCause::Cancelled))],
            "R3a: cancelled quiescent Pending dispatch pinned to dead worker must settle to Ended(Cancelled)"
        );
        assert_eq!(
            *observer.calls.lock().await,
            vec![(run_id.clone(), RunState::Ended(EndCause::Cancelled), true)],
            "R3a: observer saw Ended(Cancelled) with cancellation_requested=true"
        );
        assert_eq!(
            commit.run_state(&run_id),
            Some(RunState::Ended(EndCause::Cancelled)),
            "R3a: committed Thread ledger must record Ended(Cancelled)"
        );
        assert!(
            store
                .list_dispatches_for_session(&session_id)
                .await
                .unwrap()
                .is_empty(),
            "R3a: no unsettled dispatches remain for session"
        );
        assert_eq!(
            store.completion_events_after(0, 10).await.unwrap().len(),
            1,
            "R3a: exactly one completion tombstone written"
        );

        // R3c: Follow-up new Run on the same Thread can now be enqueued, claimed, and committed cleanly.
        let follow_up = RunId("r3c-followup-run".into());
        store
            .enqueue(crate::RunDispatch::new(test_activation(
                &follow_up, &thread_id,
            )))
            .await
            .unwrap();
        let next_claim = store
            .claim("fresh-worker", 1_000, &Default::default())
            .await
            .unwrap()
            .expect("R3c: follow-up Run must be claimable once cancelled Pending row is settled");
        assert_eq!(next_claim.lease.run_id(), &follow_up);
        awaken_agent_contract::thread::commit::commit_run(
            commit.as_ref(),
            &thread_id,
            RunDisposition::ended(follow_up.clone(), EndCause::NaturalEnd),
            Vec::new(),
            Vec::new(),
        )
        .await
        .expect("R3c: follow-up Run commits cleanly on same Thread");
        assert_eq!(
            commit.run_state(&follow_up),
            Some(RunState::Ended(EndCause::NaturalEnd))
        );
    }

    // --- R3b: Nonterminal + Awaiting + cancel=true + quiescent => Ended(Cancelled) ---
    {
        let clock = Arc::new(awaken_lease_testkit::ManualClock::new(10));
        let store = Arc::new(MemoryDispatchStore::new(clock));
        let run_id = RunId("r3b-cancelled-awaiting".into());
        let thread_id = ThreadId("r3b-thread".into());
        store
            .enqueue(crate::RunDispatch::new(test_activation(
                &run_id, &thread_id,
            )))
            .await
            .unwrap();
        let parked = store
            .claim("worker-r3b", 1_000, &Default::default())
            .await
            .unwrap()
            .unwrap();
        store
            .settle(
                &run_id,
                parked.lease.epoch(),
                DispatchOutcome::Awaiting,
                &[],
            )
            .await
            .unwrap();
        store.cancel(&run_id).await.unwrap();

        let commit = Arc::new(MemoryCommitCoordinator::new(awaken_time::system_clock()));
        let worker = DispatchWorker::from_parts(
            Arc::new(Runtime::new()),
            store.clone(),
            commit.clone(),
            commit.clone(),
            "boundary-r3b",
        );
        let settled = worker
            .reconcile_committed_terminal(&run_id, store.as_ref())
            .await
            .expect("R3b reconcile succeeds");
        assert_eq!(
            settled,
            Some((run_id.clone(), RunState::Ended(EndCause::Cancelled))),
            "R3b: cancelled quiescent Awaiting dispatch must settle to Ended(Cancelled)"
        );
        assert_eq!(
            commit.run_state(&run_id),
            Some(RunState::Ended(EndCause::Cancelled))
        );
    }

    // --- R3d: Cancelled Pending + PendingOnce observer defers safely, retry settles once ---
    {
        let clock = Arc::new(awaken_lease_testkit::ManualClock::new(10));
        let store = Arc::new(MemoryDispatchStore::new(clock.clone()));
        let run_id = RunId("r3d-cancelled-pending-observer".into());
        let thread_id = ThreadId("r3d-thread".into());
        let session_id = ThreadId("r3d-session".into());
        store
            .enqueue_session_child(
                crate::RunDispatch::new(test_activation(&run_id, &thread_id))
                    .for_session(session_id)
                    .with_session_activity_epoch(1),
                SessionChildAdmission::new(25, Vec::new()),
            )
            .await
            .unwrap();
        store.cancel(&run_id).await.unwrap();

        let commit = Arc::new(MemoryCommitCoordinator::new(awaken_time::system_clock()));
        let observer = Arc::new(PendingOnce::default());
        let worker = DispatchWorker::from_parts(
            Arc::new(Runtime::new()),
            store.clone(),
            commit.clone(),
            commit.clone(),
            "boundary-r3d",
        )
        .with_settlement_observer(observer.clone());

        let first_err = worker
            .reconcile_committed_terminal(&run_id, store.as_ref())
            .await
            .expect_err("R3d: pending observer must withhold Done");
        assert!(
            first_err.is_settlement_observation_pending(),
            "R3d: pending error"
        );
        assert_eq!(
            commit.run_state(&run_id),
            Some(RunState::Ended(EndCause::Cancelled)),
            "R3d: Cancelled commit persisted before observer deferred"
        );
        assert!(
            store
                .completion_events_after(0, 10)
                .await
                .unwrap()
                .is_empty(),
            "R3d: no Done tombstone before observer accepts"
        );
        // Immediate retry is blocked by the deferred backoff deadline.
        assert_eq!(
            worker
                .reconcile_committed_terminal(&run_id, store.as_ref())
                .await
                .unwrap(),
            None,
            "R3d: immediate retry respects deferred backoff"
        );
        let retry_after_ms = crate::pool::claim_failure_backoff(1).as_millis() as u64;
        clock.advance(retry_after_ms + 1);
        let settled = worker
            .reconcile_committed_terminal(&run_id, store.as_ref())
            .await
            .expect("R3d: retry after backoff succeeds");
        assert_eq!(
            settled,
            Some((run_id.clone(), RunState::Ended(EndCause::Cancelled))),
            "R3d: second attempt settles exact committed Cancelled once"
        );
        assert_eq!(
            observer.0.load(Ordering::SeqCst),
            2,
            "R3d: observer called twice"
        );
        assert_eq!(store.completion_events_after(0, 10).await.unwrap().len(), 1);
    }

    // --- R4a: Nonterminal + Leased + cancel=true + physical_attempt_active=true => untouched ---
    {
        let clock = Arc::new(awaken_lease_testkit::ManualClock::new(10));
        let store = Arc::new(MemoryDispatchStore::new(clock));
        let run_id = RunId("r4a-active-attempt".into());
        let thread_id = ThreadId("r4a-thread".into());
        store
            .enqueue(crate::RunDispatch::new(test_activation(
                &run_id, &thread_id,
            )))
            .await
            .unwrap();
        let snap = dead_worker_snapshot("worker-r4a");
        let claimed = store
            .claim(&snap.identity.lease_owner(), 1_000, &Default::default())
            .await
            .unwrap()
            .unwrap();
        let claim = RunClaim::from(&claimed.lease);
        let guard = awaken_worker_contract::WorkerIncarnationGuard::new((), snap);
        assert_eq!(
            store
                .admit_attempt_guarded(&claim, None, guard, false)
                .await
                .unwrap(),
            awaken_dispatch_contract::AttemptAdmission::Applied
        );
        store.cancel(&run_id).await.unwrap();

        let commit = Arc::new(MemoryCommitCoordinator::new(awaken_time::system_clock()));
        let worker = DispatchWorker::from_parts(
            Arc::new(Runtime::new()),
            store.clone(),
            commit.clone(),
            commit.clone(),
            "boundary-r4a",
        );
        assert_eq!(
            worker
                .reconcile_committed_terminal(&run_id, store.as_ref())
                .await
                .unwrap(),
            None,
            "R4a: active physical attempt must never be prematurely terminalized"
        );
        assert_eq!(commit.run_state(&run_id), None, "R4a: no premature commit");
        assert!(
            store
                .load_physical_attempt(&run_id)
                .await
                .unwrap()
                .is_some(),
            "R4a: physical attempt stays intact"
        );
    }

    // --- R5: Nonterminal + Pending + cancel=false + quiescent + dead worker => untouched ---
    {
        let clock = Arc::new(awaken_lease_testkit::ManualClock::new(10));
        let store = Arc::new(MemoryDispatchStore::new(clock));
        let run_id = RunId("r5-uncancelled-pending".into());
        let thread_id = ThreadId("r5-thread".into());
        let session_id = ThreadId("r5-session".into());
        store
            .enqueue_session_child(
                pinned_sandbox_dispatch(&run_id, &thread_id, &session_id),
                SessionChildAdmission::new(25, Vec::new()),
            )
            .await
            .unwrap();
        let dead = dead_worker_snapshot("awaken-worker-deleted-r5");
        let first = store
            .claim_placed(
                &dead,
                vec![dead.clone()],
                Arc::new(awaken_worker_contract::LeastLoadedPolicy),
                1_000,
            )
            .await
            .unwrap()
            .unwrap();
        store
            .defer_claim(&RunClaim::from(&first.lease), 0)
            .await
            .unwrap();

        let commit = Arc::new(MemoryCommitCoordinator::new(awaken_time::system_clock()));
        let worker = DispatchWorker::from_parts(
            Arc::new(Runtime::new()),
            store.clone(),
            commit.clone(),
            commit.clone(),
            "boundary-r5",
        );
        assert_eq!(
            worker
                .reconcile_committed_terminal(&run_id, store.as_ref())
                .await
                .unwrap(),
            None,
            "R5: uncancelled Pending dispatch must never be settled by terminal recovery"
        );
        assert_eq!(commit.run_state(&run_id), None);
        assert_eq!(
            store
                .dispatch_summary(&run_id)
                .await
                .unwrap()
                .unwrap()
                .state,
            crate::DispatchState::Pending,
            "R5: ordinary queued user work stays Pending"
        );
    }
}

use awaken_dispatch_contract::{
    DispatchAttemptControl as _, DispatchControlClaims as _, DispatchControlReads as _,
    DispatchReads as _, DispatchSettlement as _, SessionRunReservations as _,
};
