// @formal surface requirement=session.lifecycle.session_state
// @formal reason: Assignment grant, claim, renewal, expiry and capacity recovery mutate this Session
// @formal reason: candidate under the original epoch/generation laws before root CAS. This classification
// @formal reason: does not extend those laws to external Worker execution or delivery.
//! Realization-lease assignment on the Session aggregate.
//!
//! The durable `SessionRealizationLease` is Session state, and ADR-0089 D1
//! puts every lease decision -- grant, reuse, reassignment, renewal and
//! expiry -- in the aggregate, committed through the Session root CAS. This
//! module decides them over the loaded candidate only; the realization
//! executor carries out the effects the committed root then projects.
use super::realization_lease_generation_authorizes;
use super::{
    McpAttachmentError, McpRealizationClaim, ResourceActivationError, SessionAggregateCommandError,
    SessionAssignmentOperations, SessionEnvironmentEvent, SessionEnvironmentFacts,
    SessionEnvironmentRejection, SessionExecutionState, SessionRealizationLease,
    SessionResourceManifest, stable_fingerprint, transition_environment,
};
use crate::state::session_repo::needs_run_free_initial_preparation;
use awaken_lease_contract::fence::{Epoch, EpochIntegrityViolation};
use awaken_session_configuration_contract::mcp::McpAttachmentState;
use awaken_session_configuration_contract::resource::realization_lease_is_live_at;

/// Assignment result for one atomically loaded Session realization fence.
/// The aggregate applies the returned epoch in the same root-CAS commit that
/// installs the owner; callers cannot mint or reinterpret an epoch themselves.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionRealizationAssignment {
    Reuse,
    Assign {
        epoch: u64,
    },
    StaleOwnership,
    /// The persisted lease generation is untrustworthy: a lease at epoch 0,
    /// or one whose epoch has no successor when a successor is required.
    LeaseIntegrity(EpochIntegrityViolation),
}

/// Closed owner/incarnation/epoch arbitration used by the real Session root
/// mutation. `current_epoch` is `None` only when no fence has ever existed; a
/// lease that exists never carries epoch 0, so a persisted zero refuses before
/// any ownership decision, and exhaustion refuses only where a successor is
/// minted.
#[must_use]
pub const fn session_realization_assignment(
    current_epoch: Option<u64>,
    current_is_live: bool,
    same_owner: bool,
    same_runtime_incarnation: bool,
    reassign_existing_lease: bool,
) -> SessionRealizationAssignment {
    if let Some(0) = current_epoch {
        return SessionRealizationAssignment::LeaseIntegrity(EpochIntegrityViolation::ZeroGranted);
    }
    if current_is_live && !same_owner && !reassign_existing_lease {
        return SessionRealizationAssignment::StaleOwnership;
    }
    let needs_assignment = !current_is_live || !same_runtime_incarnation || reassign_existing_lease;
    if !needs_assignment {
        return SessionRealizationAssignment::Reuse;
    }
    match Epoch::successor_of_granted(current_epoch) {
        Ok(epoch) => SessionRealizationAssignment::Assign { epoch: epoch.get() },
        Err(violation) => SessionRealizationAssignment::LeaseIntegrity(violation),
    }
}

/// One Runtime asking to drive this Session's realization. The caller has
/// already validated the command shape and resolved the root's Workspace.
#[derive(Clone, Copy, Debug)]
pub struct SessionRealizationBeginRequest<'a> {
    owner_scope: &'a str,
    owner: &'a str,
    runtime_incarnation: &'a str,
    lease_expires_at_unix_ms: u64,
    reassign_existing_lease: bool,
    expected_resources: Option<&'a SessionResourceManifest>,
}

impl<'a> SessionRealizationBeginRequest<'a> {
    /// `owner_scope` is the Workspace that owns the loaded root;
    /// `reassign_existing_lease` explicitly replaces a live lease held by
    /// another logical Runtime; `expected_resources` is the exact Resource
    /// generation a guarded dispatch claimed (`None` selects the current
    /// desired state).
    #[must_use]
    pub const fn new(
        owner_scope: &'a str,
        owner: &'a str,
        runtime_incarnation: &'a str,
        lease_expires_at_unix_ms: u64,
        reassign_existing_lease: bool,
        expected_resources: Option<&'a SessionResourceManifest>,
    ) -> Self {
        Self {
            owner_scope,
            owner,
            runtime_incarnation,
            lease_expires_at_unix_ms,
            reassign_existing_lease,
            expected_resources,
        }
    }
}

/// Preparation-only realization request. Unlike [`SessionRealizationBeginRequest`],
/// it carries no `reassign_existing_lease` bit: run-free preparation can never
/// ask to preempt a live lease.
#[derive(Clone, Copy, Debug)]
pub struct SessionPreparationBeginRequest<'a> {
    owner_scope: &'a str,
    owner: &'a str,
    runtime_incarnation: &'a str,
    lease_expires_at_unix_ms: u64,
}

impl<'a> SessionPreparationBeginRequest<'a> {
    #[must_use]
    pub const fn new(
        owner_scope: &'a str,
        owner: &'a str,
        runtime_incarnation: &'a str,
        lease_expires_at_unix_ms: u64,
    ) -> Self {
        Self {
            owner_scope,
            owner,
            runtime_incarnation,
            lease_expires_at_unix_ms,
        }
    }
}

