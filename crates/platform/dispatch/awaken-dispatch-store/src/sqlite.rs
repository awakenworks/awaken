// @formal entrypoint remote_worker.stale_epoch_never_mutates_truth
// @formal entrypoint session_run.reservation_ttl_uses_store_clock
//! SQLite durable implementation of the dispatch-store ports.
//!
//! The embedded sibling of [`PostgresDispatchStore`](crate::PostgresDispatchStore),
//! over the *same* dispatch schema. SQLite has no `FOR UPDATE SKIP LOCKED`, but it
//! does not need it: every claim runs in a `BEGIN IMMEDIATE` transaction that
//! takes the database write lock, so claims serialize and a run is owned by one
//! worker at a time. The claim policy — recover an expired lease, then wake a
//! awaiting run with pending input, then a fresh run — matches
//! the test-support `MemoryDispatchStore` reference backend exactly. Each
//! operation holds the store's one sqlx connection (ADR-0087) for its whole span.
#![cfg_attr(
    not(test),
    deny(
        clippy::cast_possible_wrap,
        clippy::cast_sign_loss,
        clippy::cast_possible_truncation
    )
)]

use crate::dispatch::{no_running_peer, thread_available_for_claim};
use std::sync::Arc;

use async_trait::async_trait;
use awaken_agent_contract::agent::run::Id as RunId;
use awaken_agent_contract::agent::thread::Id as ThreadId;
use awaken_dispatch::store_kernel::ResumeResult;
use awaken_scoped_migration::sqlite::SqliteMigrationRunner;
use awaken_sqlite_pool::EmbeddedPool;
use awaken_sqlite_pool::EmbeddedSqlite;
use futures_util::TryStreamExt;
use sqlx::Row;
use sqlx::sqlite::{Sqlite, SqliteConnection, SqliteRow};

use crate::dispatch_schema::{
    BUNDLE_ID, CONVERGED_BUNDLE_ID, selected_converged_dispatch_bundle, selected_dispatch_bundle,
};
use crate::{
    DispatchCursor, DispatchOperation, DispatchOperationalFeed, DispatchPage, DispatchPlacement,
    LeaseLossReason, PlacementPolicy, WorkerAssignment, WorkerSnapshot, can_assign,
    can_claim_locally, durable_i64, durable_u64, next_claim_epoch, policy_selects_requester,
};
use crate::{
    dispatch::AttemptAdmission, dispatch::AttemptExecutionBinding, dispatch::CasOutcome,
    dispatch::Claimed, dispatch::CommitEpochGuard, dispatch::ContinuationAdmission,
    dispatch::DispatchCompletion, dispatch::DispatchDepths, dispatch::DispatchError,
    dispatch::DispatchLease, dispatch::DispatchOutcome, dispatch::DispatchState,
    dispatch::DispatchSummary, dispatch::ExactClaimMode, dispatch::Inbox,
    dispatch::LeaseRenewalOutcome, dispatch::Outbox, dispatch::PendingInput,
    dispatch::PendingInputSettlementPlan, dispatch::PendingRecord, dispatch::PhysicalAttempt,
    dispatch::RunIdentityDecision, dispatch::SessionChildAdmission,
    dispatch::SessionRunReservationActivation, dispatch::SessionRunReservationOutcome,
    dispatch::SessionRunReservationResolution, dispatch::SettleOutcome,
    dispatch::StoredRunIdentity, dispatch::SubmitOptions, dispatch::can_admit_claim_credentials,
    dispatch::claim_credential_operation, dispatch::claim_with_frozen,
    dispatch::classify_completed_session_run_reservation, dispatch::classify_exact_claim_mode,
    dispatch::classify_live_session_run_reservation,
    dispatch::classify_session_run_reservation_activation,
    dispatch::compile_claim_credential_bindings, dispatch::decide_lease_renewal,
    dispatch::decide_run_identity, dispatch::ensure_session_child_capacity,
    dispatch::installed_worker_credential_capabilities, dispatch::normalize_pending_millis,
    dispatch::pending_input_settlement_plan, dispatch::retry_exhaustion_evidence_is_eligible,
    dispatch::session_child_parent, dispatch::session_child_thread,
    dispatch::validate_executable_dispatch_admission, dispatch::validate_outbox_continuation,
    dispatch::validate_session_resume_activity_transition,
    dispatch::validate_session_resume_evidence, dispatch::validate_session_resume_target,
    dispatch::validate_session_run_replacement_candidates,
    dispatch::validate_session_run_reservation_request,
    dispatch::validate_session_run_reservation_resolution,
};
use awaken_credential_contract::{
    AttemptCredentialBinding, CredentialRealizationPersistenceDecision,
    CredentialRealizationReceipt, credential_realization_persistence_decision,
    verify_credential_realization_receipt,
};
use awaken_dispatch_contract::{
    CommitEpochAdmission, PhysicalAttemptSlot, PhysicalAttemptTransition, RunDispatch,
    classify_commit_epoch_admission,
};
use awaken_worker_contract::RunClaim;

