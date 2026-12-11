// @formal surface requirement=session.lifecycle.session_state
// @formal reason: Explicit backend suspend command over the sole SessionContinuations CAS and
// @formal reason: transition_environment authority; preserves every terminality, lease, active-run,
// @formal reason: and checkpoint-policy safety invariant.
//! Explicit backend Session Sandbox suspend command.

use awaken_provisioning_contract::SandboxIdleRetentionMode;
use awaken_session_contract::{
    PersistedSession, SessionEnvironmentEvent, SessionEnvironmentFacts,
    SessionEnvironmentInstruction, SessionEnvironmentRejection, SessionEnvironmentStep,
    SessionExecutionState, transition_environment,
};
use awaken_session_types::SessionId;

use crate::continuation::{
    SessionContinuationError, SessionContinuations, verify_registered_target,
};
use crate::mutation::{ROOT_CAS_ATTEMPTS, SessionMutationError};

/// Typed failure from an explicit backend sandbox suspend request.
#[derive(Debug, thiserror::Error)]
pub enum SessionSuspendError {
    #[error("Session was not found")]
    NotFound,
    #[error("Session is terminal and cannot suspend its Sandbox")]
    Terminal,
    #[error("Session Sandbox cannot be suspended: {0}")]
    Conflict(&'static str),
    #[error("Session Sandbox suspend unavailable: {0}")]
    Unavailable(String),
}

impl SessionContinuations {
    /// Explicitly suspend an idle Session's Sandbox through the canonical
    /// `Quiesce -> Checkpoint -> Release -> Hibernated` continuation saga,
    /// keeping the Session alive and automatically resumable on its next turn.
    ///
    /// Returns the committed Session snapshot once suspended (`Hibernated`),
    /// already unmaterialized (`Unmaterialized`), or durably handed to its
    /// registered external Worker (`Suspending(_)`).
    pub async fn request_environment_suspend(
        &self,
        owner_scope: &str,
        session_id: &SessionId,
        now_unix_ms: u64,
    ) -> Result<PersistedSession, SessionSuspendError> {
        let owner = match self.mutations.owner(session_id).await {
            Ok(owner) => owner,
            Err(SessionMutationError::NotFound) => return Err(SessionSuspendError::NotFound),
            Err(error) => return Err(SessionSuspendError::Unavailable(error.to_string())),
        };
        if owner != owner_scope {
            return Err(SessionSuspendError::NotFound);
        }

        for _ in 0..ROOT_CAS_ATTEMPTS {
            let mut session = match self.mutations.session_aggregate(session_id).await {
                Ok(session) => session,
                Err(awaken_session_contract::SessionRepositoryError::NotFound) => {
                    return Err(SessionSuspendError::NotFound);
                }
                Err(error) => return Err(SessionSuspendError::Unavailable(error.to_string())),
            };
            if session.is_terminal() {
                return Err(SessionSuspendError::Terminal);
            }
            match session.environment.step() {
                SessionEnvironmentStep::Unmaterialized | SessionEnvironmentStep::Hibernated => {
                    return Ok(session.into_snapshot());
                }
                SessionEnvironmentStep::Restoring => {
                    return Err(SessionSuspendError::Conflict(
                        "Session Environment is currently restoring",
                    ));
                }
                SessionEnvironmentStep::Suspending(_) => {
                    self.reconcile_environment_continuation(session_id, now_unix_ms)
                        .await
                        .map_err(map_continuation_error)?;
                    return self
                        .mutations
                        .repository()
                        .get(session_id)
                        .await
                        .map_err(|error| SessionSuspendError::Unavailable(error.to_string()));
                }
                SessionEnvironmentStep::Resident => {
                    let policy_supports_checkpoint =
                        session.frozen_baseline().is_some_and(|baseline| {
                            baseline.environment.idle_retention.mode
                                == SandboxIdleRetentionMode::CheckpointAndRelease
                        });
                    if !policy_supports_checkpoint {
                        return Err(SessionSuspendError::Conflict(
                            "Session Environment idle retention policy does not enable checkpoint_and_release",
                        ));
                    }
                    if session.execution != SessionExecutionState::Idle
                        || session.has_active_activities()
                    {
                        return Err(SessionSuspendError::Conflict(
                            "Session has an active Run or open activity",
                        ));
                    }
                    let decision = transition_environment(
                        SessionEnvironmentFacts::project_explicit_suspend(
                            session.snapshot(),
                            now_unix_ms,
                        ),
                        SessionEnvironmentEvent::AdvanceContinuation,
                    )
                    .map_err(map_rejection)?;
                    if decision.instruction() != Some(SessionEnvironmentInstruction::Quiesce) {
                        return Err(SessionSuspendError::Conflict(
                            "Session Environment is not eligible to suspend",
                        ));
                    }
                    if session.requires_external_environment_owner() {
                        let lease =
                            session
                                .realization
                                .as_ref()
                                .ok_or(SessionSuspendError::Conflict(
                                    "Session Environment realization lease is missing",
                                ))?;
                        let target = awaken_session_execution_contract::SessionRealizationTarget {
                            owner: lease.owner.clone(),
                            runtime_incarnation: lease.runtime_incarnation.clone(),
                            lease_expires_at_unix_ms: lease.expires_at_unix_ms,
                            reassign_existing_lease: false,
                        };
                        verify_registered_target(
                            &self.realizations.execution_admission,
                            &target,
                            session.snapshot(),
                            now_unix_ms,
                        )
                        .await
                        .map_err(|error| {
                            SessionSuspendError::Unavailable(format!(
                                "source worker is not ready to suspend Sandbox: {error}"
                            ))
                        })?;
                    }
                    session
                        .environment()
                        .begin_explicit_suspend_at(owner_scope, now_unix_ms)
                        .map_err(|error| {
                            SessionSuspendError::Unavailable(format!(
                                "failed to record suspend intent: {error}"
                            ))
                        })?;
                    match self
                        .mutations
                        .commit_session_snapshot_with_outcome(
                            owner_scope,
                            session,
                            "environment-explicit-suspend-intent",
                            Vec::new(),
                        )
                        .await
                    {
                        Ok(_) => {
                            self.reconcile_environment_continuation(session_id, now_unix_ms)
                                .await
                                .map_err(map_continuation_error)?;
                            return self.mutations.repository().get(session_id).await.map_err(
                                |error| SessionSuspendError::Unavailable(error.to_string()),
                            );
                        }
                        Err(SessionMutationError::Conflict) => continue,
                        Err(error) => {
                            return Err(SessionSuspendError::Unavailable(error.to_string()));
                        }
                    }
                }
            }
        }
        Err(SessionSuspendError::Conflict(
            "Session changed concurrently; retry suspend",
        ))
    }
}

fn map_rejection(rejection: SessionEnvironmentRejection) -> SessionSuspendError {
    match rejection {
        SessionEnvironmentRejection::Terminal => SessionSuspendError::Terminal,
        SessionEnvironmentRejection::ActivitiesOpen => {
            SessionSuspendError::Conflict("Session has an active Run or open activity")
        }
        SessionEnvironmentRejection::NotGenerated => {
            SessionSuspendError::Conflict("Session Sandbox binding has no suspendable generation")
        }
        SessionEnvironmentRejection::MemoryEvidenceUnproven => SessionSuspendError::Conflict(
            "Session Memory evidence does not admit Sandbox suspension",
        ),
        SessionEnvironmentRejection::LeaseNotCurrent => {
            SessionSuspendError::Conflict("Session realization lease is not current")
        }
        SessionEnvironmentRejection::GenerationExpired => {
            SessionSuspendError::Conflict("Session Sandbox generation already expired")
        }
        _ => SessionSuspendError::Conflict("Session Environment is not eligible to suspend"),
    }
}

fn map_continuation_error(error: SessionContinuationError) -> SessionSuspendError {
    match error {
        SessionContinuationError::Terminal => SessionSuspendError::Terminal,
        SessionContinuationError::Transition(_) => {
            SessionSuspendError::Conflict("Session Environment continuation rejected suspend")
        }
        SessionContinuationError::Repository(detail) => SessionSuspendError::Unavailable(detail),
        SessionContinuationError::Runtime(error) => {
            SessionSuspendError::Unavailable(error.to_string())
        }
        SessionContinuationError::DidNotConverge => {
            SessionSuspendError::Unavailable("Session Sandbox suspend did not converge".into())
        }
    }
}
