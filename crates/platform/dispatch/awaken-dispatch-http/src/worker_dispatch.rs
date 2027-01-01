// @formal entrypoint remote_worker.execution_requires_claimed_snapshot
// @formal entrypoint remote_worker.single_live_claim_owner
// @formal entrypoint session_event_batch.processed_requires_commit_observation_activity_and_dispatch_settlement
// @formal entrypoint session_execution.initial_event_path_reaches_idle_only_after_full_settlement
// @formal entrypoint session_run.stale_work_epoch_cannot_observe_authoritative_thread_commit
// @formal entrypoint session_work.release_requires_exact_owner_and_epoch
// @formal entrypoint worker.incarnation_generation_fences_stale_processes
//! Authenticated worker-facing dispatch transport.
//!
//! Wire callers submit only business data. Worker ownership, time, and lease
//! duration are derived from trusted server-side SPIs before the neutral
//! `DispatchQueue` is called.

use awaken_session_execution_contract::{ApplicationError, ApplicationErrorKind};
use std::sync::Arc;

use axum::extract::{Extension, State};
use axum::http::StatusCode;
use axum::{Json, Router, routing::post};
use serde::Deserialize;
use serde_json::{Value, json};
use tracing::Instrument;

use awaken_agent_contract::agent::run::{Id as RunId, RunState};
use awaken_agent_contract::observation::Observed;
use awaken_agent_contract::stream::checkpoint::{StreamCheckpointError, StreamCheckpointStore};
use awaken_agent_contract::stream::sink::Sink as StreamSink;
use awaken_dispatch::{
    AttemptExecutionRequest as AttemptExecutionReq, BindSandboxRequest as BindSandboxReq,
    CheckpointRequest as CheckpointReq, ClaimNewRunRequest as ClaimNewRunReq,
    ClaimRunRequest as ClaimRunReq, ClaimWorkerRequest as ClaimWorkerReq, CompletionSink,
    CredentialRealizationRequest as CredentialRealizationReq,
    DeliverAndClaimRequest as DeliverAndClaimReq, DispatchSettlementObserver,
    EnqueueRequest as EnqueueReq, HeartbeatWorkerRequest as HeartbeatWorkerReq, PlacementPolicy,
    RecoveryRequest as RecoveryReq, RegisterWorkerRequest as RegisterWorkerReq,
    RenewRequest as RenewReq, RunClaim,
    SessionRunReservationResolutionRequest as ReservationResolutionReq, SettleRequest as SettleReq,
    WorkerDirectory, WorkerIdentity, WorkerIdentityRequest as WorkerIdentityReq, WorkerSnapshot,
};

use awaken_time::{WallClock, WallClockExt};
use awaken_worker_transport_security::{
    VerifiedWorkerContext, WorkerLeasePolicy, WorkerRequestAuthenticator,
    authenticate_worker_request, verify_current_worker_identity, verify_worker_identity,
};

mod claimed_preparation;
mod credential_grant;
mod live_stream;
pub(crate) use claimed_preparation::require_current_claim;
pub use claimed_preparation::require_worker_claimed_preparation;
pub use credential_grant::WorkerCredentialGrantIssuers;
mod registry_endpoints;
use registry_endpoints::{
    deregister_worker, drain_worker, heartbeat_worker, quiesce_worker, register_worker,
};

mod execution_capacity;
pub use execution_capacity::{DEFAULT_CAPACITY_DEFER_MS, ExecutionCapacityGate};
mod preparation_work;
mod ready_shards;
mod run_dispatch_endpoints;
mod session_coordination;
mod session_realization;
mod session_requests;
mod task_attention;
pub use task_attention::worker_task_control_router;
mod terminal_repository_publication;

/// Private Worker transport DTO. The retry hint is deliberately absent from
/// the public ingress and Anthropic Managed API contracts.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RelinquishReq {
    claim: RunClaim,
    #[serde(default)]
    retry_after_ms: Option<u64>,
    /// The claim ended a failed attempt: spend one attempt of this
    /// Coordinator's retry budget. Absent from older Workers, which keep the
    /// budget-free deferral.
    #[serde(default)]
    attempt_failed: bool,
    #[serde(default)]
    identity: Option<WorkerIdentity>,
}

use preparation_work::session_preparation_finish;
use run_dispatch_endpoints::{
    begin_attempt, claim, claim_new_run, claim_retry_exhausted, claim_run, close_attempt,
    deliver_and_claim, enqueue, finish_attempt, handoff_attempt, record_credential_realization,
    relinquish, renew, resolve_session_run_reservation,
};
use session_coordination::{
    session_agent_send, session_agent_settle, session_agents_list, session_model_request_admit,
    session_run_activity_admit,
};
use session_realization::{
    acknowledge_session_realization, activate_session_realization,
    authorize_session_environment_effect, authorize_session_terminal_cleanup_disposal,
    authorize_session_terminal_cleanup_preparation, fail_session_realization,
    persist_session_environment_receipt, record_session_terminal_cleanup_disposal,
    record_session_terminal_cleanup_preparation, renew_session_realization,
    retire_session_realization, session_cleanup_claim_next, session_cleanup_poll,
    session_preparation_claim_next, session_resume,
};
use terminal_repository_publication::{
    session_repository_publication_complete, session_repository_publication_poll,
    session_repository_publication_reject,
};

/// Read-only, authenticated projection of current Environment warm demand.
/// Desired state remains in `EnvironmentWarmupSource`; this adapter owns no
/// queue, cache, or receipt store. `clock` judges the Worker's registered
/// incarnation and is the Coordinator's one clock (production and tests alike
/// inject it; there is no defaulted variant).
pub fn worker_environment_warmup_router(
    source: Arc<dyn awaken_session_configuration_contract::EnvironmentWarmupSource>,
    directory: Arc<dyn WorkerDirectory>,
    authenticator: Arc<dyn WorkerRequestAuthenticator>,
    clock: Arc<dyn WallClock>,
) -> Router {
    #[derive(Clone)]
    struct WarmupState {
        source: Arc<dyn awaken_session_configuration_contract::EnvironmentWarmupSource>,
        directory: Arc<dyn WorkerDirectory>,
        authenticator: Arc<dyn WorkerRequestAuthenticator>,
        clock: Arc<dyn WallClock>,
    }

    async fn current(
        State(state): State<WarmupState>,
        Extension(worker): Extension<VerifiedWorkerContext>,
        Json(request): Json<WorkerIdentityReq>,
    ) -> (StatusCode, Json<Value>) {
        let result = async {
            verify_current_worker_identity(
                state.directory.as_ref(),
                &worker,
                &request.identity,
                state.clock.now_ms(),
                false,
            )
            .await
            .map_err(worker_identity_failure)?;
            let warmups = state
                .source
                .current_environment_warmups()
                .await
                .map_err(ApplicationError::unavailable)?;
            Ok(json!({ "warmups": warmups }))
        }
        .await;
        respond(result)
    }

    let state = WarmupState {
        source,
        directory,
        authenticator,
        clock,
    };
    Router::new()
        .route("/v1/worker/environment/warmups", post(current))
        .route_layer(axum::middleware::from_fn_with_state(
            state.authenticator.clone(),
            authenticate_worker_request,
        ))
        .with_state(state)
}

/// Authenticated read of the original Session sources a draining Worker
/// observes and reports retained. `source` is the Coordinator's Worker
/// occupancy read; this adapter verifies the exact current incarnation and
/// owns no report, cache or decision.
pub fn worker_source_retention_router(
    source: Arc<dyn awaken_session_execution_contract::WorkerSourceRetentionSubjects>,
    directory: Arc<dyn WorkerDirectory>,
    authenticator: Arc<dyn WorkerRequestAuthenticator>,
    clock: Arc<dyn WallClock>,
) -> Router {
    #[derive(Clone)]
    struct RetentionState {
        source: Arc<dyn awaken_session_execution_contract::WorkerSourceRetentionSubjects>,
        directory: Arc<dyn WorkerDirectory>,
        authenticator: Arc<dyn WorkerRequestAuthenticator>,
        clock: Arc<dyn WallClock>,
    }

    async fn subjects(
        State(state): State<RetentionState>,
        Extension(worker): Extension<VerifiedWorkerContext>,
        Json(request): Json<WorkerIdentityReq>,
    ) -> (StatusCode, Json<Value>) {
        let result = async {
            verify_current_worker_identity(
                state.directory.as_ref(),
                &worker,
                &request.identity,
                state.clock.now_ms(),
                false,
            )
            .await
            .map_err(worker_identity_failure)?;
            let subjects = state
                .source
                .source_retention_subjects(&request.identity)
                .await
                .map_err(|error| match error.kind {
                    awaken_runtime_contract::runs::RunErrorKind::BadRequest => {
                        ApplicationError::invalid(error.to_string())
                    }
                    _ => ApplicationError::unavailable(error.to_string()),
                })?;
            Ok(json!({ "subjects": subjects }))
        }
        .await;
        respond(result)
    }

    let state = RetentionState {
        source,
        directory,
        authenticator,
        clock,
    };
    Router::new()
        .route(
            awaken_session_execution_contract::WORKER_SOURCE_RETENTION_SUBJECTS_PATH,
            post(subjects),
        )
        .route_layer(axum::middleware::from_fn_with_state(
            state.authenticator.clone(),
            authenticate_worker_request,
        ))
        .with_state(state)
}

type DirectoryListResult = Result<Arc<Vec<WorkerSnapshot>>, String>;

#[derive(Default)]
struct DirectoryListFlightState {
    next_generation: u64,
    in_flight: Option<(
        u64,
        tokio::sync::watch::Receiver<Option<DirectoryListResult>>,
    )>,
}

/// Cancel-safe single-flight coalescer for `directory.list()` so bursts of
/// concurrent Worker `claim` calls share one database read with zero staleness.
#[derive(Default)]
struct DirectoryListFlight {
    state: awaken_sync::LeafLock<DirectoryListFlightState>,
}

struct DirectoryFlightGuard<'a> {
    flight: &'a DirectoryListFlight,
    generation: u64,
}

impl Drop for DirectoryFlightGuard<'_> {
    fn drop(&mut self) {
        let mut state = self.flight.state.lock();
        if state
            .in_flight
            .as_ref()
            .is_some_and(|(current_gen, _)| *current_gen == self.generation)
        {
            state.in_flight = None;
        }
    }
}

