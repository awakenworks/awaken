// @formal entrypoint observation_reconcile.evidence_aba_has_fresh_fence
// @formal entrypoint observation_reconcile.failed_refresh_does_not_advance_fence
// @formal entrypoint observation_reconcile.skipped_epoch_was_published_or_superseded
// @formal entrypoint observation_reconcile.unchanged_evidence_coalesces
//! Coalesces Worker-observation changes into the canonical publication
//! reconciler. Heartbeats remain the retry clock; identical evidence does no
//! repeated authoring work after a successful reconcile.

use awaken_config_service::PublicationBindingReconciler;
use awaken_worker_contract::{
    WorkerObservationPublicationAdmission, WorkerObservationPublicationFence,
};

pub(crate) struct WorkerObservationReconcileGate {
    publication_fence: tokio::sync::Mutex<WorkerObservationPublicationFence<String>>,
    source: std::sync::Arc<dyn awaken_coordinator::WorkerObservationSource>,
}

impl WorkerObservationReconcileGate {
    pub(crate) fn new(
        source: std::sync::Arc<dyn awaken_coordinator::WorkerObservationSource>,
    ) -> Self {
        Self {
            publication_fence: tokio::sync::Mutex::new(WorkerObservationPublicationFence::default()),
            source,
        }
    }

    pub(crate) async fn reconcile(
        &self,
        reconciler: &dyn PublicationBindingReconciler,
    ) -> Result<usize, String> {
        let fingerprint = current_worker_observation_fingerprint(self.source.as_ref()).await?;
        self.reconcile_fingerprint(fingerprint, reconciler).await
    }

    /// Split Control has no Worker heartbeat route in its process. Poll the
    /// authenticated Coordinator projection and feed changes into this same
    /// fingerprint/retry state machine; AllInOne continues to use heartbeat as
    /// its immediate clock.
    pub(crate) fn register_periodic(
        self: std::sync::Arc<Self>,
        reconciler: std::sync::Arc<dyn PublicationBindingReconciler>,
        period: std::time::Duration,
        service_lifecycle: &awaken_service_lifecycle::ServiceLifecycle,
    ) {
        service_lifecycle.spawn(
            "control-worker-observation-reconciliation",
            move |cancel| async move {
                let mut interval = tokio::time::interval(period);
                interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                let mut error_tracker = PendingErrorLogTracker::default();
                loop {
                    tokio::select! {
                        () = cancel.cancelled() => break,
                        _ = interval.tick() => {}
                    }
                    match self.reconcile(reconciler.as_ref()).await {
                        Ok(_) => {
                            if let Some(suppressed_repeats) = error_tracker.record_success() {
                                tracing::info!(
                                    suppressed_repeats,
                                    "Worker observation reconciliation recovered"
                                );
                            }
                        }
                        Err(error) => match error_tracker.record_error(&error) {
                            PendingErrorLogAction::Warn {
                                previous_suppressed,
                            } => {
                                tracing::warn!(
                                    error = %error,
                                    previous_suppressed,
                                    "Worker observation reconciliation remains pending"
                                );
                            }
                            PendingErrorLogAction::DebugRepeat { repeat_count } => {
                                tracing::debug!(
                                    error = %error,
                                    repeat_count,
                                    "Worker observation reconciliation still pending (unchanged error)"
                                );
                            }
                        },
                    }
                }
                Ok(())
            },
        );
    }

    async fn reconcile_fingerprint(
        &self,
        fingerprint: String,
        reconciler: &dyn PublicationBindingReconciler,
    ) -> Result<usize, String> {
        // The lock coalesces concurrent Worker heartbeats. It deliberately spans
        // reconcile: only a successful publication refresh advances the fence,
        // so a failure is retried by the next heartbeat.
        let mut publication_fence = self.publication_fence.lock().await;
        match publication_fence.observe(&fingerprint) {
            WorkerObservationPublicationAdmission::Coalesce => return Ok(0),
            WorkerObservationPublicationAdmission::Publish => {}
        }
        let result = reconciler.reconcile_all().await;
        publication_fence.complete(fingerprint, result.is_ok());
        result
    }
}

#[derive(Debug, Default)]
pub(crate) struct PendingErrorLogTracker {
    last_error: Option<String>,
    suppressed_repeats: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PendingErrorLogAction {
    Warn { previous_suppressed: u64 },
    DebugRepeat { repeat_count: u64 },
}

impl PendingErrorLogTracker {
    pub(crate) fn record_error(&mut self, error: &str) -> PendingErrorLogAction {
        if self.last_error.as_deref() == Some(error) {
            self.suppressed_repeats = self.suppressed_repeats.saturating_add(1);
            PendingErrorLogAction::DebugRepeat {
                repeat_count: self.suppressed_repeats,
            }
        } else {
            let previous_suppressed = std::mem::take(&mut self.suppressed_repeats);
            self.last_error = Some(error.to_owned());
            PendingErrorLogAction::Warn {
                previous_suppressed,
            }
        }
    }

