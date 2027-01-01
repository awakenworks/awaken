// @formal entrypoint checkpoint.recovery_never_precedes_commit
// @formal entrypoint credential_effect.boundary_preserves_exact_materialization_authority
// @formal entrypoint delegation.independent_child_scheduling_lease
// @formal entrypoint ingress.pending_input_exactly_once
// @formal entrypoint remote_worker.committed_terminal_recovery_skips_execution_and_settles_dispatch
// @formal entrypoint remote_worker.execution_requires_claimed_snapshot
// @formal entrypoint remote_worker.pending_signal_is_consumed_by_commit
// @formal entrypoint remote_worker.recovery_projection_is_committed_prefix
// @formal entrypoint remote_worker.single_live_claim_owner
// @formal entrypoint session_event_batch.processed_requires_commit_observation_activity_and_dispatch_settlement
// @formal entrypoint session_execution.initial_event_path_reaches_idle_only_after_full_settlement
// @formal entrypoint session_run.recovery_claim_is_admission_only
// @formal entrypoint session_run.stale_work_epoch_cannot_observe_authoritative_thread_commit
// @formal entrypoint tool_result.terminal_run_rejects_late_result
// @formal entrypoint worker.secret_materialization_is_claim_fenced
// @formal entrypoint worker_credential.dynamic_observation_requires_exact_fact_and_half_open_lease
// @formal entrypoint worker_credential.exact_revision_and_current_epoch_required
// @formal entrypoint worker_credential.expired_observation_never_executes
//! The dispatch worker: claim one runnable dispatch, run it, settle it.
//!
//! The worker is the only place that converts a durable dispatch into a Runtime
//! attempt. It is additive over runtime control (G6): it never reaches into the
//! loop, it calls the same `RunExecutor`/`Runtime::resume` a direct caller would,
//! and it decides execute-vs-resume from *committed truth* — the awaiting ticket
//! and the run record — not from a duplicated status in the queue. That keeps the
//! DispatchQueue aggregate free of run-outcome truth.

use crate::control_dispatch::LocalWorkerDispatch;
use awaken_dispatch_contract::{
    ClaimedCheckpointTransport, DispatchClaimOwnership, DispatchExecution,
    WorkerCredentialGrantTransport,
};
use awaken_dispatch_erasure::{AnyDispatchStore, Dispatch, DispatchBinding, DispatchTopology};
use std::sync::Arc;

use awaken_agent_contract::ThreadCommit;
use awaken_agent_contract::agent::awaiting::AwaitReason;
use awaken_agent_contract::agent::content::ContentBlock;
use awaken_agent_contract::agent::message::{Id as MessageId, Message, Role};
use awaken_agent_contract::agent::run::{EndCause, Id as RunId, RunState};
use awaken_agent_contract::agent::thread::Id as ThreadId;
use awaken_agent_contract::thread::commit::RunDisposition;
use awaken_agent_contract::thread::commit::coordinator::{
    Coordinator as CommitCoordinator, OperationCoordinator,
};
use awaken_agent_contract::thread::read::committed_thread_view::CommittedThreadView;
use awaken_agent_contract::thread::read::recovery::{RunRecoverySnapshot, RunRecoverySource};
use awaken_credential_contract::{
    AttemptCredentialBinding, AttemptCredentialDelivery, AttemptCredentialRealization,
    CredentialRealizationReceipt, CredentialRealizationRecordError, CredentialRealizationRecorder,
};
use awaken_runtime::Runtime;
use awaken_runtime_contract::execution::{AttemptRecoveryMode, LiveInput, RunAttemptExecutor};
use awaken_runtime_contract::resolved::Backend;
use awaken_runtime_contract::resume::{ResumeCommand, ResumeResult};
use awaken_runtime_contract::runtime_context::{
    AttemptOwnershipError, AttemptOwnershipVerifier, RuntimeRunContext,
};
use tracing::Instrument;

use crate::Error;
use crate::commit_fence::{
    ClaimedCommitCoordinator, ClaimedRunCommit, CoordinatorRunCommits, GuardedRunCommit,
};
use crate::execution_capacity::ExecutionCapacity;
use crate::worker_context::WorkerContext;
use crate::{
    dispatch::Claimed, dispatch::DispatchOutcome, dispatch::PendingInput, dispatch::SettleOutcome,
};
use awaken_time::WallClock;
use awaken_worker_contract::RunClaim;

mod claim_renewal;
mod local_authority;
mod operator_input;
mod physical_attempt;
mod reservation_recovery;
mod terminal_recovery;

use awaken_time::WallClockExt;
use physical_attempt::{PhysicalAttemptOutcome, PhysicalAttemptRequest};
use reservation_recovery::{ReservationRecoveryContext, SessionRunReservationRecovery};

use awaken_runtime_contract::cancellation::AttemptCancellation;
pub(crate) use claim_renewal::{
    ClaimLeaseRenewal, combine_attempt_cancellation, renew_claim_while_active,
};

/// A heap-pinned claim-path future.
///
/// The claimed drive and the terminal settlement operations it awaits at many
/// sites return this instead of an `async fn` state machine. An unoptimized
/// build gives every awaited callee future its own slot in the caller's poll
/// frame, so awaiting these by value made each claim-path frame grow with the
/// sum of every callee it awaits, and nested entries repeated those sizes. A
/// boxed future is constructed in its synchronous constructor's short frame and
/// costs its awaiting caller only a pointer.
pub(super) type ClaimFuture<'a, T> =
    std::pin::Pin<Box<dyn std::future::Future<Output = Result<T, Error>> + Send + 'a>>;

/// Default lease: how long a claimed dispatch is owned before it is reclaimable.
pub const DEFAULT_LEASE_MS: u64 = 30_000;

enum WorkerCommit {
    Versioned(Arc<dyn ClaimedRunCommit>),
    Embedded(Arc<GuardedRunCommit<dyn CommitCoordinator>>),
}

/// One selected original recovery authority, retained before source erasure.
/// SDK direct constructors are explicitly unshared; the platform bound
/// constructor keeps its required preparation role. Neither variant implements
/// or caches another SDK reader, and an unshared source cannot borrow PG.
enum WorkerRecoverySource {
    Unshared(Arc<dyn RunRecoverySource>),
    Bound(Arc<dyn awaken_dispatch_contract::ClaimedRunRecoverySource>),
}
impl WorkerRecoverySource {
    fn read_source(&self) -> Arc<dyn RunRecoverySource> {
        match self {
            Self::Unshared(source) => source.clone(),
            Self::Bound(source) => source.clone(),
        }
    }
    fn prepare(
        &self,
        guard: &dyn awaken_dispatch_contract::ClaimedBackendResource,
    ) -> Result<Arc<dyn RunRecoverySource>, awaken_runtime_contract::runs::RunError> {
        match self {
            Self::Unshared(source) => guard.prepare_unshared_recovery(source.clone()),
            Self::Bound(source) => source.clone().prepare_claimed_recovery(guard),
        }
    }
}

/// Runs durable dispatches against a runtime. Generic over the store so the same
/// engine drives the in-memory reference and the Postgres backend unchanged.
pub struct DispatchWorker<S> {
    runtime: Arc<Runtime>,
    attempt_executor: awaken_sync::LeafRwLock<Arc<dyn RunAttemptExecutor>>,
    store: Arc<S>,
    ports: ExecutionAuthority,
    exec: WorkerContext,
    reader: Arc<dyn CommittedThreadView>,
    claimed_commit: WorkerCommit,
    recovery_projection: Option<Arc<crate::RecoveryProjection>>,
    recovery_source: Option<WorkerRecoverySource>,
    recovery_history: Option<Arc<crate::RecoveryHistoryCache>>,
    persistence: Option<Arc<dyn awaken_dispatch_erasure::RuntimeAuthority>>,
    terminal_scan: crate::TerminalReconciliationScan,
    terminal_reads: crate::ClaimedTerminalReads,
    settlement_observer: Option<Arc<dyn crate::DispatchSettlementObserver>>,
    reservation_recovery: SessionRunReservationRecovery,
    owner: String,
    execution_binding: Option<crate::dispatch::AttemptExecutionBinding>,
    lease_ms: u64,
    cancellation: Option<AttemptCancellation>,
    local_credential_capabilities: awaken_credential_contract::CredentialRealizationCapabilities,
    worker_credential_resolver:
        Option<Arc<dyn awaken_credential_contract::WorkerLocalCredentialResolver>>,
}

impl crate::RecoveryHistoryCache {
    #[must_use]
    pub fn bind<S>(self: Arc<Self>, mut worker: DispatchWorker<S>) -> DispatchWorker<S> {
        worker.recovery_history = Some(self);
        worker
    }
}

struct ClaimBoundOwnershipVerifier {
    dispatch: Arc<dyn DispatchClaimOwnership>,
    claim: RunClaim,
}

struct ClaimBoundCredentialRecorder {
    dispatch: Arc<dyn DispatchExecution>,
    claim: RunClaim,
}

/// The attempt's grant port: every grant it names is held under `claim`.
struct ClaimBoundCredentialGrants {
    dispatch: Arc<dyn WorkerCredentialGrantTransport>,
    claim: RunClaim,
}

/// Provider material is re-delivered under the claim only when the
/// Coordinator delivered every frozen binding with the claim: only then does
/// it hold a delivery authority to ask.
fn provider_redelivery_is_available(binding_count: usize, delivery_count: usize) -> bool {
    binding_count > 0 && delivery_count == binding_count
}

/// Process-local proof that this drive selected its committed read authority
/// for the exact claim before any physical executor can be entered. The one
/// just-loaded immutable prefix is retained for ticket/audit decisions together;
/// this is no second cache or lifecycle authority. Bare terminal-only readers
/// carry None and cannot mint physical execution merely from identity names.
struct ClaimedSnapshotAuthority {
    run_id: RunId,
    thread_id: ThreadId,
    epoch: u64,
    prefix: Option<RunRecoverySnapshot>,
}

#[must_use]
const fn claimed_snapshot_execution_admission(
    run_matches: bool,
    thread_matches: bool,
    epoch_matches: bool,
    prefix_installed: bool,
) -> bool {
    run_matches && thread_matches && epoch_matches && prefix_installed
}