/// Move-only proof token produced exclusively by
/// [`SessionAssignmentOperations::begin_run_free_preparation`].
///
/// Because its constructor and fields are private to this module, neither Run
/// paths nor application orchestration can forge a preparation grant or pass an
/// arbitrary [`SessionRealizationLease`] into
/// [`SessionAssignmentOperations::withdraw_unused_preparation`].
///
/// ```compile_fail,E0451
/// use awaken_session_configuration_contract::resource::SessionRealizationLease;
/// use awaken_session_contract::UnissuedPreparationGrant;
/// fn cannot_forge(lease: SessionRealizationLease) -> UnissuedPreparationGrant {
///     UnissuedPreparationGrant { lease }
/// }
/// ```
///
/// ```compile_fail,E0624
/// use awaken_session_contract::SessionAggregate;
/// fn cannot_call_bare_expire(mut agg: SessionAggregate) {
///     agg.assignment().expire();
/// }
/// ```
///
/// ```compile_fail,E0308
/// use awaken_session_configuration_contract::resource::SessionRealizationLease;
/// use awaken_session_contract::SessionAggregate;
/// fn cannot_pass_raw_lease_to_withdraw(mut agg: SessionAggregate, lease: &SessionRealizationLease) {
///     let _ = agg.assignment().withdraw_unused_preparation(lease);
/// }
/// ```
#[must_use]
#[derive(Debug, PartialEq, Eq)]
pub struct UnissuedPreparationGrant {
    lease: SessionRealizationLease,
}

impl UnissuedPreparationGrant {
    #[must_use]
    pub const fn lease(&self) -> &SessionRealizationLease {
        &self.lease
    }
}

/// What the caller does after `begin`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionRealizationBegin {
    /// The live lease already belongs to this incarnation and no MCP
    /// generation awaits a claim: the root is unchanged, drive it as loaded.
    Unchanged { activate_pending_resources: bool },
    /// The root now carries the claim; commit it, then drive the committed
    /// root. `assigned` means a new owner generation was installed, so the
    /// whole frozen projection must be prepared again.
    Claimed {
        assigned: bool,
        activate_pending_resources: bool,
    },
}

/// The root's disposition of an already-issued local realization grant.
/// This is a command result, never another persisted phase or failure budget.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "disposition", rename_all = "snake_case", deny_unknown_fields)]
pub enum SessionRealizationRetirement {
    Retired {},
    Preserved {},
    Superseded {},
}

/// Mandatory local-projection action derived from a root retirement outcome.
///
/// Drivers must consume this exhaustive disposition instead of matching only
/// `SessionRealizationRetirement::Retired {}`: when an abandoned driver learns
/// the root reported `Superseded {}` (either a successor epoch or a monotonic
/// renewal of the abandoned generation), leaving its background renewal task
/// running would keep renewing an abandoned preparation lease indefinitely.
#[must_use = "every retirement outcome must explicitly decide whether to invalidate or preserve local projection state"]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LocalProjectionDisposition {
    /// Stop and drop this Worker's process-local projection and background
    /// renewal loop for the abandoned generation.
    InvalidateLocalProjection,
    /// The root explicitly preserved this live generation (e.g. an active
    /// `Running` execution, continuation, or unfinished `pending`
    /// materialization intent).
    PreserveLocalProjection,
}

impl SessionRealizationRetirement {
    /// Exhaustively map a durable retirement outcome to its mandatory local
    /// projection action. No wildcard arm is permitted.
    pub const fn local_projection_disposition(self) -> LocalProjectionDisposition {
        match self {
            Self::Retired {} | Self::Superseded {} => {
                LocalProjectionDisposition::InvalidateLocalProjection
            }
            Self::Preserved {} => LocalProjectionDisposition::PreserveLocalProjection,
        }
    }
}

/// Why `begin` refused. A refusal leaves the candidate unchanged except for
/// the three command failures, which the caller discards with the candidate.
/// `reassign` refuses with the `LeaseIntegrity` and `Assignment` subset.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum SessionRealizationBeginRejection {
    #[error(transparent)]
    Environment(SessionEnvironmentRejection),
    #[error("claimed Resource Workspace does not match the Session")]
    ResourceWorkspaceMismatch,
    #[error("claimed Resource generation is neither active nor pending")]
    ResourceGenerationNotRetained,
    #[error("Session realization ownership is stale")]
    StaleOwnership,
    /// The persisted lease generation is untrustworthy. A data-integrity
    /// failure of this Session only: permanent, never retried or reset.
    #[error("Session realization lease: {0}")]
    LeaseIntegrity(EpochIntegrityViolation),
    #[error(transparent)]
    Resources(ResourceActivationError),
    #[error(transparent)]
    Mcp(McpAttachmentError),
    #[error(transparent)]
    Assignment(SessionAggregateCommandError),
}

