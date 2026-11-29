// @formal surface requirement=session.lifecycle.session_state
// @formal reason: Matched creation replay requests the existing Session preparation command;
// @formal reason: this ownership link is not a formal-proof claim.
//! Complete matched creation replay through the existing root preparation command.

use super::{
    PersistedSession, SessionCreateReceipt, SessionCreationCommands, SessionCreationCompletion,
    SessionCreationError, validated_create_replay,
};
use awaken_session_contract::{IdempotencyRecord, SessionPlacementClass, SessionPrivateBinding};
use awaken_session_execution_contract::{
    SessionRealizationControlFailure, SessionRealizationDriveError,
};

impl SessionCreationCommands {
    pub(super) async fn finish_create_replay(
        &self,
        session: PersistedSession,
        completion: SessionCreationCompletion,
        receipt: &IdempotencyRecord,
    ) -> Result<PersistedSession, SessionCreationError> {
        let session = validated_create_replay(session, completion)?;
        // The repository has already matched owner, receipt and payload. Use
        // the receipt constructor as the sole key-format authority. A replay
        // repairs only the public empty creation that now requests preparation;
        // it never lowers configuration again or reserves a model Run.
        let public_receipt =
            SessionCreateReceipt::ClientRequest.record(session.session_id.as_str(), String::new());
        let eligible = receipt.key == public_receipt.key
            && SessionPrivateBinding::of(&session).is_none()
            && !session
                .realization_progress()
                .run_free_initial_preparation()
            && !session.is_terminal()
            && !session.has_active_activities()
            && session.event_batches.is_empty()
            && session.needs_initial_realization_recovery()
            && session
                .placement_class()
                .is_some_and(SessionPlacementClass::supports_run_free_initial_preparation);
        if !eligible {
            return Ok(session);
        }
        match self
            .realizations
            .request_run_free_initial_preparation(&session.session_id)
            .await
        {
            Ok(current) => validated_create_replay(current, completion),
            // Input or termination can win after the matched snapshot. That
            // advance owns its existing path; the original replay is still a
            // valid linearization point and must not become another command.
            Err(SessionRealizationControlFailure::NotReady) => Ok(session),
            Err(error) => Err(SessionCreationError::realization(
                SessionRealizationDriveError::Control(error),
            )),
        }
    }
}
