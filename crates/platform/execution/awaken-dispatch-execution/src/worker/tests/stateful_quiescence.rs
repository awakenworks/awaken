//! Stateful property-based tests (`proptest`) for `DispatchWorker` physical
//! quiescence invariants across randomized multi-Worker operation sequences.
//!
//! Drives the real `DispatchWorker` + `MemoryDispatchStore` +
//! `MemoryCommitCoordinator` + `ManualClock` against a clean reference state
//! model and checks three invariants after every transition and at sequence end:
//! 1. **Exclusive physical slot**: At most one active physical attempt slot
//!    exists for the Run at any time, matching the exact entered `(owner, epoch)`.
//! 2. **Monotonic physical slot retention**: Once an entered attempt exits with
//!    physical uncertainty (`OpaqueUncertainOnExit` or `InlineChildDropped`),
//!    the physical attempt slot is NEVER cleared (`load_physical_attempt`
//!    retains the exact original `(owner, epoch)` with `closing == true`) and
//!    `Done` completion is NEVER published across any subsequent `CancelRun`,
//!    `AdvanceClock`, or `TickWorker` steps.
//! 3. **Clean retirement & same-Thread liveness (anti-false-positive)**: When
//!    all entered attempts finish with cleanly drained local participants
//!    (`ConfirmedSuccess`, `ConfirmedError`, `InlineChildCleanReturn`, or
//!    `ResponseOnlyIndeterminate` which closes new local entry while permitting
//!    `StructuredReturnObserved` ACK per ADR-0024), the physical slot retires
//!    cleanly (`load_physical_attempt == None`) and a follow-up Run on the exact
//!    same `ThreadId` executes and reaches `EndCause::NaturalEnd`.

use super::*;
use std::future::Future as _;
use std::pin::Pin;
use std::task::Poll;

use awaken_agent_contract::agent::run::Failure;
use awaken_dispatch_contract::DispatchControlReads as _;
use awaken_lease_testkit::ManualClock;
use awaken_runtime_contract::execution::{RunAttemptExecutor, RunExecutor};
use awaken_runtime_contract::model_operation::ModelEffectScope;
use proptest::prelude::*;
use tokio::sync::Notify;

const WORKER_COUNT: usize = 3;
const LEASE_MS: u64 = 60_000;
/// Exceeds both `LEASE_MS` (60s) and `blocked_predecessor_retry_backoff` max (900s).
const FULL_DRAIN_CLOCK_ADVANCE_MS: u64 = 1_000_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AttemptBehavior {
    OpaqueUncertainOnExit,
    ResponseOnlyIndeterminate,
    ConfirmedError,
    ConfirmedSuccess,
    InlineChildCleanReturn,
    InlineChildDropped,
}

impl AttemptBehavior {
    const fn triggers_physical_uncertainty(self) -> bool {
        matches!(self, Self::OpaqueUncertainOnExit | Self::InlineChildDropped)
    }
}

#[derive(Debug, Clone)]
enum Op {
    ClaimAndStart {
        worker_idx: usize,
        behavior: AttemptBehavior,
    },
    CancelRun,
    AdvanceClock {
        ms: u64,
    },
    FinishEnteredWorker {
        worker_idx: usize,
    },
    TickWorker {
        worker_idx: usize,
    },
}

fn behavior_strategy() -> impl Strategy<Value = AttemptBehavior> {
    prop_oneof![
        Just(AttemptBehavior::OpaqueUncertainOnExit),
        Just(AttemptBehavior::ResponseOnlyIndeterminate),
        Just(AttemptBehavior::ConfirmedError),
        Just(AttemptBehavior::ConfirmedSuccess),
        Just(AttemptBehavior::InlineChildCleanReturn),
        Just(AttemptBehavior::InlineChildDropped),
    ]
}

fn op_strategy() -> impl Strategy<Value = Op> {
    prop_oneof![
        4 => (0..WORKER_COUNT, behavior_strategy()).prop_map(|(worker_idx, behavior)| {
            Op::ClaimAndStart { worker_idx, behavior }
        }),
        2 => Just(Op::CancelRun),
        3 => prop_oneof![
            Just(5_000_u64),
            Just(30_000_u64),
            Just(65_000_u64),
            Just(125_000_u64),
        ]
        .prop_map(|ms| Op::AdvanceClock { ms }),
        3 => (0..WORKER_COUNT).prop_map(|worker_idx| Op::FinishEnteredWorker { worker_idx }),
        3 => (0..WORKER_COUNT).prop_map(|worker_idx| Op::TickWorker { worker_idx }),
    ]
}