impl SessionAssignmentOperations<'_> {
    /// Grant or reuse the realization lease and claim what it must realize.
    ///
    /// | step | facts                                         | decision                                   |
    /// |------|-----------------------------------------------|--------------------------------------------|
    /// | B1   | `BeginRealization` refused                    | `Environment(rejection)`                   |
    /// | B2   | expected Workspace differs                    | `ResourceWorkspaceMismatch`                |
    /// | B3   | expected generation is not retained           | `ResourceGenerationNotRetained`            |
    /// | B4   | expected generation absent / not active       | activate pending Resources                 |
    /// | B5   | expected generation is the active one         | keep the active Resources                  |
    /// | B6   | assignment `StaleOwnership` / `LeaseIntegrity`| the same refusal                           |
    /// | B7   | `Reuse` and no Requested/stale MCP claim       | `Unchanged`                                |
    /// | B8   | `Reuse` with Requested MCP generations        | claim them (realization law), same lease   |
    /// | B9   | `Assign { epoch }`                            | new lease; claim Requested, Realizing and Active (recovery law) |
    /// | B10  | B8/B9 with pending Resources selected (B4)    | start the pending Resource attempt         |
    /// | B11  | B9 while Preparing / Activating               | the claim counts an initial attempt        |
    ///
    /// A restore can already own its new lease before its bytes land. On
    /// Resident, rebind an older MCP claim to that current grant even though
    /// the Session lease itself is reused; unchanged claims are not restaged.
    ///
    /// Each claim's realization id and stage key derive only from the Session,
    /// the generation and the lease, so a retried attempt claims identically.
    pub fn begin(
        &mut self,
        request: SessionRealizationBeginRequest<'_>,
        now_unix_ms: u64,
    ) -> Result<SessionRealizationBegin, SessionRealizationBeginRejection> {
        let state = &self.aggregate.state;
        transition_environment(
            SessionEnvironmentFacts::project_continuation(state, now_unix_ms),
            SessionEnvironmentEvent::BeginRealization,
        )
        .map_err(SessionRealizationBeginRejection::Environment)?;
        if let super::super::SessionEnvironmentState::Suspending {
            operation,
            suspend_phase:
                super::super::SuspendPhase::Quiescing | super::super::SuspendPhase::Uploading,
            ..
        } = &state.environment
        {
            let source_is_target = operation.realization().is_some_and(|source| {
                source.owner == request.owner
                    && source.runtime_incarnation == request.runtime_incarnation
            });
            if !source_is_target || request.reassign_existing_lease {
                // Source capture cannot change incarnation/epoch. Refuse the
                // target before a claim can fence and strand its predecessor.
                return Err(SessionRealizationBeginRejection::Environment(
                    SessionEnvironmentRejection::LeaseNotCurrent,
                ));
            }
        }
        // Retained execution carries its original generation even when a
        // later replacement is pending. Choose under this same root CAS;
        // never stage a different generation and rely on Worker rejection.
        let activate_pending_resources = match request.expected_resources {
            None => true,
            Some(expected) => {
                if expected.workspace_id != request.owner_scope {
                    return Err(SessionRealizationBeginRejection::ResourceWorkspaceMismatch);
                }
                if state.resources.retained_generation(expected.revision)
                    != Some(&expected.resources)
                {
                    return Err(SessionRealizationBeginRejection::ResourceGenerationNotRetained);
                }
                expected.revision != state.resources.active_revision()
            }
        };
        let current = state.realization.as_ref();
        let current_is_live = current.is_some_and(|lease| {
            realization_lease_is_live_at(lease.expires_at_unix_ms, now_unix_ms)
        });
        let assignment = session_realization_assignment(
            current.map(|lease| lease.epoch),
            current_is_live,
            current.is_some_and(|lease| lease.owner == request.owner),
            current.is_some_and(|lease| lease.runtime_incarnation == request.runtime_incarnation),
            request.reassign_existing_lease
                || state
                    .environment_materialization()
                    .is_some_and(|facts| facts.target_not_admitted(&state.environment))
                || matches!(
                    state.environment,
                    super::super::SessionEnvironmentState::Hibernated { .. }
                ),
        );
        // One authenticated logical owner may immediately fence its prior
        // process incarnation after restart. A different owner can do so
        // only when the claim-authenticated topology edge explicitly asks
        // Control to reassign this otherwise independent Session lease.
        let (lease, assigned) = match (assignment, current) {
            (SessionRealizationAssignment::StaleOwnership, _) => {
                return Err(SessionRealizationBeginRejection::StaleOwnership);
            }
            (SessionRealizationAssignment::LeaseIntegrity(violation), _) => {
                return Err(SessionRealizationBeginRejection::LeaseIntegrity(violation));
            }
            (SessionRealizationAssignment::Assign { .. }, _)
                if request.reassign_existing_lease
                    && current_is_live
                    && needs_run_free_initial_preparation(state)
                    && state.running_interval.is_none()
                    && state.closed_runtime_intervals.is_empty() =>
            {
                // The first Run's claim does not own outstanding initial
                // preparation. Existing Running-interval evidence marks later
                // recovery, even if the Session has returned to Activating.
                // Let initial preparation publish its exact receipt and
                // readiness. The typed deferral preserves the Run's budget.
                return Err(SessionRealizationBeginRejection::Environment(
                    SessionEnvironmentRejection::MaterializationPending,
                ));
            }
            (SessionRealizationAssignment::Assign { epoch }, _) => (
                SessionRealizationLease {
                    owner: request.owner.to_owned(),
                    runtime_incarnation: request.runtime_incarnation.to_owned(),
                    epoch,
                    expires_at_unix_ms: request.lease_expires_at_unix_ms,
                },
                true,
            ),
            (SessionRealizationAssignment::Reuse, Some(current)) => (current.clone(), false),
            // Reuse requires a live current lease.
            (SessionRealizationAssignment::Reuse, None) => {
                return Err(SessionRealizationBeginRejection::StaleOwnership);
            }
        };
        if matches!(
            state.environment,
            super::super::SessionEnvironmentState::Suspending { .. }
                | super::super::SessionEnvironmentState::Restoring { .. }
                | super::super::SessionEnvironmentState::Hibernated { .. }
        ) {
            if assigned {
                self.claim(lease, false)?;
                return Ok(SessionRealizationBegin::Claimed {
                    assigned: true,
                    activate_pending_resources: false,
                });
            }
            return Ok(SessionRealizationBegin::Unchanged {
                activate_pending_resources: false,
            });
        }
        let to_claim = state
            .mcp
            .attachments
            .iter()
            .filter_map(|attachment| {
                let stale_claim = attachment.realization.as_ref().is_some_and(|claim| {
                    claim.runtime_incarnation != lease.runtime_incarnation
                        || claim.lease_epoch != lease.epoch
                });
                match attachment.state {
                    McpAttachmentState::Requested => {
                        Some((attachment.generation.clone(), assigned))
                    }
                    McpAttachmentState::Realizing | McpAttachmentState::Active
                        if assigned || stale_claim =>
                    {
                        Some((attachment.generation.clone(), true))
                    }
                    _ => None,
                }
            })
            .collect::<Vec<_>>();
        if !assigned && to_claim.is_empty() {
            return Ok(SessionRealizationBegin::Unchanged {
                activate_pending_resources,
            });
        }
        let session_id = state.session_id.clone();
        let counted = assigned
            && matches!(
                state.execution,
                SessionExecutionState::Preparing | SessionExecutionState::Activating
            );
        if activate_pending_resources && state.resources.pending.is_some() {
            self.aggregate
                .resources()
                .start_attempt()
                .map_err(SessionRealizationBeginRejection::Resources)?;
        }
        for (generation, recovery) in to_claim {
            let claim = McpRealizationClaim {
                realization_id: stable_fingerprint(&(
                    &session_id,
                    &generation,
                    &lease.runtime_incarnation,
                    lease.epoch,
                )),
                runtime_incarnation: lease.runtime_incarnation.clone(),
                lease_epoch: lease.epoch,
                lease_expires_at_unix_ms: lease.expires_at_unix_ms,
                stage_idempotency_key: format!(
                    "stage:{}:{}:{}:{}",
                    session_id,
                    generation.attachment_id().0,
                    generation.version(),
                    lease.epoch
                ),
            };
            let mut mcp = self.aggregate.mcp();
            if recovery {
                mcp.claim_recovery(&generation, claim)
            } else {
                mcp.claim_realization(&generation, claim)
            }
            .map_err(SessionRealizationBeginRejection::Mcp)?;
        }
        self.claim(lease, counted)?;
        Ok(SessionRealizationBegin::Claimed {
            assigned,
            activate_pending_resources,
        })
    }
}