mod claim;
use claim::{
    claim_exact_transaction, claim_exact_transaction_with_mode, claim_retry_exhausted_transaction,
};
mod integrity;
use integrity::{
    EXPIRED_LEASE_COLUMNS, ExpiredLeaseRow, dead_letter_expired_lease,
    refuse_untrustworthy_expired_leases,
};

/// Errors from constructing or migrating the dispatch store. Claim/settle-time
/// failures use the neutral [`DispatchError`].
#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("open: {0}")]
    Open(String),
    #[error("migrate: {0}")]
    Migrate(String),
}

/// A SQLite-backed dispatch store.
/// The component namespace for this runtime's tables (see the Postgres store).
/// Built in, not configured — one runtime is one component.
const NS: &str = "runtime";

async fn published_checksum(
    pool: &EmbeddedPool,
    bundle: &str,
    version: i64,
) -> Result<Option<String>, StoreError> {
    let ledger_exists: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1)",
    )
    .bind(format!("{NS}_schema_migrations"))
    .fetch_one(pool)
    .await
    .map_err(|error| StoreError::Migrate(error.to_string()))?;
    if !ledger_exists {
        return Ok(None);
    }
    sqlx::query_scalar(
        "SELECT checksum FROM runtime_schema_migrations WHERE bundle_id = ?1 AND version = ?2",
    )
    .bind(bundle)
    .bind(version)
    .fetch_optional(pool)
    .await
    .map_err(|error| StoreError::Migrate(error.to_string()))
}

async fn load_run_identity_evidence(
    connection: &mut SqliteConnection,
    _prefix: &str,
    run_id: &RunId,
) -> Result<SqliteRow, DispatchError> {
    sqlx::query("SELECT d.run_id AS live_run_id, d.thread_id AS live_thread_id, \
         d.status, d.request, c.sequence, c.run_id, c.request_fingerprint, \
         c.thread_id, c.session_thread_id, c.cancel_requested, c.retained_request AS retained_request_json FROM (SELECT ?1 AS run_id) k \
         LEFT JOIN runtime_dispatch d ON d.run_id = k.run_id \
         LEFT JOIN runtime_dispatch_completion c ON c.run_id = k.run_id")
    .bind(&run_id.0)
    .fetch_one(connection)
    .await
    .map_err(store_error)
}

fn decode_live_identity(row: &SqliteRow) -> Result<Option<RunDispatch>, DispatchError> {
    row.try_get::<Option<String>, _>("live_run_id")
        .map_err(store_error)?
        .map(|_| decode_live_dispatch(row))
        .transpose()
}

fn decode_live_dispatch(row: &SqliteRow) -> Result<RunDispatch, DispatchError> {
    let json: String = row.try_get("request").map_err(store_error)?;
    serde_json::from_str(&json).map_err(json_err)
}

fn decode_completed_identity(row: &SqliteRow) -> Result<Option<Option<String>>, DispatchError> {
    row.try_get::<Option<String>, _>("run_id")
        .map_err(store_error)?
        .map(|_| row.try_get("request_fingerprint").map_err(store_error))
        .transpose()
}

async fn exact_run_replay(
    tx: &mut SqliteConnection,
    prefix: &str,
    request: &RunDispatch,
) -> Result<bool, DispatchError> {
    let evidence = load_run_identity_evidence(tx, prefix, request.run_id()).await?;
    let live = decode_live_identity(&evidence)?;
    let completed = if live.is_none() {
        decode_completed_identity(&evidence)?
    } else {
        None
    };
    let stored = match (&live, &completed) {
        (Some(live), _) => StoredRunIdentity::Live(live),
        (None, Some(completed)) => StoredRunIdentity::Completed(completed.as_deref()),
        (None, None) => StoredRunIdentity::Absent,
    };
    decide_run_identity(stored, request).map(|decision| decision == RunIdentityDecision::Replay)
}

