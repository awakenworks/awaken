// @formal surface requirement=session.lifecycle.session_state
// @formal reason: Per-Session retention policy read/patch over the sole SessionMutations root CAS
// @formal reason: and controlled SessionAggregate::apply_retention_policy_patch command.
//! Per-Session configurable retention policy read and update commands.

use awaken_provisioning_contract::SandboxIdleRetentionMode;
use awaken_session_contract::{
    PersistedSession, SessionRetentionPolicy, SessionRetentionPolicyError,
    SessionRetentionPolicyPatch, session_effective_idle_suspend_after_secs,
    session_retention_policy,
};
use awaken_session_types::SessionId;

use crate::continuation::SessionContinuations;
use crate::mutation::{ROOT_CAS_ATTEMPTS, SessionMutationError};

/// Typed failure from reading or updating a Session's per-Session retention policy.
#[derive(Debug, thiserror::Error)]
pub enum SessionRetentionError {
    #[error("Session was not found")]
    NotFound,
    #[error("Session is terminal and its retention policy can no longer be changed")]
    Terminal,
    #[error("invalid retention policy: {0}")]
    Invalid(SessionRetentionPolicyError),
    #[error("Session changed concurrently; retry retention update")]
    Conflict,
    #[error("Session retention service unavailable: {0}")]
    Unavailable(String),
}

/// Effective and per-Session retention policy snapshot projected from the
/// durable [`PersistedSession`] root.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionRetentionSnapshot {
    pub session_id: String,
    pub idle_suspend_after_secs: Option<u64>,
    pub idle_archive_after_secs: Option<u64>,
    pub archived_delete_after_secs: Option<u64>,
    pub effective_idle_suspend_after_secs: Option<u64>,
    pub inherited_environment_idle_mode: &'static str,
    pub inherited_environment_idle_suspend_after_secs: Option<u64>,
}

impl SessionRetentionSnapshot {
    #[must_use]
    pub fn from_persisted(session: &PersistedSession) -> Self {
        let override_policy = session_retention_policy(session);
        let (inherited_mode, inherited_suspend) = match session
            .frozen_baseline()
            .map(|baseline| &baseline.environment.idle_retention)
        {
            Some(env_policy) => match env_policy.mode {
                SandboxIdleRetentionMode::Resident => ("resident", None),
                SandboxIdleRetentionMode::CheckpointAndRelease => (
                    "checkpoint_and_release",
                    Some(env_policy.checkpoint_after_secs),
                ),
            },
            None => ("unknown", None),
        };
        Self {
            session_id: session.session_id.to_string(),
            idle_suspend_after_secs: override_policy
                .and_then(SessionRetentionPolicy::idle_suspend_after_secs),
            idle_archive_after_secs: override_policy
                .and_then(SessionRetentionPolicy::idle_archive_after_secs),
            archived_delete_after_secs: override_policy
                .and_then(SessionRetentionPolicy::archived_delete_after_secs),
            effective_idle_suspend_after_secs: session_effective_idle_suspend_after_secs(session),
            inherited_environment_idle_mode: inherited_mode,
            inherited_environment_idle_suspend_after_secs: inherited_suspend,
        }
    }
}

impl SessionContinuations {
    /// Read the per-Session retention overrides and effective inherited
    /// Environment idle defaults for a Session owned by `owner_scope`.
    pub async fn get_session_retention(
        &self,
        owner_scope: &str,
        session_id: &SessionId,
    ) -> Result<SessionRetentionSnapshot, SessionRetentionError> {
        let owner = match self.mutations.owner(session_id).await {
            Ok(owner) => owner,
            Err(SessionMutationError::NotFound) => return Err(SessionRetentionError::NotFound),
            Err(error) => return Err(SessionRetentionError::Unavailable(error.to_string())),
        };
        if owner != owner_scope {
            return Err(SessionRetentionError::NotFound);
        }
        let session = match self.mutations.repository().get_shared(session_id).await {
            Ok(session) => session,
            Err(awaken_session_contract::SessionRepositoryError::NotFound) => {
                return Err(SessionRetentionError::NotFound);
            }
            Err(error) => return Err(SessionRetentionError::Unavailable(error.to_string())),
        };
        Ok(SessionRetentionSnapshot::from_persisted(&session))
    }

    /// Update per-Session retention overrides on any live (non-terminal)
    /// Session owned by `owner_scope` through the root CAS.
    pub async fn patch_session_retention(
        &self,
        owner_scope: &str,
        session_id: &SessionId,
        patch: SessionRetentionPolicyPatch,
    ) -> Result<SessionRetentionSnapshot, SessionRetentionError> {
        let owner = match self.mutations.owner(session_id).await {
            Ok(owner) => owner,
            Err(SessionMutationError::NotFound) => return Err(SessionRetentionError::NotFound),
            Err(error) => return Err(SessionRetentionError::Unavailable(error.to_string())),
        };
        if owner != owner_scope {
            return Err(SessionRetentionError::NotFound);
        }

        for _ in 0..ROOT_CAS_ATTEMPTS {
            let mut session = match self.mutations.session_aggregate(session_id).await {
                Ok(session) => session,
                Err(awaken_session_contract::SessionRepositoryError::NotFound) => {
                    return Err(SessionRetentionError::NotFound);
                }
                Err(error) => return Err(SessionRetentionError::Unavailable(error.to_string())),
            };
            match session.apply_retention_policy_patch(&patch) {
                Ok(_) => {}
                Err(SessionRetentionPolicyError::Terminal) => {
                    return Err(SessionRetentionError::Terminal);
                }
                Err(error) => return Err(SessionRetentionError::Invalid(error)),
            }
            match self
                .mutations
                .commit_session_snapshot_with_outcome(
                    owner_scope,
                    session,
                    "session-retention-policy-update",
                    Vec::new(),
                )
                .await
            {
                Ok(committed) => {
                    return Ok(SessionRetentionSnapshot::from_persisted(
                        &committed.into_session(),
                    ));
                }
                Err(SessionMutationError::Conflict) => continue,
                Err(SessionMutationError::NotFound) => {
                    return Err(SessionRetentionError::NotFound);
                }
                Err(error) => return Err(SessionRetentionError::Unavailable(error.to_string())),
            }
        }
        Err(SessionRetentionError::Conflict)
    }
}
