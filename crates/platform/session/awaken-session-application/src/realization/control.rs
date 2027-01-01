// @formal entrypoint session_realization.concurrent_phase_drivers_are_serialized_per_session
// @formal entrypoint session_realization.publication_excludes_staged_retired_generation
// @formal evidence session_realization.renewal_preserves_owner_incarnation_epoch_and_expiry_fence
//! Durable realization and terminal-cleanup control state machine.

use super::*;
use crate::mutation::ROOT_CAS_ATTEMPTS;
use awaken_session_application_contract::ExecutableProjectionAdmission;
use awaken_session_execution_contract::{
    AcknowledgeSessionRealization, ActivateSessionRealization, FailSessionRealization,
    RenewSessionRealization, SessionRealizationControl, SessionRealizationLeaseReceipt,
    SessionRealizationTarget,
};
use std::collections::BTreeSet;
use tracing::Instrument as _;

/// Apply one validated activation to the candidate root: commit the prepared
/// Resource generation, activate every realizing MCP generation, refresh the
/// projection leases and begin obsolete drains. Returns whether the root
/// changed and must be committed; the aggregate decides each transition.
fn apply_activation(
    session: &mut SessionAggregate,
    expected: Vec<StageMcpAttachment>,
    prepared_pending_resources: bool,
    prepared_legacy_resources: bool,
) -> Result<bool, SessionRealizationControlFailure> {
    let needs_activation_commit = prepared_pending_resources
        || prepared_legacy_resources
        || session
            .mcp
            .attachments
            .iter()
            .any(|attachment| attachment.state == McpAttachmentState::Realizing);
    if !needs_activation_commit {
        return Ok(false);
    }
    if prepared_pending_resources {
        session.resources().commit().map_err(unavailable)?;
    }
    if prepared_legacy_resources {
        session.resources().adopt_legacy_active();
    }
    for request in expected {
        let attachment = session
            .mcp
            .attachments
            .iter()
            .find(|attachment| &attachment.generation == request.generation.generation())
            .ok_or(SessionRealizationControlFailure::NotReady)?;
        if attachment.state == McpAttachmentState::Realizing {
            session
                .mcp()
                .activate(request.generation.generation(), &request.realization_id)
                .map_err(unavailable)?;
        }
    }
    // Durable authority advances without rewriting the completed physical
    // receipt. Runtime publication uses that exact receipt under its live
    // same-generation Session lease, so continual heartbeats cannot starve
    // the Stage -> Publish -> Complete transition.
    session
        .assignment()
        .refresh_projection_leases()
        .map_err(unavailable)?;
    session.mcp().begin_obsolete_drains().map_err(unavailable)?;
    // Initial creation remains non-visible until publication acknowledgement.
    // A hot mutation belongs to an already-idle Session, so keep that lifecycle
    // status while its new generation is unacknowledged; a failed replacement
    // must not turn the established Session into a failed create.
    if !session.execution.admits_activity() {
        session
            .lifecycle()
            .transition_execution(SessionExecutionState::Activating)
            .map_err(unavailable)?;
    }
    Ok(true)
}

impl SessionRealizations {
    async fn current_preparation_admission(
        &self,
        session_id: &awaken_session_types::SessionId,
        directive: &SessionRealizationDirective,
        target: &SessionRealizationTarget,
    ) -> Result<(PersistedSession, bool), SessionRealizationControlFailure> {
        let current_root = self
            .mutations
            .repository()
            .get(session_id)
            .await
            .map_err(repository_control)?;
        let admitted = match self
            .execution_admission
            .worker_for_target(target, self.clock.now_ms())
            .await?
        {
            Some(worker) => {
                worker.state == awaken_worker_contract::WorkerState::Ready
                    && current_root.revision == directive.projection.revision
                    && current_root.is_run_free_preparation_candidate()
                    && directive.authority.lease.owner == target.owner
                    && directive.authority.lease.runtime_incarnation == target.runtime_incarnation
                    && verify_lease(
                        &current_root,
                        &directive.authority.lease,
                        self.clock.now_ms(),
                    )
                    .is_ok()
                    && awaken_worker_contract::can_claim(
                        &worker.manifest,
                        &self
                            .execution_admission
                            .placement
                            .requirements(&current_root)?,
                    )
                    .is_ok()
            }
            None => false,
        };
        Ok((current_root, admitted))
    }

    /// Monotonic, idempotent demand on the one Session root. Product callers
    /// can request Worker preparation after creation or after an upgrade; the
    /// Worker polls only this retained intent and never receives a model Run.
    pub async fn request_run_free_initial_preparation(
        &self,
        session_id: &awaken_session_types::SessionId,
    ) -> Result<PersistedSession, SessionRealizationControlFailure> {
        let mutations = &self.mutations;
        for attempt in 0..ROOT_CAS_ATTEMPTS {
            let owner_scope = mutations
                .owner(session_id)
                .await
                .map_err(mutation_control)?;
            let mut session = mutations
                .session_aggregate(session_id)
                .await
                .map_err(repository_control)?;
            if session
                .realization_progress()
                .run_free_initial_preparation()
            {
                return Ok(session.into_snapshot());
            }
            if !session.placement_class().is_some_and(
                awaken_session_contract::SessionPlacementClass::supports_run_free_initial_preparation,
            ) {
                return Err(SessionRealizationControlFailure::Invalid(
                    "run-free preparation requires a non-self-hosted registered Worker Session"
                        .into(),
                ));
            }
            if session.is_terminal() || session.has_active_activities() {
                return Err(SessionRealizationControlFailure::NotReady);
            }
            if !session.needs_initial_realization_recovery() {
                // An already-completed historical Session needs no new work;
                // the caller must assess its actual Environment/MCP facts.
                return Ok(session.into_snapshot());
            }
            session
                .assignment()
                .request_run_free_preparation()
                .map_err(unavailable)?;
            match mutations
                .commit_session_snapshot_with_outcome(
                    &owner_scope,
                    session,
                    "request-run-free-initial-preparation",
                    Vec::new(),
                )
                .await
            {
                Ok(commit) => {
                    self.lifecycle.request_reconciliation();
                    return Ok(commit.into_session());
                }
                Err(SessionMutationError::Conflict) if attempt + 1 < ROOT_CAS_ATTEMPTS => {
                    continue;
                }
                Err(SessionMutationError::Conflict) => {
                    return Err(SessionRealizationControlFailure::Conflict);
                }
                Err(error) => return Err(unavailable(error)),
            }
        }
        Err(SessionRealizationControlFailure::Conflict)
    }