impl SessionAssignmentOperations<'_> {
    /// Persist the already-admitted initial-preparation request monotonically.
    pub fn request_run_free_preparation(&mut self) -> Result<bool, SessionAggregateCommandError> {
        if self.aggregate.state.is_terminal() || self.aggregate.state.has_active_activities() {
            return Err(SessionAggregateCommandError::PreparationNotReady);
        }
        let previous = self
            .aggregate
            .state
            .realization_progress
            .run_free_initial_preparation;
        self.aggregate
            .state
            .realization_progress
            .run_free_initial_preparation = true;
        Ok(!previous)
    }

    /// Install a new exact successor owner generation. A counted initial
    /// attempt clears its predecessor's failure fields in the same operation.
    /// A persisted lease at epoch 0 refuses as `LeaseIntegrity`, and so does
    /// an exhausted one a new generation would succeed.
    pub fn claim(
        &mut self,
        lease: SessionRealizationLease,
        count_initial_attempt: bool,
    ) -> Result<(), SessionAggregateCommandError> {
        let state = &mut self.aggregate.state;
        if let Some(SessionRealizationLease { epoch: 0, .. }) = state.realization {
            return Err(SessionAggregateCommandError::LeaseIntegrity(
                EpochIntegrityViolation::ZeroGranted,
            ));
        }
        let expected_epoch = successor_epoch(state.realization.as_ref());
        let same = state
            .realization
            .as_ref()
            .is_some_and(|old| realization_lease_generation_authorizes(&lease, old));
        if lease.owner.trim().is_empty()
            || lease.runtime_incarnation.trim().is_empty()
            || lease.epoch == 0
            || (same && count_initial_attempt)
            || (same
                && state
                    .realization
                    .as_ref()
                    .is_some_and(|old| lease.expires_at_unix_ms < old.expires_at_unix_ms))
        {
            return Err(SessionAggregateCommandError::InvalidLeaseGeneration);
        }
        if !same && expected_epoch?.get() != lease.epoch {
            return Err(SessionAggregateCommandError::InvalidLeaseGeneration);
        }
        if count_initial_attempt
            && !matches!(
                state.execution,
                SessionExecutionState::Preparing | SessionExecutionState::Activating
            )
        {
            return Err(SessionAggregateCommandError::PreparationNotReady);
        }
        let attempts = if count_initial_attempt {
            state
                .realization_progress
                .attempts
                .checked_add(1)
                .ok_or(SessionAggregateCommandError::AttemptCounterExhausted)?
        } else {
            state.realization_progress.attempts
        };
        if count_initial_attempt {
            state.realization_progress.attempts = attempts;
            state.realization_progress.last_error = None;
            state.realization_progress.last_error_code = None;
            state.realization_progress.failed_at_unix_ms = None;
            state.realization_progress.failure_source_run_id = None;
            state.realization_progress.uncounted_failures = 0;
        }
        state.realization = Some(lease);
        Ok(())
    }

    /// Install the next owner generation for `owner`/`runtime_incarnation`
    /// unconditionally, the way a terminal-cleanup claimant takes over a
    /// terminal Session whatever lease it last carried. Returns the installed
    /// lease; with the predecessor read before the call it is exactly what
    /// [`Self::restore_predecessor`] needs to compensate this one write.
    ///
    /// | step | facts                                        | decision                                      |
    /// |------|----------------------------------------------|-----------------------------------------------|
    /// | R1   | no lease was ever granted                    | install epoch 1                               |
    /// | R2   | current epoch `n` (live or expired, any owner)| install epoch `n + 1`                         |
    /// | R3   | current epoch `u64::MAX` or persisted 0      | `LeaseIntegrity`, root unchanged              |
    /// | R4   | owner or incarnation is blank                | `Assignment(InvalidLeaseGeneration)`, unchanged |
    ///
    /// The installed lease counts no initial attempt: reassignment never
    /// clears a predecessor's failure fields.
    pub fn reassign(
        &mut self,
        owner: &str,
        runtime_incarnation: &str,
        lease_expires_at_unix_ms: u64,
    ) -> Result<SessionRealizationLease, SessionRealizationBeginRejection> {
        let epoch = successor_epoch(self.aggregate.state.realization.as_ref())?;
        let lease = SessionRealizationLease {
            owner: owner.to_owned(),
            runtime_incarnation: runtime_incarnation.to_owned(),
            epoch: epoch.get(),
            expires_at_unix_ms: lease_expires_at_unix_ms,
        };
        self.claim(lease.clone(), false)?;
        Ok(lease)
    }

    /// Renew only the selected generation and never regress its expiry.
    pub fn renew(
        &mut self,
        lease: SessionRealizationLease,
    ) -> Result<(), SessionAggregateCommandError> {
        let state = &mut self.aggregate.state;
        let Some(current) = &state.realization else {
            return Err(SessionAggregateCommandError::MissingIncumbentLease);
        };
        if !realization_lease_generation_authorizes(&lease, current)
            || lease.expires_at_unix_ms < current.expires_at_unix_ms
        {
            return Err(SessionAggregateCommandError::InvalidLeaseRenewal);
        }
        if !state.is_terminal() {
            let mut mcp = state.mcp.clone();
            mcp.extend_active_realization_leases(
                &lease.runtime_incarnation,
                lease.epoch,
                lease.expires_at_unix_ms,
            )
            .map_err(|error| SessionAggregateCommandError::ProjectionLease(error.to_string()))?;
            state.mcp = mcp;
        }
        state.realization = Some(lease);
        Ok(())
    }

    /// Extend projections from this root's current selected lease, without
    /// accepting caller-authored owner, epoch, or expiry coordinates.
    pub fn refresh_projection_leases(&mut self) -> Result<(), McpAttachmentError> {
        let state = &mut self.aggregate.state;
        let lease = state
            .realization
            .as_ref()
            .ok_or(McpAttachmentError::StaleRealizationClaim)?;
        let mut next = state.mcp.clone();
        next.extend_active_realization_leases(
            &lease.runtime_incarnation,
            lease.epoch,
            lease.expires_at_unix_ms,
        )?;
        state.mcp = next;
        Ok(())
    }

    /// Record a failed effect and its stable class code, without changing the
    /// selected lease identity.
    pub fn record_failure(
        &mut self,
        reason: String,
        code: Option<String>,
        now: u64,
        source_run_id: Option<awaken_agent_contract::agent::run::Id>,
    ) {
        let progress = &mut self.aggregate.state.realization_progress;
        progress.last_error = Some(reason);
        progress.last_error_code = code;
        progress.failed_at_unix_ms = Some(now);
        progress.failure_source_run_id = source_run_id.map(Box::new);
    }

    /// Count one failed effect of an assignment that counted no initial
    /// attempt, so Run-free preparation and Running/Rescheduling recovery
    /// are bounded by the same realization budget as initial realization.
    ///
    /// | execution                 | not-ready | effect                 |
    /// |---------------------------|-----------|------------------------|
    /// | Preparing / Activating    | any       | unchanged (claim counted) |
    /// | any other                 | true      | unchanged (deferral)   |
    /// | any other                 | false     | count + 1              |
    ///
    /// Returns the resulting count; overflow is refused, never wrapped.
    pub fn note_uncounted_failure(
        &mut self,
        not_ready: bool,
    ) -> Result<u32, SessionAggregateCommandError> {
        let state = &mut self.aggregate.state;
        let counted = matches!(
            state.execution,
            SessionExecutionState::Preparing | SessionExecutionState::Activating
        );
        let progress = &mut state.realization_progress;
        if counted || not_ready {
            return Ok(progress.uncounted_failures);
        }
        progress.uncounted_failures = progress
            .uncounted_failures
            .checked_add(1)
            .ok_or(SessionAggregateCommandError::AttemptCounterExhausted)?;
        Ok(progress.uncounted_failures)
    }

    /// Refund exactly one counted capacity refusal, without allowing underflow.
    pub fn refund_capacity_attempt(&mut self) -> Result<(), SessionAggregateCommandError> {
        let progress = &mut self.aggregate.state.realization_progress;
        progress.attempts = progress
            .attempts
            .checked_sub(1)
            .ok_or(SessionAggregateCommandError::MissingCapacityAttempt)?;
        Ok(())
    }
}

