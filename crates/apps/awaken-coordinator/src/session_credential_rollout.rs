// @formal entrypoint credential.managed_rollout_abstract_ack_requires_every_target_adoption
// @formal entrypoint credential.managed_rollout_failure_or_busy_session_remains_pending
//! The Coordinator's adoption of Vault credential rollouts by its Sessions:
//! the target the private rollout route (and an all-in-one Control) delivers
//! to. It reads and updates Sessions only through the Session application's
//! ports, and publishes each committed root into the protocol projection
//! through one narrow port, so no protocol owns this orchestration.

use awaken_agent_contract::stable_fingerprint;
use awaken_credential_contract::{
    CredentialSourceId, ManagedCredentialAdoptionError, ManagedCredentialAdoptionProgress,
    ManagedCredentialAdoptionUnavailable, ManagedCredentialRolloutTarget,
    PendingManagedCredentialRollouts,
};
use std::sync::Arc;

use awaken_credential_contract::{ManagedCredentialOperation, ManagedCredentialRollout};
use awaken_session_application::{
    McpAttachmentCandidate, McpAttachmentCandidateTarget, SessionApplication, SessionMcpUpdate,
    SessionRootReads, SessionUpdateCommand, SessionUpdateError, SessionUpdates,
};
use awaken_session_contract::PersistedSession;

/// The disposable protocol projection a committed Session root is published
/// into (the Managed wire cache). Durable truth is already committed when it
/// is called; `false` leaves the rollout pending so it is redelivered.
pub trait SessionProjectionPublication: Send + Sync {
    fn publish_committed_session(&self, session: &PersistedSession) -> bool;
}

impl SessionProjectionPublication for awaken_protocol_managed::ManagedState {
    fn publish_committed_session(&self, session: &PersistedSession) -> bool {
        self.publish_persisted_session(session).is_ok()
    }
}

/// The Sessions an event names could not be read: log the store's own detail
/// here, and answer the closed cause.
fn sessions_unreadable(
    event: &ManagedCredentialRollout,
    error: &dyn std::fmt::Display,
) -> ManagedCredentialAdoptionError {
    tracing::warn!(rollout_id = %event.id, %error,
        "Managed credential rollout cannot read the Sessions it names");
    ManagedCredentialAdoptionError::Unavailable(ManagedCredentialAdoptionUnavailable::SessionRead)
}

/// Current active publication is adoption evidence even during another Run.
/// A pending/failed generation or any older pin still needs the idle update.
fn source_already_adopted(session: &PersistedSession, event: &ManagedCredentialRollout) -> bool {
    if matches!(
        event.operation,
        ManagedCredentialOperation::Archive | ManagedCredentialOperation::Delete
    ) {
        let references_source =
            |attachment: &awaken_session_configuration_contract::mcp::SessionMcpAttachment| {
                attachment
                    .credential
                    .as_ref()
                    .is_some_and(|access| access.credential.id == event.source_id.0)
            };
        return !session
            .mcp
            .desired_attachments()
            .into_iter()
            .any(references_source)
            && !session.mcp.attachments.iter().any(|attachment| {
                !attachment.state.is_terminal() && references_source(attachment)
            });
    }
    let mut matched = false;
    for attachment in session.mcp.desired_attachments() {
        if let Some(access) = attachment.credential.as_ref()
            && access.credential.id == event.source_id.0
        {
            matched = true;
            if access.credential.revision < event.source_version
                || attachment.state
                    != awaken_session_configuration_contract::mcp::McpAttachmentState::Active
                || !attachment.publication_acknowledged
            {
                return false;
            }
        }
    }
    matched
}

