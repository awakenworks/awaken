// @formal surface requirement=dispatch.durable_ingress.claim_and_delivery
// @formal reason: Coordinator-owned SQLite, PostgreSQL, and NATS persistence adapters for Dispatch.
//! Durable persistence adapters (SQLite, PostgreSQL, PostgreSQL NOTIFY / NATS
//! wake signals, and schema migrations) for `awaken-dispatch`.
//!
//! All domain transition rules, admission policies, and the zero-IO
//! `SessionDispatchState` remain solely owned by `awaken-dispatch`.

mod any_factory;
pub mod capacity_slots;
mod capacity_slots_schema;
mod dispatch_schema;
mod postgres;
mod postgres_checkpoint;
mod postgres_helpers;
mod postgres_identity;
mod sqlite;
mod wake;

/// Process-local, notification-only per-Run cancellation wakeup hub.
/// Retains entries only while a worker claim actively watches for cancellation.
#[derive(Default)]
pub(crate) struct CancelWakeHub {
    waiters: awaken_sync::LeafLock<std::collections::HashMap<String, CancelWakeRegistration>>,
}

struct CancelWakeRegistration {
    entry: std::sync::Arc<CancelWakeEntry>,
    subscribers: usize,
}

struct CancelWakeEntry {
    seq: std::sync::atomic::AtomicU64,
    notify: tokio::sync::Notify,
}

pub(crate) struct CancelWakeSubscription {
    hub: std::sync::Arc<CancelWakeHub>,
    run_id: String,
    entry: std::sync::Arc<CancelWakeEntry>,
    seen_seq: u64,
}

impl CancelWakeHub {
    pub(crate) fn subscribe(self: &std::sync::Arc<Self>, run_id: &str) -> CancelWakeSubscription {
        let mut waiters = self.waiters.lock();
        let registration =
            waiters
                .entry(run_id.to_owned())
                .or_insert_with(|| CancelWakeRegistration {
                    entry: std::sync::Arc::new(CancelWakeEntry {
                        seq: std::sync::atomic::AtomicU64::new(0),
                        notify: tokio::sync::Notify::new(),
                    }),
                    subscribers: 0,
                });
        registration.subscribers += 1;
        let entry = std::sync::Arc::clone(&registration.entry);
        let seen_seq = entry.seq.load(std::sync::atomic::Ordering::Acquire);
        CancelWakeSubscription {
            hub: std::sync::Arc::clone(self),
            run_id: run_id.to_owned(),
            entry,
            seen_seq,
        }
    }

    pub(crate) fn notify(&self, run_id: &str) {
        let entry = self
            .waiters
            .lock()
            .get(run_id)
            .map(|registration| std::sync::Arc::clone(&registration.entry));
        if let Some(entry) = entry {
            entry.seq.fetch_add(1, std::sync::atomic::Ordering::Release);
            entry.notify.notify_waiters();
        }
    }

    /// Wait up to `max_wait` for `observe` to report a non-`Current` lease
    /// renewal outcome, waking immediately whenever `notify(run_id)` fires.
    pub(crate) async fn wait_until_not_current<F, Fut>(
        self: &std::sync::Arc<Self>,
        run_id: &str,
        max_wait: std::time::Duration,
        mut observe: F,
    ) -> Result<
        Option<awaken_dispatch_contract::LeaseRenewalOutcome>,
        awaken_dispatch_contract::DispatchError,
    >
    where
        F: FnMut() -> Fut,
        Fut: std::future::Future<
                Output = Result<
                    awaken_dispatch_contract::LeaseRenewalOutcome,
                    awaken_dispatch_contract::DispatchError,
                >,
            >,
    {
        // Subscribe before the first read so no cancellation committed between
        // the check and the await can be missed.
        let mut sub = self.subscribe(run_id);
        let initial = observe().await?;
        if initial != awaken_dispatch_contract::LeaseRenewalOutcome::Current || max_wait.is_zero() {
            return Ok(Some(initial));
        }
        let deadline = awaken_time::mono::now() + max_wait;
        loop {
            tokio::select! {
                biased;
                () = sub.notified() => {
                    let next = observe().await?;
                    if next != awaken_dispatch_contract::LeaseRenewalOutcome::Current {
                        return Ok(Some(next));
                    }
                }
                () = tokio::time::sleep_until(deadline) => {
                    return Ok(Some(observe().await?));
                }
            }
        }
    }
}

pub(crate) type DispatchClaimObservationRow = (
    String,
    Option<String>,
    i64,
    i64,
    Option<String>,
    Option<i64>,
);

/// Classify a read-only `runtime_dispatch` claim observation row for both
/// SQLite and PostgreSQL `wait_for_cancellation` implementations.
pub(crate) fn renewal_outcome_from_row(
    row: Option<DispatchClaimObservationRow>,
    claim_owner: &str,
    claim_epoch: i64,
) -> awaken_dispatch_contract::LeaseRenewalOutcome {
    let Some((
        status,
        owner,
        persisted_epoch,
        cancellation_requested,
        attempt_owner,
        attempt_epoch,
    )) = row
    else {
        return awaken_dispatch_contract::LeaseRenewalOutcome::Lost;
    };
    let current_claim = matches!(status.as_str(), "running" | "reservation_running")
        && owner.as_deref() == Some(claim_owner)
        && persisted_epoch == claim_epoch;
    let cancelled_physical_attempt = cancellation_requested != 0
        && attempt_owner.as_deref() == Some(claim_owner)
        && attempt_epoch == Some(claim_epoch);
    dispatch::decide_lease_renewal(current_claim, cancelled_physical_attempt)
}

