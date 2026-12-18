// @formal entrypoint session_realization.concurrent_drivers_preserve_one_owner_fence
// @formal entrypoint session_realization.renewal_preserves_owner_incarnation_epoch_and_expiry_fence
// @formal evidence session_realization.concurrent_phase_drivers_are_serialized_per_session
// @formal evidence session_realization.publication_excludes_staged_retired_generation
//! Immutable realization commands, projections and exact receipt vocabulary.
//! Control roles remain at the parent boundary; no state authority moves.

use super::{
    McpGenerationRef, McpRealizationReceipt, ObservedSessionRealizationLease, RunError,
    SessionRealizationControlFailure, SessionRealizationEffectFailure, SessionRealizationLease,
    SessionRealizationLeaseReceipt, StageMcpAttachment,
};
/// Exact durable Session projection consumed by local and remote realization.
/// A Worker may cache it only as rebuildable execution input; the Session
/// aggregate remains the sole authority.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct FrozenSessionProjection {
    pub workspace_id: String,
    pub revision: crate::SessionRevision,
    pub baseline: crate::SessionBaseline,
    /// Exact executable publication selected by the frozen baseline. This is a
    /// rebuildable Coordinator projection delivered to an authority-store-free
    /// Worker, never a second persisted Session or Agent authority.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_publication: Option<awaken_runtime_contract::ExecutableAgentSnapshot>,
    #[serde(default)]
    pub environment: crate::SessionEnvironmentState,
    /// Exact root-owned original materialization facts, never a Worker cache truth.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub environment_materialization:
        Option<Box<awaken_session_contract::SessionEnvironmentMaterialization>>,
    #[serde(default)]
    pub resource_revision: u64,
    pub resources: crate::ResolvedSessionResources,
    /// Prior active generation for an in-flight physical replacement. New
    /// Coordinators always include it; absence is accepted only for legacy
    /// same-generation projections and never authorizes guessing from a Worker
    /// cache.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_resource_manifest: Option<crate::SessionResourceManifest>,
    #[serde(default)]
    pub tools: crate::SessionToolConfiguration,
    pub mcp: Vec<crate::SessionMcpAttachment>,
    /// Materialized, rebuildable view of `baseline.transcript_prefix`. These
    /// messages remain request-only and are never persisted as Thread truth.
    #[serde(default)]
    pub request_context: Vec<awaken_agent_contract::agent::message::Message>,
    /// The Registry-recorded process end of the Worker incarnation that holds
    /// the Resident source, when the Coordinator could read one
    /// ([`crate::BoundSourceEnd`]). A rebuildable Coordinator projection, never
    /// Session truth; absent means unrecorded, and older Coordinators omit it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bound_source_end: Option<crate::BoundSourceEnd>,
}

/// The two valid installation intents for a complete frozen projection.
/// Invalid partial combinations are unrepresentable at the application port.
#[derive(Clone, Debug, PartialEq)]
pub enum SessionProjectionInstallMode {
    /// Install dispatch facts before durable enqueue; no realization authority
    /// or physical Environment adoption is implied.
    Dispatch,
    /// Install the exact realization fence and optionally perform the Stage
    /// effects selected by the canonical realization driver.
    Realization {
        lease: ObservedSessionRealizationLease,
        prepare_session: bool,
    },
}

impl SessionProjectionInstallMode {
    /// Whether this installation materializes the Session execution context.
    #[must_use]
    pub const fn prepares_session(&self) -> bool {
        match self {
            Self::Dispatch => true,
            Self::Realization {
                prepare_session, ..
            } => *prepare_session,
        }
    }

    /// Whether a resident Environment binding must be adopted after prepare.
    #[must_use]
    pub const fn adopts_resident_environment(&self) -> bool {
        matches!(
            self,
            Self::Realization {
                prepare_session: true,
                ..
            }
        )
    }

    /// Exact realization fence carried by the mode, when one exists.
    #[must_use]
    pub const fn realization_lease(&self) -> Option<&crate::SessionRealizationLease> {
        match self {
            Self::Dispatch => None,
            Self::Realization { lease, .. } => Some(&lease.lease),
        }
    }
}

/// Whether decoding a frozen Resource transition can execute physical effects.
///
/// This is the sole compatibility decision for projections written before
/// `previous_resource_manifest` existed. New projections always carry both
/// aggregate-authored generations; callers that may perform Resource effects
/// must require them. Validation-only recovery may accept a bound legacy
/// projection as an already-installed no-op, but must not pass that transition
/// to a physical effect port.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FrozenResourceTransitionUse {
    ApplyEffects,
    ValidateInstalled,
}

impl FrozenSessionProjection {
    /// Read original provenance for cold observation; cleanup grants remain
    /// separate. Domain failures are mapped at this existing realization port.
    pub fn materializing_effect_fence(
        &self,
        session_id: &str,
    ) -> Result<awaken_provisioning_contract::SandboxEffectFence, crate::RunError> {
        use awaken_session_contract::SessionEnvironmentReceiptError as Error;
        awaken_session_contract::SessionEnvironmentMaterialization::materializing_effect_fence(
            self.environment_materialization.as_deref(),
            session_id,
        )
        .map_err(|error| match error {
            Error::MaterializationUnknown => crate::RunError::unavailable_classified(
                "session_terminal_unmaterialized_origin_missing",
                error.to_string(),
            ),
            Error::RealizationStale => crate::RunError::unavailable_classified(
                "session_terminal_unmaterialized_origin_lease_missing",
                error.to_string(),
            ),
            _ => crate::RunError::classified(
                "session_terminal_unmaterialized_origin_incompatible",
                error.to_string(),
            ),
        })
    }

