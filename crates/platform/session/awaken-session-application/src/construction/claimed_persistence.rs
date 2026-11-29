// @formal surface requirement=session.lifecycle.session_state
// @formal reason: Unshared SessionPersistenceSource adapter for library embedding / local-pool
// @formal reason: callers (bypassed by WorkerClaimPersistence::Postgres in served binaries).
use std::sync::Arc;

pub(super) struct UnsharedSessionPersistence(
    pub(super) awaken_session_application_contract::ClaimedSessionPersistence,
);

impl awaken_session_application_contract::SessionPersistenceSource for UnsharedSessionPersistence {
    fn prepare_session_persistence(
        &self,
        resource: Option<Arc<dyn std::any::Any + Send + Sync>>,
    ) -> Result<
        awaken_session_application_contract::ClaimedSessionPersistence,
        awaken_runtime_contract::runs::RunError,
    > {
        if resource.is_some() {
            return Err(awaken_runtime_contract::runs::RunError::classified(
                "session_persistence_source_misconfigured",
                "claimed backend requires its explicitly selected Session sources",
            ));
        }
        Ok(self.0.clone())
    }
}
