// @formal surface requirement=session.lifecycle.session_state
// @formal reason: Local physical-attempt Work receipt acquisition over ClaimedSessionPersistence
// @formal reason: (unwired on served HTTP workers; covered by awaken-session-application-contract tests).
use awaken_runtime_contract::runs::RunError;
use awaken_session_types::SessionId;

use super::{
    SessionWorkAcquisition, SessionWorkAuthorityReceipt, acquire_work_ownership,
    session_work_environment_of,
};

/// Initial local physical-attempt preparation, using the same canonical
/// no-wake acquisition and private receipt issuer as the authenticated claim
/// path. Actual Root presence is mandatory here; a missing Root cannot mint a
/// NotRequired receipt. The caller captures this tenure before physical entry
/// and subsequent reads may only match it, never substitute a new epoch.
pub async fn acquire_claimed_session_work_receipt(
    sources: &crate::ClaimedSessionPersistence,
    session_id: &SessionId,
    worker_owner: &str,
) -> Result<SessionWorkAuthorityReceipt, RunError> {
    let repository = sources.repository()?;
    let leases = sources.leases()?;
    let root = repository
        .get(session_id)
        .await
        .map_err(|error| RunError::unavailable(error.to_string()))?;
    if root.session_id != *session_id {
        return Err(RunError::unavailable(
            "selected Work source returned another Session",
        ));
    }
    let environment = session_work_environment_of(&root);
    let ownership = acquire_work_ownership(
        leases.as_ref(),
        session_id,
        worker_owner,
        Some(&root),
        environment.as_ref(),
        SessionWorkAcquisition::ClaimedRun,
    )
    .await?;
    SessionWorkAuthorityReceipt::from_acquired(session_id.as_str(), worker_owner, &ownership)
        .ok_or_else(|| {
            RunError::unavailable("initial exact Session Work is not owned; no wake was issued")
        })
}