// Candidate construction is the existing frozen MCP transformation. Session
// mutation, idempotency and publication stay in the adoption use case below.
fn rollout_candidates(
    session: &PersistedSession,
    event: &ManagedCredentialRollout,
) -> Vec<McpAttachmentCandidate> {
    let desired = session.mcp.desired_attachments();
    let mut candidates = Vec::with_capacity(desired.len());
    for attachment in desired {
        let uses_changed_source = attachment
            .credential
            .as_ref()
            .is_some_and(|access| access.credential.id == event.source_id.0);
        if uses_changed_source
            && matches!(
                event.operation,
                ManagedCredentialOperation::Archive | ManagedCredentialOperation::Delete
            )
        {
            // Revocation is fail-closed: drain the authenticated MCP
            // generation instead of silently publishing it anonymous.
            continue;
        }
        let published_credential = if uses_changed_source {
            match event.operation {
                ManagedCredentialOperation::Update => {
                    let access = attachment
                        .credential
                        .as_ref()
                        .expect("a matching credential source has an access descriptor");
                    let target_revision =
                        awaken_credential_contract::managed_credential_rollout_adoption_revision(
                            access.credential.revision,
                            event.source_version,
                        );
                    if target_revision == access.credential.revision {
                        // Duplicate or stale delivery cannot roll a Session
                        // back from a newer credential revision.
                        Some((access.credential.id.clone(), access.credential.revision))
                    } else {
                        // Resolve the exact durable revision named by this
                        // event. A revoked revision fails closed instead of
                        // silently publishing an anonymous attachment.
                        Some((event.source_id.0.clone(), target_revision))
                    }
                }
                ManagedCredentialOperation::Create => attachment
                    .credential
                    .as_ref()
                    .map(|access| (access.credential.id.clone(), access.credential.revision)),
                ManagedCredentialOperation::Archive | ManagedCredentialOperation::Delete => {
                    unreachable!("revoked attachments are removed before candidate construction")
                }
            }
        } else {
            attachment
                .credential
                .as_ref()
                .map(|access| (access.credential.id.clone(), access.credential.revision))
        };
        candidates.push(McpAttachmentCandidate {
            name: attachment.name.clone(),
            target: McpAttachmentCandidateTarget::Normalized(attachment.target.clone()),
            prompts_as_skills: attachment.prompts_as_skills,
            published_credential,
            origin: attachment.origin,
        });
    }
    candidates
}

/// Session adoption of credential rollouts over the Session application and
/// one projection publication.
pub struct SessionCredentialRolloutAdoption {
    clock: Arc<dyn awaken_time::WallClock>,
    roots: Arc<dyn SessionRootReads>,
    updates: Arc<dyn SessionUpdates>,
    publication: Arc<dyn SessionProjectionPublication>,
}

