// @formal surface requirement=platform.resilience.failure_safety
// @formal reason: This source implements the repository-controlled resilience product boundary and is
// @formal reason: classified against its product requirement; this link is not a formal-proof claim.
//! Managed Session command failures and their protocol-facing classification.

use awaken_runtime_contract::runs::{RunError, RunErrorKind};
use awaken_session_application_contract::LiveInboxError;

const SESSION_PROJECTION_RECOVERY_REQUIRED_CODE: &str = "session_projection_recovery_required";
const SESSION_EVENT_HISTORY_CONFLICT_CODE: &str = "session_event_history_conflict";

/// Why a session operation failed (mapped to an HTTP status by the router).
#[derive(Debug, thiserror::Error)]
pub enum StateError {
    #[error("session not found")]
    NotFound,
    /// A write was sent to an archived (terminated, read-only) session; the router
    /// maps it to 409 `invalid_request_error`.
    #[error("session is archived and is read-only")]
    Archived,
    /// The root Session revision changed while a command was being compiled.
    /// Callers re-read and retry the complete command; stale snapshots are never
    /// merged or written back.
    #[error("session changed concurrently; read the latest revision and retry")]
    Conflict,
    #[error("session idempotency key was reused with another request")]
    IdempotencyMismatch,
    /// Deterministic create found its exact durable receipt, but the original
    /// activation ended permanently. The identity remains occupied and cannot
    /// be replayed, retried, or replaced by the protocol adapter.
    #[error("session_create_terminal_conflict")]
    TerminalCreateConflict,
    /// A session create named a vault that does not exist (`vault_ids`); the
    /// router maps it to the standard 404 envelope naming the vault id.
    #[error("vault `{0}` not found")]
    VaultNotFound(String),
    #[error(transparent)]
    Run(#[from] RunError),
    /// A live-inbox operation was refused (inactive queue, unknown message,
    /// or a stale reorder); the router maps each case to its own status.
    #[error(transparent)]
    LiveInbox(#[from] LiveInboxError),
}

impl StateError {
    /// A completed candidate contradicted an already published event. The
    /// delivery owner supplies the exact id and typed cause before the cache
    /// CAS; callers must leave the previously visible history untouched.
    pub(crate) fn event_history_conflict(id: &str, cause: &str) -> Self {
        Self::Run(RunError {
            message: format!("committed Managed event {id} has conflicting {cause}"),
            kind: RunErrorKind::Internal,
            code: SESSION_EVENT_HISTORY_CONFLICT_CODE.into(),
        })
    }

    /// Classify a damaged committed Awaiting projection without weakening
    /// strict reply admission. Event reads expose the existing non-2xx health
    /// seam, while the Session route may still return root-owned lifecycle
    /// truth so a client can authorize the pure Interrupt recovery control.
    pub(crate) fn projection_recovery_required(message: impl Into<String>) -> Self {
        Self::Run(RunError {
            message: message.into(),
            kind: RunErrorKind::BadRequest,
            code: SESSION_PROJECTION_RECOVERY_REQUIRED_CODE.into(),
        })
    }

    pub(crate) fn is_projection_recovery_required(&self) -> bool {
        matches!(
            self,
            Self::Run(error) if error.code == SESSION_PROJECTION_RECOVERY_REQUIRED_CODE
        )
    }
}

impl From<awaken_session_contract::SessionRepositoryError> for StateError {
    fn from(error: awaken_session_contract::SessionRepositoryError) -> Self {
        match error {
            awaken_session_contract::SessionRepositoryError::NotFound => Self::NotFound,
            awaken_session_contract::SessionRepositoryError::AuthorityUnavailable(message)
            | awaken_session_contract::SessionRepositoryError::NotApplied(message) => {
                Self::Run(RunError::unavailable(message))
            }
            awaken_session_contract::SessionRepositoryError::Conflict(_) => Self::Conflict,
            error => Self::Run(RunError::classified(
                "session_repository_invalid",
                error.to_string(),
            )),
        }
    }
}

// A poisoned Managed projection lock means a holder panicked mid-update of the
// disposable wire cache; the request is refused as a retryable unavailability.
impl From<awaken_sync::LockPoisoned> for StateError {
    fn from(poisoned: awaken_sync::LockPoisoned) -> Self {
        Self::Run(RunError::unavailable(poisoned.to_string()))
    }
}

// Preserve the application classification at the protocol boundary. Keeping
// this conversion beside the direct repository conversion makes every caller
// use the same typed adapter instead of an ad hoc transport decision.
impl From<awaken_session_application::SessionMutationError> for StateError {
    fn from(error: awaken_session_application::SessionMutationError) -> Self {
        use awaken_session_application::SessionMutationError;
        match error {
            SessionMutationError::NotFound => Self::NotFound,
            SessionMutationError::Conflict => Self::Conflict,
            SessionMutationError::IdempotencyMismatch => Self::IdempotencyMismatch,
            SessionMutationError::Unavailable(message)
            | SessionMutationError::NotApplied(message)
            | SessionMutationError::StaleUsageObservation(message) => {
                Self::Run(RunError::unavailable(message))
            }
            error @ (SessionMutationError::Admission(_)
            | SessionMutationError::Internal(_)
            | SessionMutationError::Invalid(_)) => Self::Run(error.into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use awaken_session_contract::{SessionRepositoryConflict, SessionRepositoryError};

    #[test]
    fn repository_causes_survive_the_managed_boundary() {
        // Cause/effect table: R1 missing => NotFound; R2 outage => retryable
        // Unavailable; R3 CAS conflict => Conflict; R4 corrupt/invalid durable
        // state => Internal. No error is converted to an empty successful read.
        assert!(
            matches!(
                StateError::from(SessionRepositoryError::NotFound),
                StateError::NotFound
            ),
            "R1"
        );
        assert!(
            matches!(
                StateError::from(SessionRepositoryError::AuthorityUnavailable(
                    "offline".into()
                )),
                StateError::Run(RunError {
                    kind: RunErrorKind::Unavailable,
                    ..
                })
            ),
            "R2"
        );
        assert!(
            matches!(
                StateError::from(SessionRepositoryError::Conflict(
                    SessionRepositoryConflict::AlreadyExists
                )),
                StateError::Conflict
            ),
            "R3"
        );
        assert!(
            matches!(
                StateError::from(SessionRepositoryError::Corrupt("bad row".into())),
                StateError::Run(RunError {
                    kind: RunErrorKind::Internal,
                    ..
                })
            ),
            "R4"
        );
    }

    #[test]
    fn claim_admission_preserves_its_exact_run_failure_at_the_managed_boundary() {
        // A1-A4 cross each claim failure family with identical diagnostic text.
        // The original Run kind/code/message must survive; a claim conflict
        // cannot become the repository CAS retry policy or a generic outage.
        for original in [
            RunError::bad_request("same admission detail"),
            RunError::conflict("same admission detail"),
            RunError::unavailable("same admission detail"),
            RunError::classified("claim_admission_failed", "same admission detail"),
        ] {
            let expected = (
                original.kind,
                original.code.clone(),
                original.message.clone(),
            );
            let StateError::Run(observed) = StateError::from(
                awaken_session_application::SessionMutationError::admission(original),
            ) else {
                panic!("claim admission must retain its original Run failure");
            };
            assert_eq!((observed.kind, observed.code, observed.message), expected);
        }
    }

    #[test]
    fn projection_recovery_classification_is_narrow_and_caller_safe() {
        // Cause/effect table: P1 an unreconstructable committed Awaiting
        // projection => stable recovery classification plus caller-safe 400;
        // P2 an ordinary bad request => not the Session-root read exception.
        // The route-level DI table proves only P1 can leave aggregate GET
        // readable while Events GET remains unhealthy.
        let damaged = StateError::projection_recovery_required("damaged await");
        assert!(damaged.is_projection_recovery_required(), "P1");
        assert!(
            matches!(
                damaged,
                StateError::Run(RunError {
                    kind: RunErrorKind::BadRequest,
                    ..
                })
            ),
            "P1"
        );
        assert!(
            !StateError::Run(RunError::bad_request("ordinary")).is_projection_recovery_required(),
            "P2"
        );
    }
}