fn decode_dispatch_completion(row: &SqliteRow) -> Result<DispatchCompletion, DispatchError> {
    let sequence: i64 = row.try_get("sequence").map_err(store_error)?;
    Ok(DispatchCompletion {
        sequence: u64::try_from(sequence).map_err(|_| {
            DispatchError::Rejected("persisted completion sequence is negative".to_string())
        })?,
        run_id: RunId(row.try_get("run_id").map_err(store_error)?),
        thread_id: row
            .try_get::<Option<String>, _>("thread_id")
            .map_err(store_error)?
            .map(ThreadId),
        session_thread_id: row
            .try_get::<Option<String>, _>("session_thread_id")
            .map_err(store_error)?
            .map(ThreadId),
        request_fingerprint: row.try_get("request_fingerprint").map_err(store_error)?,
        cancellation_requested: row
            .try_get::<i64, _>("cancel_requested")
            .map_err(store_error)?
            != 0,
    })
}

/// The one SQLite insertion kernel after Run identity and any command-specific
/// admission have been decided in the caller's transaction.
async fn insert_new_dispatch(
    tx: &mut SqliteConnection,
    prefix: &str,
    request: &RunDispatch,
    options: &SubmitOptions,
) -> Result<(), DispatchError> {
    insert_dispatch_with_state(tx, prefix, request, options, "pending", None).await
}

/// The single SQLite row insertion owner. Session Run reservation changes only
/// the initial phase/deadline; canonical identity, dedupe, and supersession stay
/// shared with ordinary enqueue.
async fn insert_dispatch_with_state(
    tx: &mut SqliteConnection,
    _prefix: &str,
    request: &RunDispatch,
    options: &SubmitOptions,
    initial_status: &'static str,
    lease_until: Option<i64>,
) -> Result<(), DispatchError> {
    let mut epoch = 0i64;
    if options.supersede {
        epoch = crate::next_supersession_epoch(
            sqlx::query_scalar::<_, i64>(
                "SELECT COALESCE(MAX(epoch), 0) FROM runtime_dispatch WHERE thread_id = ?1",
            )
            .bind(&request.thread_id().0)
            .fetch_one(&mut *tx)
            .await
            .map_err(store_error)?,
        )?;
        let candidates = sqlx::query_as::<_, (String, String, i64, i64)>(
            "SELECT run_id, status, lease_epoch, cancel_requested \
             FROM runtime_dispatch WHERE thread_id = ?1",
        )
        .bind(&request.thread_id().0)
        .fetch_all(&mut *tx)
        .await
        .map_err(store_error)?;
        validate_session_run_replacement_candidates(
            request,
            candidates
                .iter()
                .map(|(_, status, _, _)| {
                    DispatchState::from_db(status).ok_or_else(|| {
                        DispatchError::Rejected(format!(
                            "unknown persisted dispatch state `{status}`"
                        ))
                    })
                })
                .collect::<Result<Vec<_>, _>>()?,
        )?;
        for (run_id, status, lease_epoch, cancellation_requested) in candidates {
            let Some(next) = crate::persisted_dispatch_transition(
                &status,
                lease_epoch,
                cancellation_requested != 0,
            )?
            .supersede() else {
                continue;
            };
            sqlx::query(
                "UPDATE runtime_dispatch SET status = ?2, lease_owner = NULL, \
                 lease_until = NULL WHERE run_id = ?1",
            )
            .bind(run_id)
            .bind(crate::dispatch_state_db(next.state))
            .execute(&mut *tx)
            .await
            .map_err(store_error)?;
        }
    }

    sqlx::query(
        "INSERT INTO runtime_dispatch \
         (run_id, thread_id, request, status, priority, epoch, dedupe_key, lease_until) \
         SELECT ?1,?2,?3,?7,?4,?5,?6,?8 \
         WHERE NOT EXISTS ( \
             SELECT 1 FROM runtime_dispatch \
             WHERE dedupe_key = ?6 AND status <> 'dead_letter') \
         AND NOT EXISTS (SELECT 1 FROM runtime_dispatch_completion WHERE run_id = ?1) \
         ON CONFLICT(run_id) DO NOTHING",
    )
    .bind(&request.run_id().0)
    .bind(&request.thread_id().0)
    .bind(json(request)?)
    .bind(options.priority)
    .bind(epoch)
    .bind(options.dedupe_key.as_deref())
    .bind(initial_status)
    .bind(lease_until)
    .execute(&mut *tx)
    .await
    .map_err(store_error)?;
    Ok(())
}

