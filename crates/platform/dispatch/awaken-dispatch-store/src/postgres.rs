// @formal entrypoint remote_worker.stale_epoch_never_mutates_truth
//! Postgres durable implementation of the dispatch-store ports.
//!
//! Two tables back the two aggregates: `runtime_dispatch` is the run-dispatch
//! queue (one row per accepted run, carrying the serializable
//! [`RunDispatch`] and its claim/lease state) and `runtime_pending` is
//! the thread's pending input. Claim is a single transaction using
//! `FOR UPDATE SKIP LOCKED`, so concurrent workers each take a distinct run
//! (single owner per run) without a global lock. The claim policy — recover an
//! expired lease, then wake an awaiting run with pending input, then a fresh run —
//! matches the test-support `MemoryDispatchStore` reference backend exactly.
#![cfg_attr(
    not(test),
    deny(
        clippy::cast_possible_wrap,
        clippy::cast_sign_loss,
        clippy::cast_possible_truncation
    )
)]

use crate::dispatch::{no_running_peer, thread_available_for_claim};
use async_trait::async_trait;
use awaken_agent_contract::agent::run::Id as RunId;
use awaken_agent_contract::agent::thread::Id as ThreadId;
use awaken_dispatch::store_kernel::ResumeResult;
use awaken_scoped_migration::{MigrationBundle, MigrationError};
use sqlx::Row;
use sqlx::postgres::PgPool;
use sqlx::types::Json;
use sqlx::{Postgres, Transaction};

use crate::dispatch_schema::{
    BUNDLE_ID, CONVERGED_BUNDLE_ID, selected_converged_dispatch_bundle, selected_dispatch_bundle,
};
use crate::postgres_helpers::{
    append_pending_transaction, current_worker_claim, idempotency_conflict, load_pending_input,
    retry_exhausted_candidate,
};
use crate::postgres_identity::{
    decode_admission_observation, decode_completed_identity, decode_live_identity,
    exact_run_replay, load_completion_events, load_run_identity_evidence, lock_run_identity,
    lock_session_child_admission,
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
    dispatch::SessionChildAdmission, dispatch::SessionRunReservationActivation,
    dispatch::SessionRunReservationOutcome, dispatch::SessionRunReservationResolution,
    dispatch::SettleOutcome, dispatch::SubmitOptions, dispatch::can_admit_claim_credentials,
    dispatch::claim_credential_operation, dispatch::claim_with_frozen,
    dispatch::classify_completed_session_run_reservation, dispatch::classify_exact_claim_mode,
    dispatch::classify_live_session_run_reservation,
    dispatch::classify_session_run_reservation_activation,
    dispatch::compile_claim_credential_bindings, dispatch::decide_lease_renewal,
    dispatch::ensure_session_child_capacity, dispatch::installed_worker_credential_capabilities,
    dispatch::normalize_pending_millis, dispatch::pending_input_settlement_plan,
    dispatch::retry_exhaustion_evidence_is_eligible, dispatch::session_child_parent,
    dispatch::session_child_thread, dispatch::validate_executable_dispatch_admission,
    dispatch::validate_outbox_continuation, dispatch::validate_session_resume_activity_transition,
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

mod claim_batch;

/// Errors from constructing or migrating the dispatch store. Claim/settle-time
/// failures use the neutral [`DispatchError`].
#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("connect: {0}")]
    Connect(String),
    #[error("migrate: {0}")]
    Migrate(String),
}

/// The component namespace for this runtime's tables. One runtime is one
/// component, so all its tables (dispatch and commit) share this prefix; the
/// scoped migration ledger isolates it from any other component in the same
/// database. It is built in, not configured.
pub(super) const NS: &str = "runtime";

async fn published_checksum(
    pool: &PgPool,
    bundle: &str,
    version: i64,
) -> Result<Option<String>, StoreError> {
    let ledger: Option<String> = sqlx::query_scalar("SELECT to_regclass($1)::text")
        .bind(format!("{NS}_schema_migrations"))
        .fetch_one(pool)
        .await
        .map_err(|error| StoreError::Migrate(error.to_string()))?;
    if ledger.is_none() {
        return Ok(None);
    }
    sqlx::query_scalar(
        "SELECT checksum FROM runtime_schema_migrations WHERE bundle_id = $1 AND version = $2",
    )
    .bind(bundle)
    .bind(version)
    .fetch_optional(pool)
    .await
    .map_err(|error| StoreError::Migrate(error.to_string()))
}

