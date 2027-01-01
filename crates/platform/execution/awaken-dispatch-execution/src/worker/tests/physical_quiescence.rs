//! Physical-quiescence enforcement in `DispatchWorker` (`QuiescenceGate`).
//!
//! Proves three invariants:
//! 1. Both opaque physical uncertainty (`AttemptQuiescence::mark_uncertain()`)
//!    and `ResponseOnly` `Indeterminate` returns drain local participants first
//!    and then retain the occupied physical slot fail-closed (never settling to
//!    `Done`), while deterministic `EndCause::Error` retires the slot cleanly.
//! 2. Reproduces the exact 3-Worker interleaving from Run 51068829332 Attempt 4:
//!    Worker 1 enters an opaque attempt -> `store.cancel` revokes epoch 1 ->
//!    Worker 2 claims epoch 2, observes `PredecessorUnconfirmed`, commits
//!    `EndCause::Indeterminate` (`settle` fenced) -> Worker 1 exits abandoned
//!    with opaque physical uncertainty (`mark_uncertain()`) -> Worker 3 runs
//!    `tick()` (`settle_from_committed_terminal`) -> dispatch row MUST retain
//!    its occupied physical slot (`epoch = 1`, `owner = "worker-1"`) and NEVER
//!    settle to `Done`.
//! 3. Confirmed deterministic `EndCause::Error` retires the physical slot so a
//!    second turn on the same Thread succeeds cleanly.

use super::*;
use awaken_dispatch_contract::DispatchControlReads as _;
use awaken_runtime_contract::execution::{
    Error as ExecutionError, RunAttemptExecutor, RunExecutor,
};
use tokio::sync::Notify;

fn fixture_activation(run_id: &str, thread_id: &str) -> RunActivation {
    RunActivation::new(
        RunId(run_id.into()),
        ThreadId(thread_id.into()),
        ExecutableAgentSnapshot::builder("quiescence-snapshot")
            .model(
                awaken_runtime_contract::resolved::ModelBinding::parse("test", "test", "native")
                    .expect("complete fixture model binding"),
            )
            .build(),
        Vec::new(),
    )
}

#[derive(Clone, Copy)]
enum IndeterminateReturn {
    CommittedEnded,
    ErrorIndeterminate,
}

#[derive(Clone, Copy)]
enum QuiescenceSignal {
    OpaquePhysicalUncertainty,
    ResponseOnlyUncertainty,
}

struct IndeterminateSignalExecutor {
    mode: IndeterminateReturn,
    signal: QuiescenceSignal,
}

#[async_trait::async_trait]
impl RunExecutor for IndeterminateSignalExecutor {
    fn capabilities_for_activation(
        &self,
        _activation: &RunActivation,
    ) -> awaken_runtime_contract::execution::Result<
        awaken_runtime_contract::execution::ExecutorCapabilities,
    > {
        Ok(self.capabilities())
    }

    async fn execute(
        &self,
        activation: RunActivation,
        context: RuntimeRunContext,
    ) -> awaken_runtime_contract::execution::Result<RunState> {
        match self.signal {
            QuiescenceSignal::OpaquePhysicalUncertainty => {
                context.physical_quiescence.mark_uncertain();
            }
            QuiescenceSignal::ResponseOnlyUncertainty => {
                context.physical_quiescence.mark_model_uncertain(
                    awaken_runtime_contract::model_operation::ModelEffectScope::ResponseOnly,
                );
            }
        }
        match self.mode {
            IndeterminateReturn::CommittedEnded => {
                if let Some(commit) = &context.commit {
                    commit
                        .commit(ThreadCommit::assemble(
                            activation.thread_id,
                            RunDisposition::ended(activation.run_id, EndCause::Indeterminate),
                            true,
                            Vec::new(),
                            Vec::new(),
                            Vec::new(),
                        ))
                        .await
                        .map_err(|err| ExecutionError::Commit(err.to_string()))?;
                }
                Ok(RunState::Ended(EndCause::Indeterminate))
            }
            IndeterminateReturn::ErrorIndeterminate => Err(ExecutionError::Indeterminate),
        }
    }
}

