// @formal entrypoint resource_reclamation.physical_purge_requires_zero_references_leases_and_fence
// @formal entrypoint resource_reclamation.reference_and_lease_races_fail_closed
// @formal entrypoint resource_reclamation.stale_claim_cannot_commit_receipt
//! Authorization-agnostic resource reclamation application service.
//!
//! Durable intent authorizes resource-owned logical preparation before reclamation.
//! The reclaimer consumes only intrinsic resource lifecycle/reference facts and
//! drives an idempotent physical adapter behind a fenced durable intent. Local
//! embedding and cloud deployment therefore share the same state machine while
//! supplying different repository/guard/reclaimer adapters.

use std::sync::Arc;

use awaken_resource_contract::{
    AcquireResourceReclamationOutcome, PutResourcePurgeOutcome, ResourcePhysicalReclaimer,
    ResourcePurgeError, ResourcePurgeGuard, ResourcePurgeIntent, ResourcePurgePreparation,
    ResourcePurgeReceipt, ResourcePurgeRepository,
};

/// Outcome of one reconciliation scan.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ReconcileSummary {
    pub completed: usize,
    pub deferred: usize,
    pub retryable_failures: usize,
    pub conflicts: usize,
}

/// Final, production-used admission boundary immediately before irreversible
/// physical cleanup. Storage establishes the fence/reference facts; the second
/// guard read covers independently owned lifecycle, Session and live-handle
/// sources. Failure or uncertainty in any input denies the purge.
const fn physical_purge_is_admitted(
    reclamation_fence_is_owned: bool,
    indexed_references_are_clear: bool,
    final_guard_read_succeeded: bool,
    final_guard_has_no_blockers: bool,
) -> bool {
    reclamation_fence_is_owned
        && indexed_references_are_clear
        && final_guard_read_succeeded
        && final_guard_has_no_blockers
}

/// Durable, crash-recoverable coordinator for physical resource cleanup.
pub struct ResourceReclaimer {
    owner: String,
    lease_ms: u64,
    repository: Arc<dyn ResourcePurgeRepository>,
    guards: Vec<Arc<dyn ResourcePurgeGuard>>,
    preparation: Option<Arc<dyn ResourcePurgePreparation>>,
    physical: Arc<dyn ResourcePhysicalReclaimer>,
}

impl ResourceReclaimer {
    pub fn new(
        owner: impl Into<String>,
        lease_ms: u64,
        repository: Arc<dyn ResourcePurgeRepository>,
        physical: Arc<dyn ResourcePhysicalReclaimer>,
    ) -> Result<Self, ResourcePurgeError> {
        let owner = owner.into();
        if owner.trim().is_empty() || lease_ms == 0 {
            return Err(ResourcePurgeError::InvalidClaim {
                detail: "reclaimer owner and positive lease are required".into(),
            });
        }
        Ok(Self {
            owner,
            lease_ms,
            repository,
            guards: Vec::new(),
            preparation: None,
            physical,
        })
    }

    /// Add an independently owned safety source. All guards must report no
    /// blockers before physical deletion is attempted.
    #[must_use]
    pub fn with_guard(mut self, guard: Arc<dyn ResourcePurgeGuard>) -> Self {
        self.guards.push(guard);
        self
    }

    /// Install the resource owner's idempotent logical recovery stage. Omitting
    /// it retains conservative reference blocking, never permission to purge.
    #[must_use]
    pub fn with_preparation(mut self, preparation: Arc<dyn ResourcePurgePreparation>) -> Self {
        self.preparation = Some(preparation);
        self
    }

    pub async fn enqueue(
        &self,
        intent: ResourcePurgeIntent,
    ) -> Result<PutResourcePurgeOutcome, ResourcePurgeError> {
        self.repository.put(intent).await
    }

