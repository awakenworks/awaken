// @formal surface requirement=session.lifecycle.session_state
// @formal reason: Claimed recovery and PgTransactionResource Session persistence adapters
// @formal reason: for local-pool / embedding observers (bypassed by WorkerClaimPersistence::Postgres).
use std::sync::Arc;

use awaken_dispatch_contract::DispatchSettlementError;

use super::{CoordinationEndpoint, HostDispatchSettlementObserver};

pub(super) fn prepare_claimed_recovery(
    observer: &HostDispatchSettlementObserver,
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
    observer: &HostDispatchSettlementObserver,
    resource: Option<Arc<dyn std::any::Any + Send + Sync>>,
) -> Result<awaken_session_application_contract::ClaimedSessionPersistence, DispatchSettlementError>
{
    match &observer.endpoint {
        CoordinationEndpoint::Local(application) => application
            .persistence_source()
            .map_err(|error| DispatchSettlementError(error.to_string()))?
            .prepare_session_persistence(resource)
            .map_err(|error| DispatchSettlementError(error.to_string())),
        CoordinationEndpoint::Remote { .. } => Err(DispatchSettlementError(
            "remote coordination selects participants at its server".into(),
        )),
    }
}