/// A Postgres-backed dispatch store.
pub struct PostgresDispatchStore {
    pool: PgPool,
    /// Rows whose untrustworthy claim generation this store already reported,
    /// from a claim scan or the depth read.
    reported: std::sync::Arc<crate::ReportedClaimGenerations>,
    discovery: std::sync::Arc<tokio::sync::Semaphore>,
    claim_sequencer:
        tokio::sync::OnceCell<tokio::sync::mpsc::UnboundedSender<claim_batch::PendingClaim>>,
    cancel_wakes: std::sync::Arc<crate::CancelWakeHub>,
}

async fn selected_postgres_bundles(
    pool: &PgPool,
) -> Result<(MigrationBundle, MigrationBundle), StoreError> {
    let v15_checksum = published_checksum(pool, BUNDLE_ID, 15).await?;
    let v7_checksum = published_checksum(pool, CONVERGED_BUNDLE_ID, 7).await?;
    postgres_bundles(v15_checksum.as_deref(), v7_checksum.as_deref())
        .map_err(|error| StoreError::Migrate(error.to_string()))
}

fn postgres_bundles(
    v15_checksum: Option<&str>,
    v7_checksum: Option<&str>,
) -> Result<(MigrationBundle, MigrationBundle), MigrationError> {
    Ok((
        selected_dispatch_bundle(v15_checksum)?,
        selected_converged_dispatch_bundle(v7_checksum)?,
    ))
}

pub(super) async fn migrate(pool: &PgPool) -> Result<(), StoreError> {
    let (published, converged) = selected_postgres_bundles(pool).await?;
    let runner =
        awaken_scoped_migration::postgres::PostgresMigrationRunner::with_prefix(pool.clone(), NS)
            .map_err(|err| StoreError::Migrate(err.to_string()))?;
    runner
        .run_bundle(&published)
        .await
        .map_err(|err| StoreError::Migrate(err.to_string()))?;
    runner
        .run_bundle(&converged)
        .await
        .map(|_| ())
        .map_err(|err| StoreError::Migrate(err.to_string()))
}

pub(super) async fn verify_schema(pool: &PgPool) -> Result<(), StoreError> {
    let (published, converged) = selected_postgres_bundles(pool).await?;
    let runner =
        awaken_scoped_migration::postgres::PostgresMigrationRunner::with_prefix(pool.clone(), NS)
            .map_err(|err| StoreError::Migrate(err.to_string()))?;
    runner
        .verify_bundle(&published)
        .await
        .map_err(|err| StoreError::Migrate(err.to_string()))?;
    runner
        .verify_bundle(&converged)
        .await
        .map_err(|err| StoreError::Migrate(err.to_string()))
}

/// The one PostgreSQL insertion kernel after Run identity and any command-
/// specific admission have been decided under the caller's transaction locks.
async fn insert_new_dispatch(
    tx: &mut Transaction<'_, Postgres>,
    prefix: &str,
    request: &RunDispatch,
    options: &SubmitOptions,
) -> Result<(), DispatchError> {
    insert_dispatch_with_state(tx, prefix, request, options, "pending", None).await
}