/// Closed boolean facts read from one atomically loaded Session root when
/// deciding whether an unissued run-free preparation lease may be withdrawn.
///
/// All fields stay private inside the aggregate module; callers construct via
/// named `const` transitions so no boolean axis can be transposed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PreparationWithdrawalFacts {
    admits_realization_effects: bool,
    is_terminal: bool,
    has_current_lease: bool,
    lease_matches_asserted: bool,
    current_already_expired_same_generation: bool,
    is_run_free_preparation_candidate: bool,
    has_active_activities: bool,
    is_running: bool,
    has_running_interval: bool,
    has_pending_materialization: bool,
}

impl PreparationWithdrawalFacts {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            admits_realization_effects: true,
            is_terminal: false,
            has_current_lease: false,
            lease_matches_asserted: false,
            current_already_expired_same_generation: false,
            is_run_free_preparation_candidate: false,
            has_active_activities: false,
            is_running: false,
            has_running_interval: false,
            has_pending_materialization: false,
        }
    }

    #[must_use]
    pub const fn with_admits_realization_effects(mut self, value: bool) -> Self {
        self.admits_realization_effects = value;
        self
    }

    #[must_use]
    pub const fn with_terminal(mut self, value: bool) -> Self {
        self.is_terminal = value;
        self
    }

    #[must_use]
    pub const fn with_current_lease(
        mut self,
        has_current_lease: bool,
        lease_matches_asserted: bool,
        current_already_expired_same_generation: bool,
    ) -> Self {
        self.has_current_lease = has_current_lease;
        self.lease_matches_asserted = lease_matches_asserted;
        self.current_already_expired_same_generation = current_already_expired_same_generation;
        self
    }

    #[must_use]
    pub const fn with_run_free_preparation_candidate(mut self, value: bool) -> Self {
        self.is_run_free_preparation_candidate = value;
        self
    }

    #[must_use]
    pub const fn with_active_run_state(
        mut self,
        has_active_activities: bool,
        is_running: bool,
        has_running_interval: bool,
        has_pending_materialization: bool,
    ) -> Self {
        self.has_active_activities = has_active_activities;
        self.is_running = is_running;
        self.has_running_interval = has_running_interval;
        self.has_pending_materialization = has_pending_materialization;
        self
    }
}