impl SessionCredentialRolloutAdoption {
    /// Bind this delivery only to the authenticated preparation whose original
    /// Dispatch exclusion remains borrowed. Other Sessions keep the ordinary
    /// Idle rule, and the Vault still owns complete-event acknowledgement.
    pub fn for_claimed_preparation<'a>(
        &'a self,
        context: &'a dyn awaken_session_execution_contract::ClaimedSessionCredentialPreparationContext,
    ) -> ClaimedCredentialRolloutAdoption<'a> {
        ClaimedCredentialRolloutAdoption {
            adoption: self,
            context,
            outcome: awaken_sync::InvariantLock::new(None),
        }
    }

    #[must_use]
    pub fn new(
        sessions: Arc<SessionApplication>,
        publication: Arc<dyn SessionProjectionPublication>,
    ) -> Self {
        Self {
            clock: sessions.clock(),
            roots: sessions.queries(),
            updates: sessions.update_commands(),
            publication,
        }
    }

    /// Build a claimed-preparation hook over this adoption target and a pending
    /// rollout source so Worker `/resume` commits pending credential rotations
    /// before `begin_session_realization` computes the Stage directive.
    #[must_use]
    pub fn claimed_preparer(
        self: &Arc<Self>,
        rollouts: Arc<dyn PendingManagedCredentialRollouts>,
    ) -> Arc<ClaimedCredentialRolloutPreparer> {
        Arc::new(ClaimedCredentialRolloutPreparer {
            adoption: self.clone(),
            rollouts,
        })
    }

    /// The adoption over the Session application a Managed state projects,
    /// publishing into that state's wire cache.
    #[must_use]
    pub fn over_managed(
        sessions: &Arc<SessionApplication>,
        managed: &Arc<awaken_protocol_managed::ManagedState>,
    ) -> Arc<Self> {
        Arc::new(Self::new(sessions.clone(), managed.clone()))
    }

    async fn apply_vault_rollout(
        &self,
        event: &ManagedCredentialRollout,
        preparation: Option<&ClaimedCredentialRolloutAdoption<'_>>,
    ) -> Result<ManagedCredentialAdoptionProgress, ManagedCredentialAdoptionError> {
        if let Some(target) = preparation {
            target.record(Err(ClaimedCredentialPreparationFailure::Unavailable));
        }
        let sessions = self
            .roots
            .sessions_referencing_credential_source(&event.workspace_id, &event.source_id)
            .await
            .map_err(|error| sessions_unreadable(event, &error))?;
        let mut pending = false;
        let mut selected_seen = false;
        for session in sessions {
            let claimed = preparation
                .filter(|target| target.context.session_id() == session.session_id.as_str());
            selected_seen |= claimed.is_some();
            if source_already_adopted(&session, event) {
                if let Some(target) = claimed {
                    match target
                        .context
                        .validate_session_revision(
                            &session.session_id,
                            session.revision,
                            awaken_time::WallClockExt::now_ms(self.clock.as_ref()),
                        )
                        .await
                    {
                        Ok(true) => {
                            target.record(Ok(ClaimedCredentialPreparationProgress::AlreadyAdopted))
                        }
                        Ok(false) => {
                            target.record(Err(ClaimedCredentialPreparationFailure::Conflict));
                            pending = true;
                            continue;
                        }
                        Err(error) => {
                            target.record(Err(claimed_validation_failure(error)));
                            pending = true;
                            continue;
                        }
                    }
                }
                if !self.publication.publish_committed_session(&session) {
                    pending = true;
                }
                continue;
            }
            if claimed.is_none() && session.is_terminal() {
                tracing::info!(rollout_id = %event.id, session_id = %session.session_id,
                    phase = "session_adoption", failure = "terminal",
                    "skipping terminal Session during Managed credential rollout");
                continue;
            }
            if claimed.is_none()
                && !awaken_session_contract::session_can_adopt_mcp_credential_lifecycle(&session)
            {
                tracing::info!(rollout_id = %event.id, session_id = %session.session_id,
                    phase = "session_adoption", failure = "not_idle",
                    "Managed credential rollout remains pending");
                pending = true;
                continue;
            }
            let candidates = rollout_candidates(&session, event);
            let request_fingerprint = stable_fingerprint(&(
                "managed-credential-rollout-v1",
                &event.id,
                &session.session_id,
                event.source_version,
                event.credential_revision,
            ));
            let command = SessionUpdateCommand {
                title: None,
                metadata: None,
                budget: None,
                tools: None,
                mcp_update: Some(SessionMcpUpdate::CredentialLifecycle {
                    source_id: event.source_id.0.clone(),
                    revoked: matches!(
                        event.operation,
                        ManagedCredentialOperation::Archive | ManagedCredentialOperation::Delete
                    ),
                    candidates,
                }),
                idempotency_key: Some(event.id.clone()),
                request_fingerprint,
                if_match: None,
            };
            let result = match claimed {
                Some(target) => {
                    self.updates
                        .update_claimed_session_credentials(
                            target.context,
                            &session.session_id,
                            command,
                        )
                        .await
                }
                None => {
                    self.updates
                        .update_session(&session.session_id, command)
                        .await
                }
            };
            if let Some(target) = claimed {
                target.record(match &result {
                    Ok(_) => Ok(ClaimedCredentialPreparationProgress::DesiredCommitted),
                    Err(error) => Err(match error {
                        SessionUpdateError::NotIdle => {
                            ClaimedCredentialPreparationFailure::NotReady
                        }
                        SessionUpdateError::Conflict => {
                            ClaimedCredentialPreparationFailure::Conflict
                        }
                        SessionUpdateError::NotFound => {
                            ClaimedCredentialPreparationFailure::NotFound
                        }
                        SessionUpdateError::Rejected(error)
                            if error.kind
                                == awaken_runtime_contract::runs::RunErrorKind::Unavailable =>
                        {
                            ClaimedCredentialPreparationFailure::Unavailable
                        }
                        SessionUpdateError::NotFrozen
                        | SessionUpdateError::Terminal
                        | SessionUpdateError::IdempotencyMismatch
                        | SessionUpdateError::Rejected(_) => {
                            ClaimedCredentialPreparationFailure::Invalid
                        }
                        SessionUpdateError::Realization(_)
                        | SessionUpdateError::ProjectionAfterCommit { .. }
                        | SessionUpdateError::Unavailable(_) => {
                            ClaimedCredentialPreparationFailure::Unavailable
                        }
                    }),
                });
            }
            match result {
                Ok(outcome) => {
                    if !source_already_adopted(&outcome.session, event) {
                        pending = true;
                    }
                    if !self.publication.publish_committed_session(&outcome.session) {
                        tracing::warn!(rollout_id = %event.id, session_id = %session.session_id,
                            phase = "projection_after_commit", failure = "publication",
                            "Managed credential rollout remains pending");
                        pending = true;
                    }
                }
                Err(error) => {
                    let is_terminal = matches!(error, SessionUpdateError::Terminal);
                    let (phase, failure) = match error {
                        SessionUpdateError::ProjectionAfterCommit { .. } => {
                            ("projection_after_commit", "projection")
                        }
                        SessionUpdateError::NotFound => ("session_adoption", "not_found"),
                        SessionUpdateError::NotIdle => ("session_adoption", "not_idle"),
                        SessionUpdateError::Terminal => ("session_adoption", "terminal"),
                        SessionUpdateError::NotFrozen => ("session_adoption", "not_frozen"),
                        SessionUpdateError::Conflict => ("session_adoption", "conflict"),
                        SessionUpdateError::IdempotencyMismatch => {
                            ("session_adoption", "idempotency_mismatch")
                        }
                        SessionUpdateError::Rejected(_) => ("session_adoption", "rejected"),
                        SessionUpdateError::Realization(_) => ("session_adoption", "realization"),
                        SessionUpdateError::Unavailable(_) => ("session_adoption", "unavailable"),
                    };
                    if is_terminal && claimed.is_none() {
                        tracing::info!(rollout_id = %event.id, session_id = %session.session_id,
                            phase, failure,
                            "skipping terminal Session during Managed credential rollout");
                    } else {
                        tracing::warn!(rollout_id = %event.id, session_id = %session.session_id,
                            phase, failure, "Managed credential rollout remains pending");
                        pending = true;
                    }
                }
            }
        }
        if let Some(target) = preparation
            && !selected_seen
        {
            target.record(Err(ClaimedCredentialPreparationFailure::NotFound));
            pending = true;
        }
        if !pending {
            Ok(ManagedCredentialAdoptionProgress::Converged)
        } else {
            Ok(ManagedCredentialAdoptionProgress::Pending)
        }
    }
}

