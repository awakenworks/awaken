// @formal surface obligation=config.generation_is_monotonic
// @formal surface obligation=config.stale_writer_never_applies
// @formal surface obligation=session_execution.terminal_state_never_reopens
// @formal reason: Revisioned Session update path.
//! Canonical mutable Session command and its durable/effect ordering.

use crate::mutation::ROOT_CAS_ATTEMPTS;
use awaken_time::WallClockExt as _;
use std::collections::BTreeMap;

use awaken_agent_contract::stable_fingerprint;
use awaken_runtime_contract::runs::RunError;
use awaken_session_configuration_contract::SessionToolConfiguration;
use awaken_session_configuration_contract::mcp::McpAttachmentState;
use awaken_session_configuration_contract::resource::realization_lease_is_live_at;
use awaken_session_contract::{IdempotencyRecord, PersistedSession, SessionExecutionState};
use awaken_session_contract::{SessionFieldUpdate, SessionUpdateChanges};
use awaken_session_types::SessionRevision;

use std::sync::Arc;

use super::{McpAttachmentCandidate, SessionMutationError, mutation::repository_failure};

/// Authority behind one MCP desired-set replacement. Public Managed authoring
/// and server-owned credential lifecycle share the canonical MCP state machine,
/// but only the latter may cross a profiled Session's immutable authoring fence.
#[derive(Clone, Debug)]
pub enum SessionMcpUpdate {
    PublicReplacement(Vec<McpAttachmentCandidate>),
    CredentialLifecycle {
        source_id: String,
        revoked: bool,
        candidates: Vec<McpAttachmentCandidate>,
    },
}

impl SessionMcpUpdate {
    fn is_public_replacement(&self) -> bool {
        matches!(self, Self::PublicReplacement(_))
    }

    fn candidates(&self) -> Vec<McpAttachmentCandidate> {
        match self {
            Self::PublicReplacement(candidates) | Self::CredentialLifecycle { candidates, .. } => {
                candidates.clone()
            }
        }
    }
}

/// Protocol-neutral mutable Session command.
#[derive(Clone, Debug)]
pub struct SessionUpdateCommand {
    pub title: Option<SessionFieldUpdate<String>>,
    pub metadata: Option<SessionMetadataUpdate>,
    pub budget: Option<SessionFieldUpdate<u64>>,
    pub tools: Option<SessionToolConfiguration>,
    pub mcp_update: Option<SessionMcpUpdate>,
    pub idempotency_key: Option<String>,
    /// Opaque request-equivalence fingerprint compiled by the interface that
    /// owns the request representation.
    pub request_fingerprint: String,
    pub if_match: Option<SessionRevision>,
}

/// Session metadata is patched by key rather than replaced wholesale.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SessionMetadataUpdate {
    Clear,
    Patch(BTreeMap<String, Option<String>>),
}

/// Committed outcome. `command_revision` remains the original receipt revision
/// on a replay even when later root mutations have advanced `session.revision`.
#[derive(Clone, Debug)]
pub struct SessionUpdateOutcome {
    pub session: PersistedSession,
    pub command_revision: SessionRevision,
    pub command_applied: bool,
    pub changes: SessionUpdateChanges,
}