impl ClaimedSnapshotAuthority {
    fn installed(
        claim: &RunClaim,
        thread_id: &ThreadId,
        prefix: Option<RunRecoverySnapshot>,
    ) -> Self {
        Self {
            run_id: claim.run_id.clone(),
            thread_id: thread_id.clone(),
            epoch: claim.epoch,
            prefix,
        }
    }

    fn prefix(&self) -> Result<&RunRecoverySnapshot, Error> {
        self.prefix.as_ref().ok_or_else(|| {
            Error::Dispatch(crate::DispatchError::Rejected(
                "physical execution requires its installed committed recovery prefix".into(),
            ))
        })
    }

    fn admits(&self, claim: &RunClaim, thread_id: &ThreadId) -> bool {
        claimed_snapshot_execution_admission(
            self.run_id == claim.run_id,
            self.thread_id == *thread_id,
            self.epoch == claim.epoch,
            self.prefix.is_some(),
        )
    }
}

/// Only recovered execution can reattach to a committed remote operation.
/// A cancellation can send a new remote mutation, so it must wait for the
/// ordinary predecessor fence even when it has the exact task reference.
fn select_physical_attempt_recovery(
    recovered: bool,
    cancellation_requested: bool,
    continuation: impl FnOnce() -> AttemptRecoveryMode,
) -> AttemptRecoveryMode {
    if recovered && !cancellation_requested {
        continuation()
    } else {
        AttemptRecoveryMode::RequirePredecessorQuiescence
    }
}

fn require_remote_reattachment(
    reader: &Arc<dyn CommittedThreadView>,
    claimed: &Claimed,
    activation: &awaken_runtime_contract::RunActivation,
    executor: &dyn RunAttemptExecutor,
) -> Result<(), Error> {
    let recovered = RuntimeRunContext::new().with_reader(reader.clone());
    let run_id = claimed.request.run_id();
    if !claimed.recovered
        || !claimed.pending.is_empty()
        || reader.run_state(run_id) != Some(RunState::Running)
        || reader.resume_ticket(run_id).is_some()
        || executor.physical_attempt_recovery(activation, &recovered)
            != AttemptRecoveryMode::ContinueDurableRemoteOperation
    {
        return Err(Error::ResolutionNotReady(
            "remote reattachment requires one exact accepted operation".into(),
        ));
    }
    Ok(())
}

#[async_trait::async_trait]
impl CredentialRealizationRecorder for ClaimBoundCredentialRecorder {
    async fn record(
        &self,
        receipt: CredentialRealizationReceipt,
    ) -> Result<(), CredentialRealizationRecordError> {
        match self
            .dispatch
            .record_credential_realization(&self.claim, receipt)
            .await
        {
            Ok(SettleOutcome::Applied) => Ok(()),
            Ok(SettleOutcome::Fenced) => Err(CredentialRealizationRecordError(
                "dispatch claim was superseded before receipt commit".to_string(),
            )),
            Err(error) => Err(CredentialRealizationRecordError(error.to_string())),
        }
    }
}

#[async_trait::async_trait]
impl awaken_credential_contract::ClaimCredentialGrants for ClaimBoundCredentialGrants {
    async fn grant(
        &self,
        grant: awaken_credential_contract::ClaimCredentialGrant,
    ) -> Result<Option<awaken_credential_contract::ClaimCredentialGrantMaterial>, String> {
        let material = self
            .dispatch
            .credential_grant(awaken_dispatch_contract::WorkerCredentialGrant::Claim {
                claim: self.claim.clone(),
                grant,
            })
            .await
            .map_err(|error| error.to_string())?;
        match material {
            None => Ok(None),
            Some(awaken_dispatch_contract::WorkerCredentialGrantMaterial::Claim(material)) => {
                Ok(Some(material))
            }
            // A typed, terminal answer: this Coordinator issues no such grant.
            Some(awaken_dispatch_contract::WorkerCredentialGrantMaterial::IssuerMissing(kind)) => {
                Err(format!(
                    "{}: the Coordinator issues no {kind} grants",
                    kind.issuer_missing_code()
                ))
            }
            Some(_) => Err("claim credential grant answered with another holding".into()),
        }
    }
}

/// Build the neutral ownership verifier for one exact dispatch claim.
///
/// Runtime hosts use this before Session construction; [`DispatchWorker`] uses
/// the same adapter during attempt execution. Keeping construction here avoids a
/// second claim interpretation in an embedding application. It used to take a
/// clock for the same reason, and no longer needs one: liveness is judged by the
/// store that owns the row, so there is no second clock for an embedder to
/// supply and nothing left to disagree with.
pub fn claim_bound_ownership_verifier(
    dispatch: Arc<dyn DispatchClaimOwnership>,
    claim: RunClaim,
) -> Arc<dyn AttemptOwnershipVerifier> {
    Arc::new(ClaimBoundOwnershipVerifier { dispatch, claim })
}

#[async_trait::async_trait]
impl AttemptOwnershipVerifier for ClaimBoundOwnershipVerifier {
    async fn verify_current(&self) -> Result<(), AttemptOwnershipError> {
        match self.dispatch.claim_is_current(&self.claim).await {
            Ok(true) => Ok(()),
            Ok(false) => Err(AttemptOwnershipError::Lost),
            Err(error) => Err(AttemptOwnershipError::Unavailable(error.to_string())),
        }
    }
}

/// Rebuild the sole durable causal scope from the exact claimed instruction.
/// Every claim entry uses this helper so recovery, pre-execution failure, and
/// ordinary execution cannot drift into separate trace carrier rules. It reads
/// only the claim, so it is not a Worker method.
fn claimed_dispatch_span(claimed: &Claimed) -> tracing::Span {
    awaken_observability::dispatch_span(claimed.request.traceparent.as_deref())
}