    #[cfg(feature = "test-support")]
    async fn observe_realization_root(
        &self,
        point: &'static str,
        id: &awaken_session_types::SessionId,
    ) {
        use awaken_session_execution_contract::realization_observation as observation;
        if observation::enabled() {
            let root = match self.mutations.repository().get(id).await {
                Ok(root) => root,
                Err(error) => {
                    observation::checkpoint(
                        point,
                        id,
                        serde_json::json!({"read_error": error.to_string()}),
                    )
                    .await;
                    return;
                }
            };
            let attachments = root
                .mcp
                .attachments
                .iter()
                .map(|a| {
                    serde_json::json!({
                        "key": observation::generation_observation_key(&a.generation),
                        "state": a.state, "ack": a.publication_acknowledged,
                        "claim": a.realization,
                    })
                })
                .collect::<Vec<_>>();
            observation::checkpoint(
                point,
                id,
                serde_json::json!({
                    "revision": root.revision.0, "created": root.created_at_unix_ms,
                    "updated": root.updated_at_unix_ms, "lease": root.realization,
                    "attachments": attachments,
                }),
            )
            .await;
        }
    }

    // Request-path state machines in this file return their future already
    // boxed. An unoptimized poll frame reserves a slot for every inline callee
    // it awaits and never reuses it; nested inline, one Managed request needed
    // more than a 2 MiB thread stack (see `tests/stack_boundaries.rs`).
    pub(super) fn begin_session_realization_after_refresh<'a>(
        &'a self,
        command: BeginSessionRealization,
    ) -> futures_util::future::BoxFuture<
        'a,
        Result<SessionRealizationDirective, SessionRealizationControlFailure>,
    > {
        Box::pin(async move {
            let (directive, _) = self
                .begin_session_realization_after_refresh_using(
                    command,
                    self.mutations.as_ref(),
                    false,
                )
                .await?;
            Ok(directive)
        })
    }

    pub fn begin_session_realization_with_commit<'a>(
        &'a self,
        command: BeginSessionRealization,
        commit: &'a dyn crate::SessionRootCommit,
    ) -> futures_util::future::BoxFuture<
        'a,
        Result<SessionRealizationDirective, SessionRealizationControlFailure>,
    > {
        Box::pin(async move {
            command.validate_at(self.clock.now_ms())?;
            let admission = self.refresh_executable_admission().await?;
            let (directive, _) = admission
                .enter(|| {
                    self.begin_session_realization_after_refresh_using(command, commit, false)
                })
                .await?;
            Ok(directive)
        })
    }

    fn begin_session_realization_after_refresh_using<'a>(
        &'a self,
        command: BeginSessionRealization,
        commit: &'a dyn crate::SessionRootCommit,
        require_run_free_preparation: bool,
    ) -> futures_util::future::BoxFuture<
        'a,
        Result<
            (
                SessionRealizationDirective,
                Option<awaken_session_contract::UnissuedPreparationGrant>,
            ),
            SessionRealizationControlFailure,
        >,
    > {
        Box::pin(async move {
            #[cfg(feature = "test-support")]
            let id = command.session_id.clone();
            #[cfg(feature = "test-support")]
            self.observe_realization_root("begin-before", &id).await;
            let result = self
                .begin_session_realization_inner(command, commit, require_run_free_preparation)
                .await;
            #[cfg(feature = "test-support")]
            self.observe_realization_root(
                if result.is_ok() {
                    "begin-after"
                } else {
                    "begin-error"
                },
                &id,
            )
            .await;
            result
        })
    }

    pub(super) fn activate_session_realization_after_refresh<'a>(
        &'a self,
        command: ActivateSessionRealization,
    ) -> futures_util::future::BoxFuture<
        'a,
        Result<SessionRealizationDirective, SessionRealizationControlFailure>,
    > {
        Box::pin(async move {
            #[cfg(feature = "test-support")]
            let id = command.session_id.clone();
            #[cfg(feature = "test-support")]
            self.observe_realization_root("activate-before", &id).await;
            let result = self.activate_session_realization_inner(command).await;
            #[cfg(feature = "test-support")]
            self.observe_realization_root(
                if result.is_ok() {
                    "activate-after"
                } else {
                    "activate-error"
                },
                &id,
            )
            .await;
            result
        })
    }

    pub(super) fn acknowledge_session_realization_after_refresh<'a>(
        &'a self,
        command: AcknowledgeSessionRealization,
    ) -> futures_util::future::BoxFuture<
        'a,
        Result<SessionRealizationDirective, SessionRealizationControlFailure>,
    > {
        Box::pin(async move {
            #[cfg(feature = "test-support")]
            let id = command.session_id.clone();
            #[cfg(feature = "test-support")]
            self.observe_realization_root("ack-before", &id).await;
            let result = self.acknowledge_session_realization_inner(command).await;
            #[cfg(feature = "test-support")]
            self.observe_realization_root(
                if result.is_ok() {
                    "ack-after"
                } else {
                    "ack-error"
                },
                &id,
            )
            .await;
            result
        })
    }

    /// Extend only the existing root-owned realization fence. Renewal never
    /// resolves executable catalogs, pins credentials, materializes transcript
    /// context, or advances pending MCP/Resource desired state.
    #[tracing::instrument(name = "session.realization.root_renewal", skip_all, fields(session_id = %command.session_id, epoch = command.asserted_lease.epoch))]
    pub(super) async fn renew_session_realization_after_load(
        &self,
        command: RenewSessionRealization,
    ) -> Result<SessionRealizationLease, SessionRealizationControlFailure> {
        self.renew_session_realization_with_commit(command, self.mutations.as_ref())
            .await
    }

    pub async fn renew_session_realization_with_commit(
        &self,
        command: RenewSessionRealization,
        commit: &dyn crate::SessionRootCommit,
    ) -> Result<SessionRealizationLease, SessionRealizationControlFailure> {
        command.validate_with_time(|| self.clock.now_ms())?;
        for attempt in 0..ROOT_CAS_ATTEMPTS {
            let attempt_span = tracing::info_span!("session.realization.root_cas", attempt);
            let (owner_scope, session) = self
                .queries
                .load_realization_root(&command.session_id)
                .instrument(attempt_span.clone())
                .await?;
            let mut session =
                crate::mutation::aggregate_from_snapshot(session).map_err(repository_control)?;
            if session.frozen_baseline().is_none() {
                return Err(SessionRealizationControlFailure::NotReady);
            }
            transition_environment(
                SessionEnvironmentFacts::project(
                    session.snapshot(),
                    self.clock.now_ms(),
                    Some(&command.asserted_lease),
                ),
                SessionEnvironmentEvent::RenewRealization,
            )?;
            let (current, is_terminal) = self.admit_terminal_cleanup_renewal(session.snapshot())?;
            if command.requested_expires_at_unix_ms <= current.expires_at_unix_ms {
                if !commit
                    .validate(&session.session_id, session.revision)
                    .await
                    .map_err(mutation_control)?
                {
                    return Err(SessionRealizationControlFailure::Conflict);
                }
                return Ok(current);
            }
            let mut renewed = current;
            renewed.expires_at_unix_ms = command.requested_expires_at_unix_ms;
            session.assignment().renew(renewed).map_err(unavailable)?;
            match self
                .mutations
                .commit_session_snapshot_with_outcome_using(
                    commit,
                    &owner_scope,
                    session,
                    "renew-session-realization-lease",
                    Vec::new(),
                )
                .instrument(
                    tracing::info_span!(parent: &attempt_span, "session.realization.root_commit"),
                )
                .await
            {
                Ok(commit) => {
                    return self.finish_committed_renewal(
                        &command.session_id,
                        commit.into_session().realization,
                        is_terminal,
                    );
                }
                // The existing bounded loop owns every retry; exhaustion
                // returns the same Conflict below, without a second last-row path.
                Err(SessionMutationError::Conflict) => {}
                Err(SessionMutationError::Admission(error)) => {
                    return Err(mutation_control(SessionMutationError::Admission(error)));
                }
                Err(error) => return Err(unavailable(error)),
            }
        }
        Err(SessionRealizationControlFailure::Conflict)
    }

    fn begin_session_realization_assignment(
        &self,
        session: &mut awaken_session_contract::SessionAggregate,
        owner_scope: &str,
        command: &BeginSessionRealization,
        require_run_free_preparation: bool,
    ) -> Result<
        (
            awaken_session_contract::SessionRealizationBegin,
            Option<awaken_session_contract::UnissuedPreparationGrant>,
        ),
        SessionRealizationControlFailure,
    > {
        let target = &command.target;
        let now = self.clock.now_ms();
        if require_run_free_preparation {
            let (decision, grant) = session
                .assignment()
                .begin_run_free_preparation(
                    awaken_session_contract::SessionPreparationBeginRequest::new(
                        owner_scope,
                        &target.owner,
                        &target.runtime_incarnation,
                        target.lease_expires_at_unix_ms,
                    ),
                    now,
                )
                .map_err(|rejection| {
                    super::begin_refusal(command.session_id.as_str(), rejection)
                })?;
            Ok((decision, Some(grant)))
        } else {
            let decision = session
                .assignment()
                .begin(
                    awaken_session_contract::SessionRealizationBeginRequest::new(
                        owner_scope,
                        &target.owner,
                        &target.runtime_incarnation,
                        target.lease_expires_at_unix_ms,
                        target.reassign_existing_lease,
                        command.expected_resources.as_ref(),
                    ),
                    now,
                )
                .map_err(|rejection| {
                    super::begin_refusal(command.session_id.as_str(), rejection)
                })?;
            Ok((decision, None))
        }
    }

    fn begin_session_realization_inner<'a>(
        &'a self,
        command: BeginSessionRealization,
        gate: &'a dyn crate::SessionRootCommit,
        require_run_free_preparation: bool,
    ) -> futures_util::future::BoxFuture<
        'a,
        Result<
            (
                SessionRealizationDirective,
                Option<awaken_session_contract::UnissuedPreparationGrant>,
            ),
            SessionRealizationControlFailure,
        >,
    > {
        Box::pin(async move {
            command.validate_at(self.clock.now_ms())?;
            for attempt in 0..ROOT_CAS_ATTEMPTS {
                let (owner_scope, mut session) = self
                    .session_for_realization_using(gate, &command.session_id, true)
                    .await?;
                // Exact MCP successor adoption belongs to ordinary realization.
                // Continuation retains its frozen credential pins and generations.
                let adopted = if session.environment.admits_realization_effects() {
                    self.credentials
                        .adopt_mcp_refresh_successors(&owner_scope, &mut session)
                        .await
                        .map_err(|error| {
                            SessionRealizationControlFailure::Unavailable(error.to_string())
                        })?
                } else {
                    false
                };
                if !session.environment.admits_realization_effects() {
                    crate::continuation::verify_registered_target(
                        &self.execution_admission,
                        &command.target,
                        &session,
                        self.clock.now_ms(),
                    )
                    .await?;
                }
                let (decision, preparation_grant) = self.begin_session_realization_assignment(
                    &mut session,
                    &owner_scope,
                    &command,
                    require_run_free_preparation,
                )?;
                let (assigned, activate_pending_resources) = match decision {
                    awaken_session_contract::SessionRealizationBegin::Unchanged {
                        activate_pending_resources,
                    } if !adopted => {
                        let directive = self
                            .next_action_using(
                                gate,
                                owner_scope,
                                &session,
                                false,
                                activate_pending_resources,
                            )
                            .await?;
                        return Ok((directive, preparation_grant));
                    }
                    awaken_session_contract::SessionRealizationBegin::Unchanged {
                        activate_pending_resources,
                    } => (false, activate_pending_resources),
                    awaken_session_contract::SessionRealizationBegin::Claimed {
                        assigned,
                        activate_pending_resources,
                    } => (assigned, activate_pending_resources),
                };
                if matches!(
                    session.environment,
                    awaken_session_contract::SessionEnvironmentState::Restoring { .. }
                ) {
                    session
                        .environment()
                        .admit_restore_materialization(&owner_scope, self.clock.now_ms())
                        .map_err(unavailable)?;
                }
                match self
                    .mutations
                    .commit_session_snapshot_with_outcome_using(
                        gate,
                        &owner_scope,
                        session,
                        "begin-session-realization",
                        Vec::new(),
                    )
                    .await
                {
                    Ok(commit) => {
                        let directive = self
                            .next_action_using(
                                gate,
                                owner_scope,
                                &commit.into_session(),
                                assigned,
                                activate_pending_resources,
                            )
                            .await?;
                        return Ok((directive, preparation_grant));
                    }
                    Err(SessionMutationError::Conflict) if attempt + 1 < ROOT_CAS_ATTEMPTS => {
                        continue;
                    }
                    Err(SessionMutationError::Conflict) => {
                        return Err(SessionRealizationControlFailure::Conflict);
                    }
                    Err(SessionMutationError::Admission(error)) => {
                        return Err(mutation_control(SessionMutationError::Admission(error)));
                    }
                    Err(error) => return Err(unavailable(error)),
                }
            }
            Err(SessionRealizationControlFailure::Conflict)
        })
    }

    fn activate_session_realization_inner<'a>(
        &'a self,
        command: ActivateSessionRealization,
    ) -> futures_util::future::BoxFuture<
        'a,
        Result<SessionRealizationDirective, SessionRealizationControlFailure>,
    > {
        Box::pin(async move {
            let (owner_scope, mut session) = self
                .session_for_realization(&command.session_id, false)
                .await?;
            verify_lease(&session, &command.lease, self.clock.now_ms())?;
            let mut expected = Self::realization_stage_requests(&owner_scope, &session)?;
            let receipt_generations = command
                .mcp_receipts
                .iter()
                .map(|receipt| receipt.generation.clone())
                .collect::<Vec<_>>();
            // New directives stage only current desired heads. A completed
            // in-flight predecessor receipt may still arrive from an earlier
            // directive. Admit it through the same complete claim/fingerprint
            // verifier, then require canonical activation to retire it. This
            // covers replaced and removed names without predicting a second
            // set of aggregate transitions. Current receipts remain required.
            let desired = session.mcp.desired_attachments();
            let mut predecessor_receipts = Vec::new();
            for attachment in &session.mcp.attachments {
                let predecessor = attachment.state == McpAttachmentState::Active
                    && !desired
                        .iter()
                        .any(|head| head.generation == attachment.generation)
                    && !expected
                        .iter()
                        .any(|request| request.generation.generation() == &attachment.generation);
                if (attachment.state == McpAttachmentState::Draining || predecessor)
                    && receipt_generations
                        .iter()
                        .any(|generation| generation.generation() == &attachment.generation)
                {
                    if predecessor {
                        predecessor_receipts.push(attachment.generation.clone());
                    }
                    expected.push(
                        projection::stage_mcp_request(
                            &owner_scope,
                            &session.session_id,
                            attachment,
                        )
                        .map_err(unavailable)?,
                    );
                }
            }
            let expected_generations = expected
                .iter()
                .map(|request| request.generation.clone())
                .collect::<Vec<_>>();
            if !generation_set_authorizes(&expected_generations, &receipt_generations) {
                return Err(SessionRealizationControlFailure::Invalid(
                    "MCP realization receipt set does not match the authorized generation set"
                        .into(),
                ));
            }
            // Renewal changes authority duration, not which Resource generation
            // this Stage prepared. Never consume an unreported pending mutation.
            let prepared_pending_resources = match command.prepared_resource_revision {
                Some(revision)
                    if session.resources.pending.is_some()
                        && revision == session.resources.revision =>
                {
                    true
                }
                Some(revision) if revision == session.resources.active_revision() => false,
                Some(_) => {
                    return Err(SessionRealizationControlFailure::Invalid(
                        "prepared Resource generation is neither active nor pending".into(),
                    ));
                }
                None => false,
            };
            for receipt in &command.mcp_receipts {
                let request = expected
                    .iter()
                    .find(|request| {
                        awaken_session_execution_contract::realization_generation_authorizes(
                            &request.generation,
                            &receipt.generation,
                        )
                    })
                    .ok_or_else(|| {
                        SessionRealizationControlFailure::Invalid(
                            "MCP realization receipt names an unclaimed generation".into(),
                        )
                    })?;
                // Reconstruct the exact admitted request using only its older
                // expiry. Every immutable field and the complete fingerprint still
                // pass the existing verifier. A live same-generation root lease was
                // checked above; no receipt grants or extends execution authority.
                let mut admitted = request.clone();
                admitted.generation = receipt.generation.clone();
                receipt.verify(&admitted).map_err(|error| {
                    SessionRealizationControlFailure::Invalid(error.to_string())
                })?;
            }
            let prepared_legacy_resources = if session.resources.pending.is_none()
                && session.resources.activations.is_empty()
                && !session.resources.active.inputs().is_empty()
            {
                match command.prepared_resource_revision {
                    Some(revision) if revision == session.resources.active_revision() => true,
                    Some(_) => {
                        return Err(SessionRealizationControlFailure::Invalid(
                        "prepared legacy Resource generation does not match the active Session generation"
                            .into(),
                    ));
                    }
                    None => false,
                }
            } else {
                false
            };
            let changed = apply_activation(
                &mut session,
                expected,
                prepared_pending_resources,
                prepared_legacy_resources,
            )?;
            if predecessor_receipts.iter().any(|generation| {
                !session.mcp.attachments.iter().any(|attachment| {
                    &attachment.generation == generation
                        && attachment.state == McpAttachmentState::Draining
                })
            }) {
                return Err(SessionRealizationControlFailure::Invalid(
                    "predecessor receipt was not retired by canonical activation".into(),
                ));
            }
            if changed {
                session = self
                    .resource_references
                    .commit(
                        &owner_scope,
                        session,
                        "activate-session-realization",
                        Vec::new(),
                    )
                    .await
                    .and_then(|commit| {
                        crate::mutation::aggregate_from_snapshot(commit.into_session())
                            .map_err(crate::mutation::repository_failure)
                    })
                    .map_err(|error| match error {
                        SessionMutationError::Conflict => {
                            SessionRealizationControlFailure::Conflict
                        }
                        error => unavailable(error),
                    })?;
            }
            // Activation can supersede a previously unacknowledged generation and
            // move it to Draining. Publish only receipts still named by the durable
            // publication set, keeping their actual (possibly older) lease expiry.
            // Obsolete staged receipts belong exclusively to the drain below.
            let action = publication_action(
                session.session_id.as_str(),
                &session.mcp.attachments,
                receipt_generations,
            )?;
            self.realization_directive(owner_scope, &session, action, false)
                .await
        })
    }

    fn acknowledge_session_realization_inner<'a>(
        &'a self,
        command: AcknowledgeSessionRealization,
    ) -> futures_util::future::BoxFuture<
        'a,
        Result<SessionRealizationDirective, SessionRealizationControlFailure>,
    > {
        Box::pin(async move {
            if let Some(receipt) = command.continuation.as_ref() {
                let (owner, root) = crate::continuation::commit_worker_receipt(
                    &self.mutations,
                    &command,
                    self.clock.as_ref(),
                )
                .await?;
                if matches!(receipt, awaken_session_execution_contract::SessionContinuationReceipt::ExpiredCheckpointDeleted { .. }) {
                    return self.realization_directive(owner, &root, SessionRealizationAction::Released, false).await;
                }
                let restored = matches!(
                    receipt,
                    awaken_session_execution_contract::SessionContinuationReceipt::Restored(_)
                );
                return self.next_action(owner, &root, restored, restored).await;
            }
            let (owner_scope, mut session) = self
                .session_for_realization(&command.session_id, false)
                .await?;
            verify_lease(&session, &command.lease, self.clock.now_ms())?;
            let expected_publish =
                publication_generations(&session.session_id, &session.mcp.attachments)?;
            let expected_drain =
                draining_generations(&session.session_id, &session.mcp.attachments)?;
            let keys = |items: &[McpGenerationRef]| {
                items
                    .iter()
                    .map(exact_generation_key)
                    .collect::<BTreeSet<_>>()
            };
            if !generation_set_authorizes(&command.published, &command.published)
                || keys(&command.drained).len() != command.drained.len()
            {
                return Err(SessionRealizationControlFailure::Invalid(
                    "publication acknowledgement contains a duplicate generation".into(),
                ));
            }
            let replayed_publish = command.published.iter().all(|generation| {
                session.mcp.attachments.iter().any(|attachment| {
                    attachment.state == McpAttachmentState::Active
                        && attachment.publication_acknowledged
                        && awaken_session_execution_contract::realization_mcp_generation_ref(
                            &session.session_id,
                            attachment,
                        )
                        .is_ok_and(|current| {
                            awaken_session_execution_contract::realization_generation_authorizes(
                                &current, generation,
                            )
                        })
                })
            });
            let replayed_drain = command.drained.iter().all(|generation| {
                session.mcp.attachments.iter().any(|attachment| {
                    attachment.state == McpAttachmentState::Removed
                        && awaken_session_execution_contract::realization_mcp_generation_ref(
                            &session.session_id,
                            attachment,
                        )
                        .is_ok_and(|current| current == *generation)
                })
            });
            if expected_publish.is_empty()
                && expected_drain.is_empty()
                && replayed_publish
                && replayed_drain
                && matches!(
                    session.execution,
                    SessionExecutionState::Idle | SessionExecutionState::Running
                )
            {
                return self
                    .realization_directive(
                        owner_scope,
                        &session,
                        SessionRealizationAction::Complete,
                        false,
                    )
                    .await;
            }
            let publish_mismatch =
                !generation_set_authorizes(&expected_publish, &command.published);
            let drain_mismatch = keys(&expected_drain) != keys(&command.drained);
            if publish_mismatch || drain_mismatch {
                return Err(SessionRealizationControlFailure::Invalid(
                    "publication acknowledgement does not match the durable generation set".into(),
                ));
            }
            for generation in expected_publish {
                let realization_id = session
                    .mcp
                    .attachments
                    .iter()
                    .find(|attachment| &attachment.generation == generation.generation())
                    .and_then(|attachment| attachment.realization.as_ref())
                    .map(|claim| claim.realization_id.clone())
                    .ok_or(SessionRealizationControlFailure::NotReady)?;
                session
                    .mcp()
                    .acknowledge_publication(generation.generation(), &realization_id)
                    .map_err(unavailable)?;
            }
            for generation in expected_drain {
                session
                    .mcp()
                    .finish_drain(generation.generation())
                    .map_err(unavailable)?;
            }
            let cursor = self.queries.runtime_cursor(&session).await;
            let cursor = cursor.map_err(unavailable)?;
            let initial_ready = session
                .activity()
                .realization_ready_at(self.clock.now_ms(), cursor)
                .map_err(unavailable)?;
            let ready_fact = initial_ready.then(|| {
                ManagedLifecycleFact::initial_idle(
                    &owner_scope,
                    command.session_id.as_str(),
                    self.clock.now_ms(),
                )
            });
            let session = self
                .mutations
                .commit_session_snapshot_with_outcome(
                    &owner_scope,
                    session,
                    "acknowledge-session-realization",
                    ready_fact.iter().cloned().collect(),
                )
                .await
                .map_err(|error| match error {
                    SessionMutationError::Conflict => SessionRealizationControlFailure::Conflict,
                    error => unavailable(error),
                })?
                .into_session();
            if ready_fact.is_some() {
                self.lifecycle.notify_fact();
            }
            // A hot MCP publication can unblock an existing queued command
            // while the Session is already Idle. This wake follows the root
            // CAS and grants no new activity or realization authority.
            self.lifecycle.request_reconciliation();
            self.realization_directive(
                owner_scope,
                &session,
                SessionRealizationAction::Complete,
                false,
            )
            .await
        })
    }

    fn fail_session_realization_after_refresh<'a>(
        &'a self,
        command: FailSessionRealization,
    ) -> futures_util::future::BoxFuture<'a, Result<(), SessionRealizationControlFailure>> {
        Box::pin(async move {
            let mutations = &self.mutations;
            if command.reason.trim().is_empty() {
                return Err(SessionRealizationControlFailure::Invalid(
                    "realization failure reason is empty".into(),
                ));
            }
            // Failure delivery is idempotent even though activation_failed is
            // terminal for every new phase command. Handle that exact replay before
            // the common terminal guard used by begin/activate/acknowledge.
            match mutations.session_aggregate(&command.session_id).await {
                Ok(session) if session.execution == SessionExecutionState::ActivationFailed => {
                    return Ok(());
                }
                Ok(_) | Err(SessionRepositoryError::NotFound) => {}
                Err(error) => return Err(repository_control(error)),
            }
            let (owner_scope, mut session) = self
                .session_for_realization(&command.session_id, false)
                .await?;
            verify_lease(&session, &command.lease, self.clock.now_ms())?;
            if command
                .prepared_resource_revision
                .is_some_and(|revision| session.resources.retained_generation(revision).is_none())
            {
                return Err(SessionRealizationControlFailure::Invalid(
                    "failed Resource generation is neither active nor pending".into(),
                ));
            }
            if command.prepared_resource_revision == Some(session.resources.revision)
                && session.resources.pending.is_some()
            {
                session
                    .resources()
                    .note_retryable_failure(command.reason.clone())
                    .map_err(unavailable)?;
            }
            command.record_bounded_failure(&mut session, self.realization_retry_budget)?;
            let retry_initial = {
                match command
                    .initial_realization_failure_plan(&session, self.realization_retry_budget)?
                {
                    awaken_session_execution_contract::RealizationFailureOutcome::Retry {
                        refund_attempt,
                    } => {
                        if refund_attempt {
                            session
                                .assignment()
                                .refund_capacity_attempt()
                                .map_err(unavailable)?;
                        }
                        true
                    }
                    awaken_session_execution_contract::RealizationFailureOutcome::Absorb => false,
                }
            };
            // The durable cause keeps the effect's class. An absorbed failure
            // of a non-Idle root makes the Session terminal below, so a
            // retryable one records its spent-budget class.
            let made_terminal = !retry_initial && session.execution != SessionExecutionState::Idle;
            session.assignment().record_failure(
                command.reason.clone(),
                command.recorded_code(made_terminal),
                self.clock.now_ms(),
                command.source_run_id.clone(),
            );
            // The driver closed this generation locally, so every successor
            // (a retry, Idle recovery, terminal cleanup) needs a new epoch
            // unless retrying initial realization while this exact generation
            // still owns an unfinished `pending` materialization intent.
            session.assignment().close_for_failure(retry_initial);
            if retry_initial {
                // The retry intent's response carries no applied/replayed
                // distinction: a replay observes the same realization progress.
                let _outcome = mutations
                    .commit_session_snapshot_with_outcome(
                        &owner_scope,
                        session,
                        "retry-session-realization",
                        Vec::new(),
                    )
                    .await
                    .map_err(|error| match error {
                        SessionMutationError::Conflict => {
                            SessionRealizationControlFailure::Conflict
                        }
                        error => unavailable(error),
                    })?;
                return Ok(());
            }
            let realizing = session
                .mcp
                .attachments
                .iter()
                .filter(|attachment| attachment.state == McpAttachmentState::Realizing)
                .map(|attachment| {
                    (
                        attachment.generation.clone(),
                        attachment
                            .realization
                            .as_ref()
                            .map(|claim| claim.realization_id.clone()),
                    )
                })
                .collect::<Vec<_>>();
            for (generation, realization_id) in realizing {
                session
                    .mcp()
                    .fail_realization(
                        &generation,
                        realization_id
                            .as_deref()
                            .ok_or(SessionRealizationControlFailure::NotReady)?,
                        command.reason.clone(),
                    )
                    .map_err(unavailable)?;
            }
            let emitted_runtime_interval = session.running_interval.is_some();
            if session.execution != SessionExecutionState::Idle {
                session
                    .lifecycle()
                    .transition_execution_at(
                        SessionExecutionState::ActivationFailed,
                        self.clock.now_ms(),
                    )
                    .map_err(unavailable)?;
            }
            // The aggregate compiler derives the closed interval fact from its
            // exact closing revision together with this terminal transition.
            let lifecycle_facts = Vec::new();
            // Failure is absorbing; the caller reports no applied/replayed bit.
            let _outcome = mutations
                .commit_session_snapshot_with_outcome(
                    &owner_scope,
                    session,
                    "fail-session-realization",
                    lifecycle_facts,
                )
                .await
                .map_err(|error| match error {
                    SessionMutationError::Conflict => SessionRealizationControlFailure::Conflict,
                    error => unavailable(error),
                })?;
            if emitted_runtime_interval {
                self.lifecycle.notify_fact();
            }
            Ok(())
        })
    }
}