async fn known_session_child_threads(
    tx: &mut SqliteConnection,
    _prefix: &str,
    parent: &ThreadId,
) -> Result<Vec<ThreadId>, DispatchError> {
    let live_requests = sqlx::query_scalar::<_, String>("SELECT request FROM runtime_dispatch")
        .fetch_all(&mut *tx)
        .await
        .map_err(store_error)?;
    let mut known = Vec::new();
    for stored in live_requests {
        let stored = serde_json::from_str::<RunDispatch>(&stored).map_err(json_err)?;
        if let Some(thread) = session_child_thread(&stored, parent) {
            known.push(thread.clone());
        }
    }
    let rows = sqlx::query_scalar::<_, String>(
        "SELECT thread_id FROM runtime_dispatch_completion \
         WHERE session_thread_id = ?1 AND thread_id IS NOT NULL \
         AND thread_id <> session_thread_id",
    )
    .bind(&parent.0)
    .fetch_all(&mut *tx)
    .await
    .map_err(store_error)?;
    for row in rows {
        known.push(ThreadId(row));
    }
    Ok(known)
}

pub struct SqliteDispatchStore {
    pool: EmbeddedPool,
    /// Serializes every dispatch operation with a fenced commit. SQLite is a
    /// single-process backend; an owned guard can therefore span the separate
    /// commit database write without holding a database transaction open.
    authority: Arc<tokio::sync::Mutex<()>>,
    clock: Arc<dyn awaken_time::WallClock>,
    /// Rows whose untrustworthy claim generation the scans already reported.
    reported: crate::ReportedClaimGenerations,
    /// Per-Run cancellation wakeup hub for active worker long-poll watchers.
    cancel_wakes: Arc<crate::CancelWakeHub>,
}

/// The authority guard and the store's one connection, held together for one
/// dispatch operation. The connection is released before the guard.
type HeldConnection<'a> = (
    tokio::sync::MutexGuard<'a, ()>,
    awaken_sqlite_pool::EmbeddedConnection,
);

impl SqliteDispatchStore {
    /// Open (or create) a database file and apply the dispatch migrations.
    ///
    /// The clock is required for the reason given on
    /// [`MemoryDispatchStore::new`](awaken_dispatch::MemoryDispatchStore::new): this store
    /// judges its own rows, so a default would let a caller believe it had
    /// supplied one when it had not.
    pub async fn open(
        path: &str,
        clock: Arc<dyn awaken_time::WallClock>,
    ) -> Result<Self, StoreError> {
        let pool = EmbeddedSqlite::file(path)
            .open()
            .await
            .map_err(|err| StoreError::Open(err.to_string()))?;
        Self::from_pool(pool, clock).await
    }

    /// Open a private in-memory database for tests and scenario fixtures.
    #[cfg(any(test, feature = "test-support"))]
    pub async fn open_in_memory(
        clock: Arc<dyn awaken_time::WallClock>,
    ) -> Result<Self, StoreError> {
        let pool = EmbeddedSqlite::memory()
            .open()
            .await
            .map_err(|err| StoreError::Open(err.to_string()))?;
        Self::from_pool(pool, clock).await
    }

    async fn from_pool(
        pool: EmbeddedPool,
        clock: Arc<dyn awaken_time::WallClock>,
    ) -> Result<Self, StoreError> {
        let published =
            selected_dispatch_bundle(published_checksum(&pool, BUNDLE_ID, 15).await?.as_deref())
                .map_err(|err| StoreError::Migrate(err.to_string()))?;
        let converged = selected_converged_dispatch_bundle(
            published_checksum(&pool, CONVERGED_BUNDLE_ID, 7)
                .await?
                .as_deref(),
        )
        .map_err(|err| StoreError::Migrate(err.to_string()))?;
        let runner = SqliteMigrationRunner::with_prefix(pool.sqlx().clone(), NS)
            .map_err(|err| StoreError::Migrate(err.to_string()))?;
        awaken_sqlite_pool::held(runner.run_bundle(&published))
            .await
            .map_err(|err| StoreError::Migrate(err.to_string()))?;
        awaken_sqlite_pool::held(runner.run_bundle(&converged))
            .await
            .map_err(|err| StoreError::Migrate(err.to_string()))?;
        Ok(Self {
            pool,
            authority: Arc::new(tokio::sync::Mutex::new(())),
            clock,
            reported: crate::ReportedClaimGenerations::default(),
            cancel_wakes: Arc::new(crate::CancelWakeHub::default()),
        })
    }