impl DirectoryListFlight {
    async fn run<F, Fut>(&self, fetch: F) -> Result<Vec<WorkerSnapshot>, String>
    where
        F: Fn() -> Fut,
        Fut: std::future::Future<Output = DirectoryListResult>,
    {
        enum ListRole {
            Leader(u64, tokio::sync::watch::Sender<Option<DirectoryListResult>>),
            Follower(tokio::sync::watch::Receiver<Option<DirectoryListResult>>),
        }

        loop {
            let role = {
                let mut state = self.state.lock();
                if let Some((_, rx)) = state.in_flight.as_ref() {
                    ListRole::Follower(rx.clone())
                } else {
                    state.next_generation = state.next_generation.wrapping_add(1);
                    let generation = state.next_generation;
                    let (tx, rx) = tokio::sync::watch::channel(None);
                    state.in_flight = Some((generation, rx));
                    ListRole::Leader(generation, tx)
                }
            };
            match role {
                ListRole::Leader(generation, tx) => {
                    let _cleanup = DirectoryFlightGuard {
                        flight: self,
                        generation,
                    };
                    let outcome = fetch().await;
                    {
                        let mut state = self.state.lock();
                        if state
                            .in_flight
                            .as_ref()
                            .is_some_and(|(current_gen, _)| *current_gen == generation)
                        {
                            state.in_flight = None;
                        }
                    }
                    let _ = tx.send(Some(outcome.clone()));
                    return outcome.map(|arc| (*arc).clone());
                }
                ListRole::Follower(mut rx) => match rx.wait_for(|value| value.is_some()).await {
                    Ok(guard) => {
                        if let Some(result) = guard.as_ref() {
                            return result.clone().map(|arc| (*arc).clone());
                        }
                    }
                    Err(_) => {
                        // Leader cancelled before delivering; retry as a fresh caller.
                        continue;
                    }
                },
            }
        }
    }
}

/// Explicit application service mounted by the worker HTTP adapter.
///
/// Every collaborator the Coordinator composition always supplies is a required
/// field; [`WorkerDispatchService::new`] is the only constructor. The
/// provider-dependent collaborators (`Option`s and the grant issuers) fail
/// closed when absent (see [`RegisteredDispatchDependencies`]).
pub struct WorkerDispatchService {
    ready_shards: Arc<ready_shards::ReadyShards>,
    directory_list_flight: Arc<DirectoryListFlight>,
    claim_persistence: crate::WorkerClaimPersistence,
    dispatch: Arc<dyn WorkerDispatchAuthority>,
    authenticator: Arc<dyn WorkerRequestAuthenticator>,
    clock: Arc<dyn WallClock>,
    lease_policy: Arc<dyn WorkerLeasePolicy>,
    directory: Arc<dyn WorkerDirectory>,
    placement_policy: Arc<dyn PlacementPolicy>,
    registry_ttl_ms: u64,
    checkpoint: Arc<dyn StreamCheckpointStore>,
    recovery: Arc<dyn awaken_dispatch_contract::ClaimedRunRecoverySource>,
    completion: Arc<dyn CompletionSink>,
    terminal_observer: Arc<dyn DispatchSettlementObserver>,
    stream_sink: Arc<dyn StreamSink>,
    session_control: Arc<dyn awaken_session_execution_contract::SessionRealizationControl>,
    session_preparation_control:
        Arc<dyn awaken_session_execution_contract::SessionPreparationControl>,
    session_preparation_work_release:
        Arc<dyn awaken_session_execution_contract::SessionPreparationWorkRelease>,
    terminal_cleanup_control:
        Arc<dyn awaken_session_execution_contract::SessionTerminalCleanupControl>,
    session_environment_bindings:
        Arc<dyn awaken_session_execution_contract::SessionEnvironmentBindingSink>,
    session_coordination:
        Arc<dyn awaken_session_execution_contract::RetainedSessionAgentCoordination>,
    conditional_realization_renewal:
        Option<Arc<dyn awaken_session_execution_contract::ConditionalSessionRealizationRenewal>>,
    session_work: Arc<dyn awaken_session_application_contract::SessionWorkerLeaseAuthority>,
    worker_work_release: Arc<dyn awaken_dispatch::ConditionalSessionWorkRelease>,
    persistence: Arc<dyn awaken_session_application_contract::SessionPersistenceSource>,
    credential_grants: WorkerCredentialGrantIssuers,
    mcp_credential_grants: Arc<dyn awaken_session_execution_contract::SessionMcpCredentialGrants>,
    /// Brokered grants this Coordinator issued, by grant id, until they expire
    /// or close: renew and close are admitted only to their issuing claim.
    brokered_grants: awaken_sync::LeafLock<
        std::collections::BTreeMap<String, credential_grant::IssuedBrokeredGrant>,
    >,
    max_attempts: u64,
    execution_bindings: Option<Arc<dyn awaken_dispatch::WorkerExecutionBindingSource>>,
    execution_stops: Option<Arc<dyn awaken_dispatch::WorkerExecutionStopSource>>,
    permission_evaluator: Option<Arc<dyn awaken_dispatch_contract::WorkerPermissionEvaluator>>,
    execution_capacity: Option<ExecutionCapacityGate>,
}

impl WorkerDispatchService {
    /// The one construction path, shared by the Coordinator composition root
    /// ([`registered_dispatch_router`]) and the test fixture.
    #[must_use]
    pub fn new(dependencies: RegisteredDispatchDependencies) -> Self {
        let RegisteredDispatchDependencies {
            wake,
            claim_persistence,
            execution_bindings,
            execution_stops,
            dispatch,
            checkpoint,
            directory,
            policy,
            realizations,
            terminal_cleanup,
            session_preparation,
            session_preparation_work_release,
            session_environment_bindings,
            coordination,
            session_work,
            worker_work_release,
            persistence,
            authenticator,
            recovery,
            completion,
            terminal_observer,
            stream_sink,
            credential_grants,
            mcp_credential_grants,
            clock,
            lease_policy,
            registry_ttl_ms,
            max_attempts,
        } = dependencies;
        Self {
            ready_shards: ready_shards::ReadyShards::new(wake),
            directory_list_flight: Arc::new(DirectoryListFlight::default()),
            claim_persistence,
            dispatch,
            authenticator,
            clock,
            lease_policy,
            directory,
            placement_policy: policy,
            registry_ttl_ms: registry_ttl_ms.max(1),
            checkpoint,
            recovery,
            completion,
            terminal_observer,
            stream_sink,
            session_control: realizations,
            session_preparation_control: session_preparation,
            session_preparation_work_release,
            terminal_cleanup_control: terminal_cleanup,
            session_environment_bindings,
            session_coordination: coordination,
            conditional_realization_renewal: None,
            session_work,
            worker_work_release,
            persistence,
            credential_grants,
            mcp_credential_grants,
            brokered_grants: awaken_sync::LeafLock::new(std::collections::BTreeMap::new()),
            max_attempts: max_attempts.max(1),
            execution_bindings,
            execution_stops,
            permission_evaluator: None,
            execution_capacity: None,
        }
    }

    /// Install the optional remote Worker permission evaluation authority
    /// serving `POST /v1/worker/permission/evaluate` without exposing Control
    /// credentials or stores to Worker nodes.
    #[must_use]
    pub fn with_permission_evaluator(
        mut self,
        evaluator: Arc<dyn awaken_dispatch_contract::WorkerPermissionEvaluator>,
    ) -> Self {
        self.permission_evaluator = Some(evaluator);
        self
    }

    /// Attach a workspace execution capacity gate enforcing concurrency quotas
    /// and fairness-key caps on Worker claim, renew, relinquish, and settle.
    #[must_use]
    pub fn with_execution_capacity(mut self, gate: ExecutionCapacityGate) -> Self {
        self.execution_capacity = Some(gate);
        self
    }

    /// Bind the condition-consuming realization renewal selected at startup.
    /// Model admission consumes the condition through the retained
    /// coordination's claimed entry, on the same selected source.
    #[must_use]
    pub fn with_session_publication(
        mut self,
        renewal: Arc<dyn awaken_session_execution_contract::ConditionalSessionRealizationRenewal>,
    ) -> Self {
        self.conditional_realization_renewal = Some(renewal);
        self
    }

    async fn list_worker_snapshots(&self) -> Result<Vec<WorkerSnapshot>, String> {
        self.directory_list_flight
            .run(|| async {
                self.directory
                    .list()
                    .await
                    .map(|records| {
                        Arc::new(
                            records
                                .into_iter()
                                .map(|record| record.snapshot)
                                .collect::<Vec<_>>(),
                        )
                    })
                    .map_err(|error| error.to_string())
            })
            .await
    }
}

/// HTTP projection of the security owner's already-classified failure. The
/// verifier alone decides identity/currentness; no transport repeats its read.
pub(crate) fn worker_identity_failure(
    error: awaken_worker_transport_security::WorkerAuthError,
) -> ApplicationError {
    use awaken_worker_transport_security::WorkerAuthError;
    match error {
        WorkerAuthError::Unavailable(detail) => ApplicationError::unavailable(detail),
        WorkerAuthError::Invalid(detail) => ApplicationError::invalid(detail),
        WorkerAuthError::Missing => ApplicationError::invalid("worker authentication is missing"),
    }
}

/// Claim authority is always derived from the current registered incarnation:
/// there is no directory-less mode that grants `owner = worker_id`.
#[derive(Clone)]
struct ClaimAuthority {
    owner: String,
    lease_ms: u64,
    now_ms: u64,
    snapshot: WorkerSnapshot,
}

async fn claim_authority(
    service: &WorkerDispatchService,
    worker: &VerifiedWorkerContext,
    identity: Option<&WorkerIdentity>,
    require_ready: bool,
) -> Result<ClaimAuthority, ApplicationError> {
    let now_ms = service.clock.now_ms();
    let lease_ms = service.lease_policy.lease_ms(worker);
    let identity = identity.ok_or_else(|| {
        ApplicationError::invalid("registered worker identity is required for dispatch authority")
    })?;
    let snapshot = verify_current_worker_identity(
        service.directory.as_ref(),
        worker,
        identity,
        now_ms,
        require_ready,
    )
    .await
    .map_err(worker_identity_failure)?;
    if !snapshot.manifest.supports_current_runtime_protocol() {
        return Err(ApplicationError::invalid(
            "Worker manifest does not explicitly support the current runtime protocol",
        ));
    }
    Ok(ClaimAuthority {
        owner: identity.lease_owner(),
        lease_ms,
        now_ms,
        snapshot,
    })
}

/// Authenticate only the Worker identity, live Registry lease, issued lease
/// ownership coordinates (without reading `expires_at_unix_ms`), and Session
/// Work. Wall-clock liveness and monotonic same-generation renewal belong
/// exclusively to the repository-backed Session Root (`verify_lease` /
/// `realization_lease_authorizes`); taking `RealizationOwnershipClaim` makes it
/// a compile error for this HTTP boundary to invent a second expiry rule.
async fn verify_session_realization_authority(
    service: &WorkerDispatchService,
    worker: &VerifiedWorkerContext,
    identity: &WorkerIdentity,
    session_id: &str,
    claim: Option<awaken_session_configuration_contract::resource::RealizationOwnershipClaim<'_>>,
) -> Result<(), RealizationHttpError> {
    verify_worker_identity(worker, identity)
        .map_err(ApplicationError::invalid)
        .map_err(RealizationHttpError::from)?;
    let _authority = claim_authority(service, worker, Some(identity), false).await?;
    if !claim
        .is_some_and(|claim| claim.matches_worker(&identity.worker_id, &identity.lease_owner()))
    {
        return Err(RealizationHttpError::from(ApplicationError::invalid(
            "Session realization lease is not owned by the authenticated Worker incarnation",
        )));
    }
    session_realization::acquire_session_work_owner(
        service,
        session_id,
        &identity.lease_owner(),
        awaken_session_application_contract::SessionWorkAcquisition::RealizationRenewal,
    )
    .await?;
    Ok(())
}