/// Local application drivers cross an executable-refresh boundary before they
/// enter the multi-phase protocol. This adapter reuses that proof for the
/// Stage/Activate/Acknowledge calls without adding a token, cache, or cursor.
pub(super) struct RefreshedSessionRealizationControl<'a>(pub(super) &'a SessionRealizations);

#[async_trait::async_trait]
impl SessionRealizationControl for RefreshedSessionRealizationControl<'_> {
    async fn retire_session_realization(
        &self,
        command: awaken_session_execution_contract::RetireSessionRealization,
    ) -> Result<
        awaken_session_contract::SessionRealizationRetirement,
        SessionRealizationControlFailure,
    > {
        self.0.retire_session_realization(command).await
    }

    async fn begin_session_realization(
        &self,
        command: BeginSessionRealization,
    ) -> Result<SessionRealizationDirective, SessionRealizationControlFailure> {
        self.0
            .begin_session_realization_after_refresh(command)
            .await
    }

    async fn activate_session_realization(
        &self,
        command: ActivateSessionRealization,
    ) -> Result<SessionRealizationDirective, SessionRealizationControlFailure> {
        self.0
            .activate_session_realization_after_refresh(command)
            .await
    }

    async fn acknowledge_session_realization(
        &self,
        command: AcknowledgeSessionRealization,
    ) -> Result<SessionRealizationDirective, SessionRealizationControlFailure> {
        self.0
            .acknowledge_session_realization_after_refresh(command)
            .await
    }

    async fn fail_session_realization(
        &self,
        command: FailSessionRealization,
    ) -> Result<(), SessionRealizationControlFailure> {
        self.0.fail_session_realization_after_refresh(command).await
    }

    async fn renew_session_realization(
        &self,
        command: RenewSessionRealization,
    ) -> Result<SessionRealizationLeaseReceipt, SessionRealizationControlFailure> {
        // Lease-only renewal performs no executable refresh. Reuse its public
        // entry so local and remote callers share one receipt-publication rule.
        self.0.renew_session_realization(command).await
    }
}

