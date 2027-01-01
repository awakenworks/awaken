// @formal evidence resource_reclamation.physical_purge_requires_zero_references_leases_and_fence
//! Start reclamation after the complete protected process surfaces are assembled.

use crate::observation_reconcile::{PendingErrorLogAction, PendingErrorLogTracker};
use awaken_time::WallClockExt as _;
use std::sync::Arc;

pub(super) async fn install(
    service_lifecycle: &awaken_service_lifecycle::ServiceLifecycle,
    resource_reclaimer: Arc<awaken_resource_reclaimer::ResourceReclaimer>,
    clock: Arc<dyn awaken_time::WallClock>,
) {
    if let Ok(summary) = resource_reclaimer.reconcile(clock.now_ms(), 256).await
        && summary.completed > 0
    {
        tracing::info!(
            completed = summary.completed,
            "reclaimed durable resources at startup"
        );
    }
    let recurring_resource_reclaimer = resource_reclaimer;
    let reclamation_clock = clock;
    service_lifecycle.spawn("resources-reclamation", move |cancel| async move {
        let mut interval = tokio::time::interval(std::time::Duration::from_secs(5));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut error_tracker = PendingErrorLogTracker::default();
        loop {
            tokio::select! {
                () = cancel.cancelled() => break,
                _ = interval.tick() => {}
            }
            match recurring_resource_reclaimer
                .reconcile(reclamation_clock.now_ms(), 256)
                .await
            {
                Ok(_) => {
                    if let Some(suppressed_repeats) = error_tracker.record_success() {
                        tracing::info!(suppressed_repeats, "resource reclamation retry recovered");
                    }
                }
                Err(error) => {
                    let message = error.to_string();
                    match error_tracker.record_error(&message) {
                        PendingErrorLogAction::Warn {
                            previous_suppressed,
                        } => {
                            tracing::warn!(
                                error = %message,
                                previous_suppressed,
                                "resource reclamation retry remains pending"
                            );
                        }
                        PendingErrorLogAction::DebugRepeat { repeat_count } => {
                            tracing::debug!(
                                error = %message,
                                repeat_count,
                                "resource reclamation retry still pending (unchanged error)"
                            );
                        }
                    }
                }
            }
        }
        Ok(())
    });
}