    #[must_use]
    pub fn session_init(&self) -> crate::SessionInit {
        crate::SessionInit {
            workspace_id: self.workspace_id.clone(),
            agent_id: self.baseline.agent_id.clone(),
            delegate_ids: self.baseline.delegate_ids.clone(),
            tools: Some(self.tools.clone()),
            resource_revision: self.resource_revision,
            resources: self.resources.clone(),
            model: Some(self.baseline.execution_model_ref.clone()),
            runtime: self.baseline.runtime.clone(),
            environment: self.baseline.environment.clone(),
        }
    }

    /// Decode the one aggregate-authored Resource transition for this frozen
    /// projection. The typed use keeps legacy validation separate from any
    /// effect-capable path without exposing a boolean compatibility switch.
    pub fn resource_transition(
        &self,
        transition_use: FrozenResourceTransitionUse,
    ) -> Result<crate::SessionResourceTransition, crate::RunError> {
        let desired = crate::SessionResourceManifest::at_revision(
            self.workspace_id.clone(),
            self.resource_revision,
            self.resources.clone(),
        );
        let previous = match &self.previous_resource_manifest {
            Some(previous) => previous.clone(),
            None if self.environment.binding().is_none() => {
                // A legacy never-materialized projection has no physical prior
                // generation. Empty→desired is conservative and lets a newly
                // created/deferred Environment realize the complete manifest.
                crate::SessionResourceManifest::at_revision(
                    self.workspace_id.clone(),
                    0,
                    crate::ResolvedSessionResources::default(),
                )
            }
            None if transition_use == FrozenResourceTransitionUse::ValidateInstalled => {
                desired.clone()
            }
            None => {
                return Err(crate::RunError::unavailable_classified(
                    "session_resource_transition_missing",
                    "durable Session Environment recovery requires the prior Resource generation",
                ));
            }
        };
        crate::SessionResourceTransition::new(previous, desired)
            .map_err(|error| crate::RunError::bad_request(error.to_string()))
    }
}

/// local-process identities are mapped to these strings at the authenticated
/// application edge; the aggregate never imports their protocol vocabulary.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SessionRealizationTarget {
    pub owner: String,
    pub runtime_incarnation: String,
    pub lease_expires_at_unix_ms: u64,
    /// Explicitly replace a live lease owned by another logical Runtime.
    /// Only a topology edge holding the current execution claim may set this;
    /// ordinary application callers leave it false and therefore cannot steal
    /// a live Session projection. Lease extension is a separate exact-fence
    /// command and can never be smuggled through this assignment value.
    /// An explicit reassignment also advances the same owner's epoch: normal
    /// Work retirement may already have closed it in the same process.
    #[serde(default)]
    pub reassign_existing_lease: bool,
}

impl SessionRealizationTarget {
    /// The original command-shape/time guard, not a lease or reassignment grant.
    pub fn validate_at(&self, now_ms: u64) -> Result<(), SessionRealizationControlFailure> {
        if self.owner.trim().is_empty()
            || self.runtime_incarnation.trim().is_empty()
            || !awaken_session_configuration_contract::resource::realization_lease_is_live_at(
                self.lease_expires_at_unix_ms,
                now_ms,
            )
        {
            return Err(SessionRealizationControlFailure::Invalid(
                "Runtime owner/incarnation and a future lease expiry are required".into(),
            ));
        }
        Ok(())
    }

    /// Drain may continue an already-owned terminal root, including its
    /// expired generation retry. It may not acquire another root's obligation.
    /// The caller supplies the original predecessor at uncertain-CAS readback.
    pub fn admits_terminal_cleanup_generation(
        &self,
        worker: &awaken_worker_contract::WorkerSnapshot,
        prior: Option<&SessionRealizationLease>,
    ) -> bool {
        match worker.state {
            awaken_worker_contract::WorkerState::Ready => true,
            awaken_worker_contract::WorkerState::Draining => prior.is_some_and(|lease| {
                lease.owner == self.owner && lease.runtime_incarnation == self.runtime_incarnation
            }),
            _ => false,
        }
    }