impl<S: Dispatch + 'static> DispatchWorker<S> {
    fn renew_claim_while_driving(&self, claim: &RunClaim) -> ClaimLeaseRenewal {
        renew_claim_while_active(self.store.clone(), claim, self.lease_ms)
    }

    async fn install_claimed_recovery_projection(
        &self,
        claimed: &Claimed,
        thread_id: &ThreadId,
        history_key: Option<&crate::recovery_history::HistoryKey>,
    ) -> Result<ClaimedSnapshotAuthority, Error> {
        use awaken_agent_contract::thread::read::recovery::LoadedRunRecovery;

        let claim = RunClaim::from(&claimed.lease);
        let prefix = if let Some(projection) = &self.recovery_projection {
            let (snapshot, prefix) = if let Some(piggybacked) =
                claimed.initial_recovery_snapshot.as_ref()
                && piggybacked_recovery_matches_claim(
                    &piggybacked.snapshot.thread_id == thread_id,
                    piggybacked.snapshot.claimed_run_id == claim.run_id,
                ) {
                ((*piggybacked.snapshot).clone(), piggybacked.prefix)
            } else {
                let cached = self
                    .recovery_history
                    .as_ref()
                    .and_then(|history| history.get(history_key?));
                let cached_prefix = cached.as_ref().map(|entry| entry.prefix);
                let session = claimed.request.session_thread_id();
                let loaded =
                    match &self.recovery_source {
                        Some(source) => source
                            .read_source()
                            .load_recovery(session, thread_id, &claim.run_id, cached_prefix)
                            .await
                            .map_err(|error| crate::DispatchError::Rejected(error.to_string()))?,
                        None => match &self.ports {
                            ExecutionAuthority::Remote { checkpoints, .. } => checkpoints,
                            ExecutionAuthority::Local { .. } => {
                                return Err(crate::Error::Dispatch(crate::DispatchError::Rejected(
                                "local recovery projection requires its committed recovery source"
                                    .into(),
                            )));
                            }
                        }
                        .load_recovery(
                            &claim,
                            claimed.session_work_authority.as_ref(),
                            cached_prefix,
                        )
                        .await?,
                    };
                match loaded {
                    LoadedRunRecovery::Full { snapshot, prefix } => (*snapshot, prefix),
                    LoadedRunRecovery::Reuse { reused } => {
                        let cached = cached
                            .filter(|entry| {
                                entry.prefix == reused.prefix
                                    && &entry.snapshot.thread_id == thread_id
                                    && &reused.thread_id == thread_id
                                    && reused.run_id == claim.run_id
                                    && reused.store_cursor >= entry.prefix.last_commit
                            })
                            .ok_or_else(|| {
                                crate::DispatchError::Rejected(
                                    "recovery response does not match the offered Thread prefix"
                                        .into(),
                                )
                            })?;
                        let mut snapshot = cached.snapshot.clone();
                        snapshot.claimed_run_id = reused.run_id;
                        snapshot.store_cursor = reused.store_cursor;
                        snapshot.next_commit_ordinal = reused.next_commit_ordinal;
                        snapshot.resume_tickets = reused.resume_tickets;
                        (snapshot, Some(reused.prefix))
                    }
                }
            };
            projection
                .install_cached(&claim, thread_id, snapshot.clone(), prefix)
                .map_err(|error| crate::DispatchError::Rejected(error.to_string()))?;
            Some(snapshot)
        } else {
            None
        };
        Ok(ClaimedSnapshotAuthority::installed(
            &claim, thread_id, prefix,
        ))
    }

    async fn refresh_local_recovery_projection(
        &self,
        thread_id: &ThreadId,
        run_id: &RunId,
    ) -> Result<(), Error> {
        let (Some(projection), Some(source)) = (&self.recovery_projection, &self.recovery_source)
        else {
            return Ok(());
        };
        let snapshot = source
            .read_source()
            .recovery_snapshot(thread_id, run_id)
            .await
            .map_err(|error| {
                crate::Error::Dispatch(crate::DispatchError::Rejected(error.to_string()))
            })?;
        projection
            .install(run_id, thread_id, snapshot)
            .map_err(|error| {
                crate::Error::Dispatch(crate::DispatchError::Rejected(error.to_string()))
            })
    }

    /// Persist the queue-authorized retry edge before any replacement attempt
    /// can reach an execution dependency.
    ///
    /// The dispatch row remains the only recovery/attempt authority. This writes
    /// its `Claimed.recovered` receipt through the same claim-fenced Thread
    /// commit used by the Run, so a failed marker commit prevents unobservable
    /// re-execution and is retried by the existing lease recovery path.
    async fn commit_recovered_attempt(
        &self,
        claimed: &Claimed,
        prefix: &RunRecoverySnapshot,
    ) -> Result<(), Error> {
        let disposition =
            recovered_attempt_disposition(claimed.recovered, prefix, &claimed.pending)?;
        let Some(disposition) = disposition else {
            return Ok(());
        };
        let claim = RunClaim::from(&claimed.lease);
        let context = self.execution_context_with(
            &claim,
            claimed.request.execution_scope.as_ref(),
            &None,
            &[],
            &[],
            None,
        )?;
        let coordinator = context.commit.ok_or_else(|| {
            Error::Execution(awaken_runtime_contract::execution::Error::Execution(
                "recovered dispatch has no claim-fenced commit coordinator".to_string(),
            ))
        })?;
        coordinator
            .commit(ThreadCommit::rescheduled(
                claimed.request.thread_id().clone(),
                disposition,
                claimed.lease.epoch(),
            ))
            .await
            .map_err(|error| {
                Error::Execution(awaken_runtime_contract::execution::Error::Execution(
                    format!("commit recovered dispatch lifecycle: {error}"),
                ))
            })?;
        Ok(())
    }

    /// Inherit the same attempt capabilities as direct execution. The worker
    /// still replaces commit authority with the exact claim fence; a supplied
    /// cancellation token is preserved so parent cancellation reaches a live
    /// child Run.
    #[must_use]
    pub fn with_context(mut self, context: RuntimeRunContext) -> Self {
        // The host's cause cell travels with its token, so a parent stopped by
        // authority loss never lets this child commit `Cancelled` either.
        self.cancellation = context
            .cancellation
            .clone()
            .map(|token| AttemptCancellation {
                token,
                cause: context.cancellation_cause.clone(),
            });
        self.exec = self.exec.with_context(context);
        self
    }

    /// Install one per-attempt model gate from the claim supplied by the
    /// dispatch queue. Parent and child Runs may share a Session slot, while
    /// each claimed execution retains its own fenced model admission.
    #[must_use]
    pub fn with_claimed_run_context_factory(
        mut self,
        factory: crate::ClaimedRunContextFactory,
    ) -> Self {
        self.exec = self.exec.with_claimed_run_context(factory);
        self
    }

    /// Install a coordinate obtained by trusted execution-provider composition,
    /// never by an Agent or a caller-supplied stop receipt. Admission persists
    /// it atomically and verifies the exact registered assignment before entry.
    /// Transports without a trusted binding channel reject Some, not downgrade.
    #[must_use]
    pub fn with_execution_binding(
        mut self,
        binding: crate::dispatch::AttemptExecutionBinding,
    ) -> Self {
        self.execution_binding = Some(binding);
        self
    }

    /// Install the session's selected executor before its first claim. The lock
    /// is read only long enough to clone the `Arc`; no executor call holds it.
    pub fn install_attempt_executor(&self, executor: Arc<dyn RunAttemptExecutor>) {
        *self.attempt_executor.write() = executor;
    }

    pub(crate) fn attempt_executor(&self) -> Arc<dyn RunAttemptExecutor> {
        self.attempt_executor.read().clone()
    }

    /// Replace the selected recovery cache without changing its load authority.
    /// Split local readers cannot opt into projection recovery without a source;
    /// use `new` or `new_bound` to supply the required combined commit boundary.
    pub fn with_recovery_projection(
        mut self,
        projection: Arc<crate::RecoveryProjection>,
    ) -> Result<Self, Error> {
        if matches!(self.ports, ExecutionAuthority::Local { .. }) && self.recovery_source.is_none()
        {
            return Err(Error::Dispatch(crate::DispatchError::Rejected(
                "local recovery projection requires its committed recovery source at construction"
                    .into(),
            )));
        }
        let reader: Arc<dyn CommittedThreadView> = projection.clone();
        self.reader = reader.clone();
        self.exec = self.exec.with_reader(reader);
        self.recovery_projection = Some(projection);
        Ok(self)
    }

    /// Install the one fallible hook that must complete after committed
    /// Awaiting/Ended truth and before dispatch settlement. Its error leaves the
    /// queue row intact so crash/transport recovery redelivers the same boundary.
    #[must_use]
    pub fn with_settlement_observer(
        mut self,
        observer: Arc<dyn crate::DispatchSettlementObserver>,
    ) -> Self {
        self.settlement_observer = Some(observer);
        self
    }

    #[must_use]
    pub fn with_session_run_admission_observer(
        mut self,
        observer: Arc<dyn crate::SessionRunAdmissionObserver>,
    ) -> Self {
        self.reservation_recovery.set_admission_observer(observer);
        self
    }

    /// Attach a best-effort live stream sink to every attempt this worker runs.
    #[must_use]
    pub fn with_stream_sink(
        mut self,
        sink: Arc<dyn awaken_agent_contract::stream::sink::Sink>,
    ) -> Self {
        self.exec = self.exec.with_stream_sink(sink);
        self
    }

    /// Attach the claim-aware publisher used by a database-less worker to relay
    /// live progress over its authenticated Coordinator transport.
    #[must_use]
    pub fn with_claimed_stream_publisher(
        mut self,
        publisher: Arc<dyn crate::ClaimedStreamPublisher>,
    ) -> Self {
        self.exec = self.exec.with_claimed_stream_publisher(publisher);
        self
    }

    /// Attach the durable interrupted-stream checkpoint store to every attempt, so
    /// a dispatch re-executed after a crash resumes its in-flight step (Phase 3).
    #[must_use]
    pub fn with_stream_checkpoint(
        mut self,
        store: Arc<dyn awaken_agent_contract::stream::checkpoint::StreamCheckpointStore>,
    ) -> Self {
        self.exec = self.exec.with_stream_checkpoint(store);
        self
    }

    /// Install the model→executor resolver (R1), so a worker-driven run resolves its
    /// effective model ref to the configured executor without a config service.
    #[must_use]
    pub fn with_inference_materializer(
        mut self,
        resolve: crate::worker_context::InferenceMaterializerFn,
    ) -> Self {
        self.exec = self.exec.with_inference_materializer(resolve);
        self
    }

    /// Override the lease duration.
    #[must_use]
    pub fn with_lease_ms(mut self, lease_ms: u64) -> Self {
        self.lease_ms = lease_ms;
        self
    }

    #[must_use]
    pub fn with_local_credential_capabilities(
        mut self,
        capabilities: awaken_credential_contract::CredentialRealizationCapabilities,
    ) -> Self {
        self.local_credential_capabilities = capabilities;
        self
    }

    /// Install the Worker-local adapter that owns opaque provider login state.
    /// It is consulted only for exact references already pinned by placement.
    #[must_use]
    pub fn with_worker_credential_resolver(
        mut self,
        resolver: Arc<dyn awaken_credential_contract::WorkerLocalCredentialResolver>,
    ) -> Self {
        self.worker_credential_resolver = Some(resolver);
        self
    }

    pub fn runtime(&self) -> &Arc<Runtime> {
        &self.runtime
    }

    /// The exact configured execution reader, also used by canonical child
    /// assembly. This is the existing view, never another recovery source.
    pub fn committed_reader(&self) -> Arc<dyn CommittedThreadView> {
        Arc::clone(&self.reader)
    }

    pub fn store(&self) -> &Arc<S> {
        &self.store
    }

    /// A runtime context bound to this worker's commit boundary, for an
    /// out-of-band commit such as a durable cancel.
    pub(crate) fn execution_context(&self) -> RuntimeRunContext {
        let cancellation = self.cancellation.clone().unwrap_or_default();
        self.exec
            .runtime_context(cancellation.token, None)
            .with_cancellation_cause(cancellation.cause)
    }

    /// A run context for the attempt on `run_id` claimed under lease `epoch`, whose
    /// commit boundary is FENCED by that epoch (a stale owner cannot double-apply side
    /// effects — the commit twin of the settle fence) and whose inference routes
    /// through `model_executor` when the run resolved one (its provider-resolved
    /// model), else the runtime's bound (host default) executor.
    fn execution_context_with(
        &self,
        claim: &RunClaim,
        execution_scope: Option<&awaken_agent_contract::ExecutionScopeRef>,
        model_executor: &Option<Arc<dyn awaken_runtime_contract::llm::LlmExecutor>>,
        credential_bindings: &[AttemptCredentialBinding],
        credential_deliveries: &[AttemptCredentialDelivery],
        attempt_cancellation: Option<&AttemptCancellation>,
    ) -> Result<RuntimeRunContext, Error> {
        // The base commit boundary, wrapped per drive because the fence epoch is per
        // claim. `self.store` (the dispatch queue) reports the run's current epoch, so
        // a superseded owner's per-step commits are rejected.
        let coordinator = match &self.claimed_commit {
            WorkerCommit::Versioned(writer) => ClaimedCommitCoordinator::new(
                writer.clone(),
                claim.clone(),
                self.recovery_projection.clone().ok_or_else(|| {
                    Error::Dispatch(crate::DispatchError::Rejected(
                        "versioned Worker requires a recovery projection".into(),
                    ))
                })?,
            ),
            WorkerCommit::Embedded(writer) => {
                ClaimedCommitCoordinator::embedded(writer.clone(), claim.clone())
            }
        };
        let fenced: Arc<dyn CommitCoordinator> = Arc::new(coordinator);
        let dispatch: Arc<dyn DispatchExecution> = self.store.clone();
        let ownership = claim_bound_ownership_verifier(self.store.clone(), claim.clone());
        let cancellation = attempt_cancellation
            .cloned()
            .or_else(|| self.cancellation.clone())
            .unwrap_or_default();
        let mut ctx = self
            .exec
            .runtime_context(cancellation.token, Some(claim))
            .with_cancellation_cause(cancellation.cause)
            .with_commit(fenced)
            .with_ownership(ownership);
        // Durable ingress owns terminal delivery after committed truth is visible
        // and before the dispatch is settled. Keep observers on `self.exec` for
        // that replay, but do not let Runtime's best-effort finalizer create a
        // parallel delivery path for this claimed attempt. Direct Runtime callers
        // do not use this context builder and retain their existing behavior.
        ctx.terminal_observers.clear();
        if let Some(scope) = execution_scope {
            ctx = ctx.with_execution_scope(scope.clone());
        }
        let grants = match &self.ports {
            ExecutionAuthority::Remote { credentials, .. } => Some(credentials.clone()),
            ExecutionAuthority::Local { .. } => None,
        };
        // A registered Worker's attempt always carries its claim-bound grant
        // port: brokered candidates hold no binding but obtain their grants
        // under this claim. Provider material is re-delivered through it only
        // when the Coordinator delivered every frozen binding.
        if !credential_bindings.is_empty() || grants.is_some() {
            let mut realization = AttemptCredentialRealization::new_with_deliveries(
                credential_bindings.to_vec(),
                credential_deliveries.to_vec(),
                Arc::new(ClaimBoundCredentialRecorder {
                    dispatch: dispatch.clone(),
                    claim: claim.clone(),
                }),
            )
            .map_err(|error| {
                Error::Execution(awaken_runtime_contract::execution::Error::Execution(
                    format!("claimed credential delivery validation failed: {error}"),
                ))
            })?;
            if let Some(dispatch) = grants {
                realization = realization.with_claim_grants(
                    Arc::new(ClaimBoundCredentialGrants {
                        dispatch,
                        claim: claim.clone(),
                    }),
                    provider_redelivery_is_available(
                        credential_bindings.len(),
                        credential_deliveries.len(),
                    ),
                );
            }
            ctx = ctx.with_credential_realization(realization);
        }
        // The immutable binding selects either the local epoch guard and its
        // optional checkpoint store or the required authenticated remote RPC.
        let checkpoint = self
            .persistence
            .as_ref()
            .and_then(|authority| authority.bind_run_checkpoint(claim));
        if let Some(checkpoint) = checkpoint {
            ctx = ctx.with_stream_checkpoint(checkpoint);
        } else {
            let inner_checkpoint = ctx.stream_checkpoint.clone();
            let checkpoint = match &self.ports {
                ExecutionAuthority::Local {
                    dispatch,
                    checkpoint,
                } => {
                    let source = inner_checkpoint.map(|store| {
                        checkpoint
                            .as_ref()
                            .filter(|source| source.matches(&store))
                            .cloned()
                            .unwrap_or_else(|| {
                                awaken_dispatch_erasure::CheckpointSource::unshared(store)
                            })
                    });
                    crate::FencedStreamCheckpointStore::new(source, dispatch.clone(), claim.clone())
                }
                ExecutionAuthority::Remote { checkpoints, .. } => {
                    crate::FencedStreamCheckpointStore::remote(checkpoints.clone(), claim.clone())
                }
            };
            ctx = ctx.with_stream_checkpoint(Arc::new(checkpoint));
        }
        Ok(match model_executor {
            Some(exec) => ctx.with_model_executor(exec.clone()),
            None => ctx,
        })
    }

    /// Perform a committed ScheduledAction in-process (ADR-0020), routing any
    /// inference it triggers through the run's resolved model executor when one applies
    /// and fencing its commits by the claim's lease `epoch`.
    async fn perform_scheduled(
        &self,
        claimed: &Claimed,
        ticket: &awaken_agent_contract::agent::awaiting::ResumeTicket,
        now_ms: u64,
        context: RuntimeRunContext,
    ) -> Result<RunState, Error> {
        // Both callers have read this exact ScheduledAction ticket inside the
        // existing claimed drive. Keep its original activation through Native
        // continuation, without another attempt or backend dispatch.
        Ok(RunAttemptExecutor::resume(
            self.runtime.as_ref(),
            claimed.request.activation.clone(),
            ResumeCommand::from_ticket(ticket, ResumeResult::allow(), now_ms),
            context,
        )
        .await?)
    }

    /// Claim at most one runnable dispatch for this worker's owner, without
    /// driving it. Returns the claimed work (request, lease, pending input) or
    /// `None` when the queue is idle. A process-level pool claims here and then
    /// drives the result on the *owning session's* worker via
    /// [`drive_claimed`](Self::drive_claimed), so a run always executes on the
    /// runtime carrying its thread's model/tools/config (not whichever worker
    /// happened to claim it).
    pub async fn claim_one(&self) -> Result<Option<Claimed>, Error> {
        Ok(self
            .store
            .claim(
                &self.owner,
                self.lease_ms,
                &self.local_credential_capabilities,
            )
            .await?)
    }

    /// Claim one known Run under the same lease/fence policy without taking work
    /// belonging to another session. Parent-mediated child execution uses this
    /// after scheduling the child's stable identity.
    pub async fn claim_run(&self, run_id: &RunId) -> Result<Option<Claimed>, Error> {
        Ok(self
            .store
            .claim_run(
                run_id,
                &self.owner,
                self.lease_ms,
                &self.local_credential_capabilities,
            )
            .await?)
    }

    /// Atomically admit, claim, and drive a newly created Run. This closes the
    /// enqueue/claim race with the process pool while preserving the same lease,
    /// fencing, recovery, and settlement path as every other dispatch.
    pub async fn start_run(
        &self,
        request: awaken_dispatch_contract::RunDispatch,
        clock: Arc<dyn WallClock>,
    ) -> Result<Option<(RunId, RunState)>, Error> {
        let unclaimed_request = request.clone();
        let claimed = self
            .store
            .claim_new_run(
                request,
                &self.owner,
                self.lease_ms,
                &self.local_credential_capabilities,
            )
            .await?;
        let Some(claimed) = claimed else {
            // A parent may mediate a child whose frozen placement belongs to a
            // registered remote Worker. Local exact-claim admission deliberately
            // returns `None` for that request, but `None` must not discard the
            // child: idempotently enqueue the same stable Run so the compatible
            // process pool can claim it while the parent observes committed truth.
            self.store.enqueue(unclaimed_request).await?;
            return Ok(None);
        };
        self.drive_claimed(claimed, clock).await
    }

    /// Atomically deliver one durable input, claim its exact awaiting Run, and
    /// drive the resume boundary. This is the resume-side counterpart of
    /// [`start_run`](Self::start_run).
    pub async fn resume_run(
        &self,
        input: PendingInput,
        clock: Arc<dyn WallClock>,
    ) -> Result<Option<(RunId, RunState)>, Error> {
        let claimed = self
            .store
            .deliver_and_claim(
                input,
                &self.owner,
                self.lease_ms,
                &self.local_credential_capabilities,
            )
            .await?;
        let Some(claimed) = claimed else {
            return Ok(None);
        };
        self.drive_claimed(claimed, clock).await
    }

    /// Claim and process at most one runnable dispatch. Returns the processed
    /// run's id and resulting state, or `None` when the queue is idle.
    pub async fn tick(
        &self,
        clock: Arc<dyn WallClock>,
    ) -> Result<Option<(RunId, RunState)>, Error> {
        let Some(claimed) = self.claim_one().await? else {
            return Ok(None);
        };
        self.drive_claimed(claimed, clock).await
    }

    /// Claim and drive one exact Run. This preserves queue isolation for callers
    /// that synchronously await a child boundary while the process pool remains
    /// free to drain every other Run.
    pub async fn tick_run(
        &self,
        run_id: &RunId,
        clock: Arc<dyn WallClock>,
    ) -> Result<Option<(RunId, RunState)>, Error> {
        let Some(claimed) = self.claim_run(run_id).await? else {
            return Ok(None);
        };
        self.drive_claimed(claimed, clock).await
    }

    /// Drive an already-[`claim_one`](Self::claim_one)ed dispatch to a settled
    /// outcome on *this* worker's runtime and commit boundary, then settle it.
    /// Splitting claim from drive lets a process-level pool claim centrally and
    /// route each run to its owning session's worker, so the run executes with
    /// its thread's model/tools/config. Returns the run's id and resulting state.
    pub async fn drive_claimed(
        &self,
        claimed: Claimed,
        clock: Arc<dyn WallClock>,
    ) -> Result<Option<(RunId, RunState)>, Error> {
        let claim = RunClaim::from(&claimed.lease);
        let lease_renewal = self.renew_claim_while_driving(&claim);
        let result = self
            .drive_claimed_with_cancellation(
                claimed,
                clock,
                lease_renewal.attempt_cancellation(),
                None,
            )
            .await;
        drop(lease_renewal);
        result
    }

    /// Continue one exact drive with the cancellation signal from the renewal
    /// guard that already covered pre-drive resolution. Its Pool owner retains
    /// that one guard until this awaited drive returns; no second renewal task
    /// starts at the Worker boundary.
    ///
    /// This is the heap boundary of the one claimed-drive state machine. Every
    /// claim entry (`start_run`, `resume_run`, `tick`, `tick_run`, the pool and
    /// child scheduling) reaches the drive body here. Awaited by value, the
    /// body was embedded in every entry future and copied through each entry's
    /// poll frame; beneath them a whole Runtime attempt and its claim-fenced
    /// commit run on the same stack, which exceeded a 2 MiB thread stack in an
    /// unoptimized build. See [`ClaimFuture`].
    pub(crate) fn drive_claimed_with_cancellation(
        &self,
        claimed: Claimed,
        clock: Arc<dyn WallClock>,
        claim_cancellation: AttemptCancellation,
        execution_capacity: Option<ExecutionCapacity>,
    ) -> ClaimFuture<'_, Option<(RunId, RunState)>> {
        if claimed.session_activity_admission_required {
            return Box::pin(self.drive_claimed_inner(
                claimed,
                clock,
                claim_cancellation,
                execution_capacity,
            ));
        }

        // One executable claim owns one durable trace relay. Keep execution,
        // committed-terminal replay, observer delivery, and fenced settlement
        // inside the same `wake.dispatch` span; fragmenting the span around only
        // the executor future disconnects post-commit background effects.
        let dispatch = claimed_dispatch_span(&claimed);
        Box::pin(
            self.drive_claimed_inner(claimed, clock, claim_cancellation, execution_capacity)
                .instrument(dispatch),
        )
    }

    async fn drive_claimed_inner(
        &self,
        claimed: Claimed,
        clock: Arc<dyn WallClock>,
        claim_cancellation: AttemptCancellation,
        execution_capacity: Option<ExecutionCapacity>,
    ) -> Result<Option<(RunId, RunState)>, Error> {
        let (attempt_cancellation, _cancellation_relay) =
            combine_attempt_cancellation(claim_cancellation, self.cancellation.as_ref());
        // One drive receives one edge-owned clock. Claim eligibility, lease
        // renewal, pre-effect ownership checks and settlement fencing no longer
        // read it: the store that owns the row judges those against its own
        // clock. What remains here is the attempt's own reading of now —
        // credential-binding expiry revalidation and the due time of a committed
        // ScheduledAction — and both must come from this one source so a drive
        // never mixes two timelines.
        let now_ms = clock.now_ms();
        let run_id = claimed.request.run_id().clone();
        let activation = claimed.request.activation.clone();
        let thread_id = claimed.request.thread_id().clone();
        if claimed.session_activity_admission_required {
            self.reservation_recovery
                .recover(
                    &claimed,
                    clock.as_ref(),
                    ReservationRecoveryContext {
                        store: self.store.as_ref(),
                        execution_authority: &self.ports,
                        settlement_observer: self.settlement_observer.as_deref(),
                        reservation_ttl_ms: self.lease_ms,
                    },
                )
                .await?;
            return Ok(None);
        }

        // The fence token this drive holds. Every settle below carries it so a stale
        // owner (whose lease lapsed and was re-claimed under a higher epoch) is
        // rejected and abandons instead of clobbering the reclaimer's dispatch.
        let claim = RunClaim::from(&claimed.lease);

        // Only an executable claim enters Run metrics. ReservationLeased is a
        // claim-fenced Session admission repair and returns above without model,
        // tool, or Run settlement effects; counting it as a driven Run would
        // inflate execution concurrency and recovery telemetry.
        self.runtime.metrics().record_dispatch_claimed();
        if claimed.recovered {
            self.runtime.metrics().record_dispatch_recovered();
        }
        self.runtime.metrics().record_dispatch_in_flight(1);
        let _drive_timer = DriveTimer::new(self.runtime.metrics());

        let history_key = crate::recovery_history::HistoryKey::for_claimed(&claimed);
        let claimed_snapshot = self
            .install_claimed_recovery_projection(&claimed, &thread_id, history_key.as_ref())
            .await?;
        let _retain_history = history_key.and_then(|key| {
            Some(crate::recovery_history::RetainHistory {
                cache: self.recovery_history.as_deref()?,
                projection: self.recovery_projection.as_deref()?,
                claim: claim.clone(),
                key,
            })
        });
        let mut all_pending: Vec<String> = claimed
            .pending
            .iter()
            .filter(|p| p.is_delivery())
            .map(|p| p.message_id.clone())
            .collect();

        // Committed terminal truth dominates every backend-specific path,
        // including a cancellation claim. A pool drainer may win the claim race
        // against the dedicated terminal reconciler after a commit/settle crash;
        // it must reuse the same terminal settlement owner before entering a
        // physical cancel, model, credential, or Environment effect.
        if let Some(settlement) = self
            .settle_from_committed_terminal(&claimed, &mut all_pending)
            .await?
        {
            return Ok(settlement.into_processed());
        }

        // Cause/effect recovery rule A2: a reclaimed ACP Run is opaque. The
        // previous Worker may have dispatched the prompt or an MCP effect but
        // failed before committing the reply. Re-executing here would duplicate
        // an external effect; the existing neutral Indeterminate terminal is the
        // only sound committed truth until ACP exposes an idempotent Run receipt.
        if claimed.recovered
            && Backend::from_ref(
                activation
                    .snapshot
                    .resolved_spec
                    .model_binding
                    .binding()
                    .identity()
                    .2,
            )
            .is_acp()
        {
            return self
                .end_claimed_before_execution(&claimed, EndCause::Indeterminate)
                .await;
        }

        // Cancellation is itself a durable claimed attempt. It deliberately runs
        // before model/sandbox materialization. Only an authenticated remote A2A
        // task may consume credential material here, through the same exact
        // claim binding and receipt boundary as ordinary execution. Provider,
        // advisor, MCP and sandbox credentials remain outside terminal control.
        if claimed.cancellation_requested {
            awaken_dispatch_contract::verify_claim_credential_bindings(
                &claimed.request,
                &self.local_credential_capabilities,
                claimed.lease.epoch(),
                now_ms,
                awaken_dispatch_contract::ClaimCredentialOperation::Cancel,
                &claimed.credential_bindings,
            )
            .map_err(|error| {
                Error::Execution(awaken_runtime_contract::execution::Error::Execution(
                    format!("claimed cancellation credential binding revalidation failed: {error}"),
                ))
            })?;
            let attempt_executor = self.attempt_executor();
            let context = self.execution_context_with(
                &claim,
                claimed.request.execution_scope.as_ref(),
                &None,
                &claimed.credential_bindings,
                &claimed.credential_deliveries,
                Some(&attempt_cancellation),
            )?;
            let cancel_executor = attempt_executor.clone();
            let cancel_activation = activation.clone();
            let recovery_mode = select_physical_attempt_recovery(
                claimed.recovered,
                claimed.cancellation_requested,
                || attempt_executor.physical_attempt_recovery(&activation, &context),
            );
            let state = match self
                .run_physical_attempt(
                    PhysicalAttemptRequest {
                        claimed: &claimed,
                        claimed_snapshot: &claimed_snapshot,
                        context: &context,
                        live_input: LiveInput::None,
                        recovery_mode,
                        clock: clock.clone(),
                        execution_capacity: execution_capacity.as_ref(),
                    },
                    move |attempt_context| async move {
                        cancel_executor
                            .cancel(cancel_activation.clone(), attempt_context.clone())
                            .await?;
                        // Keep cancellation and its terminal writer inside the
                        // SAME physical Attempt. The writer restores committed
                        // uncertainty on this latch before the owner decides
                        // whether to ACK; a backend no-op cannot clear it early.
                        let ticket = self.reader.resume_ticket(&cancel_activation.run_id);
                        let awaiting_tool_interrupt = cancellation_uses_tool_interruption(
                            claimed.request.session_activity_epoch.is_some(),
                            self.reader.run_state(&cancel_activation.run_id).as_ref(),
                            ticket.as_ref(),
                        );
                        if awaiting_tool_interrupt {
                            self.runtime
                                .interrupt_awaiting_tools(
                                    cancel_activation.run_id,
                                    cancel_activation.thread_id,
                                    attempt_context,
                                )
                                .await
                        } else {
                            self.runtime
                                .cancel_activation(cancel_activation, attempt_context)
                                .await
                        }
                    },
                )
                .await?
            {
                PhysicalAttemptOutcome::Returned(Ok(state)) => state,
                PhysicalAttemptOutcome::Returned(Err(error)) => {
                    return self
                        .settle_if_terminal_or_raise(&claimed, &all_pending, error)
                        .await;
                }
                PhysicalAttemptOutcome::PredecessorUnconfirmed => {
                    return self
                        .end_claimed_before_execution(&claimed, EndCause::Indeterminate)
                        .await;
                }
                PhysicalAttemptOutcome::Deferred => return Ok(None),
            };
            if matches!(&state, RunState::Ended(_)) {
                self.redeliver_terminal_observers(&claimed, &run_id, &thread_id)
                    .await?;
            }
            return Ok(self
                .settle(&claimed, Some(&state), DispatchOutcome::Done, &all_pending)
                .await?
                .applied()
                .then_some((run_id, state)));
        }

        // Recompute the exact binding set at the Worker boundary from the
        // immutable dispatch, current claim epoch, and this Worker's installed
        // capability evidence. A stale, substituted, widened, or reordered
        // wire projection cannot reach model materialization. The compiler is
        // the same authority used inside each queue claim transaction.
        awaken_dispatch_contract::verify_attempt_credential_bindings(
            &claimed.request,
            &self.local_credential_capabilities,
            claimed.lease.epoch(),
            now_ms,
            &claimed.credential_bindings,
        )
        .map_err(|error| {
            Error::Execution(awaken_runtime_contract::execution::Error::Execution(
                format!("claimed credential binding revalidation failed: {error}"),
            ))
        })?;

        let attempt_executor = self.attempt_executor();
        let remote_reattachment_only = self.exec.remote_reattachment_only();
        if remote_reattachment_only {
            require_remote_reattachment(
                &self.reader,
                &claimed,
                &activation,
                attempt_executor.as_ref(),
            )?;
        }
        // A native replacement attempt may execute only after its durable
        // reschedule receipt crossed the exact claim epoch. Committed terminal
        // recovery and opaque ACP terminalization returned above and therefore
        // never fabricate a retry edge.
        self.commit_recovered_attempt(&claimed, claimed_snapshot.prefix()?)
            .await?;

        if !claimed.request.placement.required_credentials.is_empty() {
            let resolver = self.worker_credential_resolver.as_ref().ok_or_else(|| {
                Error::Execution(awaken_runtime_contract::execution::Error::Execution(
                    "worker-local credential resolver is not installed".to_string(),
                ))
            })?;
            let ownership = claim_bound_ownership_verifier(self.store.clone(), claim.clone());
            ownership.verify_current().await.map_err(|error| {
                Error::Execution(awaken_runtime_contract::execution::Error::Execution(
                    format!("dispatch ownership was lost before credential revalidation: {error}"),
                ))
            })?;
            for required in &claimed.request.placement.required_credentials {
                let expected = awaken_agent_contract::credential::CredentialRef {
                    id: required.id.clone(),
                    revision: required.revision,
                };
                let observation = resolver
                    .revalidate_worker_reference(&expected)
                    .await
                    .map_err(|error| {
                        Error::Execution(
                            awaken_runtime_contract::execution::Error::Execution(format!(
                                "worker-local credential {} revision {} failed use-time revalidation: {error}",
                                required.id, required.revision
                            )),
                        )
                    })?;
                awaken_credential_contract::require_exact_available_worker_reference(
                    &expected,
                    observation,
                )
                .map_err(|error| {
                    Error::Execution(awaken_runtime_contract::execution::Error::Execution(
                        format!(
                            "worker-local credential {} revision {} returned invalid use-time evidence: {error}",
                            required.id, required.revision
                        ),
                    ))
                })?;
                ownership.verify_current().await.map_err(|error| {
                    Error::Execution(awaken_runtime_contract::execution::Error::Execution(
                        format!(
                            "dispatch ownership was lost during credential revalidation: {error}"
                        ),
                    ))
                })?;
            }
        }
        // Resolve this run's model to an executor once, before the activation is
        // consumed, and route every inference in this drive through it: the run's
        // effective model (its per-run override, else its snapshot binding) resolved
        // through the injected provider — which owns how the model is reached (local
        // credentials or a gateway offering). `None` leaves the runtime's bound (host
        // default) executor, so a single-model deployment is unaffected.
        let fresh_remote_checkpoint = claimed_snapshot.prefix().ok().is_some_and(|prefix| {
            crate::fenced_checkpoint::fresh_remote_checkpoint_is_safe(
                claimed.recovered,
                claimed.lease.epoch(),
                prefix.next_commit_ordinal,
            )
        });
        let mut execution_context = self.execution_context_with(
            &claim,
            claimed.request.execution_scope.as_ref(),
            &None,
            &claimed.credential_bindings,
            &claimed.credential_deliveries,
            Some(&attempt_cancellation),
        )?;
        if fresh_remote_checkpoint
            && self
                .persistence
                .as_ref()
                .and_then(|authority| authority.bind_run_checkpoint(&claim))
                .is_none()
            && let ExecutionAuthority::Remote { checkpoints, .. } = &self.ports
        {
            execution_context = execution_context.with_stream_checkpoint(Arc::new(
                crate::FencedStreamCheckpointStore::remote_fresh(
                    checkpoints.clone(),
                    claim.clone(),
                ),
            ));
        }
        let model_executor = self
            .exec
            .materialize_inference(&claimed.request.activation, &execution_context)?;
        if let Some(executor) = &model_executor {
            execution_context = execution_context.with_model_executor(executor.clone());
        }
        let prefix = claimed_snapshot.prefix()?;
        let state = match prefix
            .answerable_ticket(&run_id)
            .map_err(|error| Error::Dispatch(crate::DispatchError::Rejected(error.to_string())))?
            .cloned()
        {
            // A committed ScheduledAction (ADR-0020): the system performs the
            // deferred action, not waits for external input. This also covers a
            // crash recovery of a scheduled await (no pending input is expected).
            Some(ticket) if ticket.reason() == AwaitReason::ScheduledAction => {
                match self
                    .run_physical_attempt(
                        PhysicalAttemptRequest {
                            claimed: &claimed,
                            claimed_snapshot: &claimed_snapshot,
                            context: &execution_context,
                            live_input: LiveInput::None,
                            recovery_mode: AttemptRecoveryMode::RequirePredecessorQuiescence,
                            clock: clock.clone(),
                            execution_capacity: execution_capacity.as_ref(),
                        },
                        |attempt_context| {
                            self.perform_scheduled(&claimed, &ticket, now_ms, attempt_context)
                        },
                    )
                    .await?
                {
                    PhysicalAttemptOutcome::Returned(Ok(state)) => state,
                    PhysicalAttemptOutcome::PredecessorUnconfirmed => {
                        return self
                            .end_claimed_before_execution(&claimed, EndCause::Indeterminate)
                            .await;
                    }
                    PhysicalAttemptOutcome::Deferred => return Ok(None),
                    PhysicalAttemptOutcome::Returned(Err(err)) => {
                        return self
                            .settle_if_terminal_or_raise(&claimed, &all_pending, err)
                            .await;
                    }
                }
            }
            // The same installed prefix owns both this ticket and exact
            // ResumeApplied evidence. A later Await may reuse correlation/call
            // bytes: already-applied operation ids are cleanup-only, never an
            // answer to that later ticket (ADR-0010).
            Some(ticket) => {
                let mut matched = None;
                for input in &claimed.pending {
                    if awaiting_input_admission(prefix, &ticket, input)?
                        == PendingInputAdmission::Deliver
                        && matched.is_none()
                    {
                        matched = Some(input.clone());
                    }
                }
                match matched {
                    Some(input) => {
                        let delivery = input.delivery()?.clone();
                        let command = ResumeCommand::from_ticket(&ticket, delivery.result, now_ms)
                            .with_operation_id(input.message_id.clone())
                            .with_context_messages(delivery.context_messages);
                        let resume_executor = attempt_executor.clone();
                        let resume_activation = activation.clone();
                        match self
                            .run_physical_attempt(
                                PhysicalAttemptRequest {
                                    claimed: &claimed,
                                    claimed_snapshot: &claimed_snapshot,
                                    context: &execution_context,
                                    live_input: attempt_executor
                                        .capabilities_for_activation(&claimed.request.activation)?
                                        .live_input,
                                    recovery_mode:
                                        AttemptRecoveryMode::RequirePredecessorQuiescence,
                                    clock: clock.clone(),
                                    execution_capacity: execution_capacity.as_ref(),
                                },
                                move |attempt_context| async move {
                                    resume_executor
                                        .resume(resume_activation, command, attempt_context)
                                        .await
                                },
                            )
                            .await?
                        {
                            PhysicalAttemptOutcome::Returned(Ok(state)) => state,
                            PhysicalAttemptOutcome::PredecessorUnconfirmed => {
                                return self
                                    .end_claimed_before_execution(&claimed, EndCause::Indeterminate)
                                    .await;
                            }
                            PhysicalAttemptOutcome::Deferred => return Ok(None),
                            PhysicalAttemptOutcome::Returned(Err(err)) => {
                                return self
                                    .settle_if_terminal_or_raise(&claimed, &all_pending, err)
                                    .await;
                            }
                        }
                    }
                    None => {
                        // No input answers the current ticket; drop stale input
                        // and leave the run awaiting for a later wake.
                        return Ok(self
                            .settle(
                                &claimed,
                                Some(&RunState::Awaiting),
                                DispatchOutcome::Awaiting,
                                &all_pending,
                            )
                            .await?
                            .applied()
                            .then_some((run_id, RunState::Awaiting)));
                    }
                }
            }
            // No ticket: a fresh run, or a recovered run that already finished.
            // The committed run record disambiguates so recovery never re-runs a
            // terminal run, and any orphan pending is dropped on settle.
            None => match self
                .settle_from_committed_terminal(&claimed, &mut all_pending)
                .await?
            {
                Some(settlement) => return Ok(settlement.into_processed()),
                None => {
                    // A continuation admission carries input bound to this exact
                    // fresh Run. Generic idle-Thread input remains unbound and is
                    // still consumed by the next fresh Run (ADR-0021). Never scan
                    // another Run's bound input from the Thread inbox: two queued
                    // continuations on one Thread must remain one-to-one.
                    let thread = claimed.request.thread_id().clone();
                    let unbound: Vec<PendingInput> = if remote_reattachment_only {
                        Vec::new()
                    } else {
                        self.store
                            .list(&thread)
                            .await?
                            .into_iter()
                            .map(|r| r.input)
                            .filter(|input| {
                                input.run_id.0.is_empty()
                                    && pending_input_admission(false, None, input, false)
                                        == PendingInputAdmission::Deliver
                            })
                            .collect()
                    };
                    let mut activation = activation;
                    // Prepend each immediate fresh *input*. Claimed input with a
                    // correlation belongs to an awaiting ticket and is deliberately
                    // not reinterpreted as fresh input. The insert position tracks
                    // how many values were actually inserted, so a non-`Input` row
                    // cannot desync the index and cause a panic.
                    let mut at = 0;
                    for input in claimed
                        .pending
                        .iter()
                        .filter(|input| {
                            pending_input_admission(false, None, input, false)
                                == PendingInputAdmission::Deliver
                        })
                        .chain(unbound.iter())
                    {
                        if let ResumeResult::Input(text) = &input.delivery()?.result {
                            activation.input.insert(
                                at,
                                Message {
                                    id: MessageId(input.message_id.clone()),
                                    role: Role::User,
                                    content: vec![ContentBlock::text(text)],
                                },
                            );
                            at += 1;
                        }
                    }
                    // Consumed on settle, not on read, so a crash re-delivers them.
                    all_pending.extend(unbound.into_iter().map(|input| input.message_id));
                    let recovery_mode = select_physical_attempt_recovery(
                        claimed.recovered,
                        claimed.cancellation_requested,
                        || {
                            attempt_executor
                                .physical_attempt_recovery(&activation, &execution_context)
                        },
                    );
                    if remote_reattachment_only
                        && recovery_mode != AttemptRecoveryMode::ContinueDurableRemoteOperation
                    {
                        return Err(Error::ResolutionNotReady(
                            "remote reattachment lost its committed task".into(),
                        ));
                    }
                    let execute_executor = attempt_executor.clone();
                    match self
                        .run_physical_attempt(
                            PhysicalAttemptRequest {
                                claimed: &claimed,
                                claimed_snapshot: &claimed_snapshot,
                                context: &execution_context,
                                live_input: attempt_executor
                                    .capabilities_for_activation(&claimed.request.activation)?
                                    .live_input,
                                recovery_mode,
                                clock: clock.clone(),
                                execution_capacity: execution_capacity.as_ref(),
                            },
                            move |attempt_context| async move {
                                execute_executor.execute(activation, attempt_context).await
                            },
                        )
                        .await?
                    {
                        PhysicalAttemptOutcome::Returned(Ok(state)) => state,
                        PhysicalAttemptOutcome::PredecessorUnconfirmed => {
                            return self
                                .end_claimed_before_execution(&claimed, EndCause::Indeterminate)
                                .await;
                        }
                        PhysicalAttemptOutcome::Deferred => return Ok(None),
                        PhysicalAttemptOutcome::Returned(Err(err)) => {
                            return self
                                .settle_if_terminal_or_raise(&claimed, &all_pending, err)
                                .await;
                        }
                    }
                }
            },
        };

        let outcome = settle_outcome(&state)?;
        if matches!(&state, RunState::Ended(_)) {
            self.redeliver_terminal_observers(&claimed, &run_id, &thread_id)
                .await?;
        }
        Ok(self
            .settle(&claimed, Some(&state), outcome, &all_pending)
            .await?
            .applied()
            .then_some((run_id, state)))
    }

    /// Drain the queue until no dispatch is runnable, returning every processed
    /// run and its state. A settled run becomes non-runnable, so this terminates.
    pub async fn run_until_idle(
        &self,
        clock: Arc<dyn WallClock>,
    ) -> Result<Vec<(RunId, RunState)>, Error> {
        let mut processed = Vec::new();
        while let Some(result) = self.tick(clock.clone()).await? {
            processed.push(result);
        }
        Ok(processed)
    }
}

