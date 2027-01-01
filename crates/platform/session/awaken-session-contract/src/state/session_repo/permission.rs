// @formal surface obligation=session_execution.activity_receipts_are_unique_durable_and_exactly_settled
// @formal reason: Session aggregate accessor and terminal-state error boundary for durable per-Session narrowing permission checks.
//! Per-Session strictly-narrowing permission checks stored on [`PersistedSession`].

use awaken_runtime_contract::permission_evaluation::{
    PermissionConfigError, SessionPermissionConfiguration,
};

use super::PersistedSession;

/// Validation or lifecycle failure when updating per-Session permission checks.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum SessionPermissionUpdateError {
    #[error("{0}")]
    Invalid(#[from] PermissionConfigError),
    #[error("Session is terminal and its permission checks can no longer be changed")]
    Terminal,
}

/// Read the Session's stored per-Session permission checks, if any.
#[must_use]
pub fn session_permission_configuration(
    session: &PersistedSession,
) -> Option<&SessionPermissionConfiguration> {
    session.permission_configuration.as_ref()
}