/// Progress one exact blocked claim through the canonical independent-stop
/// application service. Physical admission, resolution backoff and terminal
/// recovery share this helper instead of growing separate stop protocols.
async fn observe_expired_predecessor(
    service: &WorkerDispatchService,
    successor: &RunClaim,
    request_budget_ms: u64,
) -> Result<Option<awaken_dispatch::WorkerProcessStopStatus>, ApplicationError> {
    // Absent only where no provider observes Worker processes; a blocked
    // successor then stays blocked (no stop is ever inferred).
    let Some(source) = &service.execution_stops else {
        return Ok(None);
    };
    let recovery = awaken_dispatch::PhysicalAttemptRecoveryRead::new(service.recovery.as_ref());
    tokio::time::timeout(
        std::time::Duration::from_millis(request_budget_ms.max(1)),
        awaken_dispatch::stop_expired_predecessor(
            service.dispatch.as_ref(),
            service.directory.as_ref(),
            source.as_ref(),
            Some(&recovery),
            successor,
            service.clock.now_ms(),
        ),
    )
    .await
    .map_err(|_| ApplicationError::unavailable("predecessor stop observation timed out"))?
}

/// Everything [`WorkerDispatchService::new`] consumes. Every collaborator is
/// required except the three whose provider exists only in some deployments.
pub struct RegisteredDispatchDependencies {
    pub wake: Option<Arc<dyn awaken_dispatch_contract::WakeSignal>>,
    pub claim_persistence: crate::WorkerClaimPersistence,
    /// Present only where a provider (systemd user units, Kubernetes Pods)
    /// observes Worker processes. Without it the unbound transport (the
    /// header-authenticated co-located Worker) freezes no physical binding;
    /// attempts are still admitted only to the current registered incarnation,
    /// under its Registry exclusion, exactly as bound attempts are.
    pub execution_bindings: Option<Arc<dyn awaken_dispatch::WorkerExecutionBindingSource>>,
    /// Present with the same providers. Without it no predecessor stop is ever
    /// observed, so a blocked successor stays blocked and closed-idle evidence
    /// is retained rather than released.
    pub execution_stops: Option<Arc<dyn awaken_dispatch::WorkerExecutionStopSource>>,
    pub dispatch: Arc<dyn WorkerDispatchAuthority>,
    pub checkpoint: Arc<dyn StreamCheckpointStore>,
    pub directory: Arc<dyn WorkerDirectory>,
    pub policy: Arc<dyn PlacementPolicy>,
    pub realizations: Arc<dyn awaken_session_execution_contract::SessionRealizationControl>,
    pub terminal_cleanup: Arc<dyn awaken_session_execution_contract::SessionTerminalCleanupControl>,
    pub session_preparation: Arc<dyn awaken_session_execution_contract::SessionPreparationControl>,
    /// The Session Work owner's decision whether a finished Run-free
    /// preparation hands back the Work its claim took.
    pub session_preparation_work_release:
        Arc<dyn awaken_session_execution_contract::SessionPreparationWorkRelease>,
    pub session_environment_bindings:
        Arc<dyn awaken_session_execution_contract::SessionEnvironmentBindingSink>,
    pub coordination: Arc<dyn awaken_session_execution_contract::RetainedSessionAgentCoordination>,
    pub session_work: Arc<dyn awaken_session_application_contract::SessionWorkerLeaseAuthority>,
    pub worker_work_release: Arc<dyn awaken_dispatch::ConditionalSessionWorkRelease>,
    pub persistence: Arc<dyn awaken_session_application_contract::SessionPersistenceSource>,
    pub authenticator: Arc<dyn WorkerRequestAuthenticator>,
    pub recovery: Arc<dyn awaken_dispatch_contract::ClaimedRunRecoverySource>,
    pub completion: Arc<dyn CompletionSink>,
    pub terminal_observer: Arc<dyn DispatchSettlementObserver>,
    pub stream_sink: Arc<dyn StreamSink>,
    /// The issuers of the one Worker credential grant endpoint. Without a
    /// Provider issuer a claim carries only its frozen envelope: an expired
    /// envelope and every re-delivery are refused as unavailable; without a
    /// brokered or MCP issuer those grant kinds are refused the same way.
    pub credential_grants: WorkerCredentialGrantIssuers,
    /// The Session read that admits an MCP bearer grant: whether a Session
    /// MCP generation lease currently pins that bearer for a Worker holder.
    pub mcp_credential_grants:
        Arc<dyn awaken_session_execution_contract::SessionMcpCredentialGrants>,
    /// The Coordinator's one wall clock: claim leases, registry freshness and
    /// Worker assertions are judged on the timeline every other owner uses.
    pub clock: Arc<dyn WallClock>,
    /// Claim lease duration granted to an authenticated Worker.
    pub lease_policy: Arc<dyn WorkerLeasePolicy>,
    /// Registry lease granted by registration and heartbeat.
    pub registry_ttl_ms: u64,
    /// The control-side crash-retry budget used by the dedicated terminal
    /// claim. The control plane, not the remote worker, owns this policy.
    pub max_attempts: u64,
}

/// Registry lease the Coordinator grants a Worker per registration/heartbeat.
pub const WORKER_REGISTRY_TTL_MS: u64 = 30_000;
/// Crash-retry budget the Coordinator applies before the terminal claim.
/// Matches `DEFAULT_REALIZATION_RETRY_BUDGET` (8) so transient materialization
/// backoff (15s..600s, 25m45s total across 7 waits) survives cluster autoscaling
/// without exhausting prematurely.
pub const WORKER_DISPATCH_MAX_ATTEMPTS: u64 = 8;

pub fn registered_dispatch_router(dependencies: RegisteredDispatchDependencies) -> Router {
    dispatch_transport_router_with_service(Arc::new(WorkerDispatchService::new(dependencies)))
}

/// Compose the complete registered-Worker transport from already-configured
/// application services.
///
/// Embedding Coordinator processes use this entry after selecting their authoritative
/// dispatch, commit, directory, authentication, recovery, and checkpoint SPIs.
/// Keeping the merge here prevents a product composition root from mounting
/// claims without the matching claim-fenced commit surface.
pub fn registered_worker_transport_router_with_services(
    dispatch_router: Router,
    resource_router: Router,
    commit_service: Arc<crate::ClaimedCommitHttpService>,
) -> Router {
    dispatch_router
        .merge(resource_router)
        .merge(crate::claimed_commit_router(commit_service))
}

pub fn dispatch_transport_router_with_service(service: Arc<WorkerDispatchService>) -> Router {
    Router::new()
        .route("/v1/worker/dispatch/enqueue", post(enqueue))
        .route("/v1/worker/dispatch/claim_new_run", post(claim_new_run))
        .route(
            "/v1/worker/dispatch/deliver_and_claim",
            post(deliver_and_claim),
        )
        .route("/v1/worker/dispatch/claim", post(claim))
        .route(
            "/v1/worker/dispatch/claim_for_request",
            post(run_dispatch_endpoints::claim_for_request),
        )
        .route(
            "/v1/worker/dispatch/claim_retry_exhausted",
            post(claim_retry_exhausted),
        )
        .route("/v1/worker/dispatch/claim_run", post(claim_run))
        .route("/v1/worker/dispatch/renew", post(renew))
        .route("/v1/worker/dispatch/attempt/begin", post(begin_attempt))
        .route("/v1/worker/dispatch/attempt/handoff", post(handoff_attempt))
        .route("/v1/worker/dispatch/attempt/finish", post(finish_attempt))
        .route("/v1/worker/dispatch/attempt/close", post(close_attempt))
        .route("/v1/worker/dispatch/relinquish", post(relinquish))
        .route(
            "/v1/worker/dispatch/reservation/resolve",
            post(resolve_session_run_reservation),
        )
        .route("/v1/worker/dispatch/bind_sandbox", post(bind_sandbox))
        .route(
            "/v1/worker/dispatch/claim_is_current",
            post(claim_is_current),
        )
        .route(
            "/v1/worker/dispatch/credential_realization",
            post(record_credential_realization),
        )
        .route(
            "/v1/worker/dispatch/credential_grant",
            post(credential_grant::credential_grant),
        )
        .route(
            awaken_dispatch_contract::WORKER_PERMISSION_EVALUATE_PATH,
            post(evaluate_worker_permission),
        )
        .route("/v1/worker/dispatch/settle", post(settle))
        .route(
            "/v1/worker/dispatch/stream",
            post(live_stream::stream_event),
        )
        .route(
            awaken_dispatch_contract::STREAM_PREVIEW_BATCH_PATH,
            post(live_stream::stream_preview_batch).layer(axum::extract::DefaultBodyLimit::max(
                awaken_dispatch_contract::MAX_STREAM_PREVIEW_BODY_BYTES,
            )),
        )
        .route(
            awaken_dispatch_contract::PROGRESS_BATCH_PATH,
            post(live_stream::append_progress_batch).layer(axum::extract::DefaultBodyLimit::max(
                awaken_dispatch_contract::PROGRESS_BATCH_BYTES + 16 * 1024,
            )),
        )
        .route("/v1/worker/register", post(register_worker))
        .route("/v1/worker/heartbeat", post(heartbeat_worker))
        .route("/v1/worker/drain", post(drain_worker))
        .route("/v1/worker/quiesced", post(quiesce_worker))
        .route("/v1/worker/deregister", post(deregister_worker))
        .route("/v1/worker/checkpoint/get", post(get_checkpoint))
        .route("/v1/worker/checkpoint/put", post(put_checkpoint))
        .route("/v1/worker/checkpoint/delete", post(delete_checkpoint))
        .route("/v1/worker/recovery/snapshot", post(recovery_snapshot))
        .route("/v1/worker/session/resume", post(session_resume))
        .route(
            "/v1/worker/session/preparation/claim-next",
            post(session_preparation_claim_next),
        )
        .route(
            "/v1/worker/session/preparation/finish",
            post(session_preparation_finish),
        )
        .route(
            "/v1/worker/session/environment/authorize",
            post(authorize_session_environment_effect),
        )
        .route(
            "/v1/worker/session/environment/persist",
            post(persist_session_environment_receipt),
        )
        .route(
            "/v1/worker/session/cleanup/claim-next",
            post(session_cleanup_claim_next),
        )
        .route(
            "/v1/worker/session/cleanup/poll",
            post(session_cleanup_poll),
        )
        .route(
            "/v1/worker/session/cleanup/preparation/authorize",
            post(authorize_session_terminal_cleanup_preparation),
        )
        .route(
            "/v1/worker/session/cleanup/preparation/record",
            post(record_session_terminal_cleanup_preparation),
        )
        .route(
            "/v1/worker/session/cleanup/disposal/authorize",
            post(authorize_session_terminal_cleanup_disposal),
        )
        .route(
            "/v1/worker/session/cleanup/disposal/record",
            post(record_session_terminal_cleanup_disposal),
        )
        .route(
            "/v1/worker/session/cleanup/repository-publication/poll",
            post(session_repository_publication_poll),
        )
        .route(
            "/v1/worker/session/cleanup/repository-publication/complete",
            post(session_repository_publication_complete),
        )
        .route(
            "/v1/worker/session/cleanup/repository-publication/reject",
            post(session_repository_publication_reject),
        )
        .route("/v1/worker/session/agents/list", post(session_agents_list))
        .route(
            "/v1/worker/session/model-request/admit",
            post(session_model_request_admit),
        )
        .route(
            "/v1/worker/session/run-activity/admit",
            post(session_run_activity_admit),
        )
        .route("/v1/worker/session/agents/send", post(session_agent_send))
        .route(
            "/v1/worker/session/agents/settle",
            post(session_agent_settle),
        )
        .route(
            "/v1/worker/session/realization/renew",
            post(renew_session_realization),
        )
        .route(
            "/v1/worker/session/realization/retire",
            post(retire_session_realization),
        )
        .route(
            "/v1/worker/session/realization/activate",
            post(activate_session_realization),
        )
        .route(
            "/v1/worker/session/realization/acknowledge",
            post(acknowledge_session_realization),
        )
        .route(
            "/v1/worker/session/realization/fail",
            post(fail_session_realization),
        )
        .route_layer(axum::middleware::from_fn_with_state(
            service.authenticator.clone(),
            authenticate_worker_request,
        ))
        .with_state(service)
}