/// Select the existing batch-aware interruption only for a managed Session's
/// externally blocked Run. A missing ticket is included deliberately: storage
/// has isolated a damaged reply token, and Runtime must inspect the durable
/// ToolBatch to reconstruct or terminally quarantine that wait. Other valid
/// await reasons retain ordinary cancellation semantics.
fn cancellation_uses_tool_interruption(
    managed_session_run: bool,
    state: Option<&RunState>,
    ticket: Option<&awaken_agent_contract::agent::awaiting::ResumeTicket>,
) -> bool {
    managed_session_run
        && matches!(state, Some(RunState::Awaiting))
        && ticket.is_none_or(|ticket| {
            matches!(
                ticket.reason(),
                AwaitReason::ToolPermission | AwaitReason::ExternalEvent
            )
        })
}

/// Records the `awaken.dispatch.drive.duration` histogram on drop, so the wall
/// time of `drive_claimed` is metered on every exit path — the happy return, an
/// early `?`, and each terminal-recovery arm — without threading a timer through
/// them. Borrows the runtime's metrics recorder for the lifetime of one drive.
struct DriveTimer<'a> {
    start: awaken_time::mono::Stopwatch,
    metrics: &'a dyn awaken_runtime_contract::metrics::MetricsRecorder,
}

impl<'a> DriveTimer<'a> {
    fn new(metrics: &'a dyn awaken_runtime_contract::metrics::MetricsRecorder) -> Self {
        Self {
            start: awaken_time::mono::Stopwatch::start(),
            metrics,
        }
    }
}