#[async_trait::async_trait]
impl RunAttemptExecutor for IndeterminateSignalExecutor {
    async fn resume(
        &self,
        activation: RunActivation,
        _command: awaken_runtime_contract::resume::ResumeCommand,
        context: RuntimeRunContext,
    ) -> awaken_runtime_contract::execution::Result<RunState> {
        self.execute(activation, context).await
    }
}

#[tokio::test]
async fn indeterminate_outcomes_retain_slot_after_draining_for_both_opaque_and_response_only() {
    for (label, mode, signal) in [
        (
            "opaque_ok_ended_indeterminate",
            IndeterminateReturn::CommittedEnded,
            QuiescenceSignal::OpaquePhysicalUncertainty,
        ),
        (
            "opaque_err_indeterminate",
            IndeterminateReturn::ErrorIndeterminate,
            QuiescenceSignal::OpaquePhysicalUncertainty,
        ),
        (
            "response_only_ok_ended_indeterminate",
            IndeterminateReturn::CommittedEnded,
            QuiescenceSignal::ResponseOnlyUncertainty,
        ),
        (
            "response_only_err_indeterminate",
            IndeterminateReturn::ErrorIndeterminate,
            QuiescenceSignal::ResponseOnlyUncertainty,
        ),
    ] {
        let clock = Arc::new(awaken_lease_testkit::ManualClock::new(0));
        let store = Arc::new(MemoryDispatchStore::new(clock.clone()));
        let commit = Arc::new(MemoryCommitCoordinator::new(awaken_time::system_clock()));
        let run_id = RunId(format!("indeterminate-slot-{label}"));
        let thread_id = ThreadId(format!("indeterminate-thread-{label}"));
        store
            .enqueue(crate::RunDispatch::new(fixture_activation(
                &run_id.0,
                &thread_id.0,
            )))
            .await
            .expect("enqueue");

        let worker = DispatchWorker::new(
            Arc::new(Runtime::new()),
            store.clone(),
            commit.clone(),
            "worker-1",
        );
        worker.install_attempt_executor(Arc::new(IndeterminateSignalExecutor { mode, signal }));

        let claimed = store
            .claim("worker-1", 60_000, &Default::default())
            .await
            .expect("claim")
            .expect("runnable");
        let _ = worker
            .drive_claimed(claimed, awaken_time::system_clock())
            .await;

        let active = store
            .load_physical_attempt(&run_id)
            .await
            .expect("load physical attempt");
        match signal {
            QuiescenceSignal::OpaquePhysicalUncertainty => {
                let active = active.unwrap_or_else(|| {
                    panic!(
                        "{label}: physical attempt slot was erroneously cleared under Opaque uncertainty"
                    )
                });
                assert_eq!(active.claim.owner, "worker-1", "{label}: exact owner");
                assert_eq!(active.claim.epoch, 1, "{label}: exact epoch");
                assert!(
                    active.closing,
                    "{label}: local entry closed must mark active_attempt_closing via close_attempt"
                );
                assert!(
                    store
                        .completion_events_after(0, 10)
                        .await
                        .expect("completions")
                        .is_empty(),
                    "{label}: indeterminate run with occupied Opaque slot must not publish Done"
                );
            }
            QuiescenceSignal::ResponseOnlyUncertainty => {
                // Per ADR-0024 (and `stateful_quiescence` Invariant 3),
                // `ResponseOnly` closes new local entry (`permits_execution() == false`)
                // while permitting `StructuredReturnObserved` ACK once all local
                // participants cleanly return, retiring the physical slot cleanly.
                assert!(
                    active.is_none(),
                    "{label}: ResponseOnly with cleanly drained local participants must retire slot: {active:?}"
                );
            }
        }
    }
}