#[async_trait::async_trait]
impl awaken_session_execution_contract::ConditionalSessionRealizationRenewal
    for SessionRealizations
{
    async fn renew_session_realization_conditionally(
        &self,
        command: RenewSessionRealization,
        condition: &awaken_session_types::SessionPublicationCondition,
    ) -> Result<SessionRealizationLeaseReceipt, SessionRealizationControlFailure> {
        self.renew_with_publication_condition(command, Some(condition))
            .await
    }
}

#[async_trait::async_trait]
impl SessionRealizationControl for SessionRealizations {
    async fn matches_remote_reattachment(
        &self,
        session_id: &awaken_session_types::SessionId,
        work: Option<&awaken_session_application_contract::SessionWorkAuthorityReceipt>,
        activation: &awaken_runtime_contract::RunActivation,
        workspace: Option<&str>,
    ) -> Result<bool, SessionRealizationControlFailure> {
        self.queries
            .observe_remote_reattachment(session_id, work, activation, workspace)
            .await
    }

    async fn retire_session_realization(
        &self,
        command: awaken_session_execution_contract::RetireSessionRealization,
    ) -> Result<
        awaken_session_contract::SessionRealizationRetirement,
        SessionRealizationControlFailure,
    > {
        if command.session_id.as_str().trim().is_empty()
            || command.lease.owner.trim().is_empty()
            || command.lease.runtime_incarnation.trim().is_empty()
            || command.lease.epoch == 0
            || command.lease.expires_at_unix_ms == 0
        {
            return Err(SessionRealizationControlFailure::Invalid(
                "issued realization grant is invalid".into(),
            ));
        }
        self.mutations
            .retire_issued_realization(command)
            .await
            .map_err(mutation_control)
    }