/// The single PostgreSQL row insertion owner. A Session reservation changes
/// only the initial phase/deadline; identity, dedupe, and supersession retain
/// the ordinary enqueue transaction.
async fn insert_dispatch_with_state(
    tx: &mut Transaction<'_, Postgres>,
    prefix: &str,
    request: &RunDispatch,
    options: &SubmitOptions,
    initial_status: &'static str,
    lease_until: Option<i64>,
) -> Result<(), DispatchError> {
    let mut epoch = 0i64;
    if options.supersede {
        let max: Option<i64> =
            sqlx::query_scalar("SELECT MAX(epoch) FROM runtime_dispatch WHERE thread_id = $1")
                .bind(&request.thread_id().0)
                .fetch_one(&mut **tx)
                .await
                .map_err(store_error)?;
        epoch = crate::next_supersession_epoch(max.unwrap_or(0))?;
        let candidates = sqlx::query(
            "SELECT run_id, status, lease_epoch, cancel_requested FROM runtime_dispatch \
             WHERE thread_id = $1 FOR UPDATE",
        )
        .bind(&request.thread_id().0)
        .fetch_all(&mut **tx)
        .await
        .map_err(store_error)?;
        validate_session_run_replacement_candidates(
            request,
            candidates
                .iter()
                .map(|candidate| {
                    let status: String = candidate.try_get("status").map_err(store_error)?;
                    DispatchState::from_db(&status).ok_or_else(|| {
                        DispatchError::Rejected(format!(
                            "unknown persisted dispatch state `{status}`"
                        ))
                    })
                })
                .collect::<Result<Vec<_>, _>>()?,
        )?;
        for candidate in candidates {
            let run_id: String = candidate.try_get("run_id").map_err(store_error)?;
            let status: String = candidate.try_get("status").map_err(store_error)?;
            let lease_epoch: i64 = candidate.try_get("lease_epoch").map_err(store_error)?;
            let cancellation_requested: i64 =
                candidate.try_get("cancel_requested").map_err(store_error)?;
            let Some(next) = crate::persisted_dispatch_transition(
                &status,
                lease_epoch,
                cancellation_requested != 0,
            )?
            .supersede() else {
                continue;
            };
            sqlx::query(
                "UPDATE runtime_dispatch SET status = $2, lease_owner = NULL, \
                 lease_until = NULL WHERE run_id = $1",
            )
            .bind(run_id)
            .bind(crate::dispatch_state_db(next.state))
            .execute(&mut **tx)
            .await
            .map_err(store_error)?;
        }
    }

    let inserted = sqlx::query(
        "INSERT INTO runtime_dispatch \
         (run_id, thread_id, request, status, priority, epoch, dedupe_key, lease_until) \
         SELECT $1, $2, $3, $7, $4, $5, $6, $8 \
         WHERE NOT EXISTS ( \
             SELECT 1 FROM runtime_dispatch WHERE dedupe_key = $6 AND status <> 'dead_letter') \
         AND NOT EXISTS (SELECT 1 FROM runtime_dispatch_completion WHERE run_id = $1) \
         ON CONFLICT (run_id) DO NOTHING",
    )
    .bind(&request.run_id().0)
    .bind(&request.thread_id().0)
    .bind(Json(request))
    .bind(options.priority)
    .bind(epoch)
    .bind(options.dedupe_key.as_deref())
    .bind(initial_status)
    .bind(lease_until)
    .execute(&mut **tx)
    .await
    .map_err(store_error)?
    .rows_affected();
    if inserted > 0 {
        if let Some(scope) = &request.execution_scope {
            // The existing operational feed barrier also covers admissions.
            // Reuse its sequence so both read views freeze at one Dispatch head.
            sqlx::query("LOCK TABLE runtime_dispatch_operation IN ROW EXCLUSIVE MODE")
                .execute(&mut **tx)
                .await
                .map_err(store_error)?;
            sqlx::query("INSERT INTO runtime_dispatch_session_membership
                 (run_id, scope_id, session_id, thread_id, sequence, recorded_at_ms, initial_status, parent_run_id)
                 VALUES ($1, $2, $3, $4,
                   nextval(pg_get_serial_sequence($5, 'sequence')::regclass),
                   FLOOR(EXTRACT(EPOCH FROM clock_timestamp()) * 1000)::bigint, $6, $7)")
            .bind(&request.run_id().0)
            .bind(scope.0.as_str())
            .bind(&request.session_thread_id().0)
            .bind(&request.thread_id().0)
            .bind(format!("{prefix}_dispatch_operation"))
            .bind(initial_status)
            .bind(request.activation.delegation_origin.as_ref().map(|origin| &origin.parent_run_id.0))
            .execute(&mut **tx).await.map_err(store_error)?;
        }
        return Ok(());
    }
    if exact_run_replay(tx, prefix, request).await? {
        return Ok(());
    }
    if let Some(dedupe_key) = options.dedupe_key.as_deref() {
        let deduped: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM runtime_dispatch \
             WHERE dedupe_key = $1 AND status <> 'dead_letter')",
        )
        .bind(dedupe_key)
        .fetch_one(&mut **tx)
        .await
        .map_err(store_error)?;
        if deduped {
            return Ok(());
        }
    }
    Err(DispatchError::Rejected(format!(
        "dispatch `{}` was not inserted despite having no matching Run or dedupe identity",
        request.run_id().0
    )))
}