    /// Match this claimed target against one observed Registry roster, retaining
    /// exact incarnation, current time, protocol and immutable manifest checks.
    /// This pure projection performs no query and grants no Root lease.
    pub fn worker_from_registry_observation(
        &self,
        workers: Vec<awaken_worker_contract::RegisteredWorker>,
        now: u64,
    ) -> Result<Option<awaken_worker_contract::WorkerSnapshot>, SessionRealizationControlFailure>
    {
        let mut matching = workers
            .into_iter()
            .filter(|registered| registered.snapshot.identity.worker_id == self.owner);
        let Some(registered) = matching.next() else {
            return Ok(None);
        };
        if matching.next().is_some() {
            return Err(SessionRealizationControlFailure::Unavailable(
                "Worker observation source returned duplicate logical owners".into(),
            ));
        }
        let worker = registered.snapshot;
        let fingerprint = worker
            .manifest
            .fingerprint()
            .map_err(|error| SessionRealizationControlFailure::Unavailable(error.to_string()))?;
        // A realization is held by a live incarnation that is serving or
        // finishing work; this context adds the lease bound, the exact
        // incarnation, the capability fingerprint and the protocol floor.
        let serving = match worker.standing(now) {
            awaken_worker_contract::WorkerStanding::Ready
            | awaken_worker_contract::WorkerStanding::Draining => true,
            awaken_worker_contract::WorkerStanding::Starting
            | awaken_worker_contract::WorkerStanding::Quiesced
            | awaken_worker_contract::WorkerStanding::Expired
            | awaken_worker_contract::WorkerStanding::Dead => false,
        };
        if !serving
            || worker.identity.lease_owner() != self.runtime_incarnation
            || self.lease_expires_at_unix_ms > worker.expires_at_ms
            || fingerprint != worker.capability_fingerprint
            || !worker.manifest.supports_current_runtime_protocol()
        {
            return Ok(None);
        }
        Ok(Some(worker))
    }
}

#[cfg(kani)]
use awaken_lease_contract::fence::EpochIntegrityViolation;
#[cfg(kani)]
use awaken_session_contract::{
    IssuedRetirementFacts, PreparationWithdrawalFacts, SessionRealizationAssignment,
    SessionRealizationRetirement, session_failure_lease_should_expire,
    session_issued_retirement_decision, session_preparation_withdrawal_decision,
    session_realization_assignment,
};

#[cfg(kani)]
/// @obligation session_realization.concurrent_drivers_preserve_one_owner_fence
#[kani::proof]
fn session_realization_assignment_never_shares_a_live_foreign_owner_or_reuses_an_epoch() {
    let has_current = kani::any::<bool>();
    let current_epoch = has_current.then(kani::any::<u64>);
    let current_is_live = kani::any::<bool>();
    let same_owner = kani::any::<bool>();
    let same_runtime_incarnation = kani::any::<bool>();
    let reassign = kani::any::<bool>();
    let decision = session_realization_assignment(
        current_epoch,
        current_is_live,
        same_owner,
        same_runtime_incarnation,
        reassign,
    );

    // A persisted zero is never a lease generation: it refuses before any
    // ownership decision, whatever the other facts.
    if current_epoch == Some(0) {
        assert_eq!(
            decision,
            SessionRealizationAssignment::LeaseIntegrity(EpochIntegrityViolation::ZeroGranted)
        );
        return;
    }
    if current_is_live && !same_owner && !reassign {
        assert_eq!(decision, SessionRealizationAssignment::StaleOwnership);
    }
    if let SessionRealizationAssignment::Assign { epoch } = decision {
        match current_epoch {
            None => assert_eq!(epoch, 1),
            Some(previous) => {
                assert!(previous < u64::MAX);
                assert_eq!(epoch, previous + 1);
            }
        }
    }
    if decision == SessionRealizationAssignment::Reuse {
        assert!(current_is_live);
        assert!(same_owner);
        assert!(same_runtime_incarnation);
        assert!(!reassign);
    }
    // A claim-authenticated continuation cannot inherit a locally retired
    // generation even when both logical owner and process incarnation match.
    // This checks every u64 epoch, including exhaustion, in the production
    // assignment kernel; it does not model HTTP ordering or physical cleanup.
    if reassign {
        assert!(matches!(
            decision,
            SessionRealizationAssignment::Assign { .. }
                | SessionRealizationAssignment::LeaseIntegrity(EpochIntegrityViolation::Exhausted)
        ));
    }
    // Once a failed nonterminal assignment is expired in the Session root,
    // even the same Host incarnation must advance its locally closed epoch.
    // Prove progress as well as no-reuse across the entire u64 epoch domain;
    // exhaustion is the sole terminal alternative to a successor assignment.
    if !current_is_live {
        assert_eq!(
            decision,
            match current_epoch {
                None => SessionRealizationAssignment::Assign { epoch: 1 },
                Some(u64::MAX) =>
                    SessionRealizationAssignment::LeaseIntegrity(EpochIntegrityViolation::Exhausted,),
                Some(epoch) => SessionRealizationAssignment::Assign { epoch: epoch + 1 },
            }
        );
    }
}