    /// Take the dispatch authority, then the store's one connection, for a whole
    /// operation. The runtime table namespace is [`NS`].
    async fn with_conn(&self) -> Result<HeldConnection<'_>, DispatchError> {
        let authority = self.authority.lock().await;
        let conn = self.with_conn_unlocked().await?;
        Ok((authority, conn))
    }

    /// Acquire the connection while the caller already owns `authority`.
    async fn with_conn_unlocked(
        &self,
    ) -> Result<awaken_sqlite_pool::EmbeddedConnection, DispatchError> {
        self.pool
            .acquire()
            .await
            .map_err(|err| DispatchError::Rejected(err.to_string()))
    }

    /// Run ids in a terminal-ish dispatch status (dead_letter, superseded), in
    /// enqueue order — backs the operational `dead_letters`/`superseded` queries.
    async fn run_ids_by_status(&self, status: &'static str) -> Result<Vec<RunId>, DispatchError> {
        let (_authority, mut conn) = self.with_conn().await?;
        let ids = sqlx::query_scalar::<_, String>(
            "SELECT run_id FROM runtime_dispatch WHERE status = ?1 ORDER BY created_at",
        )
        .bind(status)
        .fetch_all(&mut *conn)
        .await
        .map_err(store_error)?;
        Ok(ids.into_iter().map(RunId).collect())
    }

    fn decode_commit_epoch_observation(
        claim: &RunClaim,
        current: Option<crate::dispatch::GuardedClaimStorageRow<String>>,
    ) -> Result<Option<awaken_dispatch_contract::CommitEpochObservation>, DispatchError> {
        let Some((
            epoch,
            owner,
            expires_ms,
            request,
            cancellation_requested,
            attempt_owner,
            attempt_epoch,
            binding,
            closing,
        )) = current
        else {
            return Ok(None);
        };
        let epoch = crate::stored_claim_epoch(epoch)?;
        match classify_commit_epoch_admission(
            true,
            owner.is_some(),
            expires_ms.is_some(),
            owner.as_deref() == Some(&claim.owner),
            epoch == claim.epoch,
        ) {
            CommitEpochAdmission::Fenced => Ok(None),
            CommitEpochAdmission::Corrupt => Err(DispatchError::Rejected(
                "current dispatch claim has incomplete lease authority".to_string(),
            )),
            CommitEpochAdmission::Guarded => {
                let expires_ms =
                    expires_ms.expect("guard admission requires a complete lease expiry");
                let request: RunDispatch = serde_json::from_str(&request).map_err(json_err)?;
                let physical_slot = awaken_dispatch_contract::PhysicalAttemptSlot::from_facts(
                    attempt_owner.is_some(),
                    attempt_epoch.is_some(),
                    attempt_owner.as_deref() == Some(&claim.owner),
                    attempt_epoch.and_then(|epoch| u64::try_from(epoch).ok()) == Some(claim.epoch),
                );
                // The original claim admission does not depend on pure
                // physical-detail decoding. Unreadable details permit no
                // parking while preserving that existing guard policy.
                let mut physical_attempt = attempt_epoch
                    .map(crate::stored_claim_epoch)
                    .transpose()
                    .and_then(|epoch| {
                        crate::dispatch::decode_physical_attempt(
                            &claim.run_id,
                            attempt_owner,
                            epoch,
                            binding,
                            closing,
                        )
                    })
                    .ok()
                    .flatten();
                if let Some(attempt) = &mut physical_attempt {
                    attempt.thread_id = Some(request.thread_id().clone());
                    attempt.session_thread_id = request.session_thread_id.clone();
                }
                Ok(Some(awaken_dispatch_contract::CommitEpochObservation {
                    request,
                    expires_ms: durable_u64("dispatch lease expiry", expires_ms)?,
                    cancellation_requested: cancellation_requested != 0,
                    physical_slot,
                    physical_attempt,
                }))
            }
        }
    }

    /// Read-only claim observation using the WAL reader pool without acquiring
    /// `self.authority` or the single writer connection.
    async fn observe_claim_epoch_in_status(
        &self,
        claim: &RunClaim,
        required_status: &'static str,
    ) -> Result<Option<awaken_dispatch_contract::CommitEpochObservation>, DispatchError> {
        let current: Option<crate::dispatch::GuardedClaimStorageRow<String>> = sqlx::query_as(
            "SELECT lease_epoch, lease_owner, lease_until, request, cancel_requested, \
             active_attempt_owner, active_attempt_epoch, active_attempt_binding, \
             active_attempt_closing \
             FROM runtime_dispatch WHERE run_id = ?1 AND status = ?2",
        )
        .bind(&claim.run_id.0)
        .bind(required_status)
        .fetch_optional(&self.pool)
        .await
        .map_err(store_error)?;
        Self::decode_commit_epoch_observation(claim, current)
    }

    async fn lock_claim_epoch_in_status(
        &self,
        claim: &RunClaim,
        required_status: &'static str,
    ) -> Result<Option<CommitEpochGuard>, DispatchError> {
        let guard = self.authority.clone().lock_owned().await;
        let run = claim.run_id.0.clone();
        let current: Option<crate::dispatch::GuardedClaimStorageRow<String>> = {
            let mut conn = self.with_conn_unlocked().await?;
            sqlx::query_as("SELECT lease_epoch, lease_owner, lease_until, request, cancel_requested, active_attempt_owner, active_attempt_epoch, active_attempt_binding, active_attempt_closing \
                 FROM runtime_dispatch WHERE run_id = ?1 AND status = ?2")
            .bind(run)
            .bind(required_status)
            .fetch_optional(&mut *conn)
            .await
            .map_err(store_error)?
        };
        let request = Self::decode_commit_epoch_observation(claim, current)?;
        Ok(request.map(|observation| {
            CommitEpochGuard::new(guard, observation).with_operator_input_reads(
                {
                    let pool = self.pool.clone();
                    let run = claim.run_id.clone();
                    Arc::new(move || {
                        let pool = pool.clone();
                        let run = run.clone();
                        Box::pin(async move {
                            let mut connection = pool
                                .acquire()
                                .await
                                .map_err(|error| DispatchError::Rejected(error.to_string()))?;
                            physical_attempt_on_connection(&mut connection, &run).await
                        })
                    })
                },
                {
                    let pool = self.pool.clone();
                    let run = claim.run_id.clone();
                    Arc::new(move |message| {
                        let pool = pool.clone();
                        let run = run.clone();
                        Box::pin(async move {
                            let mut connection = pool
                                .acquire()
                                .await
                                .map_err(|error| DispatchError::Rejected(error.to_string()))?;
                            observe_operator_input_on_connection(&mut connection, &run, &message)
                                .await
                        })
                    })
                },
            )
        }))
    }
}