async fn admit_session_child(
    tx: &mut Transaction<'_, Postgres>,
    _prefix: &str,
    request: &RunDispatch,
    admission: &SessionChildAdmission,
) -> Result<(), DispatchError> {
    let parent = session_child_parent(request)?.clone();
    lock_session_child_admission(tx, &parent.0).await?;
    let rows = sqlx::query(
        "SELECT request FROM runtime_dispatch \
         WHERE request->>'session_thread_id' = $1",
    )
    .bind(&parent.0)
    .fetch_all(&mut **tx)
    .await
    .map_err(store_error)?;
    let mut known = Vec::new();
    for row in rows {
        let Json(stored): Json<RunDispatch> = row.try_get("request").map_err(store_error)?;
        if let Some(thread) = session_child_thread(&stored, &parent) {
            known.push(thread.clone());
        }
    }
    let completed: Vec<String> = sqlx::query_scalar(
        "SELECT thread_id FROM runtime_dispatch_completion \
         WHERE session_thread_id = $1 AND thread_id IS NOT NULL \
         AND thread_id <> session_thread_id",
    )
    .bind(&parent.0)
    .fetch_all(&mut **tx)
    .await
    .map_err(store_error)?;
    known.extend(completed.into_iter().map(ThreadId));
    ensure_session_child_capacity(request, admission, known)
}

mod migration_profiles;

impl PostgresDispatchStore {
    /// Read the PostgreSQL profiles of the selected published and convergence histories.
    pub fn postgres_migration_profiles(
        baseline: Option<&awaken_scoped_migration::MigrationReleaseBaseline>,
    ) -> Result<
        Vec<awaken_scoped_migration::MigrationReleaseProfile>,
        awaken_scoped_migration::MigrationError,
    > {
        migration_profiles::postgres_migration_profiles(baseline)
    }

    /// Connect and apply the dispatch-schema migrations.
    ///
    /// `max_connections` is deployment policy resolved by the composition root.
    /// This adapter owns connection mechanics only and never reads process
    /// configuration.
    pub async fn connect(url: &str, max_connections: u32) -> Result<Self, StoreError> {
        let pool = awaken_sql_storage::postgres_pool_options()
            .max_connections(max_connections)
            .connect(url)
            .await
            .map_err(|err| StoreError::Connect(err.to_string()))?;
        Self::with_pool(pool).await
    }

    /// Connect to a dispatch schema already applied by the deployment migration
    /// phase. This path verifies the ledger and never executes DDL.
    pub async fn connect_existing(url: &str, max_connections: u32) -> Result<Self, StoreError> {
        let pool = awaken_sql_storage::postgres_pool_options()
            .max_connections(max_connections)
            .connect(url)
            .await
            .map_err(|err| StoreError::Connect(err.to_string()))?;
        Self::with_existing_pool(pool).await
    }

    /// Build from an existing pool: apply the dispatch migrations under the
    /// runtime namespace.
    pub async fn with_pool(pool: PgPool) -> Result<Self, StoreError> {
        migrate(&pool).await?;
        Ok(Self::from_migrated_pool(pool))
    }

    /// Build from an existing pool after verifying the externally-owned ledger.
    pub async fn with_existing_pool(pool: PgPool) -> Result<Self, StoreError> {
        verify_schema(&pool).await?;
        Ok(Self::from_migrated_pool(pool))
    }

    fn from_migrated_pool(pool: PgPool) -> Self {
        let discovery = std::sync::Arc::new(tokio::sync::Semaphore::new(
            pool.options().get_max_connections() as usize,
        ));
        Self {
            pool,
            reported: std::sync::Arc::new(crate::ReportedClaimGenerations::default()),
            discovery,
            claim_sequencer: tokio::sync::OnceCell::new(),
            cancel_wakes: std::sync::Arc::new(crate::CancelWakeHub::default()),
        }
    }

    fn from_shared_handles(
        pool: PgPool,
        reported: std::sync::Arc<crate::ReportedClaimGenerations>,
        discovery: std::sync::Arc<tokio::sync::Semaphore>,
    ) -> Self {
        Self {
            pool,
            reported,
            discovery,
            claim_sequencer: tokio::sync::OnceCell::new(),
            cancel_wakes: std::sync::Arc::new(crate::CancelWakeHub::default()),
        }
    }

    async fn claim_sequencer(
        &self,
    ) -> &tokio::sync::mpsc::UnboundedSender<claim_batch::PendingClaim> {
        self.claim_sequencer
            .get_or_init(|| async {
                claim_batch::spawn_claim_sequencer(claim_batch::ClaimSequencerContext {
                    pool: self.pool.clone(),
                    reported: std::sync::Arc::clone(&self.reported),
                    discovery: std::sync::Arc::clone(&self.discovery),
                })
            })
            .await
    }