fn stateful_proptest_config() -> ProptestConfig {
    let mut config = ProptestConfig::default();
    // `ProptestConfig::default()` automatically respects `PROPTEST_CASES`
    // (e.g. `PROPTEST_CASES=2000` in nightly soak). When unset, proptest uses
    // 256; keep the local default at 64 cases without reading `std::env::var`.
    if config.cases == 256 {
        config.cases = 64;
    }
    config
}

fn fixture_activation(run_id: &str, thread_id: &str) -> RunActivation {
    RunActivation::new(
        RunId(run_id.into()),
        ThreadId(thread_id.into()),
        ExecutableAgentSnapshot::builder("stateful-quiescence-snapshot")
            .model(
                awaken_runtime_contract::resolved::ModelBinding::parse("test", "test", "native")
                    .expect("complete fixture model binding"),
            )
            .build(),
        Vec::new(),
    )
}

async fn commit_or_abandon(
    activation: &RunActivation,
    context: &RuntimeRunContext,
    cause: EndCause,
) -> awaken_runtime_contract::execution::Result<RunState> {
    let coordinator = context.commit.as_ref().expect("commit coordinator");
    let disposition = RunDisposition::ended(activation.run_id.clone(), cause);
    let state = disposition.state();
    match awaken_agent_contract::thread::commit::commit_run(
        coordinator.as_ref(),
        &activation.thread_id,
        disposition,
        Vec::new(),
        Vec::new(),
    )
    .await
    {
        Ok(_) => Ok(state),
        // Fenced commit (e.g., durable cancel or peer takeover revoked our epoch):
        // abandon the attempt without fabricating terminal truth.
        Err(_) => Err(awaken_runtime_contract::cancellation::abandoned_attempt(
            CancellationCause::ClaimLost,
        )),
    }
}

struct ParkedBehaviorExecutor {
    behavior: AttemptBehavior,
    entered: Arc<Notify>,
    release: Arc<Notify>,
}

#[async_trait::async_trait]
impl RunExecutor for ParkedBehaviorExecutor {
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
        self.entered.notify_one();
        tokio::time::timeout(std::time::Duration::from_secs(5), self.release.notified())
            .await
            .expect("stateful driver must release parked worker");

        match self.behavior {
            AttemptBehavior::OpaqueUncertainOnExit => {
                context.physical_quiescence.mark_uncertain();
                commit_or_abandon(&activation, &context, EndCause::Indeterminate).await
            }
            AttemptBehavior::ResponseOnlyIndeterminate => {
                context
                    .physical_quiescence
                    .mark_model_uncertain(ModelEffectScope::ResponseOnly);
                commit_or_abandon(&activation, &context, EndCause::Indeterminate).await
            }
            AttemptBehavior::ConfirmedError => {
                commit_or_abandon(
                    &activation,
                    &context,
                    EndCause::Error(Failure::Inference {
                        code: "stateful_confirmed_error".into(),
                        message: "confirmed deterministic error".into(),
                        retry_after_secs: None,
                    }),
                )
                .await
            }
            AttemptBehavior::ConfirmedSuccess => {
                commit_or_abandon(&activation, &context, EndCause::NaturalEnd).await
            }
            AttemptBehavior::InlineChildCleanReturn => {
                let value = context
                    .physical_quiescence
                    .observe_return(async {
                        tokio::task::yield_now().await;
                        42_u32
                    })
                    .await;
                assert_eq!(value, 42);
                commit_or_abandon(&activation, &context, EndCause::NaturalEnd).await
            }
            AttemptBehavior::InlineChildDropped => {
                // Enroll an inline child future via `observe_return`, poll it
                // once so its `PendingReturn` guard registers with `TaskTracker`,
                // then drop it unfinished — triggering `mark_uncertain()` via RAII.
                {
                    let child = context
                        .physical_quiescence
                        .observe_return(std::future::pending::<()>());
                    tokio::pin!(child);
                    let mut polled = false;
                    std::future::poll_fn(|cx| {
                        if !polled {
                            polled = true;
                            let _ = Pin::as_mut(&mut child).poll(cx);
                        }
                        Poll::Ready(())
                    })
                    .await;
                }
                commit_or_abandon(&activation, &context, EndCause::Indeterminate).await
            }
        }
    }
}

#[async_trait::async_trait]
impl RunAttemptExecutor for ParkedBehaviorExecutor {
    async fn resume(
        &self,
        activation: RunActivation,
        _command: awaken_runtime_contract::resume::ResumeCommand,
        context: RuntimeRunContext,
    ) -> awaken_runtime_contract::execution::Result<RunState> {
        self.execute(activation, context).await
    }
}