include!("sqlite/physical_attempt.rs");
include!("sqlite/release_claim.rs");
include!("sqlite/dispatch_queue.rs");
include!("sqlite/control_dispatch.rs");
include!("sqlite/summaries.rs");
include!("sqlite/message_ports.rs");
include!("sqlite/pending_rows.rs");

fn store_error(err: sqlx::Error) -> DispatchError {
    DispatchError::unavailable(err)
}

/// Open the `BEGIN IMMEDIATE` transaction every SQLite dispatch mutation runs
/// in: it takes the database write lock before the first read.
async fn immediate(
    conn: &mut SqliteConnection,
) -> Result<sqlx::Transaction<'_, Sqlite>, DispatchError> {
    sqlx::Connection::begin_with(conn, "BEGIN IMMEDIATE")
        .await
        .map_err(store_error)
}

/// A statement's affected-row count in the `usize` the dispatch ports report.
fn affected(done: sqlx::sqlite::SqliteQueryResult) -> usize {
    usize::try_from(done.rows_affected()).unwrap_or(usize::MAX)
}

#[cfg(test)]
mod migration_history_tests {
    use awaken_scoped_migration::MigrationBundle;
    use awaken_scoped_migration::sqlite::SqliteMigrationRunner;
    use awaken_sqlite_pool::EmbeddedSqlite;

    use super::{NS, SqliteDispatchStore};
    use crate::dispatch_schema::{BUNDLE_ID, CONVERGED_BUNDLE_ID, expanded_dispatch_bundle};