impl Default for PreparationWithdrawalFacts {
    fn default() -> Self {
        Self::new()
    }
}

/// Pure withdrawal decision for an unissued run-free preparation lease.
///
/// | Rule | facts                                                                | decision   |
/// |------|----------------------------------------------------------------------|------------|
/// | W1   | `!admits_realization_effects` or `is_terminal`                       | Preserved  |
/// | W2   | no current lease                                                     | Superseded |
/// | W3   | `is_running` or `has_running_interval` or `has_pending_materialization` | Preserved  |
/// | W4   | already expired (expiry 0) for same generation                       | Retired    |
/// | W5   | current lease differs from `asserted`                                | Superseded |
/// | W6   | exact unissued preparation lease with no Running/pending takeover    | Retired    |
///
/// Safety: if a concurrent Run has already transitioned the Session into
/// `Running` / opened `running_interval` or persisted an unfinished
/// `environment_materialization.pending` intent, the lease is preserved so
/// background preparation never fences an active Run or orphans a pending
/// `Create` intent.
///
/// Liveness: if a Run only opened an activity while the Session is still in
/// `Preparing`/`Activating` (`!is_running && !has_running_interval &&
/// !has_pending_materialization`), the Run's `SessionResumeReq` (`reassign=true`)
/// is blocked on `MaterializationPending` until this unissued preparation lease
/// is closed, so retiring it unblocks the Run immediately.
#[must_use]
pub const fn session_preparation_withdrawal_decision(
    facts: PreparationWithdrawalFacts,
) -> SessionRealizationRetirement {
    if !facts.admits_realization_effects || facts.is_terminal {
        return SessionRealizationRetirement::Preserved {};
    }
    if !facts.has_current_lease {
        return SessionRealizationRetirement::Superseded {};
    }
    if facts.is_running || facts.has_running_interval || facts.has_pending_materialization {
        return SessionRealizationRetirement::Preserved {};
    }
    if facts.current_already_expired_same_generation {
        return SessionRealizationRetirement::Retired {};
    }
    if !facts.lease_matches_asserted {
        return SessionRealizationRetirement::Superseded {};
    }
    SessionRealizationRetirement::Retired {}
}

/// Observed root facts for retiring an issued ordinary lease via
/// [`SessionAssignmentOperations::retire_issued`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IssuedRetirementFacts {
    admits_realization_effects: bool,
    is_terminal: bool,
    has_current_lease: bool,
    lease_matches_asserted: bool,
    current_already_expired_same_generation: bool,
    has_pending_materialization_for_lease: bool,
    has_active_run: bool,
}

impl IssuedRetirementFacts {
    /// Construct conservative defaults (preserving unless explicitly enabled).
    #[must_use]
    pub const fn new() -> Self {
        Self {
            admits_realization_effects: false,
            is_terminal: false,
            has_current_lease: false,
            lease_matches_asserted: false,
            current_already_expired_same_generation: false,
            has_pending_materialization_for_lease: false,
            has_active_run: false,
        }
    }

    #[must_use]
    pub const fn with_admits_realization_effects(mut self, value: bool) -> Self {
        self.admits_realization_effects = value;
        self
    }

    #[must_use]
    pub const fn with_terminal(mut self, value: bool) -> Self {
        self.is_terminal = value;
        self
    }

    #[must_use]
    pub const fn with_current_lease(
        mut self,
        has_current_lease: bool,
        lease_matches_asserted: bool,
        current_already_expired_same_generation: bool,
    ) -> Self {
        self.has_current_lease = has_current_lease;
        self.lease_matches_asserted = lease_matches_asserted;
        self.current_already_expired_same_generation = current_already_expired_same_generation;
        self
    }