/// Immediate clean executor used by `TickWorker` and follow-up liveness verification.
struct ImmediateSuccessExecutor;

#[async_trait::async_trait]
impl RunExecutor for ImmediateSuccessExecutor {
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
        commit_or_abandon(&activation, &context, EndCause::NaturalEnd).await
    }
}

#[async_trait::async_trait]
impl RunAttemptExecutor for ImmediateSuccessExecutor {
    async fn resume(
        &self,
        activation: RunActivation,
        _command: awaken_runtime_contract::resume::ResumeCommand,
        context: RuntimeRunContext,
    ) -> awaken_runtime_contract::execution::Result<RunState> {
        self.execute(activation, context).await
    }
}

struct ParkedWorker {
    release: Arc<Notify>,
    handle: tokio::task::JoinHandle<Result<Option<(RunId, RunState)>, Error>>,
}

struct ActiveParkedSlot {
    worker_idx: usize,
    owner: String,
    epoch: awaken_lease_contract::fence::Epoch,
    behavior: AttemptBehavior,
}

#[derive(Default)]
struct ReferenceModel {
    physically_uncertain: bool,
    pinned_uncertain_slot: Option<(String, awaken_lease_contract::fence::Epoch)>,
    active_parked_slot: Option<ActiveParkedSlot>,
}

fn worker_owner(worker_idx: usize) -> String {
    format!("worker-{worker_idx}")
}

fn make_worker(
    store: Arc<MemoryDispatchStore>,
    commit: Arc<MemoryCommitCoordinator>,
    owner: impl Into<String>,
) -> DispatchWorker<MemoryDispatchStore> {
    DispatchWorker::new(Arc::new(Runtime::new()), store, commit, owner).with_lease_ms(LEASE_MS)
}

async fn assert_invariants(
    store: &MemoryDispatchStore,
    run_id: &RunId,
    model: &ReferenceModel,
    context: &str,
) {
    let slot = store
        .load_physical_attempt(run_id)
        .await
        .expect("load_physical_attempt");
    let completions = store
        .completion_events_after(0, 10)
        .await
        .expect("completion_events_after");

    if model.physically_uncertain {
        let (expected_owner, expected_epoch) = model
            .pinned_uncertain_slot
            .as_ref()
            .expect("uncertain model must pin exact original slot");
        let active = slot.unwrap_or_else(|| {
            panic!(
                "{context}: Invariant 2 violated — physically uncertain slot ({expected_owner}, epoch {expected_epoch}) was cleared"
            )
        });
        assert_eq!(
            active.claim.owner, *expected_owner,
            "{context}: Invariant 2 violated — slot owner mutated under uncertainty"
        );
        assert_eq!(
            active.claim.epoch,
            expected_epoch.get(),
            "{context}: Invariant 2 violated — slot epoch mutated under uncertainty"
        );
        assert!(
            active.closing,
            "{context}: Invariant 2 violated — exited uncertain attempt must remain closing"
        );
        assert!(
            completions.is_empty(),
            "{context}: Invariant 2 violated — Done completion published despite physical uncertainty: {completions:?}"
        );
    } else if let Some(active_parked) = &model.active_parked_slot {
        let active = slot.unwrap_or_else(|| {
            panic!(
                "{context}: Invariant 1 violated — active parked attempt ({}, epoch {}) lost its physical slot",
                active_parked.owner, active_parked.epoch
            )
        });
        assert_eq!(
            active.claim.owner, active_parked.owner,
            "{context}: Invariant 1 violated — physical slot owner replaced while active"
        );
        assert_eq!(
            active.claim.epoch,
            active_parked.epoch.get(),
            "{context}: Invariant 1 violated — physical slot epoch replaced while active"
        );
        assert!(
            completions.is_empty(),
            "{context}: Invariant 1 violated — Done completion published while physical attempt active: {completions:?}"
        );
    } else {
        assert!(
            slot.is_none(),
            "{context}: Invariant 3 violated — physical slot remained occupied after clean attempts: {slot:?}"
        );
    }
}