struct BlockingOpaquePredecessor {
    entered: Arc<Notify>,
    release: Arc<Notify>,
}

#[async_trait::async_trait]
impl RunExecutor for BlockingOpaquePredecessor {
    fn capabilities_for_activation(
        &self,
        _activation: &RunActivation,
    ) -> awaken_runtime_contract::execution::Result<
        awaken_runtime_contract::execution::ExecutorCapabilities,
    > {
        Ok(self.capabilities())
    }

    async fn execute(
        &self,
        _activation: RunActivation,
        context: RuntimeRunContext,
    ) -> awaken_runtime_contract::execution::Result<RunState> {
        self.entered.notify_one();
        tokio::time::timeout(std::time::Duration::from_secs(5), self.release.notified())
            .await
            .expect("test must release Worker #1");
        // Mirrors the real Run 51068829332 ACP predecessor: OpaqueTurnGuard::drop
        // marks physical uncertainty and returns `abandoned_attempt(ClaimLost)`
        // after local reap without a remote provider terminal receipt.
        context.physical_quiescence.mark_uncertain();
        Err(awaken_runtime_contract::cancellation::abandoned_attempt(
            awaken_runtime_contract::cancellation::CancellationCause::ClaimLost,
        ))
    }
}

#[async_trait::async_trait]
impl RunAttemptExecutor for BlockingOpaquePredecessor {
    async fn resume(
        &self,
        activation: RunActivation,
        _command: awaken_runtime_contract::resume::ResumeCommand,
        context: RuntimeRunContext,
    ) -> awaken_runtime_contract::execution::Result<RunState> {
        self.execute(activation, context).await
    }
}