/// Failure from the mutable Session command.
#[derive(Debug, thiserror::Error)]
pub enum SessionUpdateError {
    #[error("Session was not found")]
    NotFound,
    #[error("Session updates require an idle Session")]
    NotIdle,
    #[error("terminated or archived Session cannot be updated")]
    Terminal,
    #[error("Session baseline is not frozen")]
    NotFrozen,
    #[error("Session revision conflict")]
    Conflict,
    #[error("Session idempotency key was reused with another payload")]
    IdempotencyMismatch,
    #[error("Session update was rejected: {0}")]
    Rejected(#[source] RunError),
    #[error("Session realization failed: {}", crate::realization::realization_failure_message(.0))]
    Realization(#[source] awaken_session_execution_contract::SessionRealizationDriveError),
    /// Durable truth and its command receipt committed before realization or a
    /// disposable Runtime projection failed. The outcome lets interface
    /// adapters project the committed fact once and an idempotent replay repairs
    /// the effect from current durable truth.
    #[error("Session projection failed after commit: {source}")]
    ProjectionAfterCommit {
        outcome: Box<SessionUpdateOutcome>,
        #[source]
        source: RunError,
    },
    #[error("Session update persistence is unavailable: {0}")]
    Unavailable(String),
}

impl SessionUpdateError {
    fn mutation(error: SessionMutationError) -> Self {
        match error {
            SessionMutationError::Admission(error) => Self::Rejected(error.into()),
            SessionMutationError::NotFound => Self::NotFound,
            SessionMutationError::Conflict => Self::Conflict,
            SessionMutationError::IdempotencyMismatch => Self::IdempotencyMismatch,
            SessionMutationError::Unavailable(message)
            | SessionMutationError::NotApplied(message)
            | SessionMutationError::StaleUsageObservation(message) => Self::Unavailable(message),
            error @ (SessionMutationError::Internal(_) | SessionMutationError::Invalid(_)) => {
                Self::Rejected(error.into())
            }
        }
    }
}

fn mcp_projection_requires_realization(
    session: &PersistedSession,
    runtime_incarnation: &str,
    now_unix_ms: u64,
) -> bool {
    let lease_is_current = session.realization.as_ref().is_some_and(|lease| {
        lease.runtime_incarnation == runtime_incarnation
            && realization_lease_is_live_at(lease.expires_at_unix_ms, now_unix_ms)
    });
    let active_requires_new_owner = !lease_is_current
        && session
            .mcp
            .attachments
            .iter()
            .any(|attachment| attachment.state == McpAttachmentState::Active);
    session.mcp.needs_realization() || active_requires_new_owner
}

fn claimed_preparation_error(
    error: awaken_session_execution_contract::SessionRealizationControlFailure,
) -> SessionUpdateError {
    use awaken_session_execution_contract::SessionRealizationControlFailure as Failure;
    match error {
        Failure::NotReady => SessionUpdateError::NotIdle,
        Failure::Terminal => SessionUpdateError::Terminal,
        Failure::Conflict => SessionUpdateError::Conflict,
        Failure::NotFound => SessionUpdateError::NotFound,
        Failure::Invalid(_) | Failure::Internal(_) | Failure::Retired => {
            SessionUpdateError::Rejected(RunError::bad_request(error.to_string()))
        }
        Failure::Unavailable(_) | Failure::StaleOwnership => {
            SessionUpdateError::Unavailable(error.to_string())
        }
    }
}

fn claimed_preparation_mutation_error(error: SessionMutationError) -> SessionUpdateError {
    match error {
        SessionMutationError::Admission(crate::SessionAdmissionFailure::Control(cause)) => {
            claimed_preparation_error(cause)
        }
        error => SessionUpdateError::mutation(error),
    }
}

fn realization_failure_after_commit(
    error: awaken_session_execution_contract::SessionRealizationDriveError,
) -> RunError {
    match error {
        awaken_session_execution_contract::SessionRealizationDriveError::Effect(source) => {
            source.into()
        }
        awaken_session_execution_contract::SessionRealizationDriveError::Control(
            awaken_session_execution_contract::SessionRealizationControlFailure::Invalid(message),
        ) => RunError::bad_request(message),
        awaken_session_execution_contract::SessionRealizationDriveError::Control(error) => {
            RunError::internal(error.to_string())
        }
        awaken_session_execution_contract::SessionRealizationDriveError::DidNotConverge => {
            RunError::internal("Session realization did not converge")
        }
    }
}

pub(crate) fn validate_credential_lifecycle_replacement(
    mcp: &crate::session_mcp::SessionMcpAttachmentSet,
    source_id: &str,
    revoked: bool,
    drafts: &[crate::session_mcp::McpAttachmentDraft],
) -> Result<(), RunError> {
    if source_id.trim().is_empty() {
        return Err(RunError::bad_request(
            "credential lifecycle source identity is empty",
        ));
    }
    let current = mcp.desired_attachments();
    let next = drafts
        .iter()
        .map(|draft| (draft.name.as_str(), draft))
        .collect::<BTreeMap<_, _>>();
    if next
        .keys()
        .any(|name| !current.iter().any(|attachment| attachment.name == **name))
    {
        return Err(RunError::bad_request(
            "credential lifecycle cannot add an MCP attachment",
        ));
    }

    for attachment in current {
        let current_credential = attachment
            .credential
            .as_ref()
            .map(|access| (&access.credential.id, access.credential.revision));
        let uses_source = current_credential
            .as_ref()
            .is_some_and(|(id, _)| id.as_str() == source_id);
        let candidate = next.get(attachment.name.as_str()).copied();
        if revoked && uses_source {
            if candidate.is_some() {
                return Err(RunError::bad_request(
                    "credential revocation must remove the affected MCP attachment",
                ));
            }
            continue;
        }
        let candidate = candidate.ok_or_else(|| {
            RunError::bad_request("credential lifecycle cannot remove an unrelated MCP attachment")
        })?;
        if candidate.target != attachment.target
            || candidate.prompts_as_skills != attachment.prompts_as_skills
            || candidate.origin != attachment.origin
        {
            return Err(RunError::bad_request(
                "credential lifecycle cannot change MCP topology",
            ));
        }
        let next_credential = candidate
            .credential
            .as_ref()
            .map(|access| (&access.credential.id, access.credential.revision));
        if uses_source {
            let Some((next_id, next_revision)) = next_credential else {
                return Err(RunError::bad_request(
                    "credential lifecycle update cannot clear an active credential",
                ));
            };
            let (_, current_revision) = current_credential.expect("source match has credential");
            if next_id.as_str() != source_id || next_revision < current_revision {
                return Err(RunError::bad_request(
                    "credential lifecycle update must be monotonic for the same source",
                ));
            }
        } else if next_credential != current_credential {
            return Err(RunError::bad_request(
                "credential lifecycle cannot change an unrelated credential",
            ));
        }
    }
    Ok(())
}

fn configuration_failure(
    error: awaken_session_contract::SessionAggregateCommandError,
) -> SessionUpdateError {
    match error {
        awaken_session_contract::SessionAggregateCommandError::ConfigurationNotIdle => {
            SessionUpdateError::NotIdle
        }
        awaken_session_contract::SessionAggregateCommandError::ConfigurationTerminal => {
            SessionUpdateError::Terminal
        }
        error => SessionUpdateError::Rejected(RunError::bad_request(error.to_string())),
    }
}

fn apply_configuration_update(
    session: &mut crate::SessionAggregate,
    command: &SessionUpdateCommand,
) -> Result<(), SessionUpdateError> {
    if command.title.is_none() && command.metadata.is_none() && command.tools.is_none() {
        return Ok(());
    }
    let mut configuration = session.configuration().map_err(configuration_failure)?;
    if let Some(title) = &command.title {
        configuration.set_title(match title {
            SessionFieldUpdate::Clear => None,
            SessionFieldUpdate::Replace(title) => Some(title.clone()),
        });
    }
    if let Some(patch) = &command.metadata {
        match patch {
            SessionMetadataUpdate::Clear => configuration.clear_metadata(),
            SessionMetadataUpdate::Patch(patch) => configuration.patch_metadata(patch),
        }
    }
    if let Some(tools) = &command.tools {
        configuration
            .set_tools(tools.clone())
            .map_err(configuration_failure)?;
    }
    Ok(())
}

/// Freeze the original committed-prefix read and record one aggregate decision.
/// Exact receipt replay and no-op classification precede this phase; it adds no
/// executor, persistence authority, timer, or publication path.
async fn record_update_fact(
    projection: &dyn awaken_session_execution_contract::SessionProjectionSource,
    session: &mut awaken_session_contract::SessionAggregate,
    before: &PersistedSession,
    mcp_changed: bool,
) -> Result<SessionUpdateChanges, SessionUpdateError> {
    let changes = session.configuration_update_changes(before, mcp_changed);
    let observed_runtime = if changes.any() {
        projection
            .projection_thread_snapshot(&session.session_id, session.session_id.as_str(), None)
            .await
            .map_err(SessionUpdateError::Rejected)?
            .map_or(
                awaken_session_contract::SessionEventProjectionAnchor {
                    source_commit_cursor: 0,
                },
                |snapshot| awaken_session_contract::SessionEventProjectionAnchor {
                    source_commit_cursor: snapshot.store_cursor,
                },
            )
    } else {
        awaken_session_contract::SessionEventProjectionAnchor {
            source_commit_cursor: 0,
        }
    };
    session
        .record_configuration_update(before, mcp_changed, observed_runtime)
        .map_err(|error| SessionUpdateError::Rejected(RunError::bad_request(error.to_string())))
}

/// A command that only lowers an Active budget threshold. It is admitted while
/// a Run executes, so the next model effect obeys the current authority; every
/// other field still waits for an Idle root (ADR-0103).
fn is_budget_only_tightening(
    command: &SessionUpdateCommand,
    session: &awaken_session_contract::SessionAggregate,
) -> bool {
    command.title.is_none()
        && command.metadata.is_none()
        && command.tools.is_none()
        && command.mcp_update.is_none()
        && matches!(
            (&command.budget, session.budget.max_list_cost_minor()),
            (Some(SessionFieldUpdate::Replace(next)), Some(current)) if *next < current
        )
}

fn compile_update_tool_settings(
    compiler: &dyn awaken_tool_contract::ToolConfigurationCompiler,
    command: &SessionUpdateCommand,
    session: &awaken_session_contract::SessionAggregate,
    preparation: Option<
        &dyn awaken_session_execution_contract::ClaimedSessionCredentialPreparationContext,
    >,
) -> Result<SessionUpdateCommand, SessionUpdateError> {
    let kind = if matches!(
        command.mcp_update,
        Some(SessionMcpUpdate::CredentialLifecycle { .. })
    ) {
        awaken_session_contract::SessionUpdateKind::CredentialLifecycle
    } else if is_budget_only_tightening(command, session) {
        awaken_session_contract::SessionUpdateKind::BudgetTightening
    } else {
        awaken_session_contract::SessionUpdateKind::Authoring
    };
    let claimed_credential = kind
        == awaken_session_contract::SessionUpdateKind::CredentialLifecycle
        && preparation.is_some_and(|context| {
            session.admits_claimed_mcp_credential_preparation(
                context.thread_id(),
                &context.activation().run_id,
            )
        });
    if session.is_terminal() {
        return Err(SessionUpdateError::Terminal);
    }
    if !awaken_session_contract::session_admits_update(session, kind) && !claimed_credential {
        return Err(SessionUpdateError::NotIdle);
    }
    if command.if_match.unwrap_or(session.revision) != session.revision {
        return Err(SessionUpdateError::Conflict);
    }
    // Omission preserves the already frozen settings. Unrelated authoring or
    // credential commands must not depend on recompiling those old settings.
    let Some(authored_tools) = &command.tools else {
        return Ok(command.clone());
    };
    let tools = crate::tool_compilation::compile_tool_settings(compiler, authored_tools.clone())
        .map_err(SessionUpdateError::Rejected)?;
    Ok(SessionUpdateCommand {
        tools: Some(tools),
        ..command.clone()
    })
}

/// The Session update command: title, metadata, budget, tool settings and
/// the MCP attachment set, applied through the root CAS and then projected
/// into the Runtime. It holds the CAS kernel, the clock, the credential and
/// lifecycle components, the realization and activity components that project
/// and resume after a commit, the executable-projection refresh, the tool
/// compiler and the Environment, budget and committed-projection runtime roles.
pub struct SessionUpdateCommands {
    mutations: Arc<crate::SessionMutations>,
    clock: Arc<dyn awaken_time::WallClock>,
    credentials: Arc<crate::SessionCredentials>,
    lifecycle: Arc<crate::SessionLifecycle>,
    work_assignments: Arc<crate::SessionWorkAssignments>,
    realizations: Arc<crate::SessionRealizations>,
    activities: Arc<crate::SessionActivities>,
    executable_projections: crate::ExecutableProjections,
    tool_configuration_compiler: Arc<dyn awaken_tool_contract::ToolConfigurationCompiler>,
    placement: awaken_session_execution_contract::SessionPlacementRoles,
    budget: Arc<dyn awaken_session_execution_contract::BudgetAccounting>,
    projection: Arc<dyn awaken_session_execution_contract::SessionProjectionSource>,
}

/// The collaborators one [`SessionUpdateCommands`] is built from.
pub(crate) struct SessionUpdateCollaborators {
    pub(crate) mutations: Arc<crate::SessionMutations>,
    pub(crate) clock: Arc<dyn awaken_time::WallClock>,
    pub(crate) credentials: Arc<crate::SessionCredentials>,
    pub(crate) lifecycle: Arc<crate::SessionLifecycle>,
    pub(crate) work_assignments: Arc<crate::SessionWorkAssignments>,
    pub(crate) realizations: Arc<crate::SessionRealizations>,
    pub(crate) activities: Arc<crate::SessionActivities>,
    pub(crate) executable_projections: crate::ExecutableProjections,
    pub(crate) tool_configuration_compiler:
        Arc<dyn awaken_tool_contract::ToolConfigurationCompiler>,
    pub(crate) runtime: crate::SessionExecutionRoles,
}

impl SessionUpdateCommands {
    pub(crate) fn new(collaborators: SessionUpdateCollaborators) -> Self {
        let SessionUpdateCollaborators {
            mutations,
            clock,
            credentials,
            lifecycle,
            work_assignments,
            realizations,
            activities,
            executable_projections,
            tool_configuration_compiler,
            runtime,
        } = collaborators;
        Self {
            mutations,
            clock,
            credentials,
            lifecycle,
            work_assignments,
            realizations,
            activities,
            executable_projections,
            tool_configuration_compiler,
            placement: runtime.placement.clone(),
            budget: runtime.budget.clone(),
            projection: runtime.projection_handle(),
        }
    }

    #[must_use]
    pub fn update_operation_id(session_id: &str, idempotency_key: &str) -> String {
        stable_fingerprint(&(session_id, idempotency_key))
    }

    /// Reconcile the current desired set through its one aggregate law: a
    /// failed generation allocates N+1, while obsolete never-started requests
    /// retire without replacing the current head. Exact command replay retains
    /// the original update receipt and never re-authors public fields.
    async fn reconcile_mcp_update_intent(
        &self,
        session_id: &awaken_session_types::SessionId,
        preparation: Option<
            &dyn awaken_session_execution_contract::ClaimedSessionCredentialPreparationContext,
        >,
    ) -> Result<PersistedSession, SessionUpdateError> {
        let mutations = &self.mutations;
        let commit = preparation.map_or(
            mutations.as_ref() as &dyn crate::SessionRootCommit,
            |context| context.root_commit(mutations.as_ref()),
        );
        let owner_scope = mutations
            .owner(session_id)
            .await
            .map_err(SessionUpdateError::mutation)?;
        for attempt in 0..ROOT_CAS_ATTEMPTS {
            let mut session = mutations
                .session_aggregate(session_id)
                .await
                .map_err(repository_failure)
                .map_err(SessionUpdateError::mutation)?;
            self.verify_claimed_credential_preparation(preparation, &session)
                .await?;
            let desired = session.mcp.desired_attachments();
            let drafts = desired
                .into_iter()
                .map(|attachment| crate::session_mcp::McpAttachmentDraft {
                    name: attachment.name.clone(),
                    target: attachment.target.clone(),
                    prompts_as_skills: attachment.prompts_as_skills,
                    credential: attachment.credential.clone(),
                    origin: attachment.origin,
                })
                .collect();
            let selected_holder = session
                .frozen_baseline()
                .ok_or(SessionUpdateError::NotFrozen)?
                .environment
                .credential_realization
                .mcp_holder
                .clone();
            let plan = session
                .mcp()
                .request_full_replacement(drafts, Some(selected_holder))
                .map_err(|error| {
                    SessionUpdateError::Unavailable(format!(
                        "committed MCP update could not allocate a retry generation: {error}"
                    ))
                })?;
            if !plan.changed {
                if preparation.is_some()
                    && !commit
                        .validate(&session.session_id, session.revision)
                        .await
                        .map_err(claimed_preparation_mutation_error)?
                {
                    continue;
                }
                return Ok(session.into_snapshot());
            }
            match mutations
                .commit_session_snapshot_with_outcome_using(
                    commit,
                    &owner_scope,
                    session,
                    "retry-mcp-update-realization",
                    Vec::new(),
                )
                .await
            {
                Ok(commit) => return Ok(commit.into_session()),
                Err(SessionMutationError::Conflict) if attempt + 1 < ROOT_CAS_ATTEMPTS => {
                    continue;
                }
                Err(error) => return Err(claimed_preparation_mutation_error(error)),
            }
        }
        Err(SessionUpdateError::Conflict)
    }

    /// Apply one mutable Session command and its durable receipt through the
    /// sole root CAS, then reconcile realization and disposable Runtime effects.
    pub async fn update_session(
        &self,
        session_id: &awaken_session_types::SessionId,
        command: SessionUpdateCommand,
    ) -> Result<SessionUpdateOutcome, SessionUpdateError> {
        self.update_session_inner(session_id, command, None).await
    }

    /// Commit a monotonic credential pin under the original claim admission.
    /// Held contexts preserve exact-row exclusion. PostgreSQL revalidates the
    /// same final Root gate for every CAS and current-revision read result.
    /// Physical realization follows the canonical begin/drive protocol.
    pub async fn update_claimed_session_credentials(
        &self,
        context: &dyn awaken_session_execution_contract::ClaimedSessionCredentialPreparationContext,
        session_id: &awaken_session_types::SessionId,
        command: SessionUpdateCommand,
    ) -> Result<SessionUpdateOutcome, SessionUpdateError> {
        if context.session_id() != session_id.as_str()
            || context.session_work_authority().session_id() != session_id
            || command.title.is_some()
            || command.metadata.is_some()
            || command.budget.is_some()
            || command.tools.is_some()
            || !matches!(
                command.mcp_update,
                Some(SessionMcpUpdate::CredentialLifecycle { revoked: false, .. })
            )
        {
            return Err(SessionUpdateError::Rejected(RunError::bad_request(
                "claimed credential preparation permits only the exact Session's credential update",
            )));
        }
        self.update_session_inner(session_id, command, Some(context))
            .await
    }

    async fn verify_claimed_credential_preparation(
        &self,
        preparation: Option<
            &dyn awaken_session_execution_contract::ClaimedSessionCredentialPreparationContext,
        >,
        session: &awaken_session_contract::SessionAggregate,
    ) -> Result<(), SessionUpdateError> {
        let Some(context) = preparation else {
            return Ok(());
        };
        context
            .verify_current_session_at(session.session_id.as_str(), self.clock.now_ms())
            .await
            .map_err(claimed_preparation_error)?;
        if session.is_terminal() {
            return Err(SessionUpdateError::Rejected(RunError::bad_request(
                "claimed credential preparation has inconsistent current Run coordinates",
            )));
        }
        if session.execution != SessionExecutionState::Idle {
            if session.active_activity_epochs.len() > 1 {
                return Err(SessionUpdateError::NotIdle);
            }
            let complete_current = session
                .run_activities()
                .is_some_and(|(records, unrecorded)| {
                    !unrecorded
                        && session.active_activity_epochs.first().is_some_and(|epoch| {
                            records.iter().any(|record| {
                                record.activity_epoch().get() == *epoch
                                    && record.thread_id() == context.thread_id()
                                    && record.run_id() == &context.activation().run_id
                            })
                        })
                });
            if !complete_current {
                return Err(SessionUpdateError::Rejected(RunError::bad_request(
                    "claimed credential preparation requires the original current Run activity receipt",
                )));
            }
            if !session.admits_claimed_mcp_credential_preparation(
                context.thread_id(),
                &context.activation().run_id,
            ) {
                return Err(SessionUpdateError::NotIdle);
            }
        }
        Ok(())
    }

    async fn update_session_inner(
        &self,
        session_id: &awaken_session_types::SessionId,
        command: SessionUpdateCommand,
        preparation: Option<
            &dyn awaken_session_execution_contract::ClaimedSessionCredentialPreparationContext,
        >,
    ) -> Result<SessionUpdateOutcome, SessionUpdateError> {
        if let Some(context) = preparation {
            context
                .verify_current_at(self.clock.now_ms())
                .await
                .map_err(claimed_preparation_error)?;
        }
        let command_record = command
            .idempotency_key
            .as_ref()
            .map(|key| IdempotencyRecord {
                key: format!(
                    "managed:update-command:{session_id}:{}",
                    Self::update_operation_id(session_id.as_str(), key)
                ),
                payload_hash: command.request_fingerprint.clone(),
            });

        if let Some(record) = &command_record
            && let Some(receipt) = self
                .mutations
                .repository()
                .idempotency_receipt(session_id, &record.key)
                .await
                .map_err(repository_failure)
                .map_err(SessionUpdateError::mutation)?
        {
            if receipt.payload_hash != record.payload_hash {
                return Err(SessionUpdateError::IdempotencyMismatch);
            }
            let admission = if command.mcp_update.is_some() {
                Some(
                    self.executable_projections
                        .refresh()
                        .await
                        .map_err(SessionUpdateError::Unavailable)?,
                )
            } else {
                None
            };
            let session = if command.mcp_update.is_some() {
                admission
                    .as_ref()
                    .expect("MCP retry acquired executable admission")
                    .enter(|| self.reconcile_mcp_update_intent(session_id, preparation))
                    .await?
            } else {
                self.mutations
                    .session_aggregate(session_id)
                    .await
                    .map_err(repository_failure)
                    .map_err(SessionUpdateError::mutation)?
                    .into_snapshot()
            };
            let outcome = SessionUpdateOutcome {
                session,
                command_revision: receipt.committed_revision,
                command_applied: false,
                changes: SessionUpdateChanges::default(),
            };
            return self
                .reconcile_update_runtime_for_preparation(outcome, &command, preparation)
                .await;
        }

        let persisted = self
            .mutations
            .repository()
            .get(session_id)
            .await
            .map_err(repository_failure)
            .map_err(SessionUpdateError::mutation)?;
        if let Some(SessionMcpUpdate::CredentialLifecycle { .. }) = &command.mcp_update
            && (command.title.is_some()
                || command.metadata.is_some()
                || command.budget.is_some()
                || command.tools.is_some())
        {
            return Err(SessionUpdateError::Rejected(RunError::bad_request(
                "credential lifecycle cannot mutate Session authoring fields",
            )));
        }
        if let Some(baseline) = persisted.frozen_baseline()
            && !baseline.mutation_policy.admits_public_agent_mutation()
            && (command.tools.is_some()
                || command
                    .mcp_update
                    .as_ref()
                    .is_some_and(SessionMcpUpdate::is_public_replacement))
        {
            return Err(SessionUpdateError::Rejected(RunError::bad_request(
                "profiled Session agent configuration is immutable",
            )));
        }

        let admission = if command.mcp_update.is_some() {
            Some(
                self.executable_projections
                    .refresh()
                    .await
                    .map_err(SessionUpdateError::Unavailable)?,
            )
        } else {
            None
        };

        for attempt in 0..ROOT_CAS_ATTEMPTS {
            let update = || {
                self.update_session_once(session_id, &command, command_record.clone(), preparation)
            };
            let result = match admission.as_ref() {
                Some(admission) => admission.enter(update).await,
                None => update().await,
            };
            match result {
                Err(SessionUpdateError::Conflict)
                    if command.if_match.is_none() && attempt + 1 < ROOT_CAS_ATTEMPTS =>
                {
                    continue;
                }
                Ok(outcome) => {
                    let reconciled = self
                        .reconcile_update_runtime_for_preparation(outcome, &command, preparation)
                        .await;
                    if preparation.is_some()
                        && matches!(&reconciled, Err(SessionUpdateError::Conflict))
                        && command.if_match.is_none()
                        && attempt + 1 < ROOT_CAS_ATTEMPTS
                    {
                        continue;
                    }
                    return reconciled;
                }
                result => return result,
            }
        }
        Err(SessionUpdateError::Conflict)
    }

    async fn reconcile_update_runtime_for_preparation(
        &self,
        outcome: SessionUpdateOutcome,
        command: &SessionUpdateCommand,
        preparation: Option<
            &dyn awaken_session_execution_contract::ClaimedSessionCredentialPreparationContext,
        >,
    ) -> Result<SessionUpdateOutcome, SessionUpdateError> {
        if let Some(context) = preparation {
            if !context
                .validate_session_revision(
                    &outcome.session.session_id,
                    outcome.session.revision,
                    self.clock.now_ms(),
                )
                .await
                .map_err(claimed_preparation_mutation_error)?
            {
                return Err(SessionUpdateError::Conflict);
            }
            // The caller drives the one original realization protocol after
            // this desired-state commit. Do not acquire another driver here.
            return Ok(outcome);
        }
        self.reconcile_update_runtime(outcome, command).await
    }

    async fn reconcile_update_runtime(
        &self,
        mut outcome: SessionUpdateOutcome,
        command: &SessionUpdateCommand,
    ) -> Result<SessionUpdateOutcome, SessionUpdateError> {
        if command.mcp_update.is_some()
            && mcp_projection_requires_realization(
                &outcome.session,
                self.realizations.runtime_incarnation(),
                self.clock.now_ms(),
            )
        {
            if outcome.session.requires_external_environment_owner() {
                // The committed root and its ordinary preparation index are
                // the demand. A local process role cannot replace the remote
                // Worker's lease, and a pending desired pin is not adoption.
                if let Err(source) = self
                    .work_assignments
                    .wake_for_mcp_update(&outcome.session)
                    .await
                {
                    return Err(SessionUpdateError::ProjectionAfterCommit {
                        outcome: Box::new(outcome),
                        source,
                    });
                }
                self.lifecycle.request_reconciliation();
            } else {
                match self
                    .realizations
                    .realize_session_after_refresh(&outcome.session.session_id)
                    .await
                {
                    Ok(session) => outcome.session = session,
                    Err(error) => {
                        return Err(SessionUpdateError::ProjectionAfterCommit {
                            outcome: Box::new(outcome),
                            source: realization_failure_after_commit(error),
                        });
                    }
                }
            }
        }
        if command.tools.is_some()
            && (outcome.changes.tools() || !outcome.command_applied)
            && let Err(source) = self
                .placement
                .replace_session_tools(
                    outcome.session.session_id.as_str(),
                    outcome.session.tools.clone(),
                )
                .await
        {
            return Err(SessionUpdateError::ProjectionAfterCommit {
                outcome: Box::new(outcome),
                source,
            });
        }
        if command.budget.is_some() && outcome.session.budget.can_admit_model_request() {
            outcome = self.resume_budget_pauses(outcome).await?;
        }
        Ok(outcome)
    }

    async fn resume_budget_pauses(
        &self,
        mut outcome: SessionUpdateOutcome,
    ) -> Result<SessionUpdateOutcome, SessionUpdateError> {
        let budget_runtime = self.budget.as_ref();

        use awaken_session_application_contract::{
            SessionBudgetResumeDelivery, SessionBudgetResumeDisposition, SessionBudgetResumeTicket,
        };

        let session_id = outcome.session.session_id.clone();
        let tickets = budget_runtime
            .session_budget_resume_tickets(&session_id)
            .await
            .map_err(|source| SessionUpdateError::ProjectionAfterCommit {
                outcome: Box::new(outcome.clone()),
                source,
            })?;

        for pause in tickets
            .into_iter()
            .filter(SessionBudgetResumeTicket::awaits_budget)
        {
            let ticket = pause.ticket;
            let operation_id = format!(
                "budget-resume:{}",
                stable_fingerprint(&(
                    "session-budget-resume-v2",
                    session_id.as_str(),
                    ticket.thread_id.0.as_str(),
                    ticket.run_id.0.as_str(),
                    ticket.correlation_id.as_str(),
                    pause.pause_generation,
                ))
            );
            let (_, session_activity_epoch) = self
                .activities
                .transfer_committed_activity_for_operation(
                    &session_id,
                    &operation_id,
                    pause.prior_session_activity_epoch,
                    (&ticket.thread_id, &ticket.run_id),
                )
                .await
                .map_err(|error| SessionUpdateError::ProjectionAfterCommit {
                    outcome: Box::new(outcome.clone()),
                    source: error.run_error(),
                })?;
            let disposition = match budget_runtime
                .resume_budget_reached(SessionBudgetResumeDelivery {
                    session_id: session_id.clone(),
                    thread_id: ticket.thread_id,
                    run_id: ticket.run_id,
                    correlation_id: ticket.correlation_id,
                    pause_generation: pause.pause_generation,
                    prior_session_activity_epoch: pause.prior_session_activity_epoch,
                    session_activity_epoch,
                })
                .await
            {
                Ok(disposition) => disposition,
                Err(source)
                    if source.kind == awaken_runtime_contract::runs::RunErrorKind::BadRequest =>
                {
                    // The runtime definitively rejected this exact delivery
                    // before executing it. Reclaim the just-opened activity;
                    // dependency/internal failures remain active because their
                    // staging outcome is ambiguous and update replay repairs it.
                    self.lifecycle
                        .acknowledge_activity_settlement(&session_id, session_activity_epoch, None)
                        .await
                        .map_err(|error| SessionUpdateError::ProjectionAfterCommit {
                            outcome: Box::new(outcome.clone()),
                            source: error.run_error(),
                        })?;
                    return Err(SessionUpdateError::ProjectionAfterCommit {
                        outcome: Box::new(outcome),
                        source,
                    });
                }
                Err(source) => {
                    return Err(SessionUpdateError::ProjectionAfterCommit {
                        outcome: Box::new(outcome),
                        source,
                    });
                }
            };
            if disposition == SessionBudgetResumeDisposition::Stale {
                self.lifecycle
                    .acknowledge_activity_settlement(&session_id, session_activity_epoch, None)
                    .await
                    .map_err(|error| SessionUpdateError::ProjectionAfterCommit {
                        outcome: Box::new(outcome.clone()),
                        source: error.run_error(),
                    })?;
            }
        }
        outcome.session = self
            .mutations
            .repository()
            .get(&session_id)
            .await
            .map_err(repository_failure)
            .map_err(SessionUpdateError::mutation)?;
        Ok(outcome)
    }

    /// Prepare a replacement on the borrowed aggregate only. The caller keeps
    /// the same root CAS for MCP and every other field of this command.
    async fn prepare_mcp_replacement(
        &self,
        owner_scope: &str,
        session: &mut crate::SessionAggregate,
        mcp_update: &SessionMcpUpdate,
    ) -> Result<bool, SessionUpdateError> {
        let baseline = session
            .frozen_baseline()
            .ok_or(SessionUpdateError::NotFrozen)?
            .clone();
        let selected_mcp_holder = baseline
            .environment
            .credential_realization
            .mcp_holder
            .clone();
        let drafts = self
            .credentials
            .normalize_mcp_drafts(
                owner_scope,
                mcp_update.candidates(),
                &baseline.mcp_authoring.ordered_vault_ids,
                &selected_mcp_holder,
            )
            .await
            .map_err(SessionUpdateError::Rejected)?;
        if let SessionMcpUpdate::CredentialLifecycle {
            source_id, revoked, ..
        } = mcp_update
        {
            validate_credential_lifecycle_replacement(&session.mcp, source_id, *revoked, &drafts)
                .map_err(SessionUpdateError::Rejected)?;
        }
        let plan = session
            .mcp()
            .request_full_replacement(
                drafts,
                Some(baseline.environment.credential_realization.mcp_holder),
            )
            .map_err(|error| {
                SessionUpdateError::Rejected(RunError::bad_request(error.to_string()))
            })?;
        Ok(plan.changed)
    }

    async fn update_session_once(
        &self,
        session_id: &awaken_session_types::SessionId,
        command: &SessionUpdateCommand,
        command_record: Option<IdempotencyRecord>,
        preparation: Option<
            &dyn awaken_session_execution_contract::ClaimedSessionCredentialPreparationContext,
        >,
    ) -> Result<SessionUpdateOutcome, SessionUpdateError> {
        let mutations = &self.mutations;
        let commit = preparation.map_or(
            mutations.as_ref() as &dyn crate::SessionRootCommit,
            |context| context.root_commit(mutations.as_ref()),
        );
        let owner_scope = mutations
            .owner(session_id)
            .await
            .map_err(SessionUpdateError::mutation)?;
        let mut session = mutations
            .session_aggregate(session_id)
            .await
            .map_err(repository_failure)
            .map_err(SessionUpdateError::mutation)?;
        self.verify_claimed_credential_preparation(preparation, &session)
            .await?;
        // Close the receipt/read race. A concurrent exact command may commit
        // after the public fast-path check but before this snapshot; in that
        // case the durable receipt is authoritative and no second payload is
        // compiled under the same command key.
        if let Some(record) = &command_record
            && let Some(receipt) = self
                .mutations
                .repository()
                .idempotency_receipt(session_id, &record.key)
                .await
                .map_err(repository_failure)
                .map_err(SessionUpdateError::mutation)?
        {
            if receipt.payload_hash != record.payload_hash {
                return Err(SessionUpdateError::IdempotencyMismatch);
            }
            if command.mcp_update.is_some() {
                session = crate::mutation::aggregate_from_snapshot(
                    self.reconcile_mcp_update_intent(session_id, preparation)
                        .await?,
                )
                .map_err(repository_failure)
                .map_err(SessionUpdateError::mutation)?;
            } else {
                // The snapshot above may have raced the exact command commit.
                // Reload after observing its receipt so runtime reconciliation
                // never decides from pre-command budget/tools/metadata truth.
                session = mutations
                    .session_aggregate(session_id)
                    .await
                    .map_err(repository_failure)
                    .map_err(SessionUpdateError::mutation)?;
            }
            return Ok(SessionUpdateOutcome {
                session: session.into_snapshot(),
                command_revision: receipt.committed_revision,
                command_applied: false,
                changes: SessionUpdateChanges::default(),
            });
        }
        let compiler = self.tool_configuration_compiler.as_ref();
        let command = &compile_update_tool_settings(compiler, command, &session, preparation)?;
        let before = session.snapshot().clone();
        let mcp_changed = match command.mcp_update.as_ref() {
            Some(update) => {
                self.prepare_mcp_replacement(&owner_scope, &mut session, update)
                    .await?
            }
            None => false,
        };

        apply_configuration_update(&mut session, command)?;
        if let Some(requested) = &command.budget {
            let limit = match requested {
                SessionFieldUpdate::Clear => None,
                SessionFieldUpdate::Replace(limit) => Some(*limit),
            };
            session
                .budget()
                .update_limit(limit)
                .map_err(configuration_failure)?;
        }

        let changes =
            record_update_fact(self.projection.as_ref(), &mut session, &before, mcp_changed)
                .await?;
        let mut command_applied = true;
        let mut command_revision = session.revision;
        if changes.title()
            || changes.metadata()
            || changes.tools()
            || mcp_changed
            || changes.budget()
            || command_record.is_some()
        {
            self.verify_claimed_credential_preparation(preparation, &session)
                .await?;
            let commit = match command_record {
                Some(record) => mutations
                    .commit_session_snapshot_with_record_using(
                        commit,
                        &owner_scope,
                        session,
                        record,
                        Vec::new(),
                    )
                    .await
                    .map_err(claimed_preparation_mutation_error)?,
                None => mutations
                    .commit_session_snapshot_with_outcome_using(
                        commit,
                        &owner_scope,
                        session,
                        "update",
                        Vec::new(),
                    )
                    .await
                    .map_err(claimed_preparation_mutation_error)?,
            };
            command_applied = commit.transitioned();
            command_revision = commit.committed_revision();
            session = crate::mutation::aggregate_from_snapshot(commit.into_session())
                .map_err(repository_failure)
                .map_err(SessionUpdateError::mutation)?;
        }
        Ok(SessionUpdateOutcome {
            session: session.into_snapshot(),
            command_revision,
            command_applied,
            changes,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use awaken_agent_contract::{
        credential::CredentialAccess, credential::CredentialExecutionPolicy,
        credential::CredentialMaterialSource, credential::CredentialRef,
        credential::CredentialUsage, credential::ModelExposurePolicy,
        credential::PlaintextBoundary, credential::PlaintextHolder,
    };
    use {
        awaken_agent_contract::McpTarget,
        awaken_session_configuration_contract::mcp::{
            McpAttachmentDraft, McpAttachmentOrigin, SessionMcpAttachmentSet,
        },
    };

    fn credential(source: &str, revision: u64, holder: &PlaintextHolder) -> CredentialAccess {
        CredentialAccess::new(
            CredentialRef {
                id: source.into(),
                revision,
            },
            CredentialMaterialSource::ControlPlaneReference,
            CredentialUsage::HttpHeader {
                name: "authorization".into(),
                scheme: Some("Bearer".into()),
            },
            CredentialExecutionPolicy::exact(holder.clone(), ModelExposurePolicy::VirtualOnly),
        )
    }

    fn draft(
        name: &str,
        url: &str,
        source: &str,
        revision: u64,
        holder: &PlaintextHolder,
    ) -> McpAttachmentDraft {
        McpAttachmentDraft {
            name: name.into(),
            target: McpTarget::parse_http(url).unwrap(),
            prompts_as_skills: false,
            credential: Some(credential(source, revision, holder)),
            origin: McpAttachmentOrigin::Session,
        }
    }

    #[test]
    fn credential_renewal_does_not_invent_an_unrecorded_legacy_agent_update() {
        // R1 genuine legacy Root has no accepted Agent snapshot/history; R2
        // the same source advances credential revision with byte-equal MCP
        // names, target, prompts and origin. Effect: rotate the retained MCP
        // state, but do not invent an Agent configuration change which makes
        // its next history/control read RecoveryRequired. Credential topology
        // and monotonicity refusals remain in the adjacent decision table.
        let mut legacy = crate::tests::persisted("legacy-credential-history", false, "idle");
        let holder = legacy
            .frozen_baseline()
            .unwrap()
            .environment
            .credential_realization
            .mcp_holder
            .clone();
        let initial = draft(
            "docs",
            "https://docs.example.test/mcp",
            "source-a",
            3,
            &holder,
        );
        legacy.mcp =
            SessionMcpAttachmentSet::from_initial(vec![initial], Some(holder.clone())).unwrap();
        let mut wire = serde_json::to_value(&legacy).unwrap();
        for field in ["initial_agent_configuration", "update_history"] {
            wire.as_object_mut().unwrap().remove(field);
        }
        let before: awaken_session_contract::PersistedSession =
            serde_json::from_value(wire).unwrap();
        let refreshed = vec![draft(
            "docs",
            "https://docs.example.test/mcp",
            "source-a",
            4,
            &holder,
        )];
        validate_credential_lifecycle_replacement(&before.mcp, "source-a", false, &refreshed)
            .unwrap();
        let mut root = awaken_session_contract::SessionAggregate::try_from(before.clone()).unwrap();
        assert!(
            root.mcp()
                .request_full_replacement(refreshed, Some(holder))
                .unwrap()
                .changed
        );
        assert_eq!(
            before.configured_mcp_servers(),
            root.configured_mcp_servers()
        );
        root.record_configuration_update(
            &before,
            true,
            awaken_session_contract::SessionEventProjectionAnchor {
                source_commit_cursor: 0,
            },
        )
        .unwrap();
        let after = root.into_snapshot();
        assert_ne!(before.mcp, after.mcp, "R2 actual credential replacement");
        assert!(
            awaken_session_contract::SessionUpdateHistory::agent_configuration(&after).is_none(),
            "R1 no fabricated historical acceptance"
        );
        assert!(
            awaken_session_contract::SessionUpdateHistory::for_session(&after)
                .is_none_or(|history| history.facts().is_empty()),
            "R2 credential refresh must not poison legacy presentation history"
        );
    }

    #[test]
    fn credential_lifecycle_replacement_is_monotonic_and_topology_closed() {
        // Cause/effect graph: C1 operation update/revoke names source A; C2 the
        // next set preserves names/targets/prompts/origin; C3 A's revision is
        // monotonic; C4 unrelated source B is byte-exact. Effects: E1 update
        // admits only A's monotonic pin; E2 revoke admits only removal of A;
        // E3 adding a name, changing topology, downgrading A, changing/removing
        // B, or retaining revoked A is rejected. Decision rules L1=update+
        // C2+C3+C4=>E1, L2=revoke+C2+C4-A=>E2, all violated constraints=>E3.
        let holder = PlaintextHolder::new(PlaintextBoundary::Worker, "worker-a");
        let current_drafts = vec![
            draft(
                "docs",
                "https://docs.example.test/mcp",
                "source-a",
                3,
                &holder,
            ),
            draft(
                "search",
                "https://search.example.test/mcp",
                "source-b",
                5,
                &holder,
            ),
        ];
        let current =
            SessionMcpAttachmentSet::from_initial(current_drafts.clone(), Some(holder.clone()))
                .unwrap();
        let updated = vec![
            draft(
                "docs",
                "https://docs.example.test/mcp",
                "source-a",
                4,
                &holder,
            ),
            current_drafts[1].clone(),
        ];
        assert!(
            validate_credential_lifecycle_replacement(&current, "source-a", false, &updated)
                .is_ok(),
            "L1/E1"
        );
        assert!(
            validate_credential_lifecycle_replacement(
                &current,
                "source-a",
                true,
                &[current_drafts[1].clone()],
            )
            .is_ok(),
            "L2/E2"
        );

        let mut added = updated.clone();
        added.push(draft(
            "new",
            "https://new.example.test/mcp",
            "source-a",
            4,
            &holder,
        ));
        assert!(
            validate_credential_lifecycle_replacement(&current, "source-a", false, &added).is_err(),
            "E3 add"
        );
        let topology = vec![
            draft(
                "docs",
                "https://other.example.test/mcp",
                "source-a",
                4,
                &holder,
            ),
            current_drafts[1].clone(),
        ];
        assert!(
            validate_credential_lifecycle_replacement(&current, "source-a", false, &topology)
                .is_err(),
            "E3 topology"
        );
        let downgraded = vec![
            draft(
                "docs",
                "https://docs.example.test/mcp",
                "source-a",
                2,
                &holder,
            ),
            current_drafts[1].clone(),
        ];
        assert!(
            validate_credential_lifecycle_replacement(&current, "source-a", false, &downgraded)
                .is_err(),
            "E3 downgrade"
        );
        let unrelated_changed = vec![
            updated[0].clone(),
            draft(
                "search",
                "https://search.example.test/mcp",
                "source-b",
                6,
                &holder,
            ),
        ];
        assert!(
            validate_credential_lifecycle_replacement(
                &current,
                "source-a",
                false,
                &unrelated_changed,
            )
            .is_err(),
            "E3 unrelated source"
        );
        assert!(
            validate_credential_lifecycle_replacement(
                &current,
                "source-a",
                false,
                &[updated[0].clone()],
            )
            .is_err(),
            "E3 unrelated removal"
        );
        assert!(
            validate_credential_lifecycle_replacement(&current, "source-a", true, &updated)
                .is_err(),
            "E3 revoked source retained"
        );
    }
}
