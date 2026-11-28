// @formal surface obligation=remote_worker.committed_truth_is_coordinator_owned
// @formal reason: Guarded claimed recovery source for non-participating/library-embedded
// @formal reason: RuntimeAuthority implementations; bypassed by WorkerClaimPersistence::Postgres.
use std::sync::Arc;

use awaken_agent_contract::agent::thread::Id as ThreadId;
use awaken_agent_contract::thread::read::recovery::RunRecoverySource;

use super::{RuntimeAuthority, RuntimeAuthorityError};

/// Non-participating backends keep their original source. A backend resource
/// requires its actual owner's override; it never silently opens another pool.
pub fn guarded_runtime_recovery<T: RuntimeAuthority + ?Sized + 'static>(
    runtime: Arc<T>,
    guard: &dyn awaken_dispatch_contract::ClaimedBackendResource,
) -> Result<Arc<dyn RunRecoverySource>, RuntimeAuthorityError> {
    if guard.has_resource() {
        return Err(RuntimeAuthorityError::misconfigured(
            "claimed recovery requires the selected backend resource source",
        ));
    }
    if let Some(source) = runtime.shared_recovery_source() {
        return Ok(source);
    }
    Ok(Arc::new(RuntimeRecovery {
        runtime,
        session: guard.request().session_thread_id().clone(),
    }))
}

struct RuntimeRecovery<T: ?Sized> {
    runtime: Arc<T>,
    session: ThreadId,
}

#[async_trait::async_trait]
impl<T: RuntimeAuthority + ?Sized> RunRecoverySource for RuntimeRecovery<T> {
    async fn recovery_snapshot(
        &self,
        thread: &ThreadId,
        run: &awaken_agent_contract::agent::run::Id,
    ) -> Result<
        awaken_agent_contract::thread::read::recovery::RunRecoverySnapshot,
        awaken_agent_contract::thread::read::recovery::RecoveryError,
    > {
        self.runtime
            .open_commit(&self.session.0)
            .await
            .map_err(|error| {
                awaken_agent_contract::thread::read::recovery::RecoveryError::Rejected(
                    error.to_string(),
                )
            })?
            .recovery_snapshot(thread, run)
            .await
    }
}