#[async_trait::async_trait]
impl ManagedCredentialRolloutTarget for SessionCredentialRolloutAdoption {
    async fn rollout(
        &self,
        event: &ManagedCredentialRollout,
    ) -> Result<ManagedCredentialAdoptionProgress, ManagedCredentialAdoptionError> {
        self.apply_vault_rollout(event, None).await
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClaimedCredentialPreparationProgress {
    AlreadyAdopted,
    DesiredCommitted,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ClaimedCredentialPreparationFailure {
    #[error("the selected Run is not quiescent for credential preparation")]
    NotReady,
    #[error("the selected Session changed during credential preparation")]
    Conflict,
    #[error("the selected Session does not reference the credential source")]
    NotFound,
    #[error("the selected credential preparation is invalid")]
    Invalid,
    #[error("the selected credential preparation authority is unavailable")]
    Unavailable,
}

pub struct ClaimedCredentialRolloutAdoption<'a> {
    adoption: &'a SessionCredentialRolloutAdoption,
    context: &'a dyn awaken_session_execution_contract::ClaimedSessionCredentialPreparationContext,
    outcome: awaken_sync::InvariantLock<
        Option<Result<ClaimedCredentialPreparationProgress, ClaimedCredentialPreparationFailure>>,
    >,
}

impl ClaimedCredentialRolloutAdoption<'_> {
    pub fn outcome(
        &self,
    ) -> Option<Result<ClaimedCredentialPreparationProgress, ClaimedCredentialPreparationFailure>>
    {
        match self.outcome.lock() {
            Ok(outcome) => *outcome,
            Err(_) => Some(Err(ClaimedCredentialPreparationFailure::Unavailable)),
        }
    }

    fn record(
        &self,
        result: Result<ClaimedCredentialPreparationProgress, ClaimedCredentialPreparationFailure>,
    ) {
        if let Ok(mut outcome) = self.outcome.lock() {
            *outcome = Some(result);
        }
    }
}

#[async_trait::async_trait]
impl ManagedCredentialRolloutTarget for ClaimedCredentialRolloutAdoption<'_> {
    async fn rollout(
        &self,
        event: &ManagedCredentialRollout,
    ) -> Result<ManagedCredentialAdoptionProgress, ManagedCredentialAdoptionError> {
        self.adoption.apply_vault_rollout(event, Some(self)).await
    }
}

