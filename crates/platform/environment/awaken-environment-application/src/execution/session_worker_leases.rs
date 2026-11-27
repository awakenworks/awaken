// @formal surface obligation=session_run.execution_requires_dispatch_work_and_realization_owner
// @formal reason: The original Environment-to-Session lease delegation/error mapping over one actual Work port.
//! Session lease role over the original selected Work backend.
use super::session_work_error;
use std::sync::Arc;

pub(super) struct SessionLeaseAdapter {
    source: Arc<dyn awaken_executable_environment_contract::SessionWorkerLeaseStore>,
}
impl SessionLeaseAdapter {
    pub(super) fn new(
        source: Arc<dyn awaken_executable_environment_contract::SessionWorkerLeaseStore>,
    ) -> Self {
        Self { source }
    }
}
/// Reuse the existing Session lease mapping for a call-scoped view of the same
/// original Work owner. This creates no queue, clock or lease policy.
pub fn session_worker_leases(
    source: Arc<dyn awaken_executable_environment_contract::SessionWorkerLeaseStore>,
) -> Arc<dyn awaken_session_application_contract::SessionWorkerLeases> {
    Arc::new(SessionLeaseAdapter::new(source))
}
#[async_trait::async_trait]
impl awaken_session_application_contract::SessionWorkerLeases for SessionLeaseAdapter {
    async fn renew_session(
        &self,
        environment_id: &str,
        session_id: &awaken_session_types::SessionId,
        worker_owner: &str,
    ) -> Result<
        Option<awaken_session_types::SessionWorkLease>,
        awaken_runtime_contract::runs::RunError,
    > {
        self.source
            .renew_session(environment_id, session_id, worker_owner)
            .await
            .map_err(session_work_error(session_id.as_str()))
    }

    async fn release_session(
        &self,
        lease: &awaken_session_types::SessionWorkLease,
    ) -> Result<bool, awaken_runtime_contract::runs::RunError> {
        self.source
            .release_session(lease)
            .await
            .map_err(session_work_error(lease.session_id().as_str()))
    }

    async fn acquire_session(
        &self,
        environment_id: &str,
        session_id: &awaken_session_types::SessionId,
        worker_owner: &str,
    ) -> Result<
        Option<awaken_session_types::SessionWorkLease>,
        awaken_runtime_contract::runs::RunError,
    > {
        self.source
            .acquire_session(environment_id, session_id, worker_owner)
            .await
            .map_err(session_work_error(session_id.as_str()))
    }

    async fn observe_session_work(
        &self,
        environment_id: &str,
        session_id: &awaken_session_types::SessionId,
    ) -> Result<awaken_session_types::SessionWorkRowState, awaken_runtime_contract::runs::RunError>
    {
        self.source
            .observe_session_work(environment_id, session_id)
            .await
            .map_err(session_work_error(session_id.as_str()))
    }

    async fn release_owner(
        &self,
        worker_owner: &str,
    ) -> Result<usize, awaken_runtime_contract::runs::RunError> {
        self.source
            .release_owner(worker_owner)
            .await
            .map_err(session_work_error(worker_owner))
    }

    async fn acquire_preparation_session(
        &self,
        environment_id: &str,
        session_id: &awaken_session_types::SessionId,
        worker_owner: &str,
    ) -> Result<
        Option<awaken_session_types::SessionWorkLease>,
        awaken_runtime_contract::runs::RunError,
    > {
        self.source
            .acquire_preparation_session(environment_id, session_id, worker_owner)
            .await
            .map_err(session_work_error(session_id.as_str()))
    }

    async fn release_preparation_session(
        &self,
        environment_id: &str,
        session_id: &awaken_session_types::SessionId,
        worker_owner: &str,
    ) -> Result<bool, awaken_runtime_contract::runs::RunError> {
        self.source
            .release_preparation_session(environment_id, session_id, worker_owner)
            .await
            .map_err(session_work_error(session_id.as_str()))
    }
}

#[cfg(test)]
mod tests {
    use awaken_executable_environment_contract::{
        SessionWorkStore, SessionWorkerLeaseStore, WorkConsumer,
    };
    use awaken_session_types::{SessionId, SessionWorkRowState as Row};
    use awaken_work_store::InMemoryWorkQueue;
    use std::sync::Arc;

    /// The production Session lease port reports the Work store's own row.
    /// A defaulted observation would read every row as Held, so a terminal
    /// Session's cancelled row could never be waived behind a real store.
    /// | Rule | Row      | Adapter observation |
    /// | A1   | absent   | Retired             |
    /// | A2   | queued   | Queued              |
    /// | A3   | active   | Held                |
    /// | A4   | stopped  | Retired             |
    #[tokio::test]
    async fn production_lease_port_observes_the_work_store_row() {
        let work = Arc::new(InMemoryWorkQueue::new(awaken_time::system_clock()));
        let port = super::session_worker_leases(work.clone());
        let (env, session) = ("adapter-env", SessionId::from("adapter-session"));
        let observe = async || {
            port.observe_session_work(env, &session)
                .await
                .expect("adapter observation")
        };
        assert_eq!(observe().await, Row::Retired, "A1");
        let wid = work.enqueue_session(env, &session).await.unwrap();
        assert_eq!(observe().await, Row::Queued, "A2");
        let lease = work.acquire_session(env, &session, "owner").await.unwrap();
        assert!(
            lease.is_some(),
            "A3 precondition: the queued row is acquirable"
        );
        assert_eq!(observe().await, Row::Held, "A3");
        assert_eq!(
            observe().await,
            work.observe_session_work(env, &session).await.unwrap(),
            "the adapter adds no classification of its own"
        );
        work.stop(env, &wid, "owner").await.unwrap();
        assert_eq!(observe().await, Row::Retired, "A4");
    }
}
