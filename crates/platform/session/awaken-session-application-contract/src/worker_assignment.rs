// @formal surface obligation=session_run.execution_requires_dispatch_work_and_realization_owner
// @formal reason: Session-owned projection and lease ports carry only Session coordinates, never Environment queue rows.
//! Required Session Worker assignment and lease observations.
use awaken_runtime_contract::runs::RunError;
use awaken_session_types::{SessionId, SessionWorkLease};

/// Session lifecycle intent. Enqueue reconciles; wake requires new admitted
/// work; retire follows the terminal fence. These operations never run a Worker.
#[async_trait::async_trait]
pub trait SessionWorkerAssignment: Send + Sync {
    async fn enqueue_session(
        &self,
        environment_id: &str,
        session_id: &SessionId,
    ) -> Result<String, RunError>;
    async fn wake_session(
        &self,
        environment_id: &str,
        session_id: &SessionId,
    ) -> Result<String, RunError>;
    async fn retire_session(
        &self,
        environment_id: &str,
        session_id: &SessionId,
    ) -> Result<(), RunError>;
}

/// Environment adapter over its canonical lease authority. Session decides
/// topology, terminal eligibility and revival before invoking this role. The
/// lease is granted and judged on the Work store's own clock; no caller time
/// crosses this port.
#[async_trait::async_trait]
pub trait SessionWorkerLeases: Send + Sync {
    async fn acquire_session(
        &self,
        environment_id: &str,
        session_id: &SessionId,
        worker_owner: &str,
    ) -> Result<Option<SessionWorkLease>, RunError>;
    /// Extend a live lease for this owner, or report the current foreign lease.
    /// A renewal cannot claim queued Work or create a new Work item.
    async fn renew_session(
        &self,
        environment_id: &str,
        session_id: &SessionId,
        worker_owner: &str,
    ) -> Result<Option<SessionWorkLease>, RunError>;
    /// Extend only the live assignment matching every coordinate of the lease.
    async fn renew_exact_session(
        &self,
        _lease: &SessionWorkLease,
    ) -> Result<Option<SessionWorkLease>, RunError> {
        Ok(None)
    }
    async fn release_session(&self, lease: &SessionWorkLease) -> Result<bool, RunError>;
    /// The Session's Work row after an acquisition or renewal returned no
    /// lease. Read only when terminal control could waive Work. Every adapter
    /// states its observation: a defaulted `Held` would silently keep a
    /// terminal Session's cancelled row unclaimable behind a real Work store.
    async fn observe_session_work(
        &self,
        environment_id: &str,
        session_id: &SessionId,
    ) -> Result<awaken_session_types::SessionWorkRowState, RunError>;
    async fn release_owner(&self, worker_owner: &str) -> Result<usize, RunError>;
    /// Claim or renew for a Run-free preparation (ADR-0106): a fresh claim
    /// records the preparation's hold, which any later Run acquisition clears.
    async fn acquire_preparation_session(
        &self,
        environment_id: &str,
        session_id: &SessionId,
        worker_owner: &str,
    ) -> Result<Option<SessionWorkLease>, RunError>;
    /// Hand back the Work only while this owner still holds it under the
    /// preparation's claim, as one store compare-and-release; `false` when a
    /// Run acquired it since or it is held elsewhere.
    async fn release_preparation_session(
        &self,
        environment_id: &str,
        session_id: &SessionId,
        worker_owner: &str,
    ) -> Result<bool, RunError>;
}