async fn evaluate_worker_permission(
    State(service): State<Arc<WorkerDispatchService>>,
    Extension(_worker): Extension<VerifiedWorkerContext>,
    Json(request): Json<awaken_dispatch_contract::WorkerPermissionEvalRequest>,
) -> (StatusCode, Json<Value>) {
    let Some(evaluator) = &service.permission_evaluator else {
        return (
            StatusCode::OK,
            Json(
                serde_json::to_value(awaken_dispatch_contract::WorkerPermissionEvalResponse {
                    decision: None,
                    process_bound: true,
                    remote_required: false,
                })
                .unwrap_or_else(|_| json!({ "process_bound": true, "remote_required": false })),
            ),
        );
    };
    match evaluator.evaluate(request).await {
        Ok(response) => (
            StatusCode::OK,
            Json(serde_json::to_value(response).unwrap_or_else(|_| json!({}))),
        ),
        Err(error) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "error": error })),
        ),
    }
}

pub fn respond(result: Result<Value, ApplicationError>) -> (StatusCode, Json<Value>) {
    match result {
        Ok(value) => (StatusCode::OK, Json(value)),
        Err(error) => {
            let status = match error.kind {
                ApplicationErrorKind::InvalidRequest => StatusCode::BAD_REQUEST,
                ApplicationErrorKind::Conflict => StatusCode::CONFLICT,
                ApplicationErrorKind::Internal => StatusCode::INTERNAL_SERVER_ERROR,
                ApplicationErrorKind::Unavailable => StatusCode::SERVICE_UNAVAILABLE,
            };
            (status, Json(json!({ "error": error.message })))
        }
    }
}

#[derive(Debug)]
pub enum RealizationHttpError {
    Boundary(ApplicationError),
    Control(awaken_session_execution_contract::SessionRealizationControlFailure),
    Binding(awaken_runtime_contract::runs::RunError),
}

impl RealizationHttpError {
    /// Retain the existing selected-PG application envelope for Runtime faults.
    /// The generic From<RunError> deliberately remains the separate Binding path.
    #[must_use]
    pub fn worker_boundary(error: awaken_runtime_contract::runs::RunError) -> Self {
        Self::Boundary(crate::worker_application_error(error))
    }
}

impl From<ApplicationError> for RealizationHttpError {
    fn from(error: ApplicationError) -> Self {
        Self::Boundary(error)
    }
}

impl From<awaken_session_execution_contract::SessionRealizationControlFailure>
    for RealizationHttpError
{
    fn from(error: awaken_session_execution_contract::SessionRealizationControlFailure) -> Self {
        Self::Control(error)
    }
}

impl From<awaken_runtime_contract::runs::RunError> for RealizationHttpError {
    fn from(error: awaken_runtime_contract::runs::RunError) -> Self {
        Self::Binding(error)
    }
}

fn respond_realization(result: Result<Value, RealizationHttpError>) -> (StatusCode, Json<Value>) {
    match result {
        Ok(value) => (StatusCode::OK, Json(value)),
        Err(RealizationHttpError::Boundary(error)) => {
            let (status, body) = respond(Err(error));
            if status.is_server_error() {
                tracing::warn!(
                    status = status.as_u16(),
                    error_reason = %body.0,
                    "worker realization boundary returned server error"
                );
            }
            (status, body)
        }
        Err(RealizationHttpError::Binding(error)) => {
            let status = match error.kind {
                awaken_runtime_contract::runs::RunErrorKind::BadRequest => StatusCode::BAD_REQUEST,
                awaken_runtime_contract::runs::RunErrorKind::Unavailable => {
                    StatusCode::SERVICE_UNAVAILABLE
                }
                awaken_runtime_contract::runs::RunErrorKind::Internal => {
                    StatusCode::INTERNAL_SERVER_ERROR
                }
                awaken_runtime_contract::runs::RunErrorKind::Conflict => StatusCode::CONFLICT,
            };
            if status.is_server_error() {
                tracing::warn!(
                    status = status.as_u16(),
                    error_code = %error.code,
                    error_reason = %error.message,
                    "worker realization binding returned server error"
                );
            }
            (
                status,
                Json(json!({ "error": error.message, "code": error.code })),
            )
        }
        Err(RealizationHttpError::Control(error)) => {
            use awaken_session_execution_contract::SessionRealizationControlFailure;
            let status = match &error {
                SessionRealizationControlFailure::NotFound => StatusCode::NOT_FOUND,
                SessionRealizationControlFailure::NotReady
                | SessionRealizationControlFailure::Retired
                | SessionRealizationControlFailure::Terminal
                | SessionRealizationControlFailure::StaleOwnership
                | SessionRealizationControlFailure::Conflict => StatusCode::CONFLICT,
                SessionRealizationControlFailure::Invalid(_) => StatusCode::BAD_REQUEST,
                SessionRealizationControlFailure::Internal(_) => StatusCode::INTERNAL_SERVER_ERROR,
                SessionRealizationControlFailure::Unavailable(_) => StatusCode::SERVICE_UNAVAILABLE,
            };
            if status.is_server_error() {
                tracing::warn!(
                    status = status.as_u16(),
                    error_reason = %error,
                    "worker realization control returned server error"
                );
            }
            (
                status,
                Json(json!({
                    "error": error.to_string(),
                    "realization_error": error,
                })),
            )
        }
    }
}

// Work ownership can outlive a Run claim. Delay only the blocked Dispatch long
// enough for the pool to see independent Sessions; the store owns the deadline.
const SESSION_WORK_BUSY_RETRY_MS: u64 = 5_000;

/// Attach the exact subordinate Work authority to a newly claimed Session Run.
/// This is the only production issuer: it consumes the result of the canonical
/// acquisition port and never accepts caller-supplied Work coordinates.
async fn bind_claimed_session_work_authority(
    service: &WorkerDispatchService,
    authority: &ClaimAuthority,
    mut claimed: Option<awaken_dispatch::Claimed>,
    retain_on_error: bool,
) -> Result<Option<awaken_dispatch::Claimed>, ApplicationError> {
    let Some(claimed_run) = claimed.as_mut() else {
        return Ok(None);
    };
    if !claimed_run.request.requires_session_work_authority() {
        attach_claim_piggyback(service, authority, claimed_run).await;
        return Ok(claimed);
    }
    let session_id = claimed_run.request.session_thread_id().0.as_str();
    // The store's cancellation fact selects the cause; the Session application
    // decides from its own terminal read whether terminal control may hold
    // NotRequired Work instead of the stopped Work it can never revive.
    let receipt = awaken_session_application_contract::acquire_session_work_receipt(
        service.session_work.as_ref(),
        &awaken_session_types::SessionId::from(session_id),
        &authority.owner,
        awaken_session_application_contract::SessionWorkAcquisition::for_claimed_dispatch(
            claimed_run.cancellation_requested,
        ),
    )
    .await;
    let receipt = match receipt {
        Ok(Some(receipt)) => receipt,
        Ok(None) => {
            let claim = RunClaim::from(&claimed_run.lease);
            service
                .dispatch
                .defer_claim(&claim, SESSION_WORK_BUSY_RETRY_MS)
                .await
                .map_err(|error| ApplicationError::unavailable(error.to_string()))?;
            tracing::debug!(run_id = %claim.run_id.0, session_id,
                retry_after_ms = SESSION_WORK_BUSY_RETRY_MS,
                "Session Work is held by another Worker; deferred only this Dispatch");
            return Ok(None);
        }
        Err(error) if retain_on_error => {
            return Err(ApplicationError::unavailable(error.to_string()));
        }
        Err(error) => {
            let claim = RunClaim::from(&claimed_run.lease);
            service
                .dispatch
                .relinquish_claim(&claim)
                .await
                .map_err(|rollback| ApplicationError::internal(rollback.to_string()))?;
            return Err(ApplicationError::unavailable(error.to_string()));
        }
    };
    claimed_run.session_work_authority = Some(receipt);
    attach_claim_piggyback(service, authority, claimed_run).await;
    Ok(claimed)
}