    pub async fn reconcile(
        &self,
        now_unix_ms: u64,
        limit: usize,
    ) -> Result<ReconcileSummary, ResourcePurgeError> {
        if limit == 0 {
            return Ok(ReconcileSummary::default());
        }
        let candidates = self.repository.recoverable(now_unix_ms, limit).await?;
        let mut summary = ReconcileSummary::default();
        for mut intent in candidates {
            let expected_revision = intent.revision;
            let generation = match intent.claim(&self.owner, now_unix_ms, self.lease_ms) {
                Ok(generation) => generation,
                Err(ResourcePurgeError::LeaseHeld { .. })
                | Err(ResourcePurgeError::RetentionHeld { .. }) => {
                    summary.conflicts += 1;
                    continue;
                }
                Err(error) => return Err(error),
            };
            if let Err(error) = self
                .repository
                .save(expected_revision, intent.clone())
                .await
            {
                if matches!(error, ResourcePurgeError::RevisionConflict(_)) {
                    summary.conflicts += 1;
                    continue;
                }
                return Err(error);
            }

            let mut blockers = Vec::new();
            let mut guard_error = match &self.preparation {
                Some(preparation) => preparation.prepare(&intent).await.err(),
                None => None,
            };
            for guard in &self.guards {
                if guard_error.is_some() {
                    break;
                }
                match guard
                    .blockers(&intent.target, intent.config_version, now_unix_ms)
                    .await
                {
                    Ok(mut found) => blockers.append(&mut found),
                    Err(error) => {
                        guard_error = Some(error);
                        break;
                    }
                }
            }
            if let Some(error) = guard_error {
                let claimed_revision = intent.revision;
                intent.retry(&self.owner, generation, now_unix_ms, error.to_string())?;
                self.repository.save(claimed_revision, intent).await?;
                summary.retryable_failures += 1;
                continue;
            }
            if !blockers.is_empty() {
                let claimed_revision = intent.revision;
                intent.defer(&self.owner, generation, now_unix_ms, blockers)?;
                self.repository.save(claimed_revision, intent).await?;
                summary.deferred += 1;
                continue;
            }

            let acquisition = self
                .repository
                .acquire_reclamation(&intent.intent_id, &intent.target)
                .await;
            let acquisition = match acquisition {
                Ok(outcome) => outcome,
                Err(error) => {
                    // Acquisition is an atomic/possibly-ambiguous storage seam.
                    // Preserve a same-intent fence if the adapter committed it
                    // before losing its receipt: the retry observes AlreadyOwned.
                    // Clearing the durable claim makes that retry immediately
                    // recoverable without allowing another intent to take over.
                    let claimed_revision = intent.revision;
                    intent.retry(&self.owner, generation, now_unix_ms, error.to_string())?;
                    self.repository.save(claimed_revision, intent).await?;
                    summary.retryable_failures += 1;
                    continue;
                }
            };
            let (reclamation_fence_is_owned, indexed_references_are_clear) = match acquisition {
                AcquireResourceReclamationOutcome::Acquired
                | AcquireResourceReclamationOutcome::AlreadyOwned => (true, true),
                AcquireResourceReclamationOutcome::Blocked(records) => {
                    let claimed_revision = intent.revision;
                    intent.defer(
                        &self.owner,
                        generation,
                        now_unix_ms,
                        records.into_iter().map(|record| record.reference).collect(),
                    )?;
                    self.repository.save(claimed_revision, intent).await?;
                    summary.deferred += 1;
                    continue;
                }
                AcquireResourceReclamationOutcome::Contended => {
                    let claimed_revision = intent.revision;
                    intent.retry(
                        &self.owner,
                        generation,
                        now_unix_ms,
                        "physical resource is fenced by another reclamation intent",
                    )?;
                    self.repository.save(claimed_revision, intent).await?;
                    summary.conflicts += 1;
                    continue;
                }
            };

            // Close the interval between the first guard scan and durable fence
            // acquisition. Writers represented by the reference index now fail
            // closed; independently owned guard sources get one final check.
            blockers.clear();
            guard_error = None;
            for guard in &self.guards {
                match guard
                    .blockers(&intent.target, intent.config_version, now_unix_ms)
                    .await
                {
                    Ok(mut found) => blockers.append(&mut found),
                    Err(error) => {
                        guard_error = Some(error);
                        break;
                    }
                }
            }
            let final_guard_read_succeeded = guard_error.is_none();
            let final_guard_has_no_blockers = blockers.is_empty();
            if !physical_purge_is_admitted(
                reclamation_fence_is_owned,
                indexed_references_are_clear,
                final_guard_read_succeeded,
                final_guard_has_no_blockers,
            ) {
                if let Some(error) = guard_error {
                    let release_error = self
                        .repository
                        .release_reclamation(&intent.intent_id, &intent.target)
                        .await
                        .err();
                    let claimed_revision = intent.revision;
                    intent.retry(
                        &self.owner,
                        generation,
                        now_unix_ms,
                        combine_errors(error, release_error),
                    )?;
                    self.repository.save(claimed_revision, intent).await?;
                    summary.retryable_failures += 1;
                } else if !blockers.is_empty() {
                    self.repository
                        .release_reclamation(&intent.intent_id, &intent.target)
                        .await?;
                    let claimed_revision = intent.revision;
                    intent.defer(&self.owner, generation, now_unix_ms, blockers)?;
                    self.repository.save(claimed_revision, intent).await?;
                    summary.deferred += 1;
                } else {
                    let release_error = self
                        .repository
                        .release_reclamation(&intent.intent_id, &intent.target)
                        .await
                        .err();
                    let claimed_revision = intent.revision;
                    intent.retry(
                        &self.owner,
                        generation,
                        now_unix_ms,
                        combine_errors(
                            ResourcePurgeError::AdmissionIncomplete {
                                detail: "physical purge admission facts are incomplete".into(),
                            },
                            release_error,
                        ),
                    )?;
                    self.repository.save(claimed_revision, intent).await?;
                    summary.retryable_failures += 1;
                }
                continue;
            }

            match self
                .physical
                .purge(&intent.target, intent.config_version)
                .await
            {
                Ok(evidence) => {
                    if let Err(error) = self
                        .repository
                        .release_reclamation(&intent.intent_id, &intent.target)
                        .await
                    {
                        let claimed_revision = intent.revision;
                        intent.retry(&self.owner, generation, now_unix_ms, error.to_string())?;
                        self.repository.save(claimed_revision, intent).await?;
                        summary.retryable_failures += 1;
                        continue;
                    }
                    let claimed_revision = intent.revision;
                    intent.complete(
                        &self.owner,
                        generation,
                        now_unix_ms,
                        ResourcePurgeReceipt {
                            purged_at_unix_ms: now_unix_ms,
                            evidence,
                        },
                    )?;
                    self.repository.save(claimed_revision, intent).await?;
                    summary.completed += 1;
                }
                Err(error) => {
                    let release_error = self
                        .repository
                        .release_reclamation(&intent.intent_id, &intent.target)
                        .await
                        .err();
                    let claimed_revision = intent.revision;
                    intent.retry(
                        &self.owner,
                        generation,
                        now_unix_ms,
                        combine_errors(error, release_error),
                    )?;
                    self.repository.save(claimed_revision, intent).await?;
                    summary.retryable_failures += 1;
                }
            }
        }
        Ok(summary)
    }
}

