//! Exhaustive local-projection retirement for abandoned realization drives.

use awaken_session_configuration_contract::resource::{
    SessionRealizationLease, realization_lease_generation_authorizes,
};
use awaken_session_contract::LocalProjectionDisposition;
use awaken_session_execution_contract::{
    RetireSessionRealization, SessionProjectionSynchronizer, SessionRealizationControl,
};
use awaken_session_types::SessionId;

/// Only the Session root may authorize abandoning an issued local grant.
/// Failed/missing responses preserve it; the caller still holds the same permit.
///
/// Queries the local synchronizer for any monotonic same-generation renewal so
/// `retire_session_realization` can match the current root lease immediately,
/// and exhaustively consumes [`LocalProjectionDisposition`] so `Superseded`
/// never leaves a local background renewal loop running.
pub(crate) async fn retire_projection(
    session_id: &SessionId,
    lease: &SessionRealizationLease,
    control: &dyn SessionRealizationControl,
    synchronizer: &dyn SessionProjectionSynchronizer,
) {
    let retire_lease = synchronizer
        .current_generation_lease(session_id, lease)
        .await
        .filter(|current| realization_lease_generation_authorizes(current, lease))
        .unwrap_or_else(|| lease.clone());
    let disposition = match control
        .retire_session_realization(RetireSessionRealization {
            session_id: session_id.clone(),
            lease: retire_lease.clone(),
        })
        .await
    {
        Ok(outcome) => outcome.local_projection_disposition(),
        Err(_) => LocalProjectionDisposition::PreserveLocalProjection,
    };
    match disposition {
        LocalProjectionDisposition::InvalidateLocalProjection => {
            let _ = synchronizer
                .invalidate_session_realization_lease(session_id, &retire_lease)
                .await;
        }
        LocalProjectionDisposition::PreserveLocalProjection => {}
    }
}