    async fn submit_claim_to_sequencer(
        &self,
        owner: String,
        lease_ms: u64,
        capabilities: awaken_credential_contract::CredentialRealizationCapabilities,
        audience: claim_batch::OwnedAudience,
        receipt: Option<claim_batch::OwnedClaimReceiptRequest>,
        shard: Option<u8>,
    ) -> Result<Option<Claimed>, DispatchError> {
        let deadline = awaken_time::mono::now() + std::time::Duration::from_secs(30);
        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
        let sender = self.claim_sequencer().await;
        let tracing_dispatch = tracing::dispatcher::get_default(Clone::clone);
        if sender
            .send(claim_batch::PendingClaim {
                owner,
                lease_ms,
                capabilities,
                audience,
                receipt,
                shard,
                deadline,
                tracing_dispatch,
                reply: reply_tx,
            })
            .is_err()
        {
            return Err(DispatchError::Unavailable(
                "postgres claim sequencer closed".into(),
            ));
        }
        tokio::time::timeout_at(deadline, reply_rx)
            .await
            .map_err(|_| {
                DispatchError::Unavailable("candidate discovery deadline exceeded".into())
            })?
            .unwrap_or_else(|_| {
                Err(DispatchError::Unavailable(
                    "postgres claim sequencer dropped reply".into(),
                ))
            })
    }

    /// The dispatch pool used by [`PgNotifyWake`](crate::wake::PgNotifyWake) to
    /// publish. LISTEN opens its own session with these connection options.
    pub fn wake_pool(&self) -> PgPool {
        self.pool.clone()
    }

    /// Run ids in a terminal-ish dispatch status (dead_letter, superseded), in
    /// enqueue order — backs the operational `dead_letters`/`superseded` queries.
    async fn run_ids_by_status(&self, status: &str) -> Result<Vec<RunId>, DispatchError> {
        let rows = sqlx::query(
            "SELECT run_id FROM runtime_dispatch WHERE status = $1 ORDER BY created_at",
        )
        .bind(status)
        .fetch_all(&self.pool)
        .await
        .map_err(store_error)?;
        rows.into_iter()
            .map(|row| {
                row.try_get::<String, _>("run_id")
                    .map(RunId)
                    .map_err(store_error)
            })
            .collect()
    }

    async fn lock_claim_epoch_in_status(
        &self,
        claim: &RunClaim,
        required_status: &'static str,
    ) -> Result<Option<CommitEpochGuard>, DispatchError> {
        // A concurrent update can invalidate the repeatable-read snapshot at
        // the first FOR UPDATE (SQLSTATE 40001). This is still a read-only
        // admission attempt: discard that owner and retry the exact claim in
        // a fresh transaction before giving the runtime an Unknown result.
        for attempt in 0..4 {
            let owner = awaken_sql_storage::PgTransactionOwner::begin_repeatable_read(&self.pool)
                .await
                .map_err(|error| DispatchError::unavailable(error.to_string()))?;
            let resource = owner.resource();
            let request = {
                let mut connection = resource
                    .borrow_same_source(&self.pool)
                    .await
                    .map_err(|error| DispatchError::unavailable(error.to_string()))?;
                lock_claim_row_checked(&mut connection, claim, required_status).await
            };
            let observation = match request {
                Ok(Some(observation)) => observation,
                Ok(None) => {
                    owner
                        .finish()
                        .await
                        .map_err(|error| DispatchError::unavailable(error.to_string()))?;
                    return Ok(None);
                }
                Err(PostgresClaimLockError::SerializationConflict(_)) if attempt < 3 => {
                    drop(owner);
                    // awaken-allow(wait): the four-attempt ceiling bounds a
                    // fresh claim-row lock after PostgreSQL SQLSTATE 40001.
                    tokio::time::sleep(std::time::Duration::from_millis(5 << attempt)).await;
                    continue;
                }
                Err(error) => return Err(error.into_dispatch()),
            };
            return Ok(Some(migration_profiles::with_claimed_operator_reads(
                CommitEpochGuard::new_releasing_with_resource(
                    resource.clone(),
                    async move {
                        owner
                            .finish()
                            .await
                            .map(|_| ())
                            .map_err(|error| error.to_string())
                    },
                    observation,
                ),
                resource,
                self.pool.clone(),
                claim.run_id.clone(),
            )));
        }
        unreachable!("the final claim-lock attempt returns")
    }
}

/// Typed claim-lock failure on a caller-owned PostgreSQL transaction.
/// `SerializationConflict` proves PostgreSQL aborted the `REPEATABLE READ`
/// row lock (`SQLSTATE 40001`) before any mutation in the caller's transaction
/// committed, so a fresh transaction may retry the exact claim fence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PostgresClaimLockError {
    SerializationConflict(String),
    Dispatch(DispatchError),
}