#[cfg(kani)]
/// @obligation session_realization.concurrent_drivers_preserve_one_owner_fence
#[kani::proof]
fn preparation_withdrawal_never_expires_active_run_or_pending_materialization() {
    let admits_realization_effects = kani::any::<bool>();
    let is_terminal = kani::any::<bool>();
    let has_current_lease = kani::any::<bool>();
    let lease_matches_asserted = kani::any::<bool>();
    let current_already_expired_same_generation = kani::any::<bool>();
    let is_run_free_preparation_candidate = kani::any::<bool>();
    let has_active_activities = kani::any::<bool>();
    let is_running = kani::any::<bool>();
    let has_running_interval = kani::any::<bool>();
    let has_pending_materialization = kani::any::<bool>();

    let decision = session_preparation_withdrawal_decision(
        PreparationWithdrawalFacts::new()
            .with_admits_realization_effects(admits_realization_effects)
            .with_terminal(is_terminal)
            .with_current_lease(
                has_current_lease,
                lease_matches_asserted,
                current_already_expired_same_generation,
            )
            .with_run_free_preparation_candidate(is_run_free_preparation_candidate)
            .with_active_run_state(
                has_active_activities,
                is_running,
                has_running_interval,
                has_pending_materialization,
            ),
    );

    if !admits_realization_effects || is_terminal {
        assert_eq!(decision, SessionRealizationRetirement::Preserved {});
        return;
    }
    if !has_current_lease {
        assert_eq!(decision, SessionRealizationRetirement::Superseded {});
        return;
    }
    // Safety: any Running/running-interval takeover or persisted pending
    // materialization intent must unconditionally preserve the current lease.
    // Liveness: an exact unissued grant in Preparing/Activating (even if a
    // waiting Run opened an activity) retires so the Run is not deadlocked on
    // MaterializationPending.
    if is_running || has_running_interval || has_pending_materialization {
        assert_eq!(decision, SessionRealizationRetirement::Preserved {});
        return;
    }
    if current_already_expired_same_generation || lease_matches_asserted {
        assert_eq!(decision, SessionRealizationRetirement::Retired {});
    } else {
        assert_eq!(decision, SessionRealizationRetirement::Superseded {});
    }
}

#[cfg(kani)]
/// @obligation session_realization.concurrent_drivers_preserve_one_owner_fence
#[kani::proof]
fn issued_retirement_never_expires_live_lease_with_active_run_or_pending_materialization() {
    let admits_realization_effects = kani::any::<bool>();
    let is_terminal = kani::any::<bool>();
    let has_current_lease = kani::any::<bool>();
    let lease_matches_asserted = kani::any::<bool>();
    let current_already_expired_same_generation = kani::any::<bool>();
    let has_pending_materialization_for_lease = kani::any::<bool>();
    let has_active_run = kani::any::<bool>();

    let decision = session_issued_retirement_decision(
        IssuedRetirementFacts::new()
            .with_admits_realization_effects(admits_realization_effects)
            .with_terminal(is_terminal)
            .with_current_lease(
                has_current_lease,
                lease_matches_asserted,
                current_already_expired_same_generation,
            )
            .with_active_work(has_pending_materialization_for_lease, has_active_run),
    );

    if !admits_realization_effects {
        assert_eq!(decision, SessionRealizationRetirement::Preserved {});
        return;
    }
    if !has_current_lease {
        assert_eq!(decision, SessionRealizationRetirement::Superseded {});
        return;
    }
    if current_already_expired_same_generation {
        assert_eq!(decision, SessionRealizationRetirement::Retired {});
        return;
    }
    if is_terminal || has_pending_materialization_for_lease || has_active_run {
        assert_eq!(decision, SessionRealizationRetirement::Preserved {});
        return;
    }
    if lease_matches_asserted {
        assert_eq!(decision, SessionRealizationRetirement::Retired {});
    } else {
        assert_eq!(decision, SessionRealizationRetirement::Superseded {});
    }
}

#[cfg(kani)]
/// @obligation session_realization.concurrent_drivers_preserve_one_owner_fence
#[kani::proof]
fn abandoned_ordinary_preparation_always_invalidates_local_projection() {
    use awaken_session_contract::LocalProjectionDisposition;

    let has_current_lease = kani::any::<bool>();
    let lease_matches_asserted = kani::any::<bool>();
    let current_already_expired_same_generation = kani::any::<bool>();

    let decision = session_issued_retirement_decision(
        IssuedRetirementFacts::new()
            .with_admits_realization_effects(true)
            .with_terminal(false)
            .with_current_lease(
                has_current_lease,
                lease_matches_asserted,
                current_already_expired_same_generation,
            )
            .with_active_work(false, false),
    );
    // In every non-terminal, non-Running, non-pending ordinary state, retirement
    // never preserves an abandoned preparation's local renewal loop.
    assert_eq!(
        decision.local_projection_disposition(),
        LocalProjectionDisposition::InvalidateLocalProjection
    );
}

#[cfg(kani)]
/// @obligation session_realization.concurrent_drivers_preserve_one_owner_fence
#[kani::proof]
fn retryable_failure_never_expires_lease_owning_pending_materialization() {
    let retry_initial = kani::any::<bool>();
    let has_pending = kani::any::<bool>();
    let should_expire = session_failure_lease_should_expire(retry_initial, has_pending);
    if retry_initial && has_pending {
        assert!(!should_expire);
    } else {
        assert!(should_expire);
    }
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "phase", rename_all = "snake_case")]
pub enum SessionRealizationAction {
    /// A root-authored nonterminal Environment instruction, whose full input
    /// already exists in the accompanying frozen projection.
    Continue {
        instruction: awaken_session_contract::SessionEnvironmentInstruction,
    },
    /// The exact predecessor may be invalidated locally; no physical effect
    /// or installation is authorized by a released directive.
    Released,
    /// Realize the frozen Environment/Resources and stage every exact MCP
    /// request. `prepare_session` is the exact execution-materialization bit;
    /// MCP-only hot updates must not recreate an already-live environment.
    Stage {
        prepare_session: bool,
        #[serde(default)]
        mcp_stages: Vec<StageMcpAttachment>,
    },
    /// Durable activation has committed. Publish and drain only these exact
    /// generations before acknowledging the effect back to Control.
    Publish {
        #[serde(default)]
        publish: Vec<McpGenerationRef>,
        #[serde(default)]
        drain: Vec<McpGenerationRef>,
    },
    /// Every required projection acknowledgement is durable.
    Complete,
}

