// @formal surface requirement=session.lifecycle.session_state
// @formal reason: Session application commands enforcing workspace isolation, terminal-state refusal, and CAS updates for strictly narrowing per-Session permission checks.
//! Per-Session strictly-narrowing permission checks read and update commands
//! (`/v1/awaken/sessions/{id}/permission`).

use awaken_runtime_contract::permission_evaluation::{
    AutoErrorFallback, AutoEvaluationMode, EvaluatorBackendConfig, PermissionCheckRule,
    SessionPermissionConfiguration,
};
use awaken_session_contract::{
    PersistedSession, SessionPermissionUpdateError, session_permission_configuration,
};
use awaken_session_types::SessionId;

use crate::continuation::SessionContinuations;
use crate::mutation::{ROOT_CAS_ATTEMPTS, SessionMutationError};

/// Typed failure from reading or updating per-Session permission checks.
#[derive(Debug, thiserror::Error)]
pub enum SessionPermissionError {
    #[error("Session was not found")]
    NotFound,
    #[error("Session is terminal and its permission checks can no longer be changed")]
    Terminal,
    #[error("invalid session permission checks: {0}")]
    Invalid(SessionPermissionUpdateError),
    #[error("Session changed concurrently; retry permission update")]
    Conflict,
    #[error("Session permission service unavailable: {0}")]
    Unavailable(String),
}

/// Snapshot projected from the durable [`PersistedSession`] root.
#[derive(Clone, Debug, PartialEq)]
pub struct SessionPermissionSnapshot {
    pub session_id: String,
    pub revision: u64,
    pub mode: Option<AutoEvaluationMode>,
    pub on_error: Option<AutoErrorFallback>,
    pub primary: Option<EvaluatorBackendConfig>,
    pub escalation: Option<EvaluatorBackendConfig>,
    pub guidance: Option<String>,
    pub checks: Vec<PermissionCheckRule>,
}

impl SessionPermissionSnapshot {
    #[must_use]
    pub fn from_persisted(session: &PersistedSession) -> Self {
        let cfg = session_permission_configuration(session);
        Self {
            session_id: session.session_id.to_string(),
            revision: session.revision.0,
            mode: cfg.and_then(|c| c.mode),
            on_error: cfg.and_then(|c| c.on_error),
            primary: cfg.and_then(|c| c.primary.clone()),
            escalation: cfg.and_then(|c| c.escalation.clone()),
            guidance: cfg.and_then(|c| c.guidance.clone()),
            checks: cfg.map(|c| c.checks.clone()).unwrap_or_default(),
        }
    }
}

impl SessionContinuations {
    /// Read the per-Session narrowing permission checks for a Session owned by
    /// `owner_scope`.
    pub async fn get_session_permission(
        &self,
        owner_scope: &str,
        session_id: &SessionId,
    ) -> Result<SessionPermissionSnapshot, SessionPermissionError> {
        let owner = match self.mutations.owner(session_id).await {
            Ok(owner) => owner,
            Err(SessionMutationError::NotFound) => return Err(SessionPermissionError::NotFound),
            Err(error) => return Err(SessionPermissionError::Unavailable(error.to_string())),
        };
        if owner != owner_scope {
            return Err(SessionPermissionError::NotFound);
        }
        let session = match self.mutations.repository().get_shared(session_id).await {
            Ok(session) => session,
            Err(awaken_session_contract::SessionRepositoryError::NotFound) => {
                return Err(SessionPermissionError::NotFound);
            }
            Err(error) => return Err(SessionPermissionError::Unavailable(error.to_string())),
        };
        Ok(SessionPermissionSnapshot::from_persisted(&session))
    }

    /// Replace per-Session narrowing permission checks on any live (non-terminal)
    /// Session owned by `owner_scope` through the root CAS.
    pub async fn patch_session_permission(
        &self,
        owner_scope: &str,
        session_id: &SessionId,
        config: SessionPermissionConfiguration,
    ) -> Result<SessionPermissionSnapshot, SessionPermissionError> {
        let owner = match self.mutations.owner(session_id).await {
            Ok(owner) => owner,
            Err(SessionMutationError::NotFound) => return Err(SessionPermissionError::NotFound),
            Err(error) => return Err(SessionPermissionError::Unavailable(error.to_string())),
        };
        if owner != owner_scope {
            return Err(SessionPermissionError::NotFound);
        }

        for _ in 0..ROOT_CAS_ATTEMPTS {
            let mut session = match self.mutations.session_aggregate(session_id).await {
                Ok(session) => session,
                Err(awaken_session_contract::SessionRepositoryError::NotFound) => {
                    return Err(SessionPermissionError::NotFound);
                }
                Err(error) => return Err(SessionPermissionError::Unavailable(error.to_string())),
            };
            match session.apply_permission_configuration(config.clone()) {
                Ok(_) => {}
                Err(SessionPermissionUpdateError::Terminal) => {
                    return Err(SessionPermissionError::Terminal);
                }
                Err(error) => return Err(SessionPermissionError::Invalid(error)),
            }
            match self
                .mutations
                .commit_session_snapshot_with_outcome(
                    owner_scope,
                    session,
                    "session-permission-checks-update",
                    Vec::new(),
                )
                .await
            {
                Ok(committed) => {
                    return Ok(SessionPermissionSnapshot::from_persisted(
                        &committed.into_session(),
                    ));
                }
                Err(SessionMutationError::Conflict) => continue,
                Err(SessionMutationError::NotFound) => {
                    return Err(SessionPermissionError::NotFound);
                }
                Err(error) => return Err(SessionPermissionError::Unavailable(error.to_string())),
            }
        }
        Err(SessionPermissionError::Conflict)
    }
}