impl PostgresClaimLockError {
    pub fn into_dispatch(self) -> DispatchError {
        match self {
            Self::SerializationConflict(detail) => DispatchError::Unavailable(detail),
            Self::Dispatch(error) => error,
        }
    }
}

pub(crate) fn is_pg_serialization_failure(error: &sqlx::Error) -> bool {
    awaken_sql_storage::is_pg_retryable_tx_error(error)
}

/// Acquire the ordinary running-claim fence on a caller-owned transaction
/// connection, preserving typed `SQLSTATE 40001` serialization conflicts.
pub async fn lock_running_claim_checked(
    connection: &mut sqlx::PgConnection,
    claim: &RunClaim,
) -> Result<Option<awaken_dispatch_contract::CommitEpochObservation>, PostgresClaimLockError> {
    lock_claim_row_checked(connection, claim, "running").await
}

/// Acquire the ordinary running-claim fence on a caller-owned transaction
/// connection. The caller retains that transaction through its guarded work.
/// Exact physical details are additional parking evidence; they do not add a
/// physical-decode requirement to ordinary committed-truth admission.
pub async fn lock_running_claim_for_commit(
    connection: &mut sqlx::PgConnection,
    claim: &RunClaim,
) -> Result<Option<awaken_dispatch_contract::CommitEpochObservation>, DispatchError> {
    lock_running_claim_checked(connection, claim)
        .await
        .map_err(PostgresClaimLockError::into_dispatch)
}

/// Lock current authority for operations that require a live Run lease,
/// preserving typed `SQLSTATE 40001`/`40P01` retryable lock conflicts in one
/// round trip.
pub async fn lock_live_running_claim_checked(
    connection: &mut sqlx::PgConnection,
    claim: &RunClaim,
) -> Result<Option<awaken_dispatch_contract::CommitEpochObservation>, PostgresClaimLockError> {
    let row = sqlx::query(
        "SELECT lease_epoch, lease_owner, lease_until, request, cancel_requested, \
         active_attempt_owner, active_attempt_epoch, active_attempt_binding, \
         active_attempt_closing, \
         FLOOR(EXTRACT(EPOCH FROM clock_timestamp()) * 1000)::bigint AS now_ms \
         FROM runtime_dispatch WHERE run_id = $1 AND status = 'running' FOR UPDATE",
    )
    .bind(&claim.run_id.0)
    .fetch_optional(&mut *connection)
    .await
    .map_err(|err| {
        if is_pg_serialization_failure(&err) {
            PostgresClaimLockError::SerializationConflict(err.to_string())
        } else {
            PostgresClaimLockError::Dispatch(store_error(err))
        }
    })?;
    let Some(row) = row else {
        return Ok(None);
    };
    let map_store = |err: sqlx::Error| PostgresClaimLockError::Dispatch(store_error(err));
    let now_ms = crate::clock::millis_from_db(row.try_get::<i64, _>("now_ms").map_err(map_store)?)
        .map_err(|error| {
            PostgresClaimLockError::Dispatch(DispatchError::Rejected(error.to_string()))
        })?;
    let tuple: crate::dispatch::GuardedClaimStorageRow<Json<RunDispatch>> = (
        row.try_get("lease_epoch").map_err(map_store)?,
        row.try_get("lease_owner").map_err(map_store)?,
        row.try_get("lease_until").map_err(map_store)?,
        row.try_get("request").map_err(map_store)?,
        row.try_get("cancel_requested").map_err(map_store)?,
        row.try_get("active_attempt_owner").map_err(map_store)?,
        row.try_get("active_attempt_epoch").map_err(map_store)?,
        row.try_get("active_attempt_binding").map_err(map_store)?,
        row.try_get("active_attempt_closing").map_err(map_store)?,
    );
    let Some(observation) =
        decode_postgres_claim_row(claim, Some(tuple)).map_err(PostgresClaimLockError::Dispatch)?
    else {
        return Ok(None);
    };
    Ok((observation.expires_ms > now_ms).then_some(observation))
}