impl SessionRealizationAction {
    /// Whether this phase materializes the Session itself (a preparation Stage).
    #[must_use]
    pub const fn prepares_session(&self) -> bool {
        matches!(
            self,
            Self::Stage {
                prepare_session: true,
                ..
            }
        )
    }
}

/// Secret-free next action returned after every successful Control phase.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct SessionRealizationDirective {
    pub projection: FrozenSessionProjection,
    #[serde(flatten)]
    pub authority: SessionRealizationLeaseReceipt,
    pub action: SessionRealizationAction,
}

/// One root-owned initial-preparation obligation assigned to a registered
/// Worker. The directive carries the existing exact realization lease; this
/// value is only a transport envelope, never a second persisted work item.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct SessionPreparationAssignment {
    pub session_id: crate::SessionId,
    pub directive: SessionRealizationDirective,
}

impl SessionRealizationDirective {
    /// Relative time is observation metadata, not phase progress.
    #[must_use]
    pub fn same_progress_as(&self, previous: &Self) -> bool {
        self.projection == previous.projection
            && self.authority.lease == previous.authority.lease
            && self.action == previous.action
    }
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct BeginSessionRealization {
    pub session_id: crate::SessionId,
    pub target: SessionRealizationTarget,
    /// Exact manifest decoded from a live guarded dispatch, never a browser
    /// hint. Unclaimed Control realization selects the current desired state.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_resources: Option<crate::SessionResourceManifest>,
}

impl BeginSessionRealization {
    pub fn validate_at(&self, now_ms: u64) -> Result<(), SessionRealizationControlFailure> {
        if self.session_id.as_str().trim().is_empty() {
            return Err(SessionRealizationControlFailure::Invalid(
                "Session id is required".into(),
            ));
        }
        self.target.validate_at(now_ms)
    }
}

/// Extend one already-authoritative realization lease without replaying the
/// projection/phase protocol. The asserted lease is the caller's exact fence;
/// Control may return a monotonic same-epoch successor but can never change its
/// owner, Runtime incarnation, or epoch.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct RenewSessionRealization {
    pub session_id: crate::SessionId,
    pub asserted_lease: SessionRealizationLease,
    pub requested_expires_at_unix_ms: u64,
}