#[tokio::test]
async fn cancelled_opaque_predecessor_reap_never_allows_third_worker_to_settle_indeterminate() {
    // Deterministic 3-Worker reproduction of Run 51068829332 Attempt 4:
    // 1. Worker #1 claims epoch 1 and enters an opaque physical attempt.
    // 2. `store.cancel` bumps lease_epoch (1 -> 2), leaving active_attempt_epoch=1 occupied.
    // 3. Worker #2 claims epoch 2 (`cancellation_requested = true`), hits
    //    `AttemptAdmission::Blocked -> PredecessorUnconfirmed`, commits
    //    `RunState::Ended(EndCause::Indeterminate)`, and its `settle(Done)` is Fenced.
    // 4. Worker #1 finishes local return without a provider receipt.
    // 5. Worker #3 claims epoch 3 (`tick()` -> `settle_from_committed_terminal`).
    // Invariant: dispatch row MUST still exist with epoch 1's occupied physical
    // slot and NEVER settle `Indeterminate` into `Done`.
    let clock = Arc::new(awaken_lease_testkit::ManualClock::new(0));
    let store = Arc::new(MemoryDispatchStore::new(clock.clone()));
    let commit = Arc::new(MemoryCommitCoordinator::new(awaken_time::system_clock()));
    let run_id = RunId("three-worker-indeterminate-run".into());
    let thread_id = ThreadId("three-worker-indeterminate-thread".into());
    store
        .enqueue(crate::RunDispatch::new(fixture_activation(
            &run_id.0,
            &thread_id.0,
        )))
        .await
        .expect("enqueue");

    let entered = Arc::new(Notify::new());
    let release_worker1 = Arc::new(Notify::new());

    // Step 1: Worker #1 claims epoch 1 and enters opaque execution.
    let worker1 = DispatchWorker::new(
        Arc::new(Runtime::new()),
        store.clone(),
        commit.clone(),
        "worker-1",
    )
    .with_lease_ms(60_000);
    worker1.install_attempt_executor(Arc::new(BlockingOpaquePredecessor {
        entered: entered.clone(),
        release: release_worker1.clone(),
    }));
    let claimed1 = store
        .claim("worker-1", 60_000, &Default::default())
        .await
        .expect("claim 1")
        .expect("runnable 1");
    assert_eq!(claimed1.lease.epoch(), 1);
    let worker1_drive = tokio::spawn(async move {
        worker1
            .drive_claimed(claimed1, awaken_time::system_clock())
            .await
    });

    tokio::time::timeout(std::time::Duration::from_secs(5), entered.notified())
        .await
        .expect("Worker #1 must enter opaque execution");
    let slot_after_w1_enter = store
        .load_physical_attempt(&run_id)
        .await
        .expect("load slot")
        .expect("epoch 1 occupies physical slot");
    assert_eq!(slot_after_w1_enter.claim.owner, "worker-1");
    assert_eq!(slot_after_w1_enter.claim.epoch, 1);

    // Step 2: `store.cancel` revokes epoch 1 while keeping active_attempt_epoch = 1.
    store.cancel(&run_id).await.expect("durable cancel");

    // Step 3: Worker #2 claims epoch 2, observes PredecessorUnconfirmed,
    // commits EndCause::Indeterminate, and gets Fenced on settle(Done).
    let worker2 = DispatchWorker::new(
        Arc::new(Runtime::new()),
        store.clone(),
        commit.clone(),
        "worker-2",
    )
    .with_lease_ms(60_000);
    let claimed2 = store
        .claim("worker-2", 60_000, &Default::default())
        .await
        .expect("claim 2")
        .expect("runnable 2");
    assert!(claimed2.cancellation_requested);
    assert!(claimed2.lease.epoch() > 1);
    let _ = worker2
        .drive_claimed(claimed2, awaken_time::system_clock())
        .await;
    assert_eq!(
        commit.run_state(&run_id),
        Some(RunState::Ended(EndCause::Indeterminate)),
        "Worker #2 must commit EndCause::Indeterminate when predecessor is unconfirmed"
    );

    // Step 4: Worker #1 completes local return without a provider receipt.
    release_worker1.notify_one();
    let _ = tokio::time::timeout(std::time::Duration::from_secs(5), worker1_drive)
        .await
        .expect("Worker #1 must return after release")
        .expect("worker 1 joined");

    // Step 5: Advance clock so Worker #3 can claim epoch 3 and run
    // `settle_from_committed_terminal` via `tick()`.
    clock.advance(60_000 + 60_000);
    let worker3 = DispatchWorker::new(
        Arc::new(Runtime::new()),
        store.clone(),
        commit.clone(),
        "worker-3",
    )
    .with_lease_ms(60_000);
    let _ = worker3.tick(awaken_time::system_clock()).await;

    assert!(
        store
            .completion_events_after(0, 10)
            .await
            .expect("completions")
            .is_empty(),
        "Worker #3 must NEVER settle Indeterminate to Done while predecessor physical quiescence is unconfirmed"
    );
    let summary = store
        .dispatch_summary(&run_id)
        .await
        .expect("summary")
        .expect("dispatch row must still exist");
    assert!(summary.physical_attempt_active);
    let active = store
        .load_physical_attempt(&run_id)
        .await
        .expect("load slot")
        .expect("epoch 1 physical slot must stay occupied");
    assert_eq!(active.claim.owner, "worker-1");
    assert_eq!(active.claim.epoch, 1);
    assert!(active.closing);
}

