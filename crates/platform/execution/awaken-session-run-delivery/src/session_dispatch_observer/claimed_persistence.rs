// @formal surface requirement=session.lifecycle.session_state
// @formal reason: Claimed recovery and PgTransactionResource persistence adapters for
// @formal reason: local-pool / embedding SessionDispatchObserver (bypassed by WorkerClaimPersistence::Postgres).
use std::sync::Arc;

use awaken_dispatch_contract::DispatchSettlementError;

use super::SessionDispatchObserver;

pub(super) fn prepare_claimed_recovery(
    observer: &SessionDispatchObserver,
    guard: &dyn awaken_dispatch_contract::ClaimedBackendResource,
) -> Result<
    Arc<dyn awaken_agent_contract::thread::read::recovery::RunRecoverySource>,
    DispatchSettlementError,
> {
    observer
        .recovery
        .clone()
        .prepare_claimed_recovery(guard)
        .map_err(|error| DispatchSettlementError(error.to_string()))
}

pub(super) fn prepare_session_persistence(
    observer: &SessionDispatchObserver,
    resource: Option<Arc<dyn std::any::Any + Send + Sync>>,
) -> Result<awaken_session_application_contract::ClaimedSessionPersistence, DispatchSettlementError>
{
    observer
        .persistence
        .prepare_session_persistence(resource)
        .map_err(|error| DispatchSettlementError(error.to_string()))
}