    async fn prepare_claimed_session_credentials(
        &self,
        context: &dyn awaken_session_execution_contract::ClaimedSessionCredentialPreparationContext,
        command: &BeginSessionRealization,
    ) -> Result<(), SessionRealizationControlFailure> {
        if let Some(preparer) = self.claimed_credential_preparer() {
            preparer
                .prepare_claimed_session_credentials(context, command)
                .await?;
        }
        Ok(())
    }

    async fn begin_claimed_session_realization(
        &self,
        context: &dyn awaken_session_execution_contract::ClaimedSessionCredentialPreparationContext,
        command: BeginSessionRealization,
    ) -> Result<SessionRealizationDirective, SessionRealizationControlFailure> {
        context
            .verify_current_session_at(command.session_id.as_str(), self.clock.now_ms())
            .await?;
        self.prepare_claimed_session_credentials(context, &command)
            .await?;
        if let Some(condition) = context.publication_condition() {
            return self
                .begin_session_realization_conditionally(command, Some(condition))
                .await;
        }
        let commit = context.root_commit(self.mutations.as_ref());
        self.begin_session_realization_with_commit(command, commit)
            .await
    }

    async fn begin_session_realization(
        &self,
        command: BeginSessionRealization,
    ) -> Result<SessionRealizationDirective, SessionRealizationControlFailure> {
        self.begin_session_realization_with_commit(command, self.mutations.as_ref())
            .await
    }

