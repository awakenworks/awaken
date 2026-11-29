// @formal surface requirement=session.lifecycle.session_state
// @formal reason: Claimed repository rebinding for PgTransactionResource / embedding prepared
// @formal reason: activities (bypassed by WorkerClaimPersistence::Postgres in served binaries).
use std::sync::Arc;

use super::SessionActivities;

impl SessionActivities {
    pub(crate) fn with_repository(
        &self,
        persistence: awaken_session_application_contract::PreparedSessionPersistence,
    ) -> (Self, Arc<crate::SessionMutations>) {
        let (repository, defer_root_observation) = persistence.into_repository();
        let mutations = Arc::new(
            self.mutations
                .with_repository(repository, !defer_root_observation),
        );
        let activities = Self {
            mutations: mutations.clone(),
            clock: self.clock.clone(),
            thread_reads: self.thread_reads.clone(),
            continuations: self.continuations.clone(),
            #[cfg(any(test, feature = "test-support"))]
            runtime_incarnation: self.runtime_incarnation.clone(),
        };
        (activities, mutations)
    }
}