/// Best-effort piggyback of initial recovery snapshot and frozen Session
/// realization directive inside the `Claimed` response. Works identically for
/// single-node SQLite/Memory and distributed PostgreSQL/Object deployments so
/// Workers skip redundant `/v1/worker/dispatch/claim_is_current`,
/// `/v1/worker/session/resume`, and `/v1/worker/recovery/snapshot` RPCs on the
/// hot path. Any unavailable/contested case leaves the field `None` so the
/// Worker transparently falls back to the explicit RPCs.
async fn attach_claim_piggyback(
    service: &WorkerDispatchService,
    authority: &ClaimAuthority,
    claimed_run: &mut awaken_dispatch::Claimed,
) {
    if claimed_run.cancellation_requested || claimed_run.session_activity_admission_required {
        return;
    }
    let claim = RunClaim::from(&claimed_run.lease);
    let session_id = claimed_run.request.session_thread_id().0.clone();
    let registry_expiry = authority.snapshot.expires_at_ms;
    let realization_expiry = authority
        .now_ms
        .saturating_add(authority.lease_ms)
        .min(registry_expiry);
    let make_resume_command =
        |receipt: &awaken_session_application_contract::SessionWorkAuthorityReceipt| {
            crate::WorkerSessionResumeCommand {
                claim: claim.clone(),
                session_id: awaken_session_types::SessionId::from(&session_id),
                work_authority: Some(receipt.clone()),
                continuation: None,
                target: awaken_session_execution_contract::SessionRealizationTarget {
                    owner: authority.snapshot.identity.worker_id.clone(),
                    runtime_incarnation: authority.owner.clone(),
                    lease_expires_at_unix_ms: realization_expiry,
                    // Never forcibly reassign an existing lease during claim piggyback:
                    // fresh Sessions assign epoch 1, warm Sessions on the same incarnation
                    // reuse their live lease with zero write, and contested leases fall
                    // back cleanly to explicit `/v1/worker/session/resume`.
                    reassign_existing_lease: false,
                },
                registry_expires_at_unix_ms: registry_expiry,
            }
        };

    if let crate::WorkerClaimPersistence::Postgres {
        checkpoints,
        sessions,
        ..
    } = &service.claim_persistence
    {
        if claimed_run.sandbox.is_some()
            && let Ok(awaken_agent_contract::thread::read::recovery::LoadedRunRecovery::Full {
                snapshot,
                prefix,
            }) = checkpoints
                .load_recovery(&claim, claimed_run.session_work_authority.as_ref(), None)
                .await
        {
            claimed_run.initial_recovery_snapshot =
                Some(awaken_dispatch_contract::ClaimedRecoverySnapshot { snapshot, prefix });
        }
        if claimed_run.sandbox.is_some()
            && let Some(receipt) = claimed_run.session_work_authority.as_ref()
        {
            let command = make_resume_command(receipt);
            if let Ok(Some(realization)) = sessions
                .resume(command, service.session_control.as_ref())
                .await
                && receipt.binds_realization(
                    &session_id,
                    &realization.authority.lease.runtime_incarnation,
                    realization.projection.baseline.environment.self_hosted,
                    &realization.projection.baseline.environment.environment_id,
                )
            {
                claimed_run.initial_session_directive = serde_json::to_value(&realization).ok();
            }
        }
        return;
    }

    let Ok(Some(mut guard)) = service.dispatch.acquire_commit_authority(&claim).await else {
        return;
    };
    if !guard.is_live_at(authority.now_ms) || guard.request().run_id() != &claim.run_id {
        let _ = claimed_preparation::release(guard).await;
        return;
    }
    let dispatch = guard.request().clone();
    // 1. Piggyback recovery snapshot (read-only) only for warm Sessions
    //    (`sandbox.is_some()`), preserving exact work-epoch recovery isolation
    //    on cold claims before preparation completes.
    let loaded_recovery = if claimed_run.sandbox.is_none() {
        None
    } else if let crate::WorkerClaimPersistence::Object(persistence) = &service.claim_persistence {
        persistence
            .checkpoints
            .load_recovery(&claim, claimed_run.session_work_authority.as_ref(), None)
            .await
            .ok()
    } else if let Ok(source) = service.recovery.clone().prepare_claimed_recovery(&guard) {
        source
            .load_recovery(
                dispatch.session_thread_id(),
                dispatch.thread_id(),
                dispatch.run_id(),
                None,
            )
            .await
            .ok()
    } else {
        None
    };
    if let Some(awaken_agent_contract::thread::read::recovery::LoadedRunRecovery::Full {
        snapshot,
        prefix,
    }) = loaded_recovery
    {
        claimed_run.initial_recovery_snapshot =
            Some(awaken_dispatch_contract::ClaimedRecoverySnapshot { snapshot, prefix });
    }
    // 2. Piggyback frozen Session realization directive ONLY for warm Sessions
    // (`sandbox.is_some()`), where initial preparation is already complete and
    // `reassign_existing_lease: false` hits the read-only `Reuse` fast path
    // without racing `session_preparation_claim_next` or holding `dispatch.db`
    // across a fresh `sessions.db` write.
    if claimed_run.sandbox.is_some()
        && let Some(receipt) = claimed_run.session_work_authority.as_ref()
    {
        let command = make_resume_command(receipt);
        if let Ok(expected_resources) = command.resources_for(guard.request())
            && claimed_preparation::require_worker_claimed_preparation(
                guard.observation(),
                &claim,
                receipt,
                service.clock.now_ms(),
            )
            .is_ok()
            && let Ok(realization) = claimed_preparation::begin(
                service.session_control.as_ref(),
                &mut guard,
                &claim,
                receipt,
                service.clock.as_ref(),
                awaken_session_execution_contract::BeginSessionRealization {
                    session_id: command.session_id.clone(),
                    expected_resources,
                    target: command.target.clone(),
                },
            )
            .await
            && receipt.binds_realization(
                &session_id,
                &realization.authority.lease.runtime_incarnation,
                realization.projection.baseline.environment.self_hosted,
                &realization.projection.baseline.environment.environment_id,
            )
            && guard.is_live_at(service.clock.now_ms())
        {
            claimed_run.initial_session_directive = serde_json::to_value(&realization).ok();
        }
    }
    let _ = claimed_preparation::release(guard).await;
}

async fn claim_is_current(
    State(service): State<Arc<WorkerDispatchService>>,
    Extension(worker): Extension<VerifiedWorkerContext>,
    Json(request): Json<RecoveryReq>,
) -> (StatusCode, Json<Value>) {
    let result = async {
        let authority =
            claim_authority(&service, &worker, request.identity.as_ref(), false).await?;
        if authority.owner != request.claim.owner {
            return Err(ApplicationError::invalid(
                "authenticated worker does not own the claim",
            ));
        }
        let observation = service
            .dispatch
            .observe_commit_epoch(&request.claim)
            .await
            .map_err(|error| ApplicationError::internal(error.to_string()))?;
        let Some(observation) = observation else {
            return Ok(json!({ "current": false }));
        };
        if !observation.is_live_at(authority.now_ms) {
            return Ok(json!({ "current": false }));
        }
        let dispatch = &observation.request;
        if dispatch.run_id() != &request.claim.run_id {
            return Err(ApplicationError::invalid(
                "guarded dispatch does not match the claim",
            ));
        }
        // This endpoint answers only the DispatchQueue claim question. Session
        // Work admission belongs to `session_resume`; mutating it from every
        // ownership probe creates a second scheduler and turns ordinary
        // pre-execution checks into a claim/relinquish hot loop.
        Ok(json!({ "current": true }))
    }
    .await;
    respond(result)
}

fn operator_projection_failure(error: awaken_dispatch::DispatchError) -> ApplicationError {
    match error {
        awaken_dispatch::DispatchError::Conflict(message) => ApplicationError::conflict(message),
        awaken_dispatch::DispatchError::Unavailable(message) => {
            ApplicationError::unavailable(message)
        }
        awaken_dispatch::DispatchError::Rejected(message) => ApplicationError::internal(message),
    }
}

async fn recovery_snapshot(
    State(service): State<Arc<WorkerDispatchService>>,
    Extension(worker): Extension<VerifiedWorkerContext>,
    Json(request): Json<RecoveryReq>,
) -> (StatusCode, Json<Value>) {
    let result = async {
        let authority =
            claim_authority(&service, &worker, request.identity.as_ref(), false).await?;
        if authority.owner != request.claim.owner {
            return Err(ApplicationError::invalid(
                "authenticated worker does not own the recovery claim",
            ));
        }
        if let crate::WorkerClaimPersistence::Postgres { checkpoints, .. } =
            &service.claim_persistence
        {
            if request.include_operator_input {
                let evidence = checkpoints.load_operator_input(
                    &request.claim,
                    request.session_work_authority.as_ref(),
                    Some(&authority.snapshot.identity),
                ).await.map_err(crate::worker_application_error)?;
                return Ok(json!({ "operator_input": evidence }));
            }
            let recovery = checkpoints
                .load_recovery(
                    &request.claim,
                    request.session_work_authority.as_ref(),
                    request.cached_prefix,
                )
                .await
                .map_err(crate::worker_application_error)?;
            return serde_json::to_value(recovery)
                .map_err(|error| ApplicationError::internal(error.to_string()));
        }
        let guard = service
            .dispatch
            .acquire_commit_authority(&request.claim)
            .await
            .map_err(|error| ApplicationError::internal(error.to_string()))?
            .ok_or_else(|| ApplicationError::conflict("run claim is stale"))?;
        let dispatch = guard.request().clone();
        let source = service.recovery.clone().prepare_claimed_recovery(&guard);
        let persistence = if dispatch.requires_session_work_authority() {
            service.persistence.prepare_session_persistence(guard.resource_handle().clone())
        } else { Ok(awaken_session_application_contract::ClaimedSessionPersistence::ordinary()) };
        let physical_read = request.include_operator_input.then(|| guard.require_operator_input_attempt(&request.claim));
        let claim_live = guard.is_live_at(service.clock.now_ms());
        // The claimed row's cancellation fact selects the Work recheck cause;
        // like the facts above it is read here, so the recovery future never
        // captures the claim guard.
        let recheck = awaken_session_application_contract::SessionWorkAcquisition::for_claimed_dispatch_recheck(
            guard.observation().cancellation_requested,
        );
        let recovered = async {
        let source = source.map_err(|error| ApplicationError::internal(error.to_string()))?;
        if dispatch.run_id() != &request.claim.run_id {
            return Err(ApplicationError::invalid(
                "guarded dispatch does not match the recovery claim",
            ));
        }
        if request.include_operator_input {
            if !claim_live {
                return Err(ApplicationError::conflict("operator read claim expired"));
            }
            if dispatch.durable_operator_boundary() == awaken_agent_contract::agent::operator_input::DurableInput::Unsupported {
                return Err(ApplicationError::invalid("frozen Run does not require a durable operator executor/reader"));
            }
            let physical = physical_read.expect("selected operator projection prepares its original guard read").await
                .map_err(operator_projection_failure)?;
            if physical.binding.as_ref().map(|binding| binding.worker()) != Some(&authority.snapshot.identity) {
                return Err(ApplicationError::conflict("operator read physical Worker binding differs from authenticated incarnation"));
            }
        }
        let session = dispatch.session_thread_id();
        match (
            dispatch.requires_session_work_authority(),
            request.session_work_authority.as_ref(),
        ) {
            (false, None) => {}
            (false, Some(_)) => {
                return Err(ApplicationError::invalid(
                    "ordinary recovery cannot present Session Work authority",
                ));
            }
            (true, None) => {
                return Err(ApplicationError::invalid(
                    "recovery requires exact Session Work authority",
                ));
            }
            (true, Some(receipt)) => {
                if receipt.session_id().as_str() != session.0
                    || receipt.worker_owner() != authority.owner
                {
                    return Err(ApplicationError::invalid(
                        "Session recovery Work authority identity does not match the claim",
                    ));
                }
                let sources = persistence.as_ref().map_err(|error| ApplicationError::internal(error.to_string()))?;
                let _repository = sources.repository().map_err(|error| ApplicationError::internal(error.to_string()))?;
                let _leases = sources.leases().map_err(|error| ApplicationError::internal(error.to_string()))?;
                // Re-observe with the claim-time cause's renewal counterpart:
                // a cancelled row's NotRequired receipt stays valid only while
                // its Session is terminal and no Work lease is renewable.
                let observed = service
                    .session_work
                    .acquire_claimed_session_work(
                        sources,
                        &awaken_session_types::SessionId::from(&session.0),
                        &authority.owner,
                        recheck,
                    )
                    .await
                    .map_err(|error| ApplicationError::unavailable(error.to_string()))?;
                if !receipt.matches_observation(&observed) {
                    return Err(ApplicationError::invalid(
                        "Session recovery Work authority is stale",
                    ));
                }
            }
        }
        let cached_prefix = if request.include_operator_input { None } else { request.cached_prefix };
        // Object Dispatch persistence owns its conditional committed-truth
        // read; every other topology reads the source selected at this guard.
        let recovery = if let crate::WorkerClaimPersistence::Object(persistence) = &service.claim_persistence {
            persistence
                .checkpoints
                .load_recovery(
                    &request.claim,
                    request.session_work_authority.as_ref(),
                    cached_prefix,
                )
                .await
                .map_err(|error| ApplicationError::unavailable(error.to_string()))?
        } else {
            source
                .load_recovery(
                    dispatch.session_thread_id(),
                    dispatch.thread_id(),
                    dispatch.run_id(),
                    cached_prefix,
                )
                .await
                .map_err(|error| ApplicationError::internal(error.to_string()))?
        };
        if request.include_operator_input {
            let selected = persistence.as_ref().map_err(|error| ApplicationError::unavailable(error.to_string()))?;
            let accepted = selected
                .accepted_operator_inputs(
                    &awaken_session_types::SessionId::from(&session.0),
                    dispatch.run_id(),
                )
                .await
                .map_err(|error| match error.kind {
                    awaken_runtime_contract::runs::RunErrorKind::Conflict => {
                        ApplicationError::conflict(error.message)
                    }
                    _ => ApplicationError::unavailable(error.message),
                })?;
            return Ok((recovery, Some(accepted)));
        }
        Ok((recovery, None))
        }.await;
        let recovered = match recovered {
            Err(error) => Err(error),
            Ok((recovery, None)) => serde_json::to_value(recovery).map_err(|error| ApplicationError::internal(error.to_string())),
            Ok((recovery, Some(accepted))) => {
                 let snapshot = match recovery {
                     awaken_agent_contract::thread::read::recovery::LoadedRunRecovery::Full { snapshot, .. } => *snapshot,
                     awaken_agent_contract::thread::read::recovery::LoadedRunRecovery::Reuse { .. } => return Err(ApplicationError::invalid("operator selection requires a complete current snapshot")),
                 };
                let evidence = guard.read_operator_inputs(snapshot, accepted).await;
                match evidence {
                    Err(error) => Err(operator_projection_failure(error)),
                    Ok(_) if !guard.is_live_at(service.clock.now_ms()) => Err(ApplicationError::conflict("operator read expired before publication")),
                    Ok(evidence) => Ok(json!({ "operator_input": evidence })),
                }
            }
        };
        guard.release_after(recovered).await
            .map_err(ApplicationError::unavailable)?
    }
    .await;
    respond(result)
}