    async fn renew_session_realization(
        &self,
        command: RenewSessionRealization,
    ) -> Result<SessionRealizationLeaseReceipt, SessionRealizationControlFailure> {
        SessionRealizationLeaseReceipt::issued_at(
            self.renew_session_realization_after_load(command).await?,
            self.clock.now_ms(),
        )
    }

    async fn activate_session_realization(
        &self,
        command: ActivateSessionRealization,
    ) -> Result<SessionRealizationDirective, SessionRealizationControlFailure> {
        self.refresh_executable_admission()
            .await?
            .enter(|| self.activate_session_realization_after_refresh(command))
            .await
    }

    async fn acknowledge_session_realization(
        &self,
        command: AcknowledgeSessionRealization,
    ) -> Result<SessionRealizationDirective, SessionRealizationControlFailure> {
        self.refresh_executable_admission()
            .await?
            .enter(|| self.acknowledge_session_realization_after_refresh(command))
            .await
    }

    async fn fail_session_realization(
        &self,
        command: FailSessionRealization,
    ) -> Result<(), SessionRealizationControlFailure> {
        self.fail_session_realization_after_refresh(command).await
    }
}

impl SessionRealizations {
    /// The same ordered executable-projection gate precedes begin, activate
    /// and acknowledge. Lease-only renewal deliberately does not refresh it.
    pub(super) async fn refresh_executable_admission(
        &self,
    ) -> Result<ExecutableProjectionAdmission, SessionRealizationControlFailure> {
        self.executable_projections
            .refresh()
            .await
            .map_err(unavailable)
    }
}