    #[must_use]
    pub const fn with_active_work(
        mut self,
        has_pending_materialization_for_lease: bool,
        has_active_run: bool,
    ) -> Self {
        self.has_pending_materialization_for_lease = has_pending_materialization_for_lease;
        self.has_active_run = has_active_run;
        self
    }
}

impl Default for IssuedRetirementFacts {
    fn default() -> Self {
        Self::new()
    }
}

/// Pure retirement decision for an exact issued ordinary grant.
///
/// Preserves continuation/closed phases, terminal roots, any live lease
/// currently owning an unfinished `environment_materialization.pending` intent,
/// and any live lease while an active Run is executing (`has_active_run`:
/// active activities, `Running`, or open runtime interval). Already-expired
/// same-generation leases remain replayable as `Retired` so post-failure local
/// projection invalidation still succeeds without mutating the root.
#[must_use]
pub const fn session_issued_retirement_decision(
    facts: IssuedRetirementFacts,
) -> SessionRealizationRetirement {
    if !facts.admits_realization_effects {
        return SessionRealizationRetirement::Preserved {};
    }
    if !facts.has_current_lease {
        return SessionRealizationRetirement::Superseded {};
    }
    if facts.current_already_expired_same_generation {
        return SessionRealizationRetirement::Retired {};
    }
    if facts.is_terminal || facts.has_pending_materialization_for_lease || facts.has_active_run {
        return SessionRealizationRetirement::Preserved {};
    }
    if !facts.lease_matches_asserted {
        return SessionRealizationRetirement::Superseded {};
    }
    SessionRealizationRetirement::Retired {}
}

/// Whether a realization failure closes the current lease generation.
///
/// During a retryable initial realization (`retry_initial == true`), a live
/// lease that already persisted an unfinished `environment_materialization.pending`
/// intent for its exact generation must remain reusable by the same Worker
/// incarnation so retry can idempotently replay that exact `effect_id`; expiring
/// it would force a successor epoch whose `effect_id` mismatches `pending` and
/// permanently deadlocks on `MaterializationPending`.
#[must_use]
pub const fn session_failure_lease_should_expire(
    retry_initial: bool,
    has_pending_materialization_for_current_lease: bool,
) -> bool {
    !(retry_initial && has_pending_materialization_for_current_lease)
}

fn has_pending_materialization_for_lease(
    state: &crate::state::PersistedSession,
    lease: &SessionRealizationLease,
) -> bool {
    state
        .environment_materialization
        .as_deref()
        .and_then(|facts| facts.pending())
        .and_then(|intent| intent.realization())
        .is_some_and(|owner| realization_lease_generation_authorizes(lease, owner))
}