fn combine_errors(primary: ResourcePurgeError, release: Option<ResourcePurgeError>) -> String {
    release.map_or_else(
        || primary.to_string(),
        |release| format!("{primary}; failed to release reclamation fence: {release}"),
    )
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::{
        Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    };

    use async_trait::async_trait;
    use awaken_resource_contract::{
        ResourceKind, ResourcePurgeEvidence, ResourcePurgeStatus, ResourceReclamationFence,
        ResourceReference, ResourceReferenceKind, ResourceTarget,
    };

    use super::*;

    #[test]
    fn physical_purge_admission_requires_every_safety_fact() {
        // Causes: C1 this intent owns the durable reclamation fence; C2 the
        // atomic indexed-reference scan was clear; C3 the final independent
        // guard read succeeded; C4 that read found no lifecycle, Session,
        // runtime-handle or extraction blocker. Effect E1 permits physical
        // cleanup; E2 denies it. Constraint: every fact is conjunctive.
        // Decision table: R1=1111=>E1; R2=0xxx=>E2; R3=10xx=>E2;
        // R4=110x=>E2; R5=1110=>E2.
        for (fence, references, guard_read, guard_clear, expected) in [
            (true, true, true, true, true),
            (false, true, true, true, false),
            (true, false, true, true, false),
            (true, true, false, true, false),
            (true, true, true, false, false),
        ] {
            assert_eq!(
                physical_purge_is_admitted(fence, references, guard_read, guard_clear),
                expected
            );
        }
    }

    #[derive(Default)]
    struct MemoryRepository {
        intents: Mutex<BTreeMap<String, ResourcePurgeIntent>>,
        fences: Mutex<BTreeMap<(ResourceKind, String), String>>,
        fail_acquire: AtomicBool,
        fail_release: AtomicBool,
        fail_completed_save: AtomicBool,
    }

    #[async_trait]
    impl ResourceReclamationFence for MemoryRepository {
        async fn acquire_reclamation(
            &self,
            intent_id: &str,
            target: &ResourceTarget,
        ) -> Result<AcquireResourceReclamationOutcome, ResourcePurgeError> {
            if self.fail_acquire.load(Ordering::SeqCst) {
                return Err(ResourcePurgeError::Indeterminate {
                    detail: "injected acquisition failure".into(),
                });
            }
            let mut fences = self.fences.lock().unwrap();
            let key = (target.kind, target.resource_id.clone());
            match fences.get(&key) {
                Some(owner) if owner == intent_id => {
                    Ok(AcquireResourceReclamationOutcome::AlreadyOwned)
                }
                Some(_) => Ok(AcquireResourceReclamationOutcome::Contended),
                None => {
                    fences.insert(key, intent_id.into());
                    Ok(AcquireResourceReclamationOutcome::Acquired)
                }
            }
        }

        async fn release_reclamation(
            &self,
            intent_id: &str,
            target: &ResourceTarget,
        ) -> Result<bool, ResourcePurgeError> {
            if self.fail_release.load(Ordering::SeqCst) {
                return Err(ResourcePurgeError::Indeterminate {
                    detail: "injected fence release failure".into(),
                });
            }
            let mut fences = self.fences.lock().unwrap();
            let key = (target.kind, target.resource_id.clone());
            match fences.get(&key) {
                Some(owner) if owner == intent_id => Ok(fences.remove(&key).is_some()),
                Some(_) => Err(ResourcePurgeError::StaleReclamationFence),
                None => Ok(false),
            }
        }
    }

    #[async_trait]
    impl ResourcePurgeRepository for MemoryRepository {
        async fn put(
            &self,
            intent: ResourcePurgeIntent,
        ) -> Result<PutResourcePurgeOutcome, ResourcePurgeError> {
            let mut rows = self.intents.lock().unwrap();
            if let Some(existing) = rows.get(&intent.intent_id) {
                return if existing.same_request(&intent) {
                    Ok(PutResourcePurgeOutcome::Existing)
                } else {
                    Err(ResourcePurgeError::IdempotencyConflict(
                        intent.idempotency_key,
                    ))
                };
            }
            rows.insert(intent.intent_id.clone(), intent);
            Ok(PutResourcePurgeOutcome::Inserted)
        }

        async fn get(
            &self,
            intent_id: &str,
        ) -> Result<Option<ResourcePurgeIntent>, ResourcePurgeError> {
            Ok(self.intents.lock().unwrap().get(intent_id).cloned())
        }

        async fn recoverable(
            &self,
            now_unix_ms: u64,
            limit: usize,
        ) -> Result<Vec<ResourcePurgeIntent>, ResourcePurgeError> {
            Ok(self
                .intents
                .lock()
                .unwrap()
                .values()
                .filter(|intent| {
                    !intent.status.is_terminal()
                        && intent.not_before_unix_ms <= now_unix_ms
                        && intent
                            .lease_expires_at_unix_ms
                            .is_none_or(|expires| expires <= now_unix_ms)
                })
                .take(limit)
                .cloned()
                .collect())
        }

        async fn save(
            &self,
            expected_revision: u64,
            intent: ResourcePurgeIntent,
        ) -> Result<(), ResourcePurgeError> {
            if intent.status == ResourcePurgeStatus::Completed
                && self.fail_completed_save.load(Ordering::SeqCst)
            {
                return Err(ResourcePurgeError::Indeterminate {
                    detail: "injected completed save failure".into(),
                });
            }
            let mut rows = self.intents.lock().unwrap();
            let current = rows
                .get(&intent.intent_id)
                .ok_or_else(|| ResourcePurgeError::NotFound(intent.intent_id.clone()))?;
            if current.revision != expected_revision {
                return Err(ResourcePurgeError::RevisionConflict(intent.intent_id));
            }
            rows.insert(intent.intent_id.clone(), intent);
            Ok(())
        }
    }

    struct Guard(Mutex<Vec<ResourceReference>>);

    #[async_trait]
    impl ResourcePurgeGuard for Guard {
        async fn blockers(
            &self,
            _target: &ResourceTarget,
            _config_version: Option<u64>,
            _now_unix_ms: u64,
        ) -> Result<Vec<ResourceReference>, ResourcePurgeError> {
            Ok(self.0.lock().unwrap().clone())
        }
    }

    #[derive(Default)]
    struct Physical(Mutex<usize>);

    #[async_trait]
    impl ResourcePhysicalReclaimer for Physical {
        async fn purge(
            &self,
            target: &ResourceTarget,
            _config_version: Option<u64>,
        ) -> Result<ResourcePurgeEvidence, ResourcePurgeError> {
            *self.0.lock().unwrap() += 1;
            match target.kind {
                ResourceKind::File => Ok(ResourcePurgeEvidence::File { blob_deleted: true }),
                _ => unreachable!(),
            }
        }
    }

    fn intent() -> ResourcePurgeIntent {
        ResourcePurgeIntent::new(
            "purge-1",
            "file:ws-a:file-1",
            ResourceTarget::new("ws-a", ResourceKind::File, "file-1"),
            None,
            10,
            10,
        )
        .unwrap()
    }

    #[tokio::test]
    async fn references_defer_then_release_to_exactly_one_receipt() {
        let repository = Arc::new(MemoryRepository::default());
        let physical = Arc::new(Physical::default());
        let guard = Arc::new(Guard(Mutex::new(vec![ResourceReference {
            kind: ResourceReferenceKind::SessionBinding,
            reference_id: "session-1".into(),
        }])));
        let service = ResourceReclaimer::new("worker-a", 100, repository.clone(), physical.clone())
            .unwrap()
            .with_guard(guard.clone());
        service.enqueue(intent()).await.unwrap();

        assert_eq!(
            service.reconcile(10, 10).await.unwrap(),
            ReconcileSummary {
                deferred: 1,
                ..Default::default()
            }
        );
        assert_eq!(*physical.0.lock().unwrap(), 0);
        guard.0.lock().unwrap().clear();
        assert_eq!(
            service.reconcile(11, 10).await.unwrap(),
            ReconcileSummary {
                completed: 1,
                ..Default::default()
            }
        );
        assert_eq!(*physical.0.lock().unwrap(), 1);
        let stored = repository.get("purge-1").await.unwrap().unwrap();
        assert_eq!(stored.status, ResourcePurgeStatus::Completed);
        assert!(stored.receipt.is_some());
        assert_eq!(service.reconcile(12, 10).await.unwrap(), Default::default());
    }

    #[tokio::test]
    async fn expired_claim_is_recovered_and_stale_owner_is_fenced() {
        let repository = Arc::new(MemoryRepository::default());
        let physical = Arc::new(Physical::default());
        let mut claimed = intent();
        let generation = claimed.claim("dead-worker", 10, 5).unwrap();
        repository.put(claimed.clone()).await.unwrap();
        assert_eq!(
            ResourceReclaimer::new("recovery", 10, repository.clone(), physical)
                .unwrap()
                .reconcile(15, 10)
                .await
                .unwrap()
                .completed,
            1
        );
        assert_eq!(
            claimed.retry("dead-worker", generation, 15, "late"),
            Err(ResourcePurgeError::StaleClaim)
        );
    }

    #[tokio::test]
    async fn worst_phase_lease_expiry_blocks_until_ttl_and_recovers_at_exact_boundary() {
        // Worst-phase deterministic timing proof: owner claims at T = 10_000
        // with a 30_000ms lease and crashes at T + 1ms. Periodic 5s sweeps must
        // refuse takeover throughout [T + 1ms, T + lease_ms - 1ms] and take
        // over immediately at T + lease_ms, fencing any late stale owner.
        const CLAIMED_AT: u64 = 10_000;
        const LEASE_MS: u64 = 30_000;
        let repository = Arc::new(MemoryRepository::default());
        let physical = Arc::new(Physical::default());
        let mut claimed = intent();
        let generation = claimed
            .claim("crashed-owner", CLAIMED_AT, LEASE_MS)
            .unwrap();
        repository.put(claimed.clone()).await.unwrap();

        let reclaimer =
            ResourceReclaimer::new("survivor", LEASE_MS, repository.clone(), physical.clone())
                .unwrap();

        for probe_ms in [
            CLAIMED_AT + 1,
            CLAIMED_AT + 5_000,
            CLAIMED_AT + 15_000,
            CLAIMED_AT + LEASE_MS - 1,
        ] {
            let summary = reclaimer.reconcile(probe_ms, 10).await.unwrap();
            assert_eq!(
                summary,
                ReconcileSummary::default(),
                "lease must not be stolen before expiry at {probe_ms}"
            );
            assert_eq!(*physical.0.lock().unwrap(), 0);
        }

        let summary = reclaimer
            .reconcile(CLAIMED_AT + LEASE_MS, 10)
            .await
            .unwrap();
        assert_eq!(summary.completed, 1, "exact boundary recovers immediately");
        assert_eq!(*physical.0.lock().unwrap(), 1);
        assert_eq!(
            claimed.retry("crashed-owner", generation, CLAIMED_AT + LEASE_MS, "late"),
            Err(ResourcePurgeError::StaleClaim)
        );
    }

    struct LateGuard(Mutex<usize>);

    #[async_trait]
    impl ResourcePurgeGuard for LateGuard {
        async fn blockers(
            &self,
            _target: &ResourceTarget,
            _config_version: Option<u64>,
            _now_unix_ms: u64,
        ) -> Result<Vec<ResourceReference>, ResourcePurgeError> {
            let mut calls = self.0.lock().unwrap();
            *calls += 1;
            Ok(if *calls == 1 {
                Vec::new()
            } else {
                vec![ResourceReference {
                    kind: ResourceReferenceKind::RuntimeHandle,
                    reference_id: "late-handle".into(),
                }]
            })
        }
    }

    struct ErrorOnGuardCall {
        call: AtomicUsize,
        fail_on: usize,
    }

    #[async_trait]
    impl ResourcePurgeGuard for ErrorOnGuardCall {
        async fn blockers(
            &self,
            _target: &ResourceTarget,
            _config_version: Option<u64>,
            _now_unix_ms: u64,
        ) -> Result<Vec<ResourceReference>, ResourcePurgeError> {
            let call = self.call.fetch_add(1, Ordering::SeqCst) + 1;
            if call == self.fail_on {
                Err(ResourcePurgeError::Indeterminate {
                    detail: format!("injected guard failure on call {call}"),
                })
            } else {
                Ok(Vec::new())
            }
        }
    }

    #[tokio::test]
    async fn a_late_guard_blocker_releases_the_physical_fence_before_deferring() {
        let repository = Arc::new(MemoryRepository::default());
        let physical = Arc::new(Physical::default());
        let service = ResourceReclaimer::new("worker-a", 100, repository.clone(), physical.clone())
            .unwrap()
            .with_guard(Arc::new(LateGuard(Mutex::new(0))));
        service.enqueue(intent()).await.unwrap();

        assert_eq!(
            service.reconcile(10, 1).await.unwrap(),
            ReconcileSummary {
                deferred: 1,
                ..Default::default()
            }
        );
        assert_eq!(*physical.0.lock().unwrap(), 0);
        assert!(repository.fences.lock().unwrap().is_empty());
        assert_eq!(
            repository.get("purge-1").await.unwrap().unwrap().blockers[0].reference_id,
            "late-handle"
        );
    }

    struct FailingPhysical;

    #[async_trait]
    impl ResourcePhysicalReclaimer for FailingPhysical {
        async fn purge(
            &self,
            _target: &ResourceTarget,
            _config_version: Option<u64>,
        ) -> Result<ResourcePurgeEvidence, ResourcePurgeError> {
            Err(ResourcePurgeError::Indeterminate {
                detail: "injected delete failure".into(),
            })
        }
    }

    #[tokio::test]
    async fn a_physical_failure_releases_the_fence_and_remains_retryable() {
        let repository = Arc::new(MemoryRepository::default());
        let service = ResourceReclaimer::new(
            "worker-a",
            100,
            repository.clone(),
            Arc::new(FailingPhysical),
        )
        .unwrap();
        service.enqueue(intent()).await.unwrap();

        assert_eq!(
            service.reconcile(10, 1).await.unwrap(),
            ReconcileSummary {
                retryable_failures: 1,
                ..Default::default()
            }
        );
        assert!(repository.fences.lock().unwrap().is_empty());
        let stored = repository.get("purge-1").await.unwrap().unwrap();
        assert_eq!(stored.status, ResourcePurgeStatus::Pending);
        assert!(
            stored
                .last_error
                .as_deref()
                .is_some_and(|error| error.contains("injected delete failure"))
        );
    }

    /// Acquisition-fault FMECA and cause/effect decision table. C1 the intent
    /// has a live claim; C2 the atomic fence adapter returns a storage error; C3
    /// a later retry can read the same intent/fence. Effects are E1 persist
    /// Pending with the claim cleared, E2 perform no physical purge, and E3 the
    /// repaired adapter completes exactly once. An ambiguously committed fence
    /// remains safe because only this intent can observe `AlreadyOwned`.
    ///
    /// | Rule | Acquire | Adapter repaired | Effect |
    /// |---|---|---|---|
    /// | A1 | storage error | no | E1 + E2 |
    /// | A2 | retry | yes | E3 |
    #[tokio::test]
    async fn an_acquisition_error_clears_the_claim_and_remains_immediately_retryable() {
        let repository = Arc::new(MemoryRepository::default());
        repository.fail_acquire.store(true, Ordering::SeqCst);
        let physical = Arc::new(Physical::default());
        let service =
            ResourceReclaimer::new("worker-a", 100, repository.clone(), physical.clone()).unwrap();
        service.enqueue(intent()).await.unwrap();

        assert_eq!(
            service.reconcile(10, 1).await.unwrap(),
            ReconcileSummary {
                retryable_failures: 1,
                ..Default::default()
            },
            "A1/E1"
        );
        let pending = repository.get("purge-1").await.unwrap().unwrap();
        assert_eq!(pending.status, ResourcePurgeStatus::Pending, "A1/E1");
        assert!(pending.claim_owner.is_none(), "A1/E1");
        assert_eq!(*physical.0.lock().unwrap(), 0, "A1/E2");

        repository.fail_acquire.store(false, Ordering::SeqCst);
        assert_eq!(
            service.reconcile(10, 1).await.unwrap().completed,
            1,
            "A2/E3"
        );
        assert_eq!(*physical.0.lock().unwrap(), 1, "A2/E3");
    }

    #[tokio::test]
    async fn guard_release_and_terminal_save_failures_converge_without_unsafe_success() {
        // FMECA cause/effect graph: C1 initial guard read fails; C2 final guard
        // read fails after fence acquisition; C3 physical purge succeeds but
        // fence release fails; C4 purge+release succeed but Completed save fails;
        // C5 the failed dependency recovers. Effects: E1 no purge before two
        // successful guard reads; E2 C2 releases the fence; E3 C3 retains the
        // fence and Pending intent; E4 C4 retains a recoverable claimed intent;
        // E5 C5 repeats only the required idempotent operation and reaches one
        // durable receipt. Failure modes have S=10,O=3,D=8,RPN=240 (unsafe
        // deletion/false completion). Decision rules: F1=C1->E1; F2=C2->E1+E2;
        // F3=C3->E3; F4=C4->E4; F5=(C3|C4)+C5->E5.
        for fail_on in [1, 2] {
            let repository = Arc::new(MemoryRepository::default());
            let physical = Arc::new(Physical::default());
            let service =
                ResourceReclaimer::new("worker-a", 100, repository.clone(), physical.clone())
                    .unwrap()
                    .with_guard(Arc::new(ErrorOnGuardCall {
                        call: AtomicUsize::new(0),
                        fail_on,
                    }));
            service.enqueue(intent()).await.unwrap();
            assert_eq!(
                service.reconcile(10, 1).await.unwrap().retryable_failures,
                1
            );
            assert_eq!(*physical.0.lock().unwrap(), 0, "F1/F2 E1");
            assert!(repository.fences.lock().unwrap().is_empty(), "F2 E2");
        }

        let repository = Arc::new(MemoryRepository::default());
        repository.fail_release.store(true, Ordering::SeqCst);
        let physical = Arc::new(Physical::default());
        let service =
            ResourceReclaimer::new("worker-a", 100, repository.clone(), physical.clone()).unwrap();
        service.enqueue(intent()).await.unwrap();
        assert_eq!(
            service.reconcile(10, 1).await.unwrap().retryable_failures,
            1,
            "F3"
        );
        assert_eq!(*physical.0.lock().unwrap(), 1, "F3 physical reached");
        assert!(!repository.fences.lock().unwrap().is_empty(), "F3 E3");
        repository.fail_release.store(false, Ordering::SeqCst);
        assert_eq!(service.reconcile(10, 1).await.unwrap().completed, 1, "F5");
        assert_eq!(*physical.0.lock().unwrap(), 2, "F5 idempotent replay");

        let repository = Arc::new(MemoryRepository::default());
        repository.fail_completed_save.store(true, Ordering::SeqCst);
        let physical = Arc::new(Physical::default());
        let service =
            ResourceReclaimer::new("worker-a", 100, repository.clone(), physical.clone()).unwrap();
        service.enqueue(intent()).await.unwrap();
        assert!(service.reconcile(10, 1).await.is_err(), "F4");
        assert_eq!(
            repository.get("purge-1").await.unwrap().unwrap().status,
            ResourcePurgeStatus::Claimed,
            "F4 E4"
        );
        repository
            .fail_completed_save
            .store(false, Ordering::SeqCst);
        assert_eq!(service.reconcile(111, 1).await.unwrap().completed, 1, "F5");
        assert_eq!(*physical.0.lock().unwrap(), 2, "F5 idempotent replay");
    }
}