#[tokio::test]
async fn confirmed_error_exit_retires_slot_and_allows_second_turn_on_same_thread() {
    // Anti-false-positive pair to the 3-Worker Indeterminate test:
    // Run #1 ends with a confirmed deterministic `EndCause::Error` (e.g. ACP
    // CLI `process.exit(1)` / `Truncated` after `session/new` with clean reap).
    // Its physical slot MUST retire via `finish_attempt`, settle `Done`, and
    // allow Run #2 on the exact same Thread to execute and complete `NaturalEnd`.
    struct ConfirmedErrorThenSuccessExecutor {
        error_run: RunId,
    }

    #[async_trait::async_trait]
    impl RunExecutor for ConfirmedErrorThenSuccessExecutor {
        fn capabilities_for_activation(
            &self,
            _activation: &RunActivation,
        ) -> awaken_runtime_contract::execution::Result<
            awaken_runtime_contract::execution::ExecutorCapabilities,
        > {
            Ok(self.capabilities())
        }

        async fn execute(
            &self,
            activation: RunActivation,
            context: RuntimeRunContext,
        ) -> awaken_runtime_contract::execution::Result<RunState> {
            let coordinator = context.commit.as_ref().expect("commit coordinator");
            let cause = if activation.run_id == self.error_run {
                EndCause::Error(awaken_agent_contract::agent::run::Failure::Inference {
                    code: "acp_cli_truncated".into(),
                    message: "stream disconnected before completion".into(),
                    retry_after_secs: None,
                })
            } else {
                EndCause::NaturalEnd
            };
            let disposition = RunDisposition::ended(activation.run_id.clone(), cause);
            let state = disposition.state();
            awaken_agent_contract::thread::commit::commit_run(
                coordinator.as_ref(),
                &activation.thread_id,
                disposition,
                Vec::new(),
                Vec::new(),
            )
            .await
            .map_err(|error| ExecutionError::Execution(error.to_string()))?;
            Ok(state)
        }
    }

    #[async_trait::async_trait]
    impl RunAttemptExecutor for ConfirmedErrorThenSuccessExecutor {
        async fn resume(
            &self,
            activation: RunActivation,
            _command: awaken_runtime_contract::resume::ResumeCommand,
            context: RuntimeRunContext,
        ) -> awaken_runtime_contract::execution::Result<RunState> {
            self.execute(activation, context).await
        }
    }

    let clock = Arc::new(awaken_lease_testkit::ManualClock::new(0));
    let store = Arc::new(MemoryDispatchStore::new(clock));
    let commit = Arc::new(MemoryCommitCoordinator::new(awaken_time::system_clock()));
    let thread_id = ThreadId("reusable-acp-thread".into());
    let run1 = RunId("reusable-acp-run-1".into());
    let run2 = RunId("reusable-acp-run-2".into());

    store
        .enqueue(crate::RunDispatch::new(fixture_activation(
            &run1.0,
            &thread_id.0,
        )))
        .await
        .expect("enqueue run 1");

    let worker = DispatchWorker::new(
        Arc::new(Runtime::new()),
        store.clone(),
        commit.clone(),
        "worker-reuse",
    )
    .with_lease_ms(60_000);
    worker.install_attempt_executor(Arc::new(ConfirmedErrorThenSuccessExecutor {
        error_run: run1.clone(),
    }));

    let (settled_run1, state1) = worker
        .tick(awaken_time::system_clock())
        .await
        .expect("tick run 1")
        .expect("run 1 settled");
    assert_eq!(settled_run1, run1);
    assert!(matches!(state1, RunState::Ended(EndCause::Error(_))));
    assert!(
        store
            .load_physical_attempt(&run1)
            .await
            .expect("slot 1")
            .is_none(),
        "confirmed Error exit must retire physical attempt slot"
    );
    assert!(
        store
            .dispatch_summary(&run1)
            .await
            .expect("summary 1")
            .is_none(),
        "confirmed Error exit must settle and delete dispatch row"
    );

    store
        .enqueue(crate::RunDispatch::new(fixture_activation(
            &run2.0,
            &thread_id.0,
        )))
        .await
        .expect("enqueue run 2");
    let (settled_run2, state2) = worker
        .tick(awaken_time::system_clock())
        .await
        .expect("tick run 2")
        .expect("run 2 settled on same Thread");
    assert_eq!(settled_run2, run2);
    assert_eq!(state2, RunState::Ended(EndCause::NaturalEnd));
}