async fn bind_sandbox(
    State(service): State<Arc<WorkerDispatchService>>,
    Extension(worker): Extension<VerifiedWorkerContext>,
    Json(request): Json<BindSandboxReq>,
) -> (StatusCode, Json<Value>) {
    let result = async {
        let authority =
            claim_authority(&service, &worker, request.identity.as_ref(), false).await?;
        if request.claim.owner != authority.owner {
            return Err(ApplicationError::invalid("sandbox claim owner is stale"));
        }
        if request.sandbox_ref.is_empty() {
            return Err(ApplicationError::invalid("sandbox reference is required"));
        }
        let outcome = service
            .dispatch
            .bind_sandbox(&request.claim, &request.sandbox_ref)
            .await
            .map_err(|error| ApplicationError::internal(error.to_string()))?;
        Ok(json!({ "applied": outcome.applied() }))
    }
    .await;
    respond(result)
}

fn object_persistence_error(error: awaken_dispatch_contract::DispatchError) -> ApplicationError {
    use awaken_dispatch_contract::DispatchError;
    match error {
        DispatchError::Conflict(detail) => ApplicationError::conflict(detail),
        DispatchError::Rejected(detail) => ApplicationError::invalid(detail),
        error => ApplicationError::unavailable(error.to_string()),
    }
}

async fn checkpoint_authority(
    service: &WorkerDispatchService,
    worker: &VerifiedWorkerContext,
    request: &CheckpointReq,
) -> Result<(), ApplicationError> {
    let authority = claim_authority(service, worker, request.identity.as_ref(), false).await?;
    if request.claim.owner != authority.owner {
        return Err(ApplicationError::invalid("checkpoint claim owner is stale"));
    }
    Ok(())
}

// Independent Dispatch retains no PostgreSQL scope. A resource here signals
// inconsistent composition, not permission to fall back to ordinary pool I/O.
// PostgreSQL checkpoint operations have already selected their typed owner.
fn independent_checkpoint_source(
    checkpoint: &Arc<dyn StreamCheckpointStore>,
    guard: &awaken_dispatch_contract::CommitEpochGuard,
) -> Result<Arc<dyn StreamCheckpointStore>, ApplicationError> {
    if guard.has_resource() {
        return Err(ApplicationError::internal(
            StreamCheckpointError::Storage(
                "checkpoint source does not support the retained transaction resource".into(),
            )
            .to_string(),
        ));
    }
    Ok(checkpoint.clone())
}

async fn get_checkpoint(
    State(service): State<Arc<WorkerDispatchService>>,
    Extension(worker): Extension<VerifiedWorkerContext>,
    Json(request): Json<CheckpointReq>,
) -> (StatusCode, Json<Value>) {
    let result = async {
        checkpoint_authority(&service, &worker, &request).await?;
        if let crate::WorkerClaimPersistence::Postgres { checkpoints, .. } =
            &service.claim_persistence
        {
            let checkpoint = checkpoints
                .load_stream_checkpoint(&request.claim)
                .await
                .map_err(crate::worker_application_error)?;
            return Ok(json!({ "checkpoint": checkpoint, "claim_verified": true }));
        }
        if let crate::WorkerClaimPersistence::Object(persistence) = &service.claim_persistence {
            let outcome = persistence
                .checkpoints
                .load_stream_checkpoint(&request.claim)
                .await
                .map_err(object_persistence_error)?;
            return Ok(json!({ "checkpoint": outcome, "claim_verified": true }));
        }
        let guard = service
            .dispatch
            .lock_commit_epoch(&request.claim)
            .await
            .map_err(|error| ApplicationError::internal(error.to_string()))?
            .ok_or_else(|| ApplicationError::conflict("checkpoint claim is no longer current"))?;
        // Stale authorization is not row absence. A real read and actual
        // completion must precede every present/absent wire observation.
        let prepared = if guard.is_live_at(service.clock.now_ms()) {
            independent_checkpoint_source(&service.checkpoint, &guard)
        } else {
            Err(ApplicationError::conflict("checkpoint claim has expired"))
        };
        let observed = async {
            let source = prepared?;
            match source.get(&request.claim.run_id.0).await {
                Observed::Present(checkpoint) => {
                    Ok(json!({ "checkpoint": checkpoint, "claim_verified": true }))
                }
                Observed::Absent => Ok(json!({ "checkpoint": null, "claim_verified": true })),
                Observed::Unknown(cause) => Err(ApplicationError::internal(cause.to_string())),
            }
        }
        .await;
        guard
            .release_after(observed)
            .await
            .map_err(ApplicationError::unavailable)?
    }
    .await;
    respond(result)
}

async fn put_checkpoint(
    State(service): State<Arc<WorkerDispatchService>>,
    Extension(worker): Extension<VerifiedWorkerContext>,
    Json(request): Json<CheckpointReq>,
) -> (StatusCode, Json<Value>) {
    let result = async {
        checkpoint_authority(&service, &worker, &request).await?;
        let checkpoint = request
            .checkpoint
            .ok_or_else(|| ApplicationError::invalid("checkpoint payload is required"))?;
        if checkpoint.run_id != request.claim.run_id.0 {
            return Err(ApplicationError::invalid(
                "checkpoint run id does not match claim",
            ));
        }
        if let crate::WorkerClaimPersistence::Postgres { checkpoints, .. } =
            &service.claim_persistence
        {
            let outcome = checkpoints
                .put_stream_checkpoint(&request.claim, checkpoint)
                .await
                .map_err(crate::worker_application_error)?;
            return Ok(json!({ "applied": outcome.applied() }));
        }
        if let crate::WorkerClaimPersistence::Object(persistence) = &service.claim_persistence {
            let outcome = persistence
                .checkpoints
                .put_stream_checkpoint(&request.claim, checkpoint)
                .await
                .map_err(object_persistence_error)?;
            return Ok(json!({ "applied": outcome.applied() }));
        }
        let Some(guard) = service
            .dispatch
            .lock_commit_epoch(&request.claim)
            .await
            .map_err(|error| ApplicationError::internal(error.to_string()))?
        else {
            return Ok(json!({ "applied": false }));
        };
        let prepared = guard
            .is_live_at(service.clock.now_ms())
            .then(|| independent_checkpoint_source(&service.checkpoint, &guard));
        let stored = async {
            let Some(prepared) = prepared else {
                return Ok(json!({ "applied": false }));
            };
            let source = prepared?;
            source
                .put(checkpoint)
                .await
                .map_err(|error| ApplicationError::internal(error.to_string()))?;
            Ok(json!({ "applied": true }))
        }
        .await;
        guard
            .release_after(stored)
            .await
            .map_err(ApplicationError::unavailable)?
    }
    .await;
    respond(result)
}

async fn delete_checkpoint(
    State(service): State<Arc<WorkerDispatchService>>,
    Extension(worker): Extension<VerifiedWorkerContext>,
    Json(request): Json<CheckpointReq>,
) -> (StatusCode, Json<Value>) {
    let result = async {
        checkpoint_authority(&service, &worker, &request).await?;
        if let crate::WorkerClaimPersistence::Postgres { checkpoints, .. } =
            &service.claim_persistence
        {
            let outcome = checkpoints
                .delete_stream_checkpoint(&request.claim)
                .await
                .map_err(crate::worker_application_error)?;
            return Ok(json!({ "applied": outcome.applied() }));
        }
        if let crate::WorkerClaimPersistence::Object(persistence) = &service.claim_persistence {
            let outcome = persistence
                .checkpoints
                .delete_stream_checkpoint(&request.claim)
                .await
                .map_err(object_persistence_error)?;
            return Ok(json!({ "applied": outcome.applied() }));
        }
        let Some(guard) = service
            .dispatch
            .lock_commit_epoch(&request.claim)
            .await
            .map_err(|error| ApplicationError::internal(error.to_string()))?
        else {
            return Ok(json!({ "applied": false }));
        };
        let prepared = guard
            .is_live_at(service.clock.now_ms())
            .then(|| independent_checkpoint_source(&service.checkpoint, &guard));
        let deleted = async {
            let Some(prepared) = prepared else {
                return Ok(json!({ "applied": false }));
            };
            let source = prepared?;
            source
                .delete(&request.claim.run_id.0)
                .await
                .map_err(|error| ApplicationError::internal(error.to_string()))?;
            Ok(json!({ "applied": true }))
        }
        .await;
        guard
            .release_after(deleted)
            .await
            .map_err(ApplicationError::unavailable)?
    }
    .await;
    respond(result)
}

fn verify_worker_id(
    worker: &VerifiedWorkerContext,
    worker_id: &str,
) -> Result<(), ApplicationError> {
    if worker.worker_id() != worker_id {
        return Err(ApplicationError::invalid(
            "authenticated worker id does not match request identity",
        ));
    }
    Ok(())
}

