// @formal surface obligation=remote_worker.committed_truth_is_coordinator_owned
// @formal reason: NATS dispatch wake transport adapter; alternate wake backend not instantiated
// @formal reason: in hermetic API E2E runs (covered by awaken-coordinator unit tests).
use std::sync::Arc;

use awaken_dispatch_contract::WakeSignal;

use super::CoordinatorStorage;

#[cfg(feature = "nats")]
pub(super) fn nats_wake_url(storage: &CoordinatorStorage) -> Result<&str, String> {
    storage
        .nats_url
        .as_deref()
        .ok_or_else(|| "NATS dispatch wake requires runtime.nats_url".to_owned())
}

#[cfg(not(feature = "nats"))]
pub(super) fn nats_wake_url(_storage: &CoordinatorStorage) -> Result<&str, String> {
    Err("NATS dispatch wake requested but awaken-coordinator was built without `nats`".to_owned())
}

#[cfg(feature = "nats")]
pub(super) async fn open_nats_wake(
    storage: &CoordinatorStorage,
) -> Result<Arc<dyn WakeSignal>, String> {
    let url = nats_wake_url(storage)?;
    Ok(Arc::new(
        awaken_dispatch_store::NatsWakeSignal::connect(url, storage.wake_channel.clone())
            .await
            .map_err(|error| error.to_string())?,
    ))
}

#[cfg(not(feature = "nats"))]
pub(super) async fn open_nats_wake(
    storage: &CoordinatorStorage,
) -> Result<Arc<dyn WakeSignal>, String> {
    nats_wake_url(storage)?;
    unreachable!("NATS capability validation always refuses this build")
}