    pub(crate) fn record_success(&mut self) -> Option<u64> {
        self.last_error.take()?;
        Some(std::mem::take(&mut self.suppressed_repeats))
    }
}

async fn current_worker_observation_fingerprint(
    source: &dyn awaken_coordinator::WorkerObservationSource,
) -> Result<String, String> {
    let workers = source.list().await.map_err(|error| error.to_string())?;
    worker_observation_fingerprint(workers)
}

fn worker_observation_fingerprint(
    mut workers: Vec<awaken_worker_contract::RegisteredWorker>,
) -> Result<String, String> {
    workers.sort_by(|left, right| left.snapshot.identity.cmp(&right.snapshot.identity));
    let observations: Vec<_> = workers
        .into_iter()
        .map(|worker| {
            (
                worker.snapshot.identity,
                worker.observation_sequence,
                worker.snapshot.credential_observations,
                worker.snapshot.acp_capability_observations,
            )
        })
        .collect();
    awaken_agent_contract::content_fingerprint(&observations).map_err(|error| error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use awaken_agent_contract::credential::CredentialRef;
    use awaken_worker_contract::{
        RegistryMutation, WorkerCredentialObservation, WorkerHeartbeat, WorkerRegistration,
    };

    struct FlakySource(AtomicBool);

    #[async_trait::async_trait]
    impl awaken_coordinator::WorkerObservationSource for FlakySource {
        async fn list(
            &self,
        ) -> Result<
            Vec<awaken_worker_contract::RegisteredWorker>,
            awaken_worker_contract::RegistryError,
        > {
            if self.0.swap(false, Ordering::SeqCst) {
                Err(awaken_worker_contract::RegistryError::Persistence(
                    "offline".into(),
                ))
            } else {
                Ok(Vec::new())
            }
        }
    }

    struct RecordingReconciler {
        calls: AtomicUsize,
        fail: AtomicBool,
    }

    #[async_trait::async_trait]
    impl PublicationBindingReconciler for RecordingReconciler {
        async fn reconcile(&self) -> Result<usize, String> {
            unreachable!("the Worker event uses the all-policy operation")
        }

        async fn reconcile_all(&self) -> Result<usize, String> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            if self.fail.swap(false, Ordering::SeqCst) {
                Err("transient".into())
            } else {
                Ok(2)
            }
        }
    }

    #[tokio::test]
    async fn changed_observations_coalesce_and_failed_reconcile_retries() {
        // Cause/effect decision table:
        // R1 new fingerprint + success -> reconcile once and fence it;
        // R2 same fingerprint          -> no second reconcile;
        // R3 changed fingerprint       -> reconcile again;
        // R4 reconcile failure         -> do not advance, next heartbeat retries.
        // These rules cover both fingerprint equality branches and both
        // reconciler terminal outcomes.
        let gate = WorkerObservationReconcileGate::new(awaken_coordinator::test_worker_directory());
        let reconciler = RecordingReconciler {
            calls: AtomicUsize::new(0),
            fail: AtomicBool::new(false),
        };
        assert_eq!(
            gate.reconcile_fingerprint("a".into(), &reconciler)
                .await
                .unwrap(),
            2,
            "R1"
        );
        assert_eq!(
            gate.reconcile_fingerprint("a".into(), &reconciler)
                .await
                .unwrap(),
            0,
            "R2"
        );
        assert_eq!(
            gate.reconcile_fingerprint("b".into(), &reconciler)
                .await
                .unwrap(),
            2,
            "R3"
        );
        reconciler.fail.store(true, Ordering::SeqCst);
        assert!(
            gate.reconcile_fingerprint("c".into(), &reconciler)
                .await
                .is_err(),
            "R4 first attempt"
        );
        assert_eq!(
            gate.reconcile_fingerprint("c".into(), &reconciler)
                .await
                .unwrap(),
            2,
            "R4 retry"
        );
        assert_eq!(reconciler.calls.load(Ordering::SeqCst), 4);
    }

    #[tokio::test]
    async fn observation_source_failure_retries_without_advancing_the_fence() {
        // Cause/effect decision table for split-Control polling:
        // P1 remote source unavailable -> no publication call and no fence;
        // P2 next poll succeeds -> reconcile and advance; P3 unchanged next
        // projection -> coalesce. Changed projections and reconciler failures
        // are the R3/R4 rules in the sibling gate test.
        let gate = WorkerObservationReconcileGate::new(std::sync::Arc::new(FlakySource(
            AtomicBool::new(true),
        )));
        let reconciler = RecordingReconciler {
            calls: AtomicUsize::new(0),
            fail: AtomicBool::new(false),
        };
        assert!(gate.reconcile(&reconciler).await.is_err(), "P1");
        assert_eq!(reconciler.calls.load(Ordering::SeqCst), 0, "P1");
        assert_eq!(gate.reconcile(&reconciler).await.unwrap(), 2, "P2");
        assert_eq!(gate.reconcile(&reconciler).await.unwrap(), 0, "P3");
        assert_eq!(reconciler.calls.load(Ordering::SeqCst), 1, "P2+P3");
    }

    #[tokio::test]
    async fn reverted_evidence_gets_a_new_fingerprint_but_unchanged_heartbeats_coalesce() {
        // The old content-only fingerprint admitted an ABA: evidence A -> B -> A
        // returned to A's hash, so the gate could mistake the final A for an
        // already-reconciled snapshot. The observation sequence advances on both
        // semantic changes, while an ordinary unchanged heartbeat preserves it.
        let directory = awaken_coordinator::test_worker_directory();
        let registered = directory
            .register(
                WorkerRegistration {
                    worker_id: "worker-aba".into(),
                    incarnation_id: "boot-a".into(),
                    manifest: awaken_worker_contract::WorkerManifest {
                        runtime_protocol: awaken_worker_contract::VersionRange::exact(
                            awaken_worker_contract::CURRENT_RUNTIME_PROTOCOL_VERSION,
                        ),
                        ..awaken_worker_contract::WorkerManifest::default()
                    },
                    create_ledger: None,
                },
                1,
                100,
            )
            .await
            .unwrap();
        let identity = registered.snapshot.identity;
        let evidence = |revision| {
            [WorkerCredentialObservation::available(
                CredentialRef {
                    id: "credential-a".into(),
                    revision,
                },
                10,
                100,
            )]
            .into_iter()
            .collect()
        };
        let heartbeat = |sequence, credential_observations| WorkerHeartbeat {
            sequence,
            ready: true,
            in_flight: 0,
            warm_environment_shapes: Default::default(),
            credential_observations,
            acp_capability_observations: Default::default(),
            source_retention: Default::default(),
        };

        assert_eq!(
            directory
                .heartbeat(&identity, heartbeat(1, evidence(1)), 10, 100)
                .await
                .unwrap(),
            RegistryMutation::Applied
        );
        let first = current_worker_observation_fingerprint(directory.as_ref())
            .await
            .unwrap();
        assert_eq!(
            directory
                .heartbeat(&identity, heartbeat(2, evidence(2)), 11, 100)
                .await
                .unwrap(),
            RegistryMutation::Applied
        );
        let middle = current_worker_observation_fingerprint(directory.as_ref())
            .await
            .unwrap();
        assert_eq!(
            directory
                .heartbeat(&identity, heartbeat(3, evidence(1)), 12, 100)
                .await
                .unwrap(),
            RegistryMutation::Applied
        );
        let reverted = current_worker_observation_fingerprint(directory.as_ref())
            .await
            .unwrap();
        assert_ne!(first, middle);
        assert_ne!(first, reverted, "A -> B -> A must not reuse A's fence");

        assert_eq!(
            directory
                .heartbeat(&identity, heartbeat(4, evidence(1)), 13, 100)
                .await
                .unwrap(),
            RegistryMutation::Applied
        );
        let unchanged = current_worker_observation_fingerprint(directory.as_ref())
            .await
            .unwrap();
        assert_eq!(reverted, unchanged, "unchanged evidence still coalesces");
    }

    #[test]
    fn pending_error_log_tracker_deduplicates_identical_repeats_and_reports_recovery() {
        let mut tracker = PendingErrorLogTracker::default();
        assert_eq!(tracker.record_success(), None);
        assert_eq!(
            tracker.record_error("coordinator unavailable"),
            PendingErrorLogAction::Warn {
                previous_suppressed: 0
            }
        );
        assert_eq!(
            tracker.record_error("coordinator unavailable"),
            PendingErrorLogAction::DebugRepeat { repeat_count: 1 }
        );
        assert_eq!(
            tracker.record_error("coordinator unavailable"),
            PendingErrorLogAction::DebugRepeat { repeat_count: 2 }
        );
        assert_eq!(
            tracker.record_error("auth rejected"),
            PendingErrorLogAction::Warn {
                previous_suppressed: 2
            }
        );
        assert_eq!(
            tracker.record_error("auth rejected"),
            PendingErrorLogAction::DebugRepeat { repeat_count: 1 }
        );
        assert_eq!(tracker.record_success(), Some(1));
        assert_eq!(tracker.record_success(), None);
    }
}