/// Acquire running-claim fences for a batch of distinct Run claims in one
/// deterministic `ORDER BY run_id FOR UPDATE` SQL round-trip, avoiding deadlocks
/// while returning exact per-claim observations in the caller's input order.
pub async fn lock_running_claims_for_commit_batch(
    connection: &mut sqlx::PgConnection,
    claims: &[RunClaim],
) -> Result<Vec<Option<awaken_dispatch_contract::CommitEpochObservation>>, DispatchError> {
    if claims.is_empty() {
        return Ok(Vec::new());
    }
    let mut run_ids: Vec<String> = claims.iter().map(|c| c.run_id.0.clone()).collect();
    run_ids.sort();
    run_ids.dedup();
    let rows = sqlx::query(
        "SELECT run_id, lease_epoch, lease_owner, lease_until, request, cancel_requested, \
         active_attempt_owner, active_attempt_epoch, active_attempt_binding, active_attempt_closing \
         FROM runtime_dispatch WHERE run_id = ANY($1) AND status = 'running' \
         ORDER BY run_id FOR UPDATE",
    )
    .bind(&run_ids)
    .fetch_all(&mut *connection)
    .await
    .map_err(store_error)?;
    let mut by_run: std::collections::HashMap<
        String,
        crate::dispatch::GuardedClaimStorageRow<Json<RunDispatch>>,
    > = std::collections::HashMap::with_capacity(rows.len());
    for row in rows {
        let run_id: String = row.try_get("run_id").map_err(store_error)?;
        let tuple: crate::dispatch::GuardedClaimStorageRow<Json<RunDispatch>> = (
            row.try_get("lease_epoch").map_err(store_error)?,
            row.try_get("lease_owner").map_err(store_error)?,
            row.try_get("lease_until").map_err(store_error)?,
            row.try_get("request").map_err(store_error)?,
            row.try_get("cancel_requested").map_err(store_error)?,
            row.try_get("active_attempt_owner").map_err(store_error)?,
            row.try_get("active_attempt_epoch").map_err(store_error)?,
            row.try_get("active_attempt_binding").map_err(store_error)?,
            row.try_get("active_attempt_closing").map_err(store_error)?,
        );
        by_run.insert(run_id, tuple);
    }
    let mut out = Vec::with_capacity(claims.len());
    for claim in claims {
        let row = by_run.remove(&claim.run_id.0);
        out.push(decode_postgres_claim_row(claim, row)?);
    }
    Ok(out)
}

/// Lock current authority for operations that require a live Run lease.
pub async fn lock_live_running_claim(
    connection: &mut sqlx::PgConnection,
    claim: &RunClaim,
) -> Result<Option<awaken_dispatch_contract::CommitEpochObservation>, DispatchError> {
    lock_live_running_claim_checked(connection, claim)
        .await
        .map_err(PostgresClaimLockError::into_dispatch)
}

/// The same original claim-row kernel for the existing prepared Run lane,
/// preserving typed `SQLSTATE 40001`/`40P01` retryable lock conflicts.
pub async fn lock_session_run_reservation_checked(
    connection: &mut sqlx::PgConnection,
    claim: &RunClaim,
) -> Result<Option<awaken_dispatch_contract::CommitEpochObservation>, PostgresClaimLockError> {
    lock_claim_row_checked(connection, claim, "reservation_running").await
}

/// The same original claim-row kernel for the existing prepared Run lane.
/// The caller retains this transaction through final Session activity admission.
pub async fn lock_session_run_reservation_for_admission(
    connection: &mut sqlx::PgConnection,
    claim: &RunClaim,
) -> Result<Option<awaken_dispatch_contract::CommitEpochObservation>, DispatchError> {
    lock_session_run_reservation_checked(connection, claim)
        .await
        .map_err(PostgresClaimLockError::into_dispatch)
}

include!("postgres/release_claim.rs");
include!("postgres/dispatch_queue.rs");
include!("postgres/summaries.rs");
include!("postgres/message_ports.rs");
include!("postgres/claim.rs");
include!("postgres/integrity.rs");
fn store_error(err: sqlx::Error) -> DispatchError {
    DispatchError::unavailable(err)
}