fn claimed_validation_failure(
    error: awaken_session_execution_contract::SessionMutationError,
) -> ClaimedCredentialPreparationFailure {
    use awaken_session_execution_contract::{
        SessionAdmissionFailure as Admission, SessionMutationError as Mutation,
        SessionRealizationControlFailure as Control,
    };
    match error {
        Mutation::Conflict => ClaimedCredentialPreparationFailure::Conflict,
        Mutation::NotFound | Mutation::Admission(Admission::Control(Control::NotFound)) => {
            ClaimedCredentialPreparationFailure::NotFound
        }
        Mutation::Admission(Admission::Control(Control::Conflict)) => {
            ClaimedCredentialPreparationFailure::Conflict
        }
        Mutation::Admission(Admission::Control(Control::NotReady)) => {
            ClaimedCredentialPreparationFailure::NotReady
        }
        Mutation::Unavailable(_)
        | Mutation::NotApplied(_)
        | Mutation::Admission(Admission::Control(
            Control::Unavailable(_) | Control::StaleOwnership,
        ))
        | Mutation::Admission(Admission::Runtime {
            kind: awaken_runtime_contract::runs::RunErrorKind::Unavailable,
            ..
        }) => ClaimedCredentialPreparationFailure::Unavailable,
        _ => ClaimedCredentialPreparationFailure::Invalid,
    }
}

/// Claimed-Session credential preparation over pending Managed Vault `Update`
/// rollouts. Executed under the authenticated Dispatch claim before
/// `begin_session_realization` so a busy `Running` Session can monotonically
/// adopt a hot-rotated MCP bearer across Run admission/retry without
/// deadlocking against the ordinary Idle-only rollout gate.
pub struct ClaimedCredentialRolloutPreparer {
    adoption: Arc<SessionCredentialRolloutAdoption>,
    rollouts: Arc<dyn PendingManagedCredentialRollouts>,
}