#[cfg(test)]
mod exhaustive {
    use super::*;

    /// @exhaustive bool(2) x bool(2) x bool(2) x bool(2) = 16
    /// @obligation resource_reclamation.physical_purge_requires_zero_references_leases_and_fence
    /// @obligation resource_reclamation.reference_and_lease_races_fail_closed
    #[test]
    fn physical_purge_requires_zero_references_leases_and_fence() {
        // Enumerated form of the final production admission table. The loops cover every
        // combination and proves that a missing fence, indexed reference, failed
        // guard read, or live guard-reported lease/reference always denies purge.
        for reclamation_fence_is_owned in [false, true] {
            for indexed_references_are_clear in [false, true] {
                for final_guard_read_succeeded in [false, true] {
                    for final_guard_has_no_blockers in [false, true] {
                        let admitted = physical_purge_is_admitted(
                            reclamation_fence_is_owned,
                            indexed_references_are_clear,
                            final_guard_read_succeeded,
                            final_guard_has_no_blockers,
                        );

                        assert_eq!(
                            admitted,
                            reclamation_fence_is_owned
                                && indexed_references_are_clear
                                && final_guard_read_succeeded
                                && final_guard_has_no_blockers
                        );
                        if !reclamation_fence_is_owned
                            || !indexed_references_are_clear
                            || !final_guard_read_succeeded
                            || !final_guard_has_no_blockers
                        {
                            assert!(!admitted);
                        }
                    }
                }
            }
        }
    }
}