async fn finish_parked_worker(
    worker_idx: usize,
    parked_workers: &mut [Option<ParkedWorker>],
    model: &mut ReferenceModel,
) {
    let Some(parked) = parked_workers[worker_idx].take() else {
        return;
    };
    parked.release.notify_one();
    let _ = tokio::time::timeout(std::time::Duration::from_secs(5), parked.handle)
        .await
        .expect("released worker must finish promptly")
        .expect("released worker task panicked");
    let active_slot = model
        .active_parked_slot
        .take()
        .expect("parked worker must match active_parked_slot");
    assert_eq!(active_slot.worker_idx, worker_idx);
    if active_slot.behavior.triggers_physical_uncertainty() {
        model.physically_uncertain = true;
        model.pinned_uncertain_slot = Some((active_slot.owner, active_slot.epoch));
    }
}

async fn run_stateful_quiescence_sequence(ops: &[Op]) {
    let clock = Arc::new(ManualClock::new(0));
    let store = Arc::new(MemoryDispatchStore::new(clock.clone()));
    let commit = Arc::new(MemoryCommitCoordinator::new(clock.clone()));
    let thread_id = ThreadId("stateful-quiescence-thread".into());
    let run_id = RunId("stateful-quiescence-run-1".into());

    store
        .enqueue(crate::RunDispatch::new(fixture_activation(
            &run_id.0,
            &thread_id.0,
        )))
        .await
        .expect("enqueue initial run");

    let mut parked_workers: Vec<Option<ParkedWorker>> = (0..WORKER_COUNT).map(|_| None).collect();
    let mut model = ReferenceModel::default();

    assert_invariants(&store, &run_id, &model, "initial").await;

    for (step_idx, op) in ops.iter().enumerate() {
        let step_label = format!("step[{step_idx}]={op:?}");
        match *op {
            Op::ClaimAndStart {
                worker_idx,
                behavior,
            } => {
                if parked_workers[worker_idx].is_some() {
                    continue;
                }
                let owner = worker_owner(worker_idx);
                let Some(claimed) = store
                    .claim(&owner, LEASE_MS, &Default::default())
                    .await
                    .expect("claim")
                else {
                    assert_invariants(&store, &run_id, &model, &step_label).await;
                    continue;
                };
                let claimed_epoch = claimed.lease.epoch();
                let entered = Arc::new(Notify::new());
                let release = Arc::new(Notify::new());
                let worker = make_worker(store.clone(), commit.clone(), owner.clone());
                worker.install_attempt_executor(Arc::new(ParkedBehaviorExecutor {
                    behavior,
                    entered: entered.clone(),
                    release: release.clone(),
                }));
                let drive_clock = clock.clone();
                let mut handle =
                    tokio::spawn(async move { worker.drive_claimed(claimed, drive_clock).await });

                let entered_execute =
                    tokio::time::timeout(std::time::Duration::from_secs(5), async {
                        tokio::select! {
                            biased;
                            _ = entered.notified() => true,
                            join_res = &mut handle => {
                                let _ = join_res.expect("worker drive task panicked");
                                false
                            }
                        }
                    })
                    .await
                    .expect("ClaimAndStart must either enter execute or finish promptly");

                if entered_execute {
                    assert!(
                        model.active_parked_slot.is_none(),
                        "{step_label}: Invariant 1 violated — two physical attempts entered concurrently"
                    );
                    assert!(
                        !model.physically_uncertain,
                        "{step_label}: Invariant 2 violated — new physical attempt entered after physical uncertainty"
                    );
                    let slot = store
                        .load_physical_attempt(&run_id)
                        .await
                        .expect("load slot")
                        .expect("entered worker must occupy durable physical slot");
                    assert_eq!(slot.claim.owner, owner);
                    assert_eq!(slot.claim.epoch, claimed_epoch);
                    model.active_parked_slot = Some(ActiveParkedSlot {
                        worker_idx,
                        owner,
                        epoch: awaken_lease_contract::fence::Epoch::try_from(claimed_epoch)
                            .expect("claimed lease epoch is non-zero"),
                        behavior,
                    });
                    parked_workers[worker_idx] = Some(ParkedWorker { release, handle });
                }
            }
            Op::CancelRun => {
                let _ = store.cancel(&run_id).await.expect("cancel");
            }
            Op::AdvanceClock { ms } => {
                clock.advance(ms);
            }
            Op::FinishEnteredWorker { worker_idx } => {
                finish_parked_worker(worker_idx, &mut parked_workers, &mut model).await;
            }
            Op::TickWorker { worker_idx } => {
                if parked_workers[worker_idx].is_some() {
                    continue;
                }
                let worker = make_worker(store.clone(), commit.clone(), worker_owner(worker_idx));
                worker.install_attempt_executor(Arc::new(ImmediateSuccessExecutor));
                let _ = worker.tick(clock.clone()).await;
            }
        }

        assert_invariants(&store, &run_id, &model, &step_label).await;
    }

    // Release any still-parked worker cleanly before checking terminal invariants.
    for worker_idx in 0..WORKER_COUNT {
        if parked_workers[worker_idx].is_some() {
            finish_parked_worker(worker_idx, &mut parked_workers, &mut model).await;
            assert_invariants(
                &store,
                &run_id,
                &model,
                &format!("post-sequence-release[worker-{worker_idx}]"),
            )
            .await;
        }
    }

    if model.physically_uncertain {
        // Adversarial probe: durable cancel + multiple lease expirations + worker
        // ticks MUST NEVER clear the uncertain slot or publish Done.
        let _ = store.cancel(&run_id).await.expect("probe cancel");
        let probe_worker = make_worker(store.clone(), commit.clone(), "worker-probe");
        probe_worker.install_attempt_executor(Arc::new(ImmediateSuccessExecutor));
        for round in 0..2 {
            clock.advance(FULL_DRAIN_CLOCK_ADVANCE_MS);
            let _ = probe_worker.tick(clock.clone()).await;
            assert_invariants(
                &store,
                &run_id,
                &model,
                &format!("post-sequence-uncertain-probe[{round}]"),
            )
            .await;
        }
    } else {
        // Anti-false-positive guarantee: every physically clean attempt MUST
        // retire its physical slot so the Run settles cleanly and a follow-up
        // Run on the exact same ThreadId executes and reaches NaturalEnd.
        let drain_worker = make_worker(store.clone(), commit.clone(), "worker-drain");
        drain_worker.install_attempt_executor(Arc::new(ImmediateSuccessExecutor));
        for _ in 0..4 {
            if store
                .dispatch_summary(&run_id)
                .await
                .expect("dispatch_summary")
                .is_none()
            {
                break;
            }
            clock.advance(FULL_DRAIN_CLOCK_ADVANCE_MS);
            let _ = drain_worker.tick(clock.clone()).await;
        }
        assert!(
            store
                .load_physical_attempt(&run_id)
                .await
                .expect("slot after clean drain")
                .is_none(),
            "Invariant 3 violated: clean Run still retained physical attempt slot"
        );
        assert!(
            store
                .dispatch_summary(&run_id)
                .await
                .expect("summary after clean drain")
                .is_none(),
            "Invariant 3 violated: clean Run failed to settle and clear dispatch row"
        );

        let followup_run_id = RunId("stateful-quiescence-run-2".into());
        store
            .enqueue(crate::RunDispatch::new(fixture_activation(
                &followup_run_id.0,
                &thread_id.0,
            )))
            .await
            .expect("enqueue follow-up run on same ThreadId");
        let followup_worker = make_worker(store.clone(), commit.clone(), "worker-followup");
        followup_worker.install_attempt_executor(Arc::new(ImmediateSuccessExecutor));
        let settled = followup_worker
            .tick(clock.clone())
            .await
            .expect("tick follow-up run")
            .expect("follow-up run must execute and settle on same ThreadId");
        assert_eq!(
            settled,
            (
                followup_run_id.clone(),
                RunState::Ended(EndCause::NaturalEnd)
            ),
            "Invariant 3 violated: follow-up Run on same ThreadId did not reach NaturalEnd"
        );
        assert!(
            store
                .load_physical_attempt(&followup_run_id)
                .await
                .expect("follow-up physical slot")
                .is_none(),
            "Invariant 3 violated: follow-up Run did not retire its physical slot"
        );
        assert_eq!(
            commit.run_state(&followup_run_id),
            Some(RunState::Ended(EndCause::NaturalEnd)),
            "Invariant 3 violated: committed follow-up Run state mismatch"
        );
    }
}

proptest! {
    #![proptest_config(stateful_proptest_config())]

    #[test]
    fn dispatch_worker_quiescence_stateful_invariants(
        ops in prop::collection::vec(op_strategy(), 1..=24),
    ) {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio current-thread runtime");
        rt.block_on(run_stateful_quiescence_sequence(&ops));
    }

    #[test]
    fn parked_attempt_under_multi_worker_chaos_preserves_quiescence_invariants(
        initial_behavior in behavior_strategy(),
        tail_ops in prop::collection::vec(op_strategy(), 1..=20),
    ) {
        let mut ops = Vec::with_capacity(1 + tail_ops.len());
        ops.push(Op::ClaimAndStart {
            worker_idx: 0,
            behavior: initial_behavior,
        });
        ops.extend(tail_ops);
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio current-thread runtime");
        rt.block_on(run_stateful_quiescence_sequence(&ops));
    }
}