impl Drop for DriveTimer<'_> {
    fn drop(&mut self) {
        self.metrics.record_dispatch_drive(self.start.elapsed());
        self.metrics.record_dispatch_in_flight(-1);
    }
}

/// Decide whether a reclaimed lease will actually execute and preserve the
/// Run's current committed disposition in its reschedule receipt.
///
/// A crash after an Awaiting/Ended commit but before queue settlement is a
/// settlement-repair window, not automatically another execution attempt.
/// Scheduled waits and an Awaiting ticket with its exact delivered reply do
/// execute; an unmatched ticket is simply returned to Awaiting.
fn recovered_attempt_disposition(
    recovered: bool,
    prefix: &RunRecoverySnapshot,
    pending: &[PendingInput],
) -> Result<Option<RunDisposition>, Error> {
    let run_id = &prefix.claimed_run_id;
    let state = prefix
        .run_record(run_id)
        .map_err(|error| Error::Dispatch(crate::DispatchError::Rejected(error.to_string())))?
        .map(|record| &record.state);
    let ticket = prefix
        .answerable_ticket(run_id)
        .map_err(|error| Error::Dispatch(crate::DispatchError::Rejected(error.to_string())))?;
    if !recovered || matches!(state, Some(RunState::Ended(_))) {
        return Ok(None);
    }
    match (state, ticket) {
        (Some(RunState::Awaiting), Some(ticket)) => {
            let mut will_execute = ticket.reason() == AwaitReason::ScheduledAction;
            for input in pending {
                will_execute |= awaiting_input_admission(prefix, ticket, input)?
                    == PendingInputAdmission::Deliver;
            }
            Ok(will_execute.then(|| RunDisposition::awaiting(ticket.clone())))
        }
        (Some(RunState::Awaiting), None) => {
            Err(Error::Dispatch(crate::DispatchError::Rejected(format!(
                "recovered Awaiting Run {} has no committed resume ticket",
                run_id.0
            ))))
        }
        (Some(RunState::Running) | None, None) => Ok(Some(RunDisposition::running(run_id.clone()))),
        (Some(RunState::Running) | None, Some(_)) => {
            Err(Error::Dispatch(crate::DispatchError::Rejected(format!(
                "recovered non-Awaiting Run {} has a committed resume ticket",
                run_id.0
            ))))
        }
        (Some(RunState::Ended(_)), _) => unreachable!("terminal returned above"),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PendingInputAdmission {
    Deliver,
    ConsumedByCommittedTruth,
    /// This slice has no installed durable boundary consumer. Never reinterpret
    /// Operator as a resume or report it consumed; the original settle owns it.
    RetainUnsupportedOperator,
}

#[must_use]
const fn classify_pending_input_admission(
    committed_terminal: bool,
    committed_ticket_exists: bool,
    correlation_matches_ticket: bool,
    input_is_unbound: bool,
    exact_resume_applied: bool,
) -> PendingInputAdmission {
    if committed_terminal || exact_resume_applied {
        PendingInputAdmission::ConsumedByCommittedTruth
    } else if committed_ticket_exists {
        if correlation_matches_ticket {
            PendingInputAdmission::Deliver
        } else {
            PendingInputAdmission::ConsumedByCommittedTruth
        }
    } else if input_is_unbound {
        PendingInputAdmission::Deliver
    } else {
        PendingInputAdmission::ConsumedByCommittedTruth
    }
}

/// One committed-truth rule shared by fresh execution, awaiting resume and
/// recovery. Terminal or exact applied-operation truth makes a signal an
/// original settlement concern even if a later ticket reuses its correlation.
/// Unbound input is admitted only to a fresh Run. The applied bool is derived
/// only from the same complete prefix used to select the awaiting ticket.
fn pending_input_admission(
    committed_terminal: bool,
    ticket: Option<&awaken_agent_contract::agent::awaiting::ResumeTicket>,
    input: &PendingInput,
    exact_resume_applied: bool,
) -> PendingInputAdmission {
    let Ok(delivery) = input.delivery() else {
        return PendingInputAdmission::RetainUnsupportedOperator;
    };
    classify_pending_input_admission(
        committed_terminal,
        ticket.is_some(),
        ticket.is_some_and(|ticket| ticket.correlation_id == delivery.correlation_id),
        delivery.correlation_id.is_empty(),
        exact_resume_applied,
    )
}

fn awaiting_input_admission(
    prefix: &RunRecoverySnapshot,
    ticket: &awaken_agent_contract::agent::awaiting::ResumeTicket,
    input: &PendingInput,
) -> Result<PendingInputAdmission, Error> {
    let reject = |message: String| Error::Dispatch(crate::DispatchError::Rejected(message));
    if input.run_id != prefix.claimed_run_id
        || input.thread_id != prefix.thread_id
        || ticket.run_id != prefix.claimed_run_id
        || ticket.thread_id != prefix.thread_id
    {
        return Err(reject(
            "pending input differs from its installed claimed recovery prefix".into(),
        ));
    }
    let Ok(delivery) = input.delivery() else {
        return Ok(PendingInputAdmission::RetainUnsupportedOperator);
    };
    let applied = if delivery.correlation_id.is_empty() {
        false
    } else {
        prefix
            .applied_resume_operation(&input.run_id, &delivery.correlation_id, &input.message_id)
            .map_err(|error| reject(error.to_string()))?
            .is_some()
    };
    Ok(pending_input_admission(false, Some(ticket), input, applied))
}

/// Map a settled executor state to the dispatch outcome the worker commits.
///
/// `execute`/`resume` only ever return an awaiting or ended state; `Running` exists
/// as durable mid-flight truth, never as an executor result. A `Running` result
/// therefore signals a broken executor, and the worker fails loudly rather than
/// settle a live run to a terminal (`Done`) or awaiting outcome — committed truth,
/// not a bogus return, decides a run's fate (G1/G13).
fn settle_outcome(state: &RunState) -> Result<DispatchOutcome, Error> {
    match state {
        RunState::Awaiting => Ok(DispatchOutcome::Awaiting),
        RunState::Ended(_) => Ok(DispatchOutcome::Done),
        RunState::Running => Err(Error::Execution(
            awaken_runtime_contract::execution::Error::Execution(
                "executor returned a non-settled Running state".to_string(),
            ),
        )),
    }
}

/// Every topology supplies its required authority before any claim is driven.
enum ExecutionAuthority {
    Local {
        dispatch: Arc<dyn LocalWorkerDispatch>,
        checkpoint: Option<awaken_dispatch_erasure::CheckpointSource>,
    },
    Remote {
        checkpoints: Arc<dyn ClaimedCheckpointTransport>,
        credentials: Arc<dyn WorkerCredentialGrantTransport>,
    },
}
impl DispatchWorker<AnyDispatchStore> {
    /// Remote bindings load their required signed claim-scoped prefix. An
    /// erased Local binding remains terminal-only without a recovery source;
    /// identity labels alone cannot authorize physical execution.
    pub fn from_binding(
        runtime: Arc<Runtime>,
        binding: DispatchBinding,
        commit: Arc<dyn CommitCoordinator>,
        reader: Arc<dyn CommittedThreadView>,
        owner: impl Into<String>,
    ) -> Result<Self, Error> {
        let claimed_commit = match binding.placement() {
            DispatchTopology::Local(local) => WorkerCommit::Embedded(Arc::new(
                GuardedRunCommit::from_plain(commit.clone(), local.clone()),
            )),
            DispatchTopology::Coordinator { .. } => {
                return Err(Error::Dispatch(crate::DispatchError::Rejected(
                    "Coordinator Worker requires a committed recovery source".into(),
                )));
            }
            DispatchTopology::Remote { commit, .. } => WorkerCommit::Versioned(commit.clone()),
        };
        Ok(construct_bound_dispatch_worker(
            runtime,
            binding,
            commit,
            reader,
            owner,
            claimed_commit,
        ))
    }

    pub fn new_bound<C>(
        runtime: Arc<Runtime>,
        binding: DispatchBinding,
        commit: Arc<C>,
        owner: impl Into<String>,
    ) -> Self
    where
        C: OperationCoordinator
            + CommittedThreadView
            + awaken_dispatch_contract::ClaimedRunRecoverySource
            + Send
            + Sync
            + 'static,
    {
        let projection = Arc::new(crate::RecoveryProjection::new());
        let local = binding.local_owner().is_some();
        let claimed_commit: Arc<dyn ClaimedRunCommit> = match binding.placement() {
            DispatchTopology::Local(local) => {
                Arc::new(GuardedRunCommit::new(commit.clone(), local.clone()))
            }
            DispatchTopology::Coordinator { commit, .. } => {
                Arc::new(CoordinatorRunCommits(commit.clone()))
            }
            DispatchTopology::Remote { commit, .. } => commit.clone(),
        };
        let mut worker = construct_bound_dispatch_worker(
            runtime,
            binding,
            commit.clone(),
            projection.clone(),
            owner,
            WorkerCommit::Versioned(claimed_commit),
        );
        if local {
            worker.recovery_projection = Some(projection);
            worker.recovery_source = Some(WorkerRecoverySource::Bound(commit));
        }
        worker
    }
}

// Binding lowering holds no Worker state. Both typed compositions reach the
// same Worker constructor after their required authority is selected.
fn construct_bound_dispatch_worker(
    runtime: Arc<Runtime>,
    binding: DispatchBinding,
    commit: Arc<dyn CommitCoordinator>,
    reader: Arc<dyn CommittedThreadView>,
    owner: impl Into<String>,
    claimed_commit: WorkerCommit,
) -> DispatchWorker<AnyDispatchStore> {
    let ports = match binding.placement() {
        DispatchTopology::Local(local) | DispatchTopology::Coordinator { owner: local, .. } => {
            ExecutionAuthority::Local {
                dispatch: local.clone(),
                checkpoint: local.stream_checkpoint_source(),
            }
        }
        DispatchTopology::Remote {
            checkpoints,
            credentials,
            ..
        } => ExecutionAuthority::Remote {
            checkpoints: checkpoints.clone(),
            credentials: credentials.clone(),
        },
    };
    // Remote execution always loads one claim-scoped prefix before entry.
    // Caller-provided provisional readers cannot bypass that required load.
    let projection = matches!(ports, ExecutionAuthority::Remote { .. })
        .then(|| Arc::new(crate::RecoveryProjection::new()));
    let reader: Arc<dyn CommittedThreadView> = projection
        .as_ref()
        .map_or(reader, |projection| projection.clone());
    let mut worker = construct_dispatch_worker(
        runtime,
        binding.queue(),
        commit,
        reader,
        owner,
        ports,
        claimed_commit,
    );
    worker.recovery_projection = projection;
    worker.persistence = binding.runtime_authority();
    worker
}

fn construct_dispatch_worker<S: Dispatch + 'static>(
    runtime: Arc<Runtime>,
    store: Arc<S>,
    commit: Arc<dyn CommitCoordinator>,
    reader: Arc<dyn CommittedThreadView>,
    owner: impl Into<String>,
    ports: ExecutionAuthority,
    claimed_commit: WorkerCommit,
) -> DispatchWorker<S> {
    let attempt_executor: Arc<dyn RunAttemptExecutor> = runtime.clone();
    let mut exec = WorkerContext::new(commit.clone()).with_reader(reader.clone());
    if let ExecutionAuthority::Local {
        checkpoint: Some(source),
        ..
    } = &ports
    {
        // Install this Worker's raw selected source before inherited Context
        // erasure. with_context keeps this handle and discards a parent's
        // already-fenced one; each attempt wraps only its own claim below.
        exec = exec.with_stream_checkpoint(source.store());
    }
    DispatchWorker {
        runtime,
        attempt_executor: awaken_sync::LeafRwLock::new(attempt_executor),
        store,
        ports,
        exec,
        reader,
        claimed_commit,
        recovery_projection: None,
        recovery_source: None,
        recovery_history: None,
        persistence: None,
        terminal_scan: Default::default(),
        terminal_reads: Default::default(),
        settlement_observer: None,
        reservation_recovery: SessionRunReservationRecovery::default(),
        owner: owner.into(),
        execution_binding: None,
        lease_ms: DEFAULT_LEASE_MS,
        cancellation: None,
        local_credential_capabilities: Default::default(),
        worker_credential_resolver: None,
    }
}

impl ExecutionAuthority {
    async fn reservation_guard(
        &self,
        claim: &RunClaim,
        required: bool,
    ) -> Result<Option<awaken_dispatch_contract::ClaimAuthority>, Error> {
        if !required {
            return Ok(None);
        }
        match self {
            Self::Local { dispatch, .. } => Ok(dispatch
                .acquire_session_run_reservation_authority(claim)
                .await?),
            Self::Remote { .. } => Ok(None),
        }
    }
}

#[cfg(test)]
mod operator_retention_tests {
    use super::*;
    #[test]
    fn operator_is_neither_resume_nor_consumed_without_its_boundary_owner() {
        use awaken_agent_contract::agent::operator_input::{OperatorInput, OperatorInputPosition};
        // R1 queued Operator has no installed boundary consumer in this slice.
        // For every ticket/terminal/applied-resume boolean it stays explicit
        // RetainUnsupported, never a fabricated Delivery/ResumeApplied receipt.
        // Original Done settlement independently owns all same-Run deletion.
        let input = PendingInput {
            message_id: "operator".into(),
            run_id: RunId("r".into()),
            thread_id: ThreadId("t".into()),
            available_at_ms: None,
            payload: awaken_dispatch_contract::PendingInputPayload::Operator {
                position: OperatorInputPosition {
                    admitted_revision: 1,
                    event_ordinal: 0,
                },
                input: OperatorInput::Pause {},
            },
        };
        let ticket = awaken_agent_contract::agent::awaiting::ResumeTicket::new(
            "c",
            input.run_id.clone(),
            input.thread_id.clone(),
            "snapshot",
            "catalog",
            awaken_agent_contract::agent::awaiting::AwaitTarget::Pause(
                awaken_agent_contract::agent::awaiting::PauseReason::Manual,
            ),
        );
        for terminal in [false, true] {
            for applied in [false, true] {
                for ticket in [None, Some(&ticket)] {
                    assert_eq!(
                        pending_input_admission(terminal, ticket, &input, applied),
                        PendingInputAdmission::RetainUnsupportedOperator
                    );
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use awaken_dispatch_contract::DispatchClaims;
    use awaken_dispatch_contract::DispatchEnqueue;
    include!("worker/tests.rs");
}

#[cfg(test)]
mod exhaustive {
    use super::*;

    /// @exhaustive bool(2) x bool(2) x bool(2) x bool(2) x bool(2) = 32
    /// @obligation remote_worker.pending_signal_is_consumed_by_commit
    /// @obligation tool_result.terminal_run_rejects_late_result
    #[test]
    fn pending_signal_is_deliverable_only_without_consuming_commit() {
        // Terminal or exact applied-operation evidence dominates correlation
        // reuse. Without either, the original ticket/unbound admission law stays
        // unchanged. The exact-audit bool comes only from the same-prefix helper.
        for mask in 0_u8..32 {
            let terminal = mask & 1 != 0;
            let ticket = mask & 2 != 0;
            let correlation_matches = mask & 4 != 0;
            let unbound = mask & 8 != 0;
            let applied = mask & 16 != 0;
            assert_eq!(
                classify_pending_input_admission(
                    terminal,
                    ticket,
                    correlation_matches,
                    unbound,
                    applied
                ) == PendingInputAdmission::Deliver,
                !terminal && !applied && ((ticket && correlation_matches) || (!ticket && unbound))
            );
        }
    }

    /// @exhaustive bool(2) x bool(2) x bool(2) x bool(2) = 16
    /// @obligation remote_worker.execution_requires_claimed_snapshot
    #[test]
    fn claimed_snapshot_execution_requires_exact_identity() {
        // E1 exact Run+Thread+epoch AND an actually installed prefix; every
        // complementary row refuses physical execution. Bare terminal-only
        // readers cannot mint this proof by supplying the three identity names.
        for mask in 0_u8..16 {
            let run_matches = mask & 1 != 0;
            let thread_matches = mask & 2 != 0;
            let epoch_matches = mask & 4 != 0;
            let installed = mask & 8 != 0;
            assert_eq!(
                claimed_snapshot_execution_admission(
                    run_matches,
                    thread_matches,
                    epoch_matches,
                    installed
                ),
                run_matches && thread_matches && epoch_matches && installed
            );
        }
    }

    #[test]
    fn piggybacked_recovery_requires_exact_thread_and_run_table() {
        for thread_matches in [false, true] {
            for run_matches in [false, true] {
                assert_eq!(
                    piggybacked_recovery_matches_claim(thread_matches, run_matches),
                    thread_matches && run_matches
                );
            }
        }
    }
}

/// Pure identity guard for consuming a Coordinator-piggybacked recovery snapshot
/// without an extra `/v1/worker/recovery/snapshot` RPC.
#[must_use]
pub(crate) const fn piggybacked_recovery_matches_claim(
    thread_matches: bool,
    run_matches: bool,
) -> bool {
    thread_matches && run_matches
}

#[cfg(kani)]
mod piggyback_recovery_proofs {
    use super::*;

    /// @obligation remote_worker.execution_requires_claimed_snapshot
    #[kani::proof]
    fn piggybacked_recovery_requires_exact_thread_and_run_identity() {
        let snapshot_thread: u8 = kani::any();
        let claim_thread: u8 = kani::any();
        let snapshot_run: u8 = kani::any();
        let claim_run: u8 = kani::any();
        let thread_matches = snapshot_thread == claim_thread;
        let run_matches = snapshot_run == claim_run;
        let admitted = piggybacked_recovery_matches_claim(
            snapshot_thread == claim_thread,
            snapshot_run == claim_run,
        );
        assert_eq!(admitted, thread_matches && run_matches);
        if !thread_matches || !run_matches {
            assert!(!admitted);
        }
    }
}