impl RenewSessionRealization {
    /// Sample the caller's trusted clock only after identity and monotonicity
    /// pass, preserving the original short-circuit order without owning a clock.
    pub fn validate_with_time(
        &self,
        now_ms: impl FnOnce() -> u64,
    ) -> Result<(), SessionRealizationControlFailure> {
        if self.session_id.as_str().trim().is_empty()
            || self.asserted_lease.owner.trim().is_empty()
            || self.asserted_lease.runtime_incarnation.trim().is_empty()
            || self.requested_expires_at_unix_ms < self.asserted_lease.expires_at_unix_ms
            || !awaken_session_configuration_contract::resource::realization_lease_is_live_at(
                self.requested_expires_at_unix_ms,
                now_ms(),
            )
        {
            return Err(SessionRealizationControlFailure::Invalid(
                "Session id, exact asserted lease, and a monotonic future expiry are required"
                    .into(),
            ));
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct ActivateSessionRealization {
    pub session_id: crate::SessionId,
    pub lease: SessionRealizationLease,
    /// Exact Resource generation prepared by the Stage effect. `None` means
    /// this was an MCP-only phase and must not settle an independently pending
    /// Resource transition.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prepared_resource_revision: Option<u64>,
    #[serde(default)]
    pub mcp_receipts: Vec<McpRealizationReceipt>,
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct AcknowledgeSessionRealization {
    pub session_id: crate::SessionId,
    pub lease: SessionRealizationLease,
    #[serde(default)]
    pub published: Vec<McpGenerationRef>,
    #[serde(default)]
    pub drained: Vec<McpGenerationRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub continuation: Option<SessionContinuationReceipt>,
}

/// Observations of the existing Environment laws. This wire envelope holds no
/// phase or retry authority; only the Session root applies these receipts.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "effect", content = "receipt", rename_all = "snake_case")]
pub enum SessionContinuationReceipt {
    Quiesced(crate::QuiescenceReceipt),
    Checkpointed(crate::CheckpointReceipt),
    SourceReleasePrepared(crate::SourceReleasePreparedReceipt),
    SourceDisposed(crate::SourceDisposedReceipt),
    Restored(crate::RestoreReceipt),
    ExpiredCheckpointDeleted { checkpoint_id: String },
}

/// A Worker reports that its claimed Run-free preparation finished locally
/// under `lease`; the Session root decides whether its Work is released.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FinishSessionPreparation {
    pub session_id: crate::SessionId,
    pub lease: SessionRealizationLease,
}

/// Ask the existing Session root whether an issued local grant may be closed.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RetireSessionRealization {
    pub session_id: crate::SessionId,
    pub lease: SessionRealizationLease,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct FailSessionRealization {
    pub session_id: crate::SessionId,
    pub lease: SessionRealizationLease,
    /// Exact Resource generation whose preparation failed, when this failure
    /// crossed the Resource effect boundary. MCP-only failures leave pending
    /// Resource work untouched.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prepared_resource_revision: Option<u64>,
    /// Retryable effects retain desired state and expire this lease. Permanent
    /// failures, or retryable failures after the persisted budget is exhausted,
    /// enter the existing terminal failure path.
    #[serde(default)]
    pub retryable: bool,
    /// The retryable report is no failure but a request-local "not yet": the
    /// environment backend had no room (ADR-0092), or the provider is still
    /// provisioning within its own deadline (ADR-0015). It consumes no attempt
    /// of the persisted budget. The wire keeps the historical member name;
    /// absent means `false`.
    #[serde(
        rename = "capacity_unavailable",
        default,
        skip_serializing_if = "std::ops::Not::not"
    )]
    pub not_ready: bool,
    /// Exact claimed Run that drove the failed effect, when one exists.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_run_id: Option<awaken_agent_contract::agent::run::Id>,
    pub reason: String,
    /// Stable class code of the failed effect (its `RunError` code). Absent
    /// from a Worker that predates it; the reason alone is then recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
}

/// Exact active or pending Resource target authorized by one Session realization lease.
/// The Workspace is intentionally absent: the Session root adds it only after
/// matching this untrusted transport value to its retained generation and target.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "kind", content = "target", rename_all = "snake_case")]
pub enum SessionResourceMaterializationTarget {
    Input(Box<crate::ResolvedInput>),
    Skill(crate::ResolvedSkillBinding),
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionResourceMaterializationIntent {
    session_id: crate::SessionId,
    resource_revision: u64,
    target: SessionResourceMaterializationTarget,
    lease: SessionRealizationLease,
}

impl SessionResourceMaterializationIntent {
    pub fn try_new(
        session_id: impl Into<crate::SessionId>,
        resource_revision: u64,
        input: crate::ResolvedInput,
        lease: SessionRealizationLease,
    ) -> Result<Self, String> {
        let session_id = session_id.into();
        if session_id.as_str().trim().is_empty() || resource_revision == 0 {
            return Err(
                "Session Resource materialization intent requires identity and revision".into(),
            );
        }
        Ok(Self {
            session_id,
            resource_revision,
            target: SessionResourceMaterializationTarget::Input(Box::new(input)),
            lease,
        })
    }

    pub fn try_new_skill(
        session_id: impl Into<crate::SessionId>,
        resource_revision: u64,
        binding: crate::ResolvedSkillBinding,
        lease: SessionRealizationLease,
    ) -> Result<Self, String> {
        let session_id = session_id.into();
        if session_id.as_str().trim().is_empty() || resource_revision == 0 {
            return Err(
                "Session Resource materialization intent requires identity and revision".into(),
            );
        }
        Ok(Self {
            session_id,
            resource_revision,
            target: SessionResourceMaterializationTarget::Skill(binding),
            lease,
        })
    }

    #[must_use]
    pub fn session_id(&self) -> &crate::SessionId {
        &self.session_id
    }

    #[must_use]
    pub const fn resource_revision(&self) -> u64 {
        self.resource_revision
    }

    #[must_use]
    pub const fn target(&self) -> &SessionResourceMaterializationTarget {
        &self.target
    }