/// The Coordinator's Worker Registry commands over this service's ports.
fn registry_commands(
    service: &WorkerDispatchService,
) -> awaken_dispatch::WorkerRegistryCommands<'_> {
    awaken_dispatch::WorkerRegistryCommands {
        directory: service.directory.as_ref(),
        dispatch: service.dispatch.as_ref(),
        bindings: service.execution_bindings.as_deref(),
        stops: service.execution_stops.as_deref(),
        clock: service.clock.as_ref(),
        ttl_ms: service.registry_ttl_ms,
    }
}

/// Closure and final physical admission share the Registry exclusion. A closed
/// exact incarnation cannot acquire another slot after this authoritative read.
async fn release_closed_idle_worker_evidence(
    service: &WorkerDispatchService,
    identity: &WorkerIdentity,
) -> Result<(), ApplicationError> {
    // Without a stop source the evidence is retained, never released.
    if service.execution_stops.is_none() {
        return Ok(());
    }
    registry_commands(service)
        .release_closed_idle_evidence(identity)
        .await
}

async fn settle(
    State(service): State<Arc<WorkerDispatchService>>,
    Extension(worker): Extension<VerifiedWorkerContext>,
    Json(request): Json<SettleReq>,
) -> (StatusCode, Json<Value>) {
    let result: Result<Value, RealizationHttpError> = async {
        let authority =
            claim_authority(&service, &worker, request.identity.as_ref(), false).await?;
        // Bind the epoch to the authenticated owner before settling. Dropping the
        // guard before `settle` is safe: any intervening re-owner increments epoch,
        // causing the subsequent settle to be fenced.
        let claim = RunClaim {
            run_id: RunId(request.run_id.clone()),
            owner: authority.owner,
            epoch: request.epoch,
        };
        let authorized = service
            .dispatch
            .observe_commit_epoch(&claim)
            .await
            .map_err(|error| {
                RealizationHttpError::from(ApplicationError::internal(error.to_string()))
            })?;
        let Some(observation) = authorized else {
            return Ok(json!({ "settled": false }));
        };
        // No observer, Memory extraction, or Work release may run merely
        // because logical Ended truth exists while a predecessor still runs.
        if !observation.permits_settlement() {
            // A committed-terminal recovery claim never re-enters physical
            // admission. Give it the same independent predecessor-stop
            // progression as a blocked begin, then require the ordinary settle
            // retry to reacquire and observe the exact slot as empty.
            let observation = observe_expired_predecessor(&service, &claim, authority.lease_ms)
                .await
                .map_err(RealizationHttpError::from)?;
            tracing::debug!(
                ?observation,
                "blocked settlement predecessor stop observation"
            );
            return Ok(json!({ "settled": false }));
        }
        let dispatch = observation.request;
        let thread_id = dispatch.thread_id().clone();
        let session_thread_id = dispatch.session_thread_id().clone();
        let owns_session_work = thread_id == session_thread_id;
        let terminal_observer = (request.outcome == awaken_dispatch::DispatchOutcome::Done)
            .then_some(&service.terminal_observer);
        let coordinated_dispatch = dispatch.session_activity_epoch.is_some();
        let recovery = match &service.claim_persistence {
            crate::WorkerClaimPersistence::Independent | crate::WorkerClaimPersistence::Object(_) => service
                .recovery
                .recovery_snapshot_in_session(&session_thread_id, &thread_id, &claim.run_id)
                .await
                .map(Some)
                .map_err(|error| {
                    ApplicationError::unavailable(format!(
                        "read committed terminal settlement state: {error}"
                    ))
                }),
            crate::WorkerClaimPersistence::Postgres { sessions, .. } => sessions
                .settlement_snapshot(&claim)
                .await
                .map_err(crate::worker_application_error),
        };
        // Preserve one exact prefix for both terminal publication and foreground
        // completion; a post-settle read could lose the physical Session owner.
        let prefix = match recovery {
            Ok(Some(snapshot))
                if snapshot.thread_id == thread_id && snapshot.claimed_run_id == claim.run_id =>
            {
                Some(Arc::new(snapshot))
            }
            Ok(None) => return Ok(json!({ "settled": false })),
            Ok(Some(_)) if terminal_observer.is_some() => {
                return Err(RealizationHttpError::from(ApplicationError::invalid(
                    "terminal settlement recovery does not match the guarded dispatch",
                )));
            }
            Ok(Some(_)) => None,
            Err(error) if terminal_observer.is_some() => {
                return Err(RealizationHttpError::from(error));
            }
            // The legacy uncoordinated Awaiting path consumes no committed
            // proof. This is not an absent observation: Done propagates Unknown,
            // and coordinated settlement below still requires matching truth.
            Err(_) => None,
        };
        let committed_state = match prefix.as_ref() {
            Some(prefix) => prefix.run_record(&claim.run_id)
                .map_err(|error| RealizationHttpError::from(ApplicationError::unavailable(error.to_string())))?
                .map(|record| record.state.clone()),
            None => None,
        };

        let Some(rechecked) = service
            .dispatch
            .observe_commit_epoch(&claim)
            .await
            .map_err(|error| {
                RealizationHttpError::from(ApplicationError::internal(error.to_string()))
            })?
        else {
            return Ok(json!({ "settled": false }));
        };
        if !rechecked.request.same_original_dispatch(&dispatch) {
            return Ok(json!({ "settled": false }));
        }
        if !rechecked.permits_settlement() {
            let observation = observe_expired_predecessor(&service, &claim, authority.lease_ms)
                .await
                .map_err(RealizationHttpError::from)?;
            tracing::debug!(
                ?observation,
                "blocked settlement predecessor stop observation"
            );
            return Ok(json!({ "settled": false }));
        }
        let cancellation_requested = rechecked.cancellation_requested;
        if let Some(observer) = terminal_observer {
            let committed_state = committed_state.as_ref().ok_or_else(|| {
                RealizationHttpError::from(ApplicationError::invalid(
                    "terminal settlement recovery has no matching committed Run",
                ))
            })?;
            if !matches!(committed_state, RunState::Ended(_)) {
                return Err(RealizationHttpError::from(ApplicationError::invalid(
                    "Done settlement requires matching committed Ended truth",
                )));
            }
            // The settle HTTP request is transport activity and may carry no
            // trace context (or an unrelated retry context). The epoch-guarded
            // RunDispatch is the durable admission provenance, so rebuild its
            // canonical relay only around the post-commit observer that can
            // detach background work.
            let observation = awaken_observability::span_with_remote_parent(
                tracing::info_span!(
                    parent: None,
                    "dispatch.settlement.observe",
                    otel.kind = "internal"
                ),
                dispatch.traceparent.as_deref(),
            );
            observer
                .before_settle(
                    &dispatch,
                    &claim,
                    committed_state,
                    cancellation_requested,
                    prefix.clone(),
                )
                .instrument(observation)
                .await
                .map_err(|error| {
                    RealizationHttpError::from(ApplicationError::unavailable(error.to_string()))
                })?;
        }
        // Work retirement revokes execution admission, not an already committed
        // terminal fact. Terminal cleanup retires Work before waiting for this
        // dispatch to quiesce; requiring the retired lease here would deadlock
        // both owners. Only exact claim-guarded Ended truth permits this closure.
        let committed_terminal = request.outcome == awaken_dispatch::DispatchOutcome::Done
            && matches!(committed_state.as_ref(), Some(RunState::Ended(_)));
        let session_boundary = if coordinated_dispatch {
            if let Some(session_activity_epoch) = dispatch.session_activity_epoch {
                let state = committed_state.as_ref().ok_or_else(|| {
                    RealizationHttpError::from(ApplicationError::invalid(
                        "coordinated settlement has no matching committed Run",
                    ))
                })?;
                let state_matches = matches!(
                    (request.outcome, state),
                    (
                        awaken_dispatch::DispatchOutcome::Awaiting,
                        RunState::Awaiting
                    ) | (awaken_dispatch::DispatchOutcome::Done, RunState::Ended(_))
                );
                if !state_matches {
                    return Err(RealizationHttpError::from(ApplicationError::invalid(
                        "coordinated settlement does not match committed Session activity truth",
                    )));
                }
                awaken_session_execution_contract::SessionAgentBoundaryCommand::from_claimed_boundary(
                    Some(session_activity_epoch),
                    Some(&session_thread_id),
                    (
                        dispatch.thread_id(),
                        dispatch.run_id(),
                        &dispatch.activation.snapshot.root_agent_id.0,
                    ),
                    &claim.run_id,
                    state,
                    cancellation_requested,
                )
                .map_err(|_| RealizationHttpError::from(ApplicationError::invalid(
                    "coordinated settlement does not match committed Session activity truth",
                )))?
            } else {
                None
            }
        } else {
            None
        };
        // Cause graph: a Work item is the Environment's single active ownership
        // fence, not a permanent reservation for every idle Session. Keeping a
        // root Session's Work active after its Run settles starves every queued
        // Session in that Environment. Release only the root after all fenced
        // commits have landed; a later activity revives and reacquires its stable
        // Work item. Child Runs borrow the parent's fence and must retain it.
        if owns_session_work {
            let released = awaken_session_application_contract::release_owned_session_work(
                service.session_work.as_ref(),
                &awaken_session_types::SessionId::from(session_thread_id.0),
                &claim.owner,
            )
            .await
            .map_err(|error| {
                RealizationHttpError::from(ApplicationError::internal(error.to_string()))
            })?;
            if !released && !committed_terminal {
                return Err(RealizationHttpError::from(ApplicationError::invalid(
                    "Session Work ownership was lost before Run settlement",
                )));
            }
        }
        let outcome = service
            .dispatch
            .settle(
                &claim.run_id,
                claim.epoch,
                request.outcome,
                &request.consumed,
            )
            .await
            .map_err(|error| {
                RealizationHttpError::from(ApplicationError::internal(error.to_string()))
            })?;
        if outcome.applied()
            && let (Some(gate), Ok(attempt_epoch)) = (
                &service.execution_capacity,
                awaken_lease_contract::fence::Epoch::try_from(claim.epoch),
            )
        {
            let workspace = dispatch
                .execution_scope
                .as_ref()
                .map(|scope| scope.0.0.as_str());
            gate.release_slot(workspace, &claim.run_id.0, attempt_epoch)
                .await;
        }
        if outcome.applied()
            && let Some(state) = committed_state.as_ref()
        {
            service.completion.settled(&claim.run_id, state);
        }
        if outcome.applied()
            && let Some(command) = session_boundary
        {
            service
                .session_coordination
                .finalize_session_agent_boundary(command)
                .await
                .map_err(|error| {
                    RealizationHttpError::from(ApplicationError::unavailable(error.to_string()))
                })?;
        }
        Ok(json!({ "settled": outcome.applied() }))
    }
    .await;
    respond_realization(result)
}

use awaken_dispatch_contract::{
    DispatchClaims, DispatchControlClaims, DispatchEnqueue, DispatchSettlement,
    SessionReservationAuthority,
};
/// Required server-side authority for authenticated Worker dispatch endpoints.
/// Administration, queue maintenance, inbox writes and reservation mutations are excluded.
pub trait WorkerDispatchAuthority:
    awaken_dispatch::AttemptControlAuthority
    + awaken_dispatch::PhysicalAttemptReads
    + DispatchEnqueue
    + DispatchClaims
    + DispatchSettlement
    + DispatchControlClaims
    + SessionReservationAuthority
{
}
impl<
    T: awaken_dispatch::AttemptControlAuthority
        + awaken_dispatch::PhysicalAttemptReads
        + DispatchEnqueue
        + DispatchClaims
        + DispatchSettlement
        + DispatchControlClaims
        + SessionReservationAuthority,