impl SessionAssignmentOperations<'_> {
    /// Begin realization exclusively for a run-free preparation candidate.
    ///
    /// Checks `is_run_free_preparation_candidate()` inside the aggregate before
    /// minting or reusing any lease, forbids `reassign_existing_lease`, and
    /// returns the move-only [`UnissuedPreparationGrant`] required by
    /// [`Self::withdraw_unused_preparation`].
    pub fn begin_run_free_preparation(
        &mut self,
        request: SessionPreparationBeginRequest<'_>,
        now_unix_ms: u64,
    ) -> Result<(SessionRealizationBegin, UnissuedPreparationGrant), SessionRealizationBeginRejection>
    {
        if !self.aggregate.state.is_run_free_preparation_candidate() {
            return Err(SessionRealizationBeginRejection::Assignment(
                SessionAggregateCommandError::PreparationNotReady,
            ));
        }
        // Once an active activity already shares the root with a live
        // realization lease, run-free preparation must not silently `Reuse`
        // that live lease; an unbound or expired root remains claimable for
        // initial preparation (e.g. M4 memory preparation).
        if self.aggregate.state.has_active_activities()
            && self
                .aggregate
                .state
                .realization
                .as_ref()
                .is_some_and(|lease| {
                    realization_lease_is_live_at(lease.expires_at_unix_ms, now_unix_ms)
                })
        {
            return Err(SessionRealizationBeginRejection::Assignment(
                SessionAggregateCommandError::PreparationNotReady,
            ));
        }
        let begin = self.begin(
            SessionRealizationBeginRequest::new(
                request.owner_scope,
                request.owner,
                request.runtime_incarnation,
                request.lease_expires_at_unix_ms,
                false,
                None,
            ),
            now_unix_ms,
        )?;
        let lease = self
            .aggregate
            .state
            .realization
            .clone()
            .ok_or(SessionRealizationBeginRejection::StaleOwnership)?;
        Ok((begin, UnissuedPreparationGrant { lease }))
    }

    /// Withdraw only an unissued run-free preparation grant through the
    /// aggregate's single lease-invariants boundary. Accepts only the sealed
    /// [`UnissuedPreparationGrant`] minted by [`Self::begin_run_free_preparation`].
    /// If a concurrent Run has already taken over the Session or any
    /// `environment_materialization` intent is pending, the lease is preserved.
    pub fn withdraw_unused_preparation(
        &mut self,
        grant: &UnissuedPreparationGrant,
    ) -> SessionRealizationRetirement {
        let asserted = &grant.lease;
        let state = &self.aggregate.state;
        let current = state.realization.as_ref();
        let current_already_expired_same_generation = current.is_some_and(|lease| {
            lease.expires_at_unix_ms == 0
                && realization_lease_generation_authorizes(asserted, lease)
        });
        let has_pending_materialization = state
            .environment_materialization
            .as_deref()
            .and_then(|facts| facts.pending())
            .is_some();
        let decision = session_preparation_withdrawal_decision(
            PreparationWithdrawalFacts::new()
                .with_admits_realization_effects(state.environment.admits_realization_effects())
                .with_terminal(state.is_terminal())
                .with_current_lease(
                    current.is_some(),
                    current == Some(asserted),
                    current_already_expired_same_generation,
                )
                .with_run_free_preparation_candidate(state.is_run_free_preparation_candidate())
                .with_active_run_state(
                    state.has_active_activities(),
                    state.execution == SessionExecutionState::Running,
                    state.running_interval.is_some(),
                    has_pending_materialization,
                ),
        );
        if decision == (SessionRealizationRetirement::Retired {})
            && !current_already_expired_same_generation
        {
            self.expire();
        }
        decision
    }

    /// Close the current lease generation on realization failure when doing so
    /// cannot strand an unfinished `environment_materialization.pending` intent
    /// owned by this exact generation during retry.
    pub fn close_for_failure(&mut self, retry_initial: bool) -> bool {
        let has_pending = self
            .aggregate
            .state
            .realization
            .as_ref()
            .is_some_and(|lease| {
                has_pending_materialization_for_lease(&self.aggregate.state, lease)
            });
        if session_failure_lease_should_expire(retry_initial, has_pending) {
            self.expire();
            true
        } else {
            false
        }
    }

    /// Retire only the exact issued ordinary grant. Continuation and terminal
    /// cleanup retain their source; a monotonic renewal is already a different
    /// observation; a live lease owning an unfinished `pending` materialization
    /// intent is preserved so its epoch-bound `effect_id` is never stranded.
    /// The caller commits Retired through the same root CAS as Suspend intent,
    /// without recording a failed effect or spending budget.
    pub fn retire_issued(
        &mut self,
        asserted: &SessionRealizationLease,
    ) -> SessionRealizationRetirement {
        let state = &self.aggregate.state;
        let current = state.realization.as_ref();
        let current_already_expired_same_generation = current.is_some_and(|lease| {
            lease.expires_at_unix_ms == 0
                && realization_lease_generation_authorizes(asserted, lease)
        });
        let has_pending_for_lease = has_pending_materialization_for_lease(state, asserted);
        // Only a Run that has already entered `Running` or opened its
        // `running_interval` owns this live lease. While still in
        // `Preparing`/`Activating` with `running_interval == None` and no
        // `pending` materialization intent, a waiting Run (`reassign=true`) is
        // blocked on `MaterializationPending` until run-free preparation
        // retires this lease.
        let has_active_run =
            state.execution == SessionExecutionState::Running || state.running_interval.is_some();
        let decision = session_issued_retirement_decision(
            IssuedRetirementFacts::new()
                .with_admits_realization_effects(state.environment.admits_realization_effects())
                .with_terminal(state.is_terminal())
                .with_current_lease(
                    current.is_some(),
                    current == Some(asserted),
                    current_already_expired_same_generation,
                )
                .with_active_work(has_pending_for_lease, has_active_run),
        );
        if decision == (SessionRealizationRetirement::Retired {})
            && !current_already_expired_same_generation
        {
            self.expire();
        }
        decision
    }

    /// Close the current disposable assignment while retaining its generation.
    /// Kept private to the aggregate so every external caller passes through a
    /// guarded lease-lifecycle decision (`withdraw_unused_preparation`,
    /// `retire_issued`, or `close_for_failure`).
    fn expire(&mut self) {
        if let Some(lease) = &mut self.aggregate.state.realization {
            lease.expires_at_unix_ms = 0;
        }
    }
}

impl SessionAssignmentOperations<'_> {
    /// Compensate only the claimant's exact generation after authority
    /// withdrawal. A predecessor whose persisted generation is untrustworthy
    /// (epoch 0, or no successor) refuses as `LeaseIntegrity`.
    pub fn restore_predecessor(
        &mut self,
        attempted: &SessionRealizationLease,
        predecessor: Option<SessionRealizationLease>,
    ) -> Result<(), SessionAggregateCommandError> {
        let state = &mut self.aggregate.state;
        if state.realization.as_ref() != Some(attempted) {
            return Err(SessionAggregateCommandError::StaleCompensation);
        }
        if successor_epoch(predecessor.as_ref())?.get() != attempted.epoch {
            return Err(SessionAggregateCommandError::InvalidPredecessor);
        }
        state.realization = predecessor;
        Ok(())
    }
}

/// The generation the next grant mints over `current`: the aggregate's one
/// classification of its persisted lease generation, through the lease
/// contract's granted-successor law. No lease mints the first generation; a
/// lease at epoch 0 or with no successor is a data-integrity failure.
fn successor_epoch(
    current: Option<&SessionRealizationLease>,
) -> Result<Epoch, SessionAggregateCommandError> {
    Epoch::successor_of_granted(current.map(|lease| lease.epoch))
        .map_err(SessionAggregateCommandError::LeaseIntegrity)
}

/// The aggregate's one projection of its command failures onto a begin or
/// reassignment refusal: a lease-generation integrity failure keeps its own
/// permanent class, every other command failure is an `Assignment` refusal.
impl From<SessionAggregateCommandError> for SessionRealizationBeginRejection {
    fn from(error: SessionAggregateCommandError) -> Self {
        match error {
            SessionAggregateCommandError::LeaseIntegrity(violation) => {
                Self::LeaseIntegrity(violation)
            }
            error => Self::Assignment(error),
        }
    }
}