    #[tokio::test]
    async fn published_v7_lineages_preserve_receipts_and_converge_once() {
        use crate::dispatch_schema::{
            converged_dispatch_bundle, dispatch_bundle, selected_converged_dispatch_bundle,
        };
        use awaken_scoped_migration::{Dialect, Migration};
        // Causes: C1 V7 is main's entry closure or the deployed operational
        // index; C2 restart after applying V8. Effects: E1 retain exact V7
        // checksum; E2 both effects exist once; E3 reopen creates no receipts.
        // R1=C1 closure -> append index@8; R2=C1 index -> append closure@8;
        // R3=R1/R2+C2 -> same 14 receipts: V9 records completion cancellation,
        // V10 adds nullable retained Task source, V11 and V12 record the SQLite
        // no-ops for Session membership and replayable Worker claims, V13 the
        // SQLite no-op for Session-shard candidates, and V14 closes the pending
        // Delivery and Operator payload.
        // The task-source upgrade tests
        // own legacy-row/checksum preservation. Unknown V7 is tested separately.
        for index_first in [false, true] {
            let pool = EmbeddedSqlite::memory().open().await.unwrap();
            let runner = SqliteMigrationRunner::with_prefix(pool.sqlx().clone(), NS).unwrap();
            runner
                .run_bundle(&dispatch_bundle().unwrap())
                .await
                .unwrap();
            let canonical = converged_dispatch_bundle().unwrap();
            let index = Migration::new(
                7,
                "index exact Run operational replay over the existing global event identities",
                include_str!("migrations/V0008__dispatch_operation_run_sequence.sql").trim(),
            )
            .unwrap();
            let original = if index_first {
                index
            } else {
                canonical.migrations()[6].clone()
            };
            let checksum = original.checksum_for(Dialect::Sqlite);
            let mut prefix = canonical.migrations()[..6].to_vec();
            prefix.push(original);
            runner
                .run_bundle(&MigrationBundle::new(CONVERGED_BUNDLE_ID, prefix).unwrap())
                .await
                .unwrap();
            let store = SqliteDispatchStore::from_pool(pool, awaken_time::system_clock())
                .await
                .unwrap();
            let pool = store.pool.clone();
            let runner = SqliteMigrationRunner::with_prefix(pool.sqlx().clone(), NS).unwrap();
            let selected = selected_converged_dispatch_bundle(Some(&checksum)).unwrap();
            assert!(
                runner.run_bundle(&selected).await.unwrap().is_empty(),
                "E3 store startup has already applied the exact selected stream"
            );
            let retained: String = sqlx::query_scalar(
                "SELECT checksum FROM runtime_schema_migrations WHERE bundle_id=?1 AND version=7",
            )
            .bind(CONVERGED_BUNDLE_ID)
            .fetch_one(&pool)
            .await
            .unwrap();
            assert_eq!(retained, checksum, "E1 immutable V7 receipt");
            let receipts: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM runtime_schema_migrations WHERE bundle_id=?1",
            )
            .bind(CONVERGED_BUNDLE_ID)
            .fetch_one(&pool)
            .await
            .unwrap();
            assert_eq!(
                receipts, 14,
                "E3 exact replay including replayable-claim V12, shard V13 and closed-input V14"
            );
            let closed_columns: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM pragma_table_info('runtime_dispatch') WHERE name='active_attempt_closing'",
            )
            .fetch_one(&pool)
            .await
            .unwrap();
            let indexes: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='index' AND name='runtime_dispatch_operation_run_sequence'",
            )
            .fetch_one(&pool)
            .await
            .unwrap();
            assert_eq!((closed_columns, indexes), (1, 1), "E2 both effects once");
        }
    }

    #[tokio::test]
    async fn unknown_v7_receipt_cannot_select_a_compatibility_stream() {
        use crate::dispatch_schema::{converged_dispatch_bundle, dispatch_bundle};
        // R4 unknown V7 checksum -> ordinary migration mismatch, no repair or
        // receipt overwrite. A lookalike schema never authorizes migration.
        let pool = EmbeddedSqlite::memory().open().await.unwrap();
        let runner = SqliteMigrationRunner::with_prefix(pool.sqlx().clone(), NS).unwrap();
        runner
            .run_bundle(&dispatch_bundle().unwrap())
            .await
            .unwrap();
        let canonical = converged_dispatch_bundle().unwrap();
        runner
            .run_bundle(
                &MigrationBundle::new(CONVERGED_BUNDLE_ID, canonical.migrations()[..7].to_vec())
                    .unwrap(),
            )
            .await
            .unwrap();
        sqlx::query(
            "UPDATE runtime_schema_migrations SET checksum=?1 WHERE bundle_id=?2 AND version=7",
        )
        .bind("unknown")
        .bind(CONVERGED_BUNDLE_ID)
        .execute(&pool)
        .await
        .unwrap();
        assert!(
            matches!(
                SqliteDispatchStore::from_pool(pool, awaken_time::system_clock()).await,
                Err(super::StoreError::Migrate(_))
            ),
            "R4 reject"
        );
    }

    #[tokio::test]
    async fn store_open_selects_and_converges_the_durable_expanded_history() {
        /* Adapter-selection cause/effect table:
         * Q1 no ledger -> fresh compact history; Q2 exact expanded V15 receipt
         * with V1..V24 -> finish expanded V25..V29 then apply converged V1..V14;
         * Q3 reopen Q2 -> no duplicate columns/triggers or receipts, including
         * V9 completion cancellation, V10 nullable retained Task source,
         * SQLite no-op receipts for Session membership and replayable Worker
         * claims and Session-shard candidates, and V14 closed pending input.
         * This test owns Q2/Q3; ordinary open-in-memory tests own Q1.
         */
        let directory = tempfile::tempdir().expect("migration database directory");
        let path = directory.path().join("dispatch.db");
        let seed = EmbeddedSqlite::file(&path)
            .open()
            .await
            .expect("seed database");
        let expanded = expanded_dispatch_bundle().expect("expanded history");
        let published = MigrationBundle::new(BUNDLE_ID, expanded.migrations()[..24].to_vec())
            .expect("expanded prefix");
        SqliteMigrationRunner::with_prefix(seed.sqlx().clone(), NS)
            .expect("runner")
            .run_bundle(&published)
            .await
            .expect("seed expanded history");
        let migrated = SqliteDispatchStore::from_pool(seed, awaken_time::system_clock())
            .await
            .expect("Q2 selected migration");
        drop(migrated);
        let reopened = SqliteDispatchStore::open(
            path.to_str().expect("UTF-8 migration path"),
            awaken_time::system_clock(),
        )
        .await
        .expect("Q3 idempotent reopen");
        let published_max: i64 = sqlx::query_scalar(
            "SELECT MAX(version) FROM runtime_schema_migrations WHERE bundle_id = ?1",
        )
        .bind(BUNDLE_ID)
        .fetch_one(&reopened.pool)
        .await
        .expect("Q2 published terminal");
        let converged_count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM runtime_schema_migrations WHERE bundle_id = ?1",
        )
        .bind(CONVERGED_BUNDLE_ID)
        .fetch_one(&reopened.pool)
        .await
        .expect("Q2 convergence receipt");
        assert_eq!(published_max, 29, "Q2 expanded terminal");
        assert_eq!(
            converged_count, 14,
            "Q2/Q3 seal, paired slot, Thread exclusion, retired epoch, execution binding, retry deadline, entry closure, operation index, completion cancel fact, retained Task source, SQLite no-op receipts for Session membership, replayable Worker claims and Session-shard candidates, and V14 closed pending input"
        );
    }
}

#[cfg(test)]
#[path = "sqlite/guarded_admission_tests.rs"]
mod guarded_admission_tests;

fn decode_admission_observation(
    run_id: &RunId,
    row: &SqliteRow,
) -> Result<awaken_dispatch_contract::SessionRunAdmissionObservation, DispatchError> {
    use awaken_dispatch_contract::SessionRunAdmissionObservation;
    if let Some(request) = decode_live_identity(row)? {
        crate::dispatch::validate_observed_dispatch_key(
            run_id,
            &awaken_agent_contract::ThreadId(row.try_get("live_thread_id").map_err(store_error)?),
            &request,
        )?;
        return Ok(SessionRunAdmissionObservation::Live(Box::new(request)));
    }
    if decode_completed_identity(row)?.is_some() {
        let completion = decode_dispatch_completion(row)?;
        let retained_request = row
            .try_get::<Option<String>, _>("retained_request_json")
            .map_err(store_error)
            .and_then(|json| {
                crate::dispatch::decode_retained_completion_request(&completion, json.as_deref())
            });
        return Ok(SessionRunAdmissionObservation::Completed {
            completion,
            retained_request,
        });
    }
    Ok(SessionRunAdmissionObservation::Missing)
}