#[async_trait::async_trait]
impl awaken_session_execution_contract::ClaimedSessionCredentialPreparer
    for ClaimedCredentialRolloutPreparer
{
    async fn prepare_claimed_session_credentials(
        &self,
        context: &dyn awaken_session_execution_contract::ClaimedSessionCredentialPreparationContext,
        command: &awaken_session_execution_contract::BeginSessionRealization,
    ) -> Result<(), awaken_session_execution_contract::SessionRealizationControlFailure> {
        use awaken_session_execution_contract::SessionRealizationControlFailure as Failure;

        let session = match self.adoption.roots.session(&command.session_id).await {
            Ok(session) => session,
            Err(awaken_session_contract::SessionRepositoryError::NotFound) => return Ok(()),
            Err(error) => return Err(Failure::Unavailable(error.to_string())),
        };
        if session.is_terminal() || !session.environment.admits_realization_effects() {
            return Ok(());
        }
        let workspace_id = match self.adoption.roots.owner(&command.session_id).await {
            Ok(owner) => owner,
            Err(awaken_session_application::SessionMutationError::NotFound) => return Ok(()),
            Err(error) => return Err(Failure::Unavailable(error.to_string())),
        };
        let mut source_ids = Vec::new();
        for attachment in session.mcp.desired_attachments() {
            if let Some(access) = attachment.credential.as_ref() {
                let id = CredentialSourceId(access.credential.id.clone());
                if !source_ids.contains(&id) {
                    source_ids.push(id);
                }
            }
        }
        if source_ids.is_empty() {
            return Ok(());
        }
        let events = self
            .rollouts
            .pending_update_rollouts_for_sources(&workspace_id, &source_ids)
            .await
            .map_err(|error| Failure::Unavailable(error.to_string()))?;
        // When multiple Update rollouts are pending for the same source (e.g.
        // rev 2 then rev 3 while the Session stayed Running), Vault serves only
        // the latest revision. Delivering a superseded revision would fail the
        // exact-revision check in `normalize_mcp_drafts`, whereas adopting the
        // latest pending revision monotonically satisfies every earlier outbox
        // event once background reconciliation observes the new revision.
        let mut latest_by_source: std::collections::BTreeMap<
            String,
            awaken_credential_contract::ManagedCredentialRollout,
        > = std::collections::BTreeMap::new();
        for event in events {
            let key = event.source_id.0.clone();
            let replace = latest_by_source.get(&key).is_none_or(|existing| {
                (
                    event.source_version,
                    event.credential_revision,
                    event.id.as_str(),
                ) > (
                    existing.source_version,
                    existing.credential_revision,
                    existing.id.as_str(),
                )
            });
            if replace {
                latest_by_source.insert(key, event);
            }
        }
        for event in latest_by_source.into_values() {
            let scoped = self.adoption.for_claimed_preparation(context);
            let delivered = self.rollouts.deliver_rollout(&event, &scoped).await;
            match scoped.outcome() {
                Some(Ok(
                    ClaimedCredentialPreparationProgress::AlreadyAdopted
                    | ClaimedCredentialPreparationProgress::DesiredCommitted,
                ))
                | Some(Err(ClaimedCredentialPreparationFailure::NotFound)) => {}
                Some(Err(ClaimedCredentialPreparationFailure::NotReady)) => {
                    return Err(Failure::NotReady);
                }
                Some(Err(ClaimedCredentialPreparationFailure::Conflict)) => {
                    return Err(Failure::Conflict);
                }
                Some(Err(ClaimedCredentialPreparationFailure::Invalid)) => {
                    return Err(Failure::Invalid(
                        "claimed Session credential preparation was rejected".into(),
                    ));
                }
                Some(Err(ClaimedCredentialPreparationFailure::Unavailable)) => {
                    return Err(Failure::Unavailable(
                        "claimed Session credential preparation is unavailable".into(),
                    ));
                }
                None => {
                    if let Err(error) = delivered {
                        return Err(Failure::Unavailable(error.to_string()));
                    }
                }
            }
        }
        Ok(())
    }
}

/// The private rollout route over this Coordinator's Session adoption.
pub(crate) fn router(
    sessions: &Arc<SessionApplication>,
    managed: &Arc<awaken_protocol_managed::ManagedState>,
    authenticator: Arc<dyn awaken_service_auth_contract::ServiceRequestAuthenticator>,
) -> axum::Router {
    crate::credential_rollout_router_with_authenticator(
        SessionCredentialRolloutAdoption::over_managed(sessions, managed),
        authenticator,
    )
}
