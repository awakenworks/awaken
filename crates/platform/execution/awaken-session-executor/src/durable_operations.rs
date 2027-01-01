// @formal surface obligation=remote_worker.operation_identity_maps_to_one_hash_and_append
// @formal surface obligation=run.commit_shape_atomicity
// @formal reason: Host durable operation identities and commit commands.
//! Adapter exposing Host run/session orchestration through the neutral Run Ingress port.

use awaken_agent_contract::agent::message::Message;
use awaken_agent_contract::agent::run::Id as RunId;
use awaken_dispatch_execution::durable_control::RunResidence;
use awaken_session_execution_contract::{
    ApplicationError, DurableDispatchStatus, DurableRunOperations, OperatorQuarantineOperations,
};
use awaken_session_run_delivery::application_error;

use crate::session_execution_error::to_durable_error;

#[async_trait::async_trait]
impl OperatorQuarantineOperations for crate::SessionRuns {
    async fn retire_quarantined_attempt(
        &self,
        _thread: &str,
        _expected_claim: &awaken_worker_contract::RunClaim,
        _operator_evidence_ref: &str,
        _now_ms: u64,
    ) -> Result<bool, ApplicationError> {
        Err(ApplicationError::conflict(
            "operator quarantine retirement is unsupported on this runtime",
        ))
    }
}

#[async_trait::async_trait]
impl DurableRunOperations for crate::SessionRuns {
    async fn cancel(&self, _thread: &str, run_id: &str) -> Result<(), ApplicationError> {
        self.require_durable_delivery().map_err(to_durable_error)?;
        // The application records intent for the exact Run even when registered
        // Workers own every attempt. Standalone inline cancellation retains its
        // local-pool admission and live accelerator in `cancel_durable`.
        self.threads
            .durable_run_control()
            .map_err(application_error)?
            .cancel(&RunId(run_id.to_owned()), RunResidence::Elsewhere)
            .await
            .map_err(|error| application_error(error.into()))
    }

    async fn pause(&self, thread: &str, run_id: Option<&str>) -> Result<String, ApplicationError> {
        self.pause_durable(thread, run_id)
            .await
            .map_err(to_durable_error)
    }

    async fn resume(&self, thread: &str, text: String) -> Result<String, ApplicationError> {
        self.stage_manual_resume(thread, text)
            .await
            .map_err(to_durable_error)
    }

    async fn wake(&self, thread: &str, run_id: &str) -> Result<(), ApplicationError> {
        self.wake_durable(thread, run_id)
            .await
            .map_err(to_durable_error)
    }

    async fn deliver(&self, thread: &str, allow: bool) -> Result<String, ApplicationError> {
        self.stage_decision(thread, allow)
            .await
            .map_err(to_durable_error)
    }

    async fn messages(&self, thread: &str) -> Result<Vec<Message>, ApplicationError> {
        self.thread_reads
            .committed_messages(thread)
            .await
            .map_err(awaken_session_run_delivery::application_error)
    }

    async fn superseded(&self, thread: &str) -> Result<Vec<String>, ApplicationError> {
        self.superseded(thread).await.map_err(to_durable_error)
    }

    async fn dispatches(
        &self,
        thread: &str,
    ) -> Result<Vec<DurableDispatchStatus>, ApplicationError> {
        self.list_dispatches(thread)
            .await
            .map(|rows| {
                rows.into_iter()
                    .map(
                        |(run_id, status, attempts, sandbox_bound)| DurableDispatchStatus {
                            run_id,
                            status,
                            attempts,
                            sandbox_bound,
                        },
                    )
                    .collect()
            })
            .map_err(to_durable_error)
    }

    async fn reconcile(&self, thread: &str) -> Result<Vec<String>, ApplicationError> {
        self.reconcile(thread).await.map_err(to_durable_error)
    }

    async fn quarantine_retry_exhausted(
        &self,
        thread: &str,
        max_attempts: u64,
        now_ms: u64,
    ) -> Result<usize, ApplicationError> {
        self.quarantine_retry_exhausted(thread, max_attempts, now_ms)
            .await
            .map_err(to_durable_error)
    }

    async fn dead_letters(&self, thread: &str) -> Result<Vec<String>, ApplicationError> {
        self.dead_letters(thread).await.map_err(to_durable_error)
    }

    async fn requeue_dead_letter(
        &self,
        thread: &str,
        run_id: &str,
    ) -> Result<bool, ApplicationError> {
        self.requeue_dead_letter(thread, run_id)
            .await
            .map_err(to_durable_error)
    }

    async fn purge_dead_letters(&self, thread: &str) -> Result<usize, ApplicationError> {
        self.purge_dead_letters(thread)
            .await
            .map_err(to_durable_error)
    }
}