#[async_trait::async_trait]
impl awaken_session_execution_contract::SessionPreparationControl for SessionRealizations {
    async fn validate_session_preparation_assignment(
        &self,
        assignment: &awaken_session_execution_contract::SessionPreparationAssignment,
        target: &SessionRealizationTarget,
    ) -> Result<bool, SessionRealizationControlFailure> {
        self.current_preparation_admission(&assignment.session_id, &assignment.directive, target)
            .await
            .map(|(_, admitted)| admitted)
    }

    async fn claim_next_session_preparation(
        &self,
        target: awaken_session_execution_contract::SessionRealizationTarget,
    ) -> Result<
        Option<awaken_session_execution_contract::SessionPreparationAssignment>,
        SessionRealizationControlFailure,
    > {
        target.validate_at(self.clock.now_ms())?;
        if target.reassign_existing_lease {
            return Err(SessionRealizationControlFailure::Invalid(
                "initial Session preparation cannot reassign a live lease".into(),
            ));
        }
        self.refresh_executable_admission()
            .await?
            .enter(|| async {
                let Some(worker) = self
                    .execution_admission
                    .worker_for_target(&target, self.clock.now_ms())
                    .await?
                else {
                    return Ok(None);
                };
                if worker.state != awaken_worker_contract::WorkerState::Ready {
                    return Ok(None);
                }
                let cursor_state = {
                    let mut cursors = self.session_preparation_cursors.lock().await;
                    let key = target.runtime_incarnation.clone();
                    if cursors.len() >= 4096 && !cursors.contains_key(&key) {
                        // Positions are disposable hints. Cap abandoned Worker
                        // incarnations without dropping Session/root authority.
                        if let Some(evicted_key) = cursors.keys().next().cloned() {
                            cursors.remove(&evicted_key);
                        }
                    }
                    Arc::clone(
                        cursors
                            .entry(key)
                            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(None))),
                    )
                };
                // Serialize this incarnation's disposable position through
                // selection. Advance only past examined roots, not the whole
                // fetched page: an unfinished head must not starve its peers.
                let mut cursor = cursor_state.lock().await;
                let scan = self
                    .mutations
                    .repository()
                    .preparation_candidates(cursor.as_ref())
                    .await
                    .map_err(repository_control)?;
                if let (Some(previous), Some(next)) = (cursor.as_ref(), scan.next_cursor.as_ref())
                    && next.session_id() == previous.session_id()
                {
                    return Err(SessionRealizationControlFailure::Unavailable(
                        "Session preparation cursor did not advance".into(),
                    ));
                }
                for scoped in scan.sessions {
                    let session_id = scoped.session.session_id;
                    *cursor = Some(
                        awaken_session_contract::SessionScanCursor::after_session_id(
                            session_id.as_str(),
                        ),
                    );
                    // The scan is a wake hint only. Eligibility and the
                    // directive are both re-derived from the current root.
                    let current = match self.mutations.repository().get(&session_id).await {
                        Ok(session) => session,
                        Err(SessionRepositoryError::NotFound) => continue,
                        Err(error) => return Err(repository_control(error)),
                    };
                    if !current.is_run_free_preparation_candidate()
                        || is_realization_retry_deferred(&current, self.clock.now_ms())
                    {
                        continue;
                    }
                    let compiler = self.execution_admission.placement.as_ref();
                    let requirements = compiler.requirements(&current)?;
                    if awaken_worker_contract::can_claim(&worker.manifest, &requirements).is_err() {
                        continue;
                    }
                    let (directive, preparation_grant) = match self
                        .begin_session_realization_after_refresh_using(
                            BeginSessionRealization {
                                session_id: session_id.clone(),
                                target: target.clone(),
                                expected_resources: None,
                            },
                            self.mutations.as_ref(),
                            true,
                        )
                        .await
                    {
                        Ok((directive, Some(grant))) => (directive, grant),
                        Ok((_, None)) => unreachable!(
                            "run-free preparation always mints its UnissuedPreparationGrant"
                        ),
                        Err(
                            SessionRealizationControlFailure::StaleOwnership
                            | SessionRealizationControlFailure::NotReady
                            | SessionRealizationControlFailure::Conflict,
                        ) => continue,
                        Err(error) => return Err(error),
                    };
                    let work = self
                        .work_assignments
                        .acquire_for_preparation(&session_id, preparation_grant.lease())
                        .await;
                    // A withdrawn Worker cannot start physical effects from
                    // a lease minted just before its Registry transition. The
                    // aggregate withdraws the unissued grant only if the root
                    // is still an untouched run-free preparation candidate with
                    // no active Run or pending materialization intent.
                    let (_current_root, admitted) = self
                        .current_preparation_admission(&session_id, &directive, &target)
                        .await?;
                    let work_admitted = work.as_ref().is_ok_and(|ownership| {
                        ownership.permits_effect_for(&target.runtime_incarnation)
                    });
                    if !admitted || !work_admitted {
                        self.mutations
                            .withdraw_unused_preparation(&session_id, preparation_grant)
                            .await?;
                        // A continuation retains its source generation for retry;
                        // withholding a directive is not physical closure.
                        let _ = work?;
                        return Ok(None);
                    }
                    return Ok(Some(
                        awaken_session_execution_contract::SessionPreparationAssignment {
                            session_id,
                            directive,
                        },
                    ));
                }
                // Every returned row was examined. Retain the repository's
                // continuation (including an empty filtered page), or wrap at
                // the proven end of this index snapshot on the next poll.
                *cursor = scan.next_cursor;
                Ok(None)
            })
            .await
    }
}
