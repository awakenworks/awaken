// @formal surface obligation=session_run.execution_requires_dispatch_work_and_realization_owner
// @formal reason: PreparedSessionPersistence handoff and OrdinarySessionPersistence adapter for
// @formal reason: library-embedded prepared-activity callbacks; unwired on served HTTP workers.
use std::sync::Arc;

use awaken_runtime_contract::runs::RunError;
use awaken_session_contract::SessionRepository;

use super::{
    ClaimedSessionPersistence, OrdinarySessionPersistence, PreparedSessionPersistence, Selection,
    SessionPersistenceSource, missing,
};

impl PreparedSessionPersistence {
    /// Trusted Session-owner handoff, not a CRUD facade or authorization grant.
    /// Rust has no cross-crate friend visibility: this accessor is public, and
    /// the sole production consumer is SessionActivities' source selection.
    #[must_use]
    pub fn into_repository(self) -> (Arc<dyn SessionRepository>, bool) {
        (self.repository, self.defer_root_observation)
    }
}

impl ClaimedSessionPersistence {
    pub fn for_prepared_activity(self) -> Result<PreparedSessionPersistence, RunError> {
        match self.0 {
            Selection::Session {
                repository,
                defer_root_observation,
                ..
            } => Ok(PreparedSessionPersistence {
                repository,
                defer_root_observation,
            }),
            Selection::Ordinary => Err(missing()),
        }
    }

    /// The concrete source factory may conservatively suppress only the lossy
    /// committed sandbox diagnostic for its guarded call. This is monotone:
    /// consumers cannot turn a tentative source back into a committed one.
    /// It affects no Root receipt, lifecycle fact or notification authority.
    #[must_use]
    pub fn defer_root_observation(mut self) -> Self {
        if let Selection::Session {
            defer_root_observation,
            ..
        } = &mut self.0
        {
            *defer_root_observation = true;
        }
        self
    }
}

impl SessionPersistenceSource for OrdinarySessionPersistence {
    fn prepare_session_persistence(
        &self,
        _: Option<Arc<dyn std::any::Any + Send + Sync>>,
    ) -> Result<ClaimedSessionPersistence, RunError> {
        Ok(ClaimedSessionPersistence::ordinary())
    }
}