/// Capture the existing claim fence on a caller-owned transaction connection.
/// The caller must keep that transaction alive through its guarded operation;
/// these data facts alone never authorize work after the row lock releases.
fn decode_postgres_claim_row(
    claim: &RunClaim,
    row: Option<crate::dispatch::GuardedClaimStorageRow<Json<RunDispatch>>>,
) -> Result<Option<awaken_dispatch_contract::CommitEpochObservation>, DispatchError> {
    let Some((
        epoch,
        owner,
        expiry,
        Json(request),
        cancelled,
        physical_owner,
        physical_epoch,
        binding,
        closing,
    )) = row
    else {
        return Ok(None);
    };
    let epoch = crate::stored_claim_epoch(epoch)?;
    match classify_commit_epoch_admission(
        true,
        owner.is_some(),
        expiry.is_some(),
        owner.as_deref() == Some(&claim.owner),
        epoch == claim.epoch,
    ) {
        CommitEpochAdmission::Fenced => return Ok(None),
        CommitEpochAdmission::Corrupt => {
            return Err(DispatchError::Rejected(
                "current dispatch claim has incomplete lease authority".into(),
            ));
        }
        CommitEpochAdmission::Guarded => {}
    }
    let physical_slot = PhysicalAttemptSlot::from_facts(
        physical_owner.is_some(),
        physical_epoch.is_some(),
        physical_owner.as_deref() == Some(&claim.owner),
        physical_epoch.and_then(|value| u64::try_from(value).ok()) == Some(claim.epoch),
    );
    // Physical details are additional parking evidence, not a new condition
    // on the original claim guard. Query/claim errors above remain errors;
    // an unreadable pure physical record proves no parking permission.
    let mut physical_attempt = physical_epoch
        .map(crate::stored_claim_epoch)
        .transpose()
        .and_then(|epoch| {
            crate::dispatch::decode_physical_attempt(
                &claim.run_id,
                physical_owner,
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
        expires_ms: durable_u64(
            "dispatch lease expiry",
            expiry.expect("guard admission requires expiry"),
        )?,
        cancellation_requested: cancelled != 0,
        physical_slot,
        physical_attempt,
    }))
}

async fn lock_claim_row_checked(
    connection: &mut sqlx::PgConnection,
    claim: &RunClaim,
    required_status: &'static str,
) -> Result<Option<awaken_dispatch_contract::CommitEpochObservation>, PostgresClaimLockError> {
    let row: Option<crate::dispatch::GuardedClaimStorageRow<Json<RunDispatch>>> = sqlx::query_as(
        "SELECT lease_epoch, lease_owner, lease_until, request, cancel_requested, active_attempt_owner, active_attempt_epoch, active_attempt_binding, active_attempt_closing FROM runtime_dispatch WHERE run_id=$1 AND status=$2 FOR UPDATE",
    )
    .bind(&claim.run_id.0)
    .bind(required_status)
    .fetch_optional(&mut *connection)
    .await
    .map_err(|err| {
        if is_pg_serialization_failure(&err) {
            PostgresClaimLockError::SerializationConflict(err.to_string())
        } else {
            PostgresClaimLockError::Dispatch(store_error(err))
        }
    })?;
    decode_postgres_claim_row(claim, row).map_err(PostgresClaimLockError::Dispatch)
}

async fn observe_claim_row(
    pool: &PgPool,
    claim: &RunClaim,
    required_status: &'static str,
) -> Result<Option<awaken_dispatch_contract::CommitEpochObservation>, DispatchError> {
    let row: Option<crate::dispatch::GuardedClaimStorageRow<Json<RunDispatch>>> = sqlx::query_as(
        "SELECT lease_epoch, lease_owner, lease_until, request, cancel_requested, active_attempt_owner, active_attempt_epoch, active_attempt_binding, active_attempt_closing FROM runtime_dispatch WHERE run_id=$1 AND status=$2",
    )
    .bind(&claim.run_id.0)
    .bind(required_status)
    .fetch_optional(pool)
    .await
    .map_err(store_error)?;
    decode_postgres_claim_row(claim, row)
}

#[cfg(test)]
mod reservation_recovery_tests {
    use super::{
        MAX_RESERVATION_RECOVERY_EPOCHS, ReservationRecoveryAdmission,
        evaluate_reservation_recovery,
    };

    #[test]
    fn reservation_recovery_boundary_and_equivalence_partitions() {
        // Equivalence Partitioning over dispatch status × Boundary Value Analysis
        // around MAX_RESERVATION_RECOVERY_EPOCHS (0, 1, N-1, N, N+1, i64::MAX).
        let boundaries = [
            0,
            1,
            MAX_RESERVATION_RECOVERY_EPOCHS - 1,
            MAX_RESERVATION_RECOVERY_EPOCHS,
            MAX_RESERVATION_RECOVERY_EPOCHS + 1,
            i64::MAX,
        ];
        for epoch in boundaries {
            let expected = if epoch >= MAX_RESERVATION_RECOVERY_EPOCHS {
                ReservationRecoveryAdmission::Exhausted
            } else {
                ReservationRecoveryAdmission::AdmitReclaim
            };
            assert_eq!(
                evaluate_reservation_recovery("reservation_running", epoch),
                expected
            );
            for other in ["pending", "running", "reserved", "awaiting", "dead_letter"] {
                assert_eq!(
                    evaluate_reservation_recovery(other, epoch),
                    ReservationRecoveryAdmission::AdmitReclaim
                );
            }
        }
    }
}