    #[must_use]
    pub const fn lease(&self) -> &SessionRealizationLease {
        &self.lease
    }
}

#[derive(Debug, thiserror::Error)]
pub enum SessionRealizationDriveError {
    #[error(transparent)]
    Effect(#[from] SessionRealizationEffectFailure),
    #[error(transparent)]
    Control(#[from] SessionRealizationControlFailure),
    #[error("Session realization phase protocol did not converge")]
    DidNotConverge,
}

impl From<RunError> for SessionRealizationDriveError {
    fn from(error: RunError) -> Self {
        Self::Effect(error.into())
    }
}

/// Preserve an effect's exact kind/code/message, or the Control disposition,
/// when an application presents the existing phase protocol as a Run failure.
impl From<SessionRealizationDriveError> for RunError {
    fn from(error: SessionRealizationDriveError) -> Self {
        match error {
            SessionRealizationDriveError::Effect(error) => error.into(),
            SessionRealizationDriveError::Control(error) => error.into(),
            SessionRealizationDriveError::DidNotConverge => {
                Self::unavailable("Session realization did not converge")
            }
        }
    }
}

#[cfg(test)]
mod worker_observation_tests {
    use super::SessionRealizationTarget;
    use awaken_worker_contract::{
        CURRENT_RUNTIME_PROTOCOL_VERSION, RegisteredWorker, VersionRange, WorkerIdentity,
        WorkerManifest, WorkerSnapshot, WorkerState,
    };

    fn registered(state: WorkerState, expires_at_ms: u64) -> RegisteredWorker {
        let manifest = WorkerManifest {
            runtime_protocol: VersionRange::exact(CURRENT_RUNTIME_PROTOCOL_VERSION),
            ..WorkerManifest::default()
        };
        RegisteredWorker {
            snapshot: WorkerSnapshot {
                identity: WorkerIdentity::new("worker", "boot", 1),
                state,
                capability_fingerprint: manifest.fingerprint().unwrap(),
                manifest,
                in_flight: 0,
                warm_environment_shapes: Default::default(),
                credential_observations: Default::default(),
                acp_capability_observations: Default::default(),
                expires_at_ms,
            },
            heartbeat_sequence: 0,
            observation_sequence: 0,
            registered_at_ms: 0,
            heartbeat_at_ms: 0,
            drain_deadline_ms: None,
            process_exit: None,
            create_ledger: None,
            source_retention: Default::default(),
        }
    }

    fn target(lease_expires_at_unix_ms: u64) -> SessionRealizationTarget {
        SessionRealizationTarget {
            owner: "worker".into(),
            runtime_incarnation: WorkerIdentity::new("worker", "boot", 1).lease_owner(),
            lease_expires_at_unix_ms,
            reassign_existing_lease: false,
        }
    }

    #[test]
    fn realization_worker_is_a_serving_standing_plus_this_context() {
        // Standing: only Ready and Draining serve a realization; a lapsed lease
        // (Expired) or Dead never does. Context rows: L the requested lease must
        // end no later than the Registry lease; I the exact incarnation; F the
        // persisted fingerprint; P the current protocol floor.
        let now = 100;
        for (state, live, serving) in [
            (WorkerState::Starting, true, false),
            (WorkerState::Ready, true, true),
            (WorkerState::Draining, true, true),
            (WorkerState::Quiesced, true, false),
            (WorkerState::Dead, true, false),
            (WorkerState::Ready, false, false),
            (WorkerState::Draining, false, false),
        ] {
            let expires = if live { 200 } else { now };
            let observed = target(expires)
                .worker_from_registry_observation(vec![registered(state, expires)], now)
                .unwrap();
            assert_eq!(observed.is_some(), serving, "{state:?} live={live}");
        }
        let ready = || registered(WorkerState::Ready, 200);
        assert!(
            target(201)
                .worker_from_registry_observation(vec![ready()], now)
                .unwrap()
                .is_none(),
            "L lease beyond the Registry lease"
        );
        let mut other = target(150);
        other.runtime_incarnation = WorkerIdentity::new("worker", "boot", 2).lease_owner();
        assert!(
            other
                .worker_from_registry_observation(vec![ready()], now)
                .unwrap()
                .is_none(),
            "I another incarnation"
        );
        let mut forged = ready();
        forged.snapshot.capability_fingerprint = "sha256:other".into();
        assert!(
            target(150)
                .worker_from_registry_observation(vec![forged], now)
                .unwrap()
                .is_none(),
            "F fingerprint mismatch"
        );
        let mut legacy = ready();
        legacy.snapshot.manifest.runtime_protocol = VersionRange::ANY;
        legacy.snapshot.capability_fingerprint = legacy.snapshot.manifest.fingerprint().unwrap();
        assert!(
            target(150)
                .worker_from_registry_observation(vec![legacy], now)
                .unwrap()
                .is_none(),
            "P protocol floor"
        );
    }
}

#[cfg(test)]
mod failure_report_compatibility {
    use super::*;

    #[derive(Debug, PartialEq, serde::Serialize, serde::Deserialize)]
    struct LegacyFailureReport {
        session_id: crate::SessionId,
        lease: SessionRealizationLease,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        prepared_resource_revision: Option<u64>,
        #[serde(default)]
        retryable: bool,
        #[serde(
            rename = "capacity_unavailable",
            default,
            skip_serializing_if = "std::ops::Not::not"
        )]
        not_ready: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        source_run_id: Option<awaken_agent_contract::agent::run::Id>,
        reason: String,
    }

    #[test]
    fn the_optional_failure_class_is_compatible_in_both_report_directions() {
        // Cause/effect table: C1 a new Worker reports its class to an old
        // Control -> the original struct decoder reads every original field
        // and ignores the additive code; C2 an old Worker omits the class ->
        // new Control defaults it to None and preserves the original fields.
        let report = FailSessionRealization {
            session_id: "compatibility".into(),
            lease: SessionRealizationLease {
                owner: "worker".into(),
                runtime_incarnation: "worker:1".into(),
                epoch: 1,
                expires_at_unix_ms: 200,
            },
            prepared_resource_revision: None,
            retryable: true,
            not_ready: false,
            source_run_id: None,
            reason: "mcp server `offline`: connection refused".into(),
            code: Some("mcp_connection_failed".into()),
        };
        let mut wire = serde_json::to_value(&report).unwrap();
        let old: LegacyFailureReport = serde_json::from_value(wire.clone()).unwrap();
        wire.as_object_mut().unwrap().remove("code");
        assert_eq!(
            serde_json::to_value(&old).unwrap(),
            wire,
            "C1 every old field unchanged"
        );
        let decoded: FailSessionRealization = serde_json::from_value(wire).unwrap();
        assert_eq!(
            decoded,
            FailSessionRealization {
                code: None,
                ..report
            },
            "C2 default only the new field"
        );
    }
}

#[cfg(test)]
mod command_validation_tests {
    use super::*;