impl CancelWakeSubscription {
    pub(crate) async fn notified(&mut self) {
        loop {
            let notified = self.entry.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            let current = self.entry.seq.load(std::sync::atomic::Ordering::Acquire);
            if current != self.seen_seq {
                self.seen_seq = current;
                return;
            }
            notified.await;
        }
    }
}

impl Drop for CancelWakeSubscription {
    fn drop(&mut self) {
        let mut waiters = self.hub.waiters.lock();
        if let Some(registration) = waiters.get_mut(&self.run_id) {
            registration.subscribers = registration.subscribers.saturating_sub(1);
            if registration.subscribers == 0 {
                waiters.remove(&self.run_id);
            }
        }
    }
}

// Re-export the shared zero-IO domain helpers internally so the moved SQLite
// and PostgreSQL submodules keep their exact authority calls without duplicating
// any domain transition rule.
#[allow(unused_imports)]
pub(crate) use awaken_dispatch::store_kernel::{
    ClaimGenerationViolation, DispatchPlacement, ReportedClaimGenerations,
    UntrustworthyClaimGeneration, application, claim_generation_integrity, claim_request, clock,
    dispatch, dispatch_state_db, durable_i64, durable_u64, inbox_mutation,
    minted_claim_epoch_column, next_claim_epoch, next_supersession_epoch,
    observe_untrustworthy_claim_generation, operator_input, persisted_dispatch_transition,
    policy_selects_requester, sql_claim_generation_admits, sql_claim_generation_violation,
    stored_claim_epoch, transition_error,
};
#[allow(unused_imports)]
pub(crate) use awaken_dispatch::{
    AnyCoordinatorDispatch, AnyDispatchStore, AttemptAcknowledgementRecord, AttemptAdmission,
    AttemptClosureEvent, AttemptClosurePage, AttemptClosureRecord, AttemptExecutionBinding,
    AttemptPhysicalFact, AttemptReturnCause, CasOutcome, Claimed, ClaimedCheckpointTransport,
    CommitEpochGuard, ContinuationAdmission, DispatchAdministration, DispatchAttemptControl,
    DispatchAttemptRecordReads, DispatchClaimOwnership, DispatchClaims, DispatchCommitAuthority,
    DispatchCompletion, DispatchControlClaims, DispatchControlReads, DispatchCursor,
    DispatchDepths, DispatchEnqueue, DispatchError, DispatchExecution, DispatchLease,
    DispatchMaintenance, DispatchOperation, DispatchOperationalEvent, DispatchOperationalFeed,
    DispatchOutcome, DispatchPage, DispatchReads, DispatchSettlement, DispatchSettlementError,
    DispatchSettlementObserver, DispatchState, DispatchSummary, Inbox, InboxRead, LeaseLossReason,
    LeaseRenewalOutcome, Outbox, PendingInput, PendingRecord, PhysicalAttempt, PlacementPolicy,
    PlacementRequirements, RunClaim, RunDispatch, SessionChildAdmission, SessionContinuationOutbox,
    SessionReservationAuthority, SessionRunReservationActivation, SessionRunReservationOutcome,
    SessionRunReservationResolution, SessionRunReservations, SettleOutcome, SubmitOptions,
    WorkerAssignment, WorkerIdentity, WorkerSnapshot, can_assign, can_claim_locally,
};

#[cfg(any(test, feature = "test-support"))]
pub use any_factory::open_sqlite_in_memory as open_sqlite_dispatch_store_in_memory;
pub use any_factory::{
    connect_postgres as connect_postgres_dispatch_store,
    connect_postgres_existing as connect_postgres_existing_dispatch_store,
    connect_postgres_existing_with_wake as connect_postgres_existing_dispatch_store_with_wake,
    connect_postgres_with_wake as connect_postgres_dispatch_store_with_wake,
    from_postgres_store as erase_postgres_dispatch_store,
    open_sqlite as open_sqlite_dispatch_store,
    with_existing_postgres_pool as with_existing_postgres_dispatch_pool,
    with_existing_postgres_pool_and_wake as with_existing_postgres_dispatch_pool_and_wake,
    with_postgres_pool as with_postgres_dispatch_pool,
    with_postgres_pool_and_wake as with_postgres_dispatch_pool_and_wake,
};
#[cfg(feature = "nats")]
pub use any_factory::{
    connect_postgres_existing_with_nats_wake as connect_postgres_existing_dispatch_store_with_nats_wake,
    connect_postgres_with_nats_wake as connect_postgres_dispatch_store_with_nats_wake,
};
pub use capacity_slots::{
    PostgresExecutionSlotStore, SLOT_LEDGER_BUNDLE_ID, SLOT_LEDGER_NAMESPACE,
    SqliteExecutionSlotStore, execution_slot_bundle,
};
pub use dispatch_schema::{
    converged_dispatch_bundle, dispatch_bundle, selected_converged_dispatch_bundle,
};
pub use postgres::{
    PostgresClaimLockError, PostgresDispatchStore, StoreError as PostgresStoreError,
    lock_live_running_claim, lock_live_running_claim_checked, lock_running_claim_checked,
    lock_running_claim_for_commit, lock_running_claims_for_commit_batch,
    lock_session_run_reservation_checked, lock_session_run_reservation_for_admission,
    observe_operator_input_on_connection as postgres_operator_input_on,
    physical_attempt_on_connection as postgres_physical_attempt_on,
};
pub use postgres_checkpoint::{PostgresCheckpointWriteError, PostgresStreamCheckpointStore};
pub use sqlite::{SqliteDispatchStore, StoreError as SqliteStoreError};
#[cfg(feature = "nats")]
pub use wake::NatsWakeSignal;
pub use wake::PgNotifyWake;