> WorkerDispatchAuthority for T
{
}

#[cfg(test)]
mod application_response_tests {
    #[test]
    fn independent_checkpoint_reuses_only_the_original_unretained_source() {
        // C1 original Independent guard has no resource / unexpectedly has an
        // opaque resource. R1 no resource => exact same SDK Arc; R2 resource =>
        // original Internal storage error before a source can escape to IO.
        // Typed PG verbs return through their selected owner before this helper;
        // live transaction/pool affinity is tested by the original PG cases.
        use awaken_dispatch_contract::{
            CommitEpochGuard, CommitEpochObservation, PhysicalAttemptSlot, RunDispatch,
        };
        let checkpoint: std::sync::Arc<dyn super::StreamCheckpointStore> =
            std::sync::Arc::new(awaken_store_inmem::MemoryStreamCheckpointStore::new());
        let observation = CommitEpochObservation {
            request: RunDispatch::new(awaken_dispatch_testkit::worker_http::activation(
                "independent-checkpoint",
            )),
            expires_ms: 10,
            cancellation_requested: false,
            physical_slot: PhysicalAttemptSlot::Empty,
            physical_attempt: None,
        };
        let ordinary = CommitEpochGuard::new((), observation.clone());
        let selected = super::independent_checkpoint_source(&checkpoint, &ordinary).unwrap();
        assert!(
            std::sync::Arc::ptr_eq(&selected, &checkpoint),
            "R1 exact original SDK source"
        );
        let retained = CommitEpochGuard::new_releasing_with_resource(
            std::sync::Arc::new(()),
            async { Ok(()) },
            observation,
        );
        let error = super::independent_checkpoint_source(&checkpoint, &retained)
            .err()
            .expect("R2 no retained-to-ordinary fallback");
        assert_eq!(error.kind, super::ApplicationErrorKind::Internal);
        assert_eq!(
            error.message,
            "stream checkpoint storage unavailable: checkpoint source does not support the retained transaction resource"
        );
    }

    use super::respond;
    use awaken_session_execution_contract::ApplicationError;
    use axum::{Json, http::StatusCode};
    use serde_json::json;

    #[test]
    fn operator_projection_preserves_read_uncertainty_separately_from_lost_physical_authority() {
        // E1 actual epoch/open/binding conflict -> 409. E2 SQL/resource/acquire
        // Unavailable -> 503; E3 malformed/uninstalled read source -> 500.
        // Neither read failure becomes Fenced just because its text names a
        // claim; the existing client retains ambiguity/current-owner Defer.
        for (error, expected) in [
            (
                awaken_dispatch::DispatchError::Conflict("physical lost".into()),
                StatusCode::CONFLICT,
            ),
            (
                awaken_dispatch::DispatchError::Unavailable("claim SQL failed".into()),
                StatusCode::SERVICE_UNAVAILABLE,
            ),
            (
                awaken_dispatch::DispatchError::Rejected("source not installed".into()),
                StatusCode::INTERNAL_SERVER_ERROR,
            ),
        ] {
            let (status, _) = respond(Err(super::operator_projection_failure(error)));
            assert_eq!(status, expected);
        }
    }

    #[test]
    fn application_response_preserves_original_success_and_each_error_cause() {
        // Cause/effect table for the one projection shared by Worker, Durable
        // and the Claimed Commit error arm. C1=Success or one of four error
        // kinds; C2=the message contains misleading kind-like words and quotes.
        // R0 Success => 200 with the entire original Value unchanged.
        // R1 InvalidRequest => 400; R2 Conflict => 409; R3 Internal => 500;
        // R4 Unavailable => 503. R1-R4 all preserve the exact message as the
        // single error field, regardless of C2. Strict object equality rejects
        // extra code/retry fields. The existing Durable/Worker/Claimed Commit
        // route tests retain authentication, no-mutation and receipt behavior.
        let original = json!({ "items": [1, { "ok": true }], "error": "business data" });
        let (status, Json(value)) = respond(Ok(original.clone()));
        assert_eq!(status, StatusCode::OK, "R0");
        assert_eq!(value, original, "R0 complete success value");
        const MESSAGE: &str = r#"invalid/conflict/internal/unavailable: keep "quotes" and bytes"#;
        for (rule, error, expected_status) in [
            (
                "R1",
                ApplicationError::invalid(MESSAGE),
                StatusCode::BAD_REQUEST,
            ),
            (
                "R2",
                ApplicationError::conflict(MESSAGE),
                StatusCode::CONFLICT,
            ),
            (
                "R3",
                ApplicationError::internal(MESSAGE),
                StatusCode::INTERNAL_SERVER_ERROR,
            ),
            (
                "R4",
                ApplicationError::unavailable(MESSAGE),
                StatusCode::SERVICE_UNAVAILABLE,
            ),
        ] {
            let (status, Json(value)) = respond(Err(error));
            assert_eq!(status, expected_status, "{rule}");
            assert_eq!(
                value,
                json!({ "error": MESSAGE }),
                "{rule} exact one-field error"
            );
        }
    }

    #[tokio::test]
    async fn directory_list_flight_coalesces_concurrent_callers_and_recovers_on_leader_cancel() {
        // Decision table M4-1 / M4-2 / M4-3:
        // C1: 16 concurrent callers arrive while Leader blocks on a gate -> E1: backend called once.
        // C2: Leader is cancelled/dropped while 4 Followers wait -> E2: a Follower promotes to Leader
        //     and all 4 complete without hanging.
        // C3: Stale Leader 1 guard drops after Leader 2 installed generation 2 -> E3: Leader 2 slot
        //     remains intact.
        use super::{DirectoryFlightGuard, DirectoryListFlight};
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::sync::Notify;

        let flight = Arc::new(DirectoryListFlight::default());
        let calls = Arc::new(AtomicUsize::new(0));
        let entered = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());

        // M4-1: 16 concurrent callers collapse to 1 backend fetch.
        let leader = {
            let flight = Arc::clone(&flight);
            let calls = Arc::clone(&calls);
            let entered = Arc::clone(&entered);
            let release = Arc::clone(&release);
            tokio::spawn(async move {
                flight
                    .run(|| {
                        let calls = Arc::clone(&calls);
                        let entered = Arc::clone(&entered);
                        let release = Arc::clone(&release);
                        async move {
                            calls.fetch_add(1, Ordering::SeqCst);
                            entered.notify_one();
                            tokio::time::timeout(
                                std::time::Duration::from_secs(5),
                                release.notified(),
                            )
                            .await
                            .expect("M4-1 release signal");
                            Ok(Arc::new(Vec::new()))
                        }
                    })
                    .await
            })
        };
        tokio::time::timeout(std::time::Duration::from_secs(5), entered.notified())
            .await
            .expect("M4-1 leader entered");
        let mut handles = Vec::with_capacity(15);
        for _ in 0..15 {
            let flight = Arc::clone(&flight);
            let calls = Arc::clone(&calls);
            handles.push(tokio::spawn(async move {
                flight
                    .run(|| {
                        let calls = Arc::clone(&calls);
                        async move {
                            calls.fetch_add(1, Ordering::SeqCst);
                            Ok(Arc::new(Vec::new()))
                        }
                    })
                    .await
            }));
        }
        // On current-thread #[tokio::test], yielding polls all 15 followers
        // until they park on the Leader's watch::Receiver.
        for _ in 0..32 {
            tokio::task::yield_now().await;
        }
        release.notify_waiters();
        assert!(leader.await.unwrap().is_ok(), "M4-1 leader");
        for h in handles {
            assert!(h.await.unwrap().is_ok(), "M4-1 follower");
        }
        assert_eq!(calls.load(Ordering::SeqCst), 1, "M4-1 single backend call");

        // M4-2: Leader cancelled mid-flight while 4 Followers wait -> Followers promote cleanly.
        let cancel_calls = Arc::new(AtomicUsize::new(0));
        let cancel_entered = Arc::new(Notify::new());
        let never_release = Arc::new(Notify::new());
        let doomed = {
            let flight = Arc::clone(&flight);
            let cancel_calls = Arc::clone(&cancel_calls);
            let cancel_entered = Arc::clone(&cancel_entered);
            let never_release = Arc::clone(&never_release);
            tokio::spawn(async move {
                flight
                    .run(|| {
                        let cancel_calls = Arc::clone(&cancel_calls);
                        let cancel_entered = Arc::clone(&cancel_entered);
                        let never_release = Arc::clone(&never_release);
                        async move {
                            cancel_calls.fetch_add(1, Ordering::SeqCst);
                            cancel_entered.notify_one();
                            let _ = tokio::time::timeout(
                                std::time::Duration::from_secs(5),
                                never_release.notified(),
                            )
                            .await;
                            Ok(Arc::new(Vec::new()))
                        }
                    })
                    .await
            })
        };
        tokio::time::timeout(std::time::Duration::from_secs(5), cancel_entered.notified())
            .await
            .expect("M4-2 doomed leader entered");
        let mut followers = Vec::with_capacity(4);
        for _ in 0..4 {
            let flight = Arc::clone(&flight);
            let cancel_calls = Arc::clone(&cancel_calls);
            followers.push(tokio::spawn(async move {
                flight
                    .run(|| {
                        let cancel_calls = Arc::clone(&cancel_calls);
                        async move {
                            cancel_calls.fetch_add(1, Ordering::SeqCst);
                            Ok(Arc::new(Vec::new()))
                        }
                    })
                    .await
            }));
        }
        for _ in 0..16 {
            tokio::task::yield_now().await;
        }
        doomed.abort();
        let _ = doomed.await;
        for f in followers {
            let result = tokio::time::timeout(std::time::Duration::from_secs(2), f)
                .await
                .expect("M4-2 follower must not hang after leader cancel")
                .expect("M4-2 join");
            assert!(result.is_ok(), "M4-2 promoted follower succeeds");
        }
        assert!(
            cancel_calls.load(Ordering::SeqCst) >= 2,
            "M4-2 replacement leader executed"
        );

        // M4-3: Generation guard prevents stale Leader 1 drop from clearing Leader 2 slot.
        let guard_flight = DirectoryListFlight::default();
        let (_tx2, rx2) = tokio::sync::watch::channel(None);
        {
            let mut st = guard_flight.state.lock();
            st.next_generation = 2;
            st.in_flight = Some((2, rx2));
        }
        let stale_guard = DirectoryFlightGuard {
            flight: &guard_flight,
            generation: 1,
        };
        drop(stale_guard);
        assert_eq!(
            guard_flight
                .state
                .lock()
                .in_flight
                .as_ref()
                .map(|(g, _)| *g),
            Some(2),
            "M4-3 stale guard drop must not clear generation 2"
        );
    }
}

#[cfg(test)]
mod error_classification_tests;