    fn target() -> SessionRealizationTarget {
        SessionRealizationTarget {
            owner: "worker".into(),
            runtime_incarnation: "worker/boot".into(),
            lease_expires_at_unix_ms: 11,
            reassign_existing_lease: false,
        }
    }

    #[test]
    fn target_and_begin_shape_checks_preserve_error_order_and_do_not_authorize_reassignment() {
        // The moved guards are pure command-value rules, not Root/Registry
        // admission. Cause graph is OR of blank owner, blank incarnation and
        // exhausted expiry; single-invalid rows give each cause independence.
        // T5 combines failures. Both reassignment spellings have identical
        // shape results; only the original Root/claim may authorize reassignment.
        let invalid = SessionRealizationControlFailure::Invalid(
            "Runtime owner/incarnation and a future lease expiry are required".into(),
        );
        for (rule, owner, incarnation, expiry, now, valid) in [
            ("T0", "worker", "boot", 11, 10, true),
            ("T1", " ", "boot", 11, 10, false),
            ("T2", "worker", " ", 11, 10, false),
            ("T3 exact expiry", "worker", "boot", 10, 10, false),
            ("T4 expired", "worker", "boot", 9, 10, false),
            ("T5 combined", "", "", 0, 10, false),
            ("T6 maximum", "worker", "boot", u64::MAX, u64::MAX - 1, true),
        ] {
            for reassign in [false, true] {
                let value = SessionRealizationTarget {
                    owner: owner.into(),
                    runtime_incarnation: incarnation.into(),
                    lease_expires_at_unix_ms: expiry,
                    reassign_existing_lease: reassign,
                };
                assert_eq!(
                    value.validate_at(now),
                    if valid { Ok(()) } else { Err(invalid.clone()) },
                    "{rule}/{reassign}"
                );
            }
        }
        // B1 empty Session has priority even when target is bad. B2 a named
        // Session delegates to the same Target rule; B0 remains valid.
        let mut begin = BeginSessionRealization {
            session_id: "session".into(),
            target: target(),
            expected_resources: None,
        };
        assert!(begin.validate_at(10).is_ok(), "B0");
        begin.session_id = " ".into();
        begin.target.owner.clear();
        assert_eq!(
            begin.validate_at(10),
            Err(SessionRealizationControlFailure::Invalid(
                "Session id is required".into()
            )),
            "B1"
        );
        begin.session_id = "session".into();
        assert_eq!(begin.validate_at(10), Err(invalid), "B2");
    }

    #[test]
    fn renewal_preserves_identity_monotonicity_and_strict_expiry_without_a_new_epoch_rule() {
        // R0/R1 permit extension or exact live equality; R2 isolates expiry
        // regression; R3/R4 isolate the authority clock boundary; R5-R7 isolate
        // required identities. R8 preserves the original shape-only scope:
        // epoch validity still belongs to Root's exact-fence transition.
        let invalid = SessionRealizationControlFailure::Invalid(
            "Session id, exact asserted lease, and a monotonic future expiry are required".into(),
        );
        // The trusted sample is lazy: R2/R5-R7 reject without touching the
        // original Clock; the remaining rows sample once at the expiry guard.
        for (rule, session, owner, incarnation, prior, requested, now, epoch, valid, samples) in [
            ("R0", "session", "worker", "boot", 11, 12, 10, 1, true, 1),
            (
                "R1 equality",
                "session",
                "worker",
                "boot",
                11,
                11,
                10,
                1,
                true,
                1,
            ),
            (
                "R2 regression",
                "session",
                "worker",
                "boot",
                12,
                11,
                10,
                1,
                false,
                0,
            ),
            (
                "R3 boundary",
                "session",
                "worker",
                "boot",
                10,
                10,
                10,
                1,
                false,
                1,
            ),
            (
                "R4 expired",
                "session",
                "worker",
                "boot",
                9,
                9,
                10,
                1,
                false,
                1,
            ),
            ("R5", " ", "worker", "boot", 11, 12, 10, 1, false, 0),
            ("R6", "session", " ", "boot", 11, 12, 10, 1, false, 0),
            ("R7", "session", "worker", " ", 11, 12, 10, 1, false, 0),
            (
                "R8 shape only",
                "session",
                "worker",
                "boot",
                11,
                12,
                10,
                0,
                true,
                1,
            ),
        ] {
            let value = RenewSessionRealization {
                session_id: session.into(),
                asserted_lease: SessionRealizationLease {
                    owner: owner.into(),
                    runtime_incarnation: incarnation.into(),
                    epoch,
                    expires_at_unix_ms: prior,
                },
                requested_expires_at_unix_ms: requested,
            };
            let observed = std::cell::Cell::new(0);
            let result = value.validate_with_time(|| {
                observed.set(observed.get() + 1);
                now
            });
            assert_eq!(observed.get(), samples, "{rule} lazy trusted clock");
            assert_eq!(
                result,
                if valid { Ok(()) } else { Err(invalid.clone()) },
                "{rule}"
            );
        }
    }
}
