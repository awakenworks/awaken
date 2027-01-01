// @formal entrypoint delegation.independent_child_scheduling_lease
// @formal entrypoint ingress.epoch_reclaim
// @formal entrypoint ingress.single_owner
// @formal entrypoint remote_worker.single_live_claim_owner
// @formal entrypoint run_ingress.dispatch_transition_is_claim_fenced_exact_terminal_and_cancel_absorbing
// @formal entrypoint worker.retry_preserves_pinned_binding
//! Adaptive zero-wait PostgreSQL Group Claim Sequencer and single-transaction
//! batch claim kernel.
//!
//! At low concurrency (`len == 1`), callers execute immediately with zero
//! artificial sleep. Under concurrent bursts (multi-slot local pools or
//! multiple remote Workers), simultaneous discovery requests coalesce into one
//! candidate scan, one fair round-robin assignment enforcing pairwise distinct
//! Threads, and one PostgreSQL transaction acquiring per-Thread advisory locks
//! in strictly ascending 64-bit lock-key order followed by `FOR UPDATE SKIP
//! LOCKED`, one post-lock `clock_timestamp()`, one multi-table writable CTE,
//! and one shared WAL fsync.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use awaken_agent_contract::agent::run::Id as RunId;
use awaken_agent_contract::agent::thread::Id as ThreadId;
use awaken_credential_contract::CredentialRealizationReceipt;
use awaken_dispatch_contract::{ClaimRequest, RunDispatch};
use awaken_worker_contract::RunClaim;
use sqlx::Row;
use sqlx::postgres::PgPool;
use sqlx::types::Json;
use tokio::sync::{mpsc, oneshot};
use tracing::instrument::WithSubscriber as _;

use super::{
    CandidateAudience, ClaimWindow, Claimed, DispatchError, DispatchLease, DispatchOperation,
    DispatchPlacement, DispatchState, ExactClaimMode, LeaseLossReason, PlacementPolicy,
    RUNNABLE_SCAN_LEN, RUNNABLE_SCAN_LIMIT, WorkerAssignment, WorkerSnapshot,
    can_admit_claim_credentials, can_assign, can_claim_locally, claim_credential_operation,
    claim_with_frozen, classify_exact_claim_mode, compile_claim_credential_bindings,
    next_claim_epoch, policy_selects_requester, refuse_untrustworthy_expired_leases,
    runnable_runs_sql, store_error,
};
use crate::claim_request::{
    CLAIM_RECEIPT_TTL_MS, CLAIM_REQUEST_CLOCK_SKEW_MS, ClaimReceiptRequest,
};

pub(super) const MAX_CLAIM_BATCH: usize = 32;

pub(super) enum OwnedAudience {
    Local,
    Compatible(WorkerSnapshot),
    Placed {
        requester: WorkerSnapshot,
        workers: Vec<WorkerSnapshot>,
        policy: Arc<dyn PlacementPolicy>,
    },
}

pub(super) struct OwnedClaimReceiptRequest {
    pub(super) request: ClaimRequest,
    pub(super) expires_at_ms: i64,
}

impl OwnedClaimReceiptRequest {
    pub(super) fn as_borrowed(&self) -> ClaimReceiptRequest<'_> {
        ClaimReceiptRequest {
            request: &self.request,
            expires_at_ms: self.expires_at_ms,
        }
    }
}

pub(super) struct PendingClaim {
    pub(super) owner: String,
    pub(super) lease_ms: u64,
    pub(super) capabilities: awaken_credential_contract::CredentialRealizationCapabilities,
    pub(super) audience: OwnedAudience,
    pub(super) receipt: Option<OwnedClaimReceiptRequest>,
    pub(super) shard: Option<u8>,
    pub(super) deadline: tokio::time::Instant,
    pub(super) tracing_dispatch: tracing::Dispatch,
    pub(super) reply: oneshot::Sender<Result<Option<Claimed>, DispatchError>>,
}

#[derive(Clone)]
pub(super) struct ClaimSequencerContext {
    pub(super) pool: PgPool,
    pub(super) reported: Arc<crate::ReportedClaimGenerations>,
    pub(super) discovery: Arc<tokio::sync::Semaphore>,
}

/// Partition queued claim waiters into `(active, deferred)` so that `active`
/// contains at most `max_batch` waiters sharing the exact same
/// `(shard, replays_receipts)` scan coherence key as the leading waiter.
pub(super) fn partition_claim_batch<T>(
    queued: Vec<T>,
    max_batch: usize,
    key_of: impl Fn(&T) -> (Option<u8>, bool),
) -> (Vec<T>, Vec<T>) {
    let limit = max_batch.max(1);
    let mut active = Vec::with_capacity(queued.len().min(limit));
    let mut deferred = Vec::new();
    let mut target_key: Option<(Option<u8>, bool)> = None;

    for item in queued {
        let key = key_of(&item);
        match target_key {
            None => {
                target_key = Some(key);
                active.push(item);
            }
            Some(expected) if key == expected && active.len() < limit => {
                active.push(item);
            }
            Some(_) => {
                deferred.push(item);
            }
        }
    }
    (active, deferred)
}

#[cfg(any(test, kani))]
fn partition_claim_mask<const N: usize>(
    keys: &[(Option<u8>, bool); N],
    len: usize,
    max_batch: usize,
) -> ([bool; N], usize) {
    let limit = max_batch.max(1);
    let mut selected = [false; N];
    let mut active_count = 0usize;
    let mut has_target = false;
    let mut target = (None, false);

    let mut idx = 0usize;
    while idx < len {
        let key = keys[idx];
        if !has_target {
            has_target = true;
            target = key;
            selected[idx] = true;
            active_count = 1;
        } else if key == target && active_count < limit {
            selected[idx] = true;
            active_count += 1;
        }
        idx += 1;
    }
    (selected, active_count)
}

#[cfg(any(test, kani))]
fn match_claims_matrix<const W: usize, const C: usize>(
    waiter_count: usize,
    cand_count: usize,
    cand_keys: &[(u8, u8); C],
    eligible: &[[bool; C]; W],
) -> ([Option<usize>; W], usize) {
    let mut assigned_cand = [None; W];
    let mut matched_count = 0usize;
    if waiter_count == 0 || cand_count == 0 {
        return (assigned_cand, 0);
    }

    let mut used_cand = [false; C];
    let mut c = 0usize;
    while c < cand_count && matched_count < waiter_count {
        let (thread_id, run_id) = cand_keys[c];
        let mut collides = false;
        let mut prev_c = 0usize;
        while prev_c < c {
            if used_cand[prev_c]
                && (cand_keys[prev_c].0 == thread_id || cand_keys[prev_c].1 == run_id)
            {
                collides = true;
                break;
            }
            prev_c += 1;
        }
        if !collides {
            let start = c % waiter_count;
            let mut offset = 0usize;
            while offset < waiter_count {
                let w = (start + offset) % waiter_count;
                if assigned_cand[w].is_none() && eligible[w][c] {
                    assigned_cand[w] = Some(c);
                    used_cand[c] = true;
                    matched_count += 1;
                    break;
                }
                offset += 1;
            }
        }
        c += 1;
    }
    (assigned_cand, matched_count)
}

pub(super) fn spawn_claim_sequencer(
    ctx: ClaimSequencerContext,
) -> mpsc::UnboundedSender<PendingClaim> {
    let (tx, rx) = mpsc::unbounded_channel();
    tokio::spawn(run_claim_sequencer(rx, ctx));
    tx
}

async fn run_claim_sequencer(
    mut rx: mpsc::UnboundedReceiver<PendingClaim>,
    ctx: ClaimSequencerContext,
) {
    let mut backlog: Vec<PendingClaim> = Vec::new();
    loop {
        if backlog.is_empty() {
            match rx.recv().await {
                Some(first) => backlog.push(first),
                None => break,
            }
        }
        // Drain every concurrent caller already waiting without artificial sleep.
        while backlog.len() < MAX_CLAIM_BATCH * 2 {
            match rx.try_recv() {
                Ok(item) => backlog.push(item),
                Err(_) => break,
            }
        }
        // Drop callers whose receiving future was already cancelled before
        // touching PostgreSQL so we never mint a lease for a dead caller.
        backlog.retain(|item| !item.reply.is_closed());
        if backlog.is_empty() {
            continue;
        }
        let (active, deferred) = partition_claim_batch(backlog, MAX_CLAIM_BATCH, |item| {
            (item.shard, item.receipt.is_some())
        });
        backlog = deferred;

        if active.len() == 1 {
            if let Some(item) = active.into_iter().next() {
                let dispatch = item.tracing_dispatch.clone();
                let result = execute_single_claim(&ctx, &item)
                    .with_subscriber(dispatch)
                    .await;
                let _ = item.reply.send(result);
            }
        } else {
            execute_batch_claim(&ctx, active).await;
        }
    }
}

async fn execute_single_claim(
    ctx: &ClaimSequencerContext,
    item: &PendingClaim,
) -> Result<Option<Claimed>, DispatchError> {
    let store = super::PostgresDispatchStore::from_shared_handles(
        ctx.pool.clone(),
        Arc::clone(&ctx.reported),
        Arc::clone(&ctx.discovery),
    );
    let receipt = item
        .receipt
        .as_ref()
        .map(OwnedClaimReceiptRequest::as_borrowed);
    let window = ClaimWindow {
        lease_ms: item.lease_ms,
        deadline: item.deadline,
    };
    match &item.audience {
        OwnedAudience::Local => {
            store
                .claim_discovered_single(
                    &item.owner,
                    window,
                    &item.capabilities,
                    CandidateAudience::Local,
                    receipt,
                    item.shard,
                )
                .await
        }
        OwnedAudience::Compatible(worker) => {
            store
                .claim_discovered_single(
                    &item.owner,
                    window,
                    &item.capabilities,
                    CandidateAudience::Compatible(worker),
                    receipt,
                    item.shard,
                )
                .await
        }
        OwnedAudience::Placed {
            requester,
            workers,
            policy,
        } => {
            store
                .claim_placed_single(
                    requester,
                    workers.clone(),
                    Arc::clone(policy),
                    window,
                    receipt,
                    item.shard,
                )
                .await
        }
    }
}

struct DecodedCandidate {
    run_id: String,
    thread_id: String,
    request: RunDispatch,
    sandbox: Option<String>,
    worker_assignment: Option<WorkerAssignment>,
    status: String,
    cancel_requested: i64,
    lease_epoch: i64,
    thread_eligible: bool,
    local_eligible: bool,
}

fn decode_candidate_row(row: &sqlx::postgres::PgRow) -> Result<DecodedCandidate, DispatchError> {
    let Json(request): Json<RunDispatch> = row.try_get("request").map_err(store_error)?;
    let worker_assignment: Option<Json<WorkerAssignment>> =
        row.try_get("worker_assignment").map_err(store_error)?;
    Ok(DecodedCandidate {
        run_id: row.try_get("run_id").map_err(store_error)?,
        thread_id: row.try_get("thread_id").map_err(store_error)?,
        request,
        sandbox: row.try_get("sandbox").map_err(store_error)?,
        worker_assignment: worker_assignment.map(|Json(v)| v),
        status: row.try_get("status").map_err(store_error)?,
        cancel_requested: row.try_get("cancel_requested").map_err(store_error)?,
        lease_epoch: row.try_get("lease_epoch").map_err(store_error)?,
        thread_eligible: row.try_get("thread_eligible").map_err(store_error)?,
        local_eligible: row.try_get("local_eligible").map_err(store_error)?,
    })
}

fn candidate_admissible_for_waiter(
    cand: &DecodedCandidate,
    waiter: &PendingClaim,
    live_in_flight: &HashMap<String, u32>,
    now_ms: u64,
    reported: &crate::ReportedClaimGenerations,
) -> Result<bool, DispatchError> {
    if !cand.thread_eligible {
        return Ok(false);
    }
    if matches!(waiter.audience, OwnedAudience::Local) && !cand.local_eligible {
        return Ok(false);
    }
    let worker_manifest = match &waiter.audience {
        OwnedAudience::Local => None,
        OwnedAudience::Compatible(worker) => Some(&worker.manifest),
        OwnedAudience::Placed { requester, .. } => Some(&requester.manifest),
    };
    if cand
        .request
        .worker_codec_admission(worker_manifest)
        .is_err()
    {
        return Ok(false);
    }
    if !crate::sql_claim_generation_admits(reported, &cand.run_id, cand.lease_epoch) {
        return Ok(false);
    }
    let terminal_resolution = matches!(cand.status.as_str(), "reserved" | "reservation_running");
    let operation = claim_credential_operation(terminal_resolution, cand.cancel_requested != 0);
    let credentials_admitted = next_claim_epoch(cand.lease_epoch).is_ok_and(|epoch| {
        can_admit_claim_credentials(
            &cand.request,
            &waiter.capabilities,
            epoch,
            now_ms,
            operation,
        )
    });
    match &waiter.audience {
        OwnedAudience::Local => Ok(credentials_admitted),
        OwnedAudience::Compatible(worker) => Ok(terminal_resolution
            || (cand.cancel_requested != 0 && credentials_admitted)
            || (can_assign(
                worker,
                &cand.request.placement,
                cand.worker_assignment.as_ref(),
                cand.sandbox.is_some(),
                now_ms,
            )
            .is_ok()
                && credentials_admitted)),
        OwnedAudience::Placed {
            requester,
            workers,
            policy,
        } => {
            if terminal_resolution || (cand.cancel_requested != 0 && credentials_admitted) {
                return Ok(true);
            }
            if !credentials_admitted {
                return Ok(false);
            }
            let adjusted_workers: Vec<WorkerSnapshot> = workers
                .iter()
                .map(|w| {
                    let mut clone = w.clone();
                    let owner = w.identity.lease_owner();
                    clone.in_flight = live_in_flight.get(&owner).copied().unwrap_or(0);
                    clone
                })
                .collect();
            policy_selects_requester(
                &cand.request,
                policy.as_ref(),
                DispatchPlacement {
                    recovered: cand.status == "running",
                    previous: cand.worker_assignment.as_ref(),
                    sandbox_bound: cand.sandbox.is_some(),
                    requester: &requester.identity,
                    workers: &adjusted_workers,
                    now_ms,
                },
            )
        }
    }
}

#[derive(serde::Deserialize)]
struct PendingRowJson {
    message_id: String,
    run_id: String,
    thread_id: String,
    payload: awaken_dispatch_contract::PendingInputPayload,
    available_at: Option<i64>,
}

struct LockedBatchRow {
    status: String,
    lease_until: Option<i64>,
    request: RunDispatch,
    sandbox: Option<String>,
    worker_assignment: Option<WorkerAssignment>,
    cancel_requested: i64,
    lease_owner: Option<String>,
    lease_epoch: i64,
    retry_not_before: Option<i64>,
    active_attempt_owner: Option<String>,
    active_attempt_epoch: Option<i64>,
    thread_available: bool,
    no_running_peer: bool,
    has_due_delivery: bool,
    pending_rows: Vec<PendingRowJson>,
}

/// Private non-`Copy` typestate witness proving that every acquired row in this
/// batch was locked by both per-Thread `pg_try_advisory_xact_lock` (in strictly
/// ascending 64-bit lock-key order) AND row-level `FOR UPDATE SKIP LOCKED` (in
/// strictly ascending `run_id` order) BEFORE `clock_timestamp()` was sampled.
struct LockedThreadBatchAuthority {
    observed_ms: u64,
    rows: Vec<Option<LockedBatchRow>>,
}

impl LockedThreadBatchAuthority {
    fn observed_at_ms(&self) -> u64 {
        self.observed_ms
    }
}

async fn lock_dispatch_threads_and_clock_batch(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    run_ids: &[String],
) -> Result<LockedThreadBatchAuthority, DispatchError> {
    let rows = sqlx::query(
        "WITH inp AS ( \
             SELECT idx, run_id \
             FROM UNNEST($1::text[]) WITH ORDINALITY AS t(run_id, idx) \
         ), \
         resolved AS ( \
             SELECT inp.idx, inp.run_id, d.thread_id, \
                    hashtextextended( \
                        jsonb_build_array('runtime_dispatch'::regclass::oid, d.thread_id::text)::text, \
                        0 \
                    ) AS lock_key \
             FROM inp \
             JOIN runtime_dispatch d ON d.run_id = inp.run_id \
         ), \
         locked AS MATERIALIZED ( \
             SELECT lock_key, pg_try_advisory_xact_lock(lock_key) AS acquired \
             FROM (SELECT DISTINCT lock_key FROM resolved ORDER BY lock_key) ordered_locks \
         ), \
         row_locked AS MATERIALIZED ( \
             SELECT d.run_id \
             FROM runtime_dispatch d \
             JOIN resolved res ON res.run_id = d.run_id \
             JOIN locked l ON l.lock_key = res.lock_key AND l.acquired \
             ORDER BY d.run_id \
             FOR UPDATE OF d SKIP LOCKED \
         ), \
         clock AS MATERIALIZED ( \
             SELECT FLOOR(EXTRACT(EPOCH FROM clock_timestamp()) * 1000)::bigint AS now_ms \
             FROM (SELECT COUNT(*) FROM row_locked) _barrier \
         ) \
         SELECT \
             (rl.run_id IS NOT NULL) AS acquired, \
             clock.now_ms, \
             d.status, \
             d.lease_until, \
             d.request, \
             d.sandbox, \
             d.worker_assignment, \
             d.cancel_requested, \
             d.lease_owner, \
             d.lease_epoch, \
             d.retry_not_before, \
             d.active_attempt_owner, \
             d.active_attempt_epoch, \
             CASE WHEN rl.run_id IS NOT NULL THEN ( \
                 (d.cancel_requested = 1 AND NOT EXISTS ( \
                     SELECT 1 FROM runtime_dispatch r \
                     WHERE r.thread_id = d.thread_id AND r.run_id <> d.run_id \
                       AND r.status IN ('running', 'reservation_running') \
                 )) OR (d.cancel_requested = 0 AND NOT EXISTS ( \
                     SELECT 1 FROM runtime_dispatch r \
                     WHERE r.thread_id = d.thread_id AND r.run_id <> d.run_id \
                       AND r.status IN ('running', 'reservation_running', 'awaiting') \
                 )) \
             ) ELSE FALSE END AS thread_available, \
             CASE WHEN rl.run_id IS NOT NULL THEN NOT EXISTS ( \
                 SELECT 1 FROM runtime_dispatch r \
                 WHERE r.thread_id = d.thread_id AND r.run_id <> d.run_id \
                   AND r.status IN ('running', 'reservation_running') \
             ) ELSE FALSE END AS no_running_peer, \
             CASE WHEN rl.run_id IS NOT NULL THEN EXISTS ( \
                 SELECT 1 FROM runtime_pending pe \
                 WHERE pe.run_id = d.run_id \
                   AND pe.payload ->> 'kind' = 'delivery' \
                   AND (pe.available_at IS NULL OR pe.available_at <= clock.now_ms) \
             ) ELSE FALSE END AS has_due_delivery, \
             CASE WHEN rl.run_id IS NOT NULL THEN COALESCE(( \
                 SELECT jsonb_agg( \
                     jsonb_build_object( \
                         'message_id', pe.message_id, \
                         'run_id', pe.run_id, \
                         'thread_id', pe.thread_id, \
                         'payload', pe.payload, \
                         'available_at', pe.available_at \
                     ) ORDER BY pe.created_at \
                 ) \
                 FROM runtime_pending pe \
                 WHERE pe.run_id = d.run_id \
                   AND (pe.available_at IS NULL OR pe.available_at <= clock.now_ms) \
             ), '[]'::jsonb) ELSE '[]'::jsonb END AS pending_rows \
         FROM inp \
         CROSS JOIN clock \
         LEFT JOIN row_locked rl ON rl.run_id = inp.run_id \
         LEFT JOIN runtime_dispatch d ON rl.run_id IS NOT NULL AND d.run_id = inp.run_id \
         ORDER BY inp.idx",
    )
    .bind(run_ids)
    .fetch_all(&mut **tx)
    .await
    .map_err(store_error)?;

    let raw_now_ms = rows
        .first()
        .map(|row| row.try_get::<i64, _>("now_ms").map_err(store_error))
        .transpose()?
        .unwrap_or(0);
    let observed_ms = crate::clock::millis_from_db(raw_now_ms)
        .map_err(|error| DispatchError::Rejected(error.to_string()))?;

    let mut locked_rows = Vec::with_capacity(rows.len());
    for row in rows {
        let acquired: bool = row.try_get("acquired").map_err(store_error)?;
        if !acquired {
            locked_rows.push(None);
            continue;
        }
        let Some(status): Option<String> = row.try_get("status").map_err(store_error)? else {
            locked_rows.push(None);
            continue;
        };
        let Json(request): Json<RunDispatch> = row.try_get("request").map_err(store_error)?;
        let worker_assignment: Option<Json<WorkerAssignment>> =
            row.try_get("worker_assignment").map_err(store_error)?;
        let Json(pending_rows): Json<Vec<PendingRowJson>> =
            row.try_get("pending_rows").map_err(store_error)?;
        locked_rows.push(Some(LockedBatchRow {
            status,
            lease_until: row.try_get("lease_until").map_err(store_error)?,
            request,
            sandbox: row.try_get("sandbox").map_err(store_error)?,
            worker_assignment: worker_assignment.map(|Json(v)| v),
            cancel_requested: row.try_get("cancel_requested").map_err(store_error)?,
            lease_owner: row.try_get("lease_owner").map_err(store_error)?,
            lease_epoch: row.try_get("lease_epoch").map_err(store_error)?,
            retry_not_before: row.try_get("retry_not_before").map_err(store_error)?,
            active_attempt_owner: row.try_get("active_attempt_owner").map_err(store_error)?,
            active_attempt_epoch: row.try_get("active_attempt_epoch").map_err(store_error)?,
            thread_available: row.try_get("thread_available").map_err(store_error)?,
            no_running_peer: row.try_get("no_running_peer").map_err(store_error)?,
            has_due_delivery: row.try_get("has_due_delivery").map_err(store_error)?,
            pending_rows,
        }));
    }

    Ok(LockedThreadBatchAuthority {
        observed_ms,
        rows: locked_rows,
    })
}

fn locked_row_is_eligible(row: &LockedBatchRow, mode: ExactClaimMode, now_ms: u64) -> bool {
    let now_db = crate::clock::db_millis(now_ms);
    if row.retry_not_before.is_some_and(|t| t > now_db) {
        return false;
    }
    match mode {
        ExactClaimMode::Runnable => {
            (row.status == "running" && row.lease_until.is_some_and(|t| t <= now_db))
                || (row.status == "awaiting"
                    && (row.cancel_requested == 1 || row.has_due_delivery)
                    && row.thread_available)
                || (row.status == "pending" && row.thread_available)
        }
        ExactClaimMode::ReservationRecovery => {
            matches!(row.status.as_str(), "reserved" | "reservation_running")
                && row.lease_until.is_some_and(|t| t <= now_db)
                && row.no_running_peer
        }
        ExactClaimMode::TerminalRecovery => {
            row.active_attempt_owner.is_none()
                && row.active_attempt_epoch.is_none()
                && ((row.status == "running" && row.lease_until.is_some_and(|t| t <= now_db))
                    || (matches!(row.status.as_str(), "pending" | "awaiting")
                        && row.lease_owner.is_none()
                        && row.lease_until.is_none()
                        && row.no_running_peer))
        }
        ExactClaimMode::RetryExhausted { .. } => false,
    }
}

#[derive(serde::Serialize)]
struct BatchDispatchUpdateRow<'a> {
    run_id: &'a str,
    status: &'a str,
    lease_owner: &'a str,
    lease_until: i64,
    attempt_inc: i64,
    lease_epoch: i64,
    worker_assignment: Option<&'a WorkerAssignment>,
    credential_bindings: &'a [awaken_credential_contract::AttemptCredentialBinding],
    credential_receipts: Vec<CredentialRealizationReceipt>,
}

#[derive(serde::Serialize)]
struct BatchOperationInsertRow<'a> {
    run_id: &'a str,
    operation: crate::dispatch::StoredDispatchOperation,
}

#[derive(serde::Serialize)]
struct BatchReceiptInsertRow<'a> {
    lease_owner: &'a str,
    request_id: &'a str,
    requested_run: Option<&'a str>,
    run_id: &'a str,
    lease_epoch: i64,
    claimed: &'a Claimed,
    expires_at_ms: i64,
}

enum BatchTxOutcome {
    Committed {
        /// Indexed by matched pair position: `Some(Claimed)` if won, `None` if
        /// the row was skipped/ineligible after acquiring locks.
        winners: Vec<Option<Claimed>>,
    },
    /// A concurrent duplicate `request_id` collided on `ON CONFLICT DO NOTHING`;
    /// transaction was rolled back cleanly so callers fall back to exact replay.
    ReceiptConflictFallback,
}

async fn claim_exact_batch_transaction(
    pool: &PgPool,
    waiters: &[PendingClaim],
    matches: &[(usize, String)],
) -> Result<BatchTxOutcome, DispatchError> {
    let run_ids: Vec<String> = matches.iter().map(|(_, run_id)| run_id.clone()).collect();
    let mut tx = pool.begin().await.map_err(store_error)?;
    let authority = lock_dispatch_threads_and_clock_batch(&mut tx, &run_ids).await?;
    let now_ms = authority.observed_at_ms();

    struct WinnerPlan {
        match_idx: usize,
        waiter_idx: usize,
        claimed_status: &'static str,
        expires: u64,
        attempt_inc: i64,
        claim_epoch_db: i64,
        claimed: Claimed,
        operations: Vec<crate::dispatch::StoredDispatchOperation>,
    }

    let mut winners_out: Vec<Option<Claimed>> = (0..matches.len()).map(|_| None).collect();
    let mut plans: Vec<WinnerPlan> = Vec::with_capacity(matches.len());

    for (match_idx, ((waiter_idx, run_id_str), locked_row)) in
        matches.iter().zip(authority.rows).enumerate()
    {
        let Some(row) = locked_row else {
            continue;
        };
        let waiter = &waiters[*waiter_idx];
        let state = DispatchState::from_db(&row.status).ok_or_else(|| {
            DispatchError::Rejected(format!("unknown persisted dispatch state `{}`", row.status))
        })?;
        let deadline = row
            .lease_until
            .map(crate::clock::millis_from_db)
            .transpose()
            .map_err(|error| DispatchError::Rejected(error.to_string()))?;
        let mode = classify_exact_claim_mode(state, deadline, now_ms);
        if !locked_row_is_eligible(&row, mode, now_ms) {
            continue;
        }
        let worker_snapshot = match &waiter.audience {
            OwnedAudience::Local => None,
            OwnedAudience::Compatible(worker) => Some(worker),
            OwnedAudience::Placed { requester, .. } => Some(requester),
        };
        let terminal_resolution = mode.bypasses_execution_admission();
        if row
            .request
            .worker_codec_admission(worker_snapshot.map(|w| &w.manifest))
            .is_err()
        {
            continue;
        }
        if !terminal_resolution
            && row.cancel_requested == 0
            && match worker_snapshot {
                Some(worker) => can_assign(
                    worker,
                    &row.request.placement,
                    row.worker_assignment.as_ref(),
                    row.sandbox.is_some(),
                    now_ms,
                )
                .is_err(),
                None => !can_claim_locally(&row.request.placement),
            }
        {
            continue;
        }
        let current_transition = crate::persisted_dispatch_transition(
            &row.status,
            row.lease_epoch,
            row.cancel_requested != 0,
        )?;
        let Some((claimed_transition, request)) =
            claim_with_frozen(current_transition, row.request, mode)
                .map_err(crate::transition_error)?
        else {
            continue;
        };
        let claim_epoch = claimed_transition.lease_epoch;
        let credential_operation =
            claim_credential_operation(terminal_resolution, row.cancel_requested != 0);
        let Ok(credential_bindings) = compile_claim_credential_bindings(
            &request,
            &waiter.capabilities,
            claim_epoch,
            now_ms,
            credential_operation,
        ) else {
            continue;
        };
        let expires = crate::clock::deadline_millis(now_ms, waiter.lease_ms);
        let claimed_status = crate::dispatch_state_db(claimed_transition.state);
        let claim_epoch_db = crate::minted_claim_epoch_column(claim_epoch)?;
        let assignment = (!terminal_resolution)
            .then(|| worker_snapshot.map(WorkerAssignment::from))
            .flatten();
        let run_id = RunId(run_id_str.clone());
        let claim = RunClaim {
            run_id: run_id.clone(),
            owner: waiter.owner.clone(),
            epoch: claim_epoch,
        };
        let mut operations = Vec::with_capacity(2);
        let attempt_inc = if matches!(row.status.as_str(), "running" | "reservation_running") {
            let previous_owner = row.lease_owner.ok_or_else(|| {
                DispatchError::Rejected(
                    "expired running dispatch has no persisted lease owner".to_owned(),
                )
            })?;
            let previous = RunClaim {
                run_id: run_id.clone(),
                owner: previous_owner,
                epoch: crate::stored_claim_epoch(row.lease_epoch)?,
            };
            operations.push(crate::dispatch::StoredDispatchOperation::from(
                &DispatchOperation::LeaseLost {
                    claim: previous.clone(),
                    reason: LeaseLossReason::Expired,
                },
            ));
            operations.push(crate::dispatch::StoredDispatchOperation::from(
                &DispatchOperation::Reclaimed {
                    previous,
                    claim: claim.clone(),
                },
            ));
            i64::from(row.status == "running")
        } else {
            operations.push(crate::dispatch::StoredDispatchOperation::from(
                &DispatchOperation::Claimed {
                    claim: claim.clone(),
                },
            ));
            0
        };

        let mut pending = Vec::with_capacity(row.pending_rows.len());
        for p_row in row.pending_rows {
            let input = crate::dispatch::PendingInput {
                message_id: p_row.message_id,
                run_id: RunId(p_row.run_id),
                thread_id: ThreadId(p_row.thread_id),
                payload: p_row.payload,
                available_at_ms: p_row
                    .available_at
                    .map(crate::clock::millis_from_db)
                    .transpose()
                    .map_err(|error| DispatchError::Rejected(error.to_string()))?,
            };
            input.validate()?;
            pending.push(input);
        }

        let claimed = Claimed {
            session_work_authority: None,
            request,
            lease: DispatchLease::from_persisted(claim.run_id, claim.owner, expires, claim.epoch)?,
            credential_bindings,
            credential_deliveries: Vec::new(),
            cancellation_requested: row.cancel_requested != 0,
            pending,
            recovered: row.status == "running",
            session_activity_admission_required: mode == ExactClaimMode::ReservationRecovery,
            sandbox: row.sandbox,
            assignment,
            initial_recovery_snapshot: None,
            initial_session_directive: None,
        };
        plans.push(WinnerPlan {
            match_idx,
            waiter_idx: *waiter_idx,
            claimed_status,
            expires,
            attempt_inc,
            claim_epoch_db,
            claimed,
            operations,
        });
    }

    if plans.is_empty() {
        tx.rollback().await.map_err(store_error)?;
        return Ok(BatchTxOutcome::Committed {
            winners: winners_out,
        });
    }

    let mut update_rows = Vec::with_capacity(plans.len());
    let mut op_rows = Vec::with_capacity(plans.len());
    let mut receipt_rows = Vec::new();

    for plan in &plans {
        let waiter = &waiters[plan.waiter_idx];
        let run_id_str = plan.claimed.lease.run_id().0.as_str();
        update_rows.push(BatchDispatchUpdateRow {
            run_id: run_id_str,
            status: plan.claimed_status,
            lease_owner: &waiter.owner,
            lease_until: crate::clock::db_millis(plan.expires),
            attempt_inc: plan.attempt_inc,
            lease_epoch: plan.claim_epoch_db,
            worker_assignment: plan.claimed.assignment.as_ref(),
            credential_bindings: &plan.claimed.credential_bindings,
            credential_receipts: Vec::new(),
        });
        for op in &plan.operations {
            op_rows.push(BatchOperationInsertRow {
                run_id: run_id_str,
                operation: op.clone(),
            });
        }
        if let Some(receipt) = waiter.receipt.as_ref() {
            receipt_rows.push(BatchReceiptInsertRow {
                lease_owner: &waiter.owner,
                request_id: &receipt.request.request_id,
                requested_run: receipt.request.run_id.as_ref().map(|id| id.0.as_str()),
                run_id: run_id_str,
                lease_epoch: plan.claim_epoch_db,
                claimed: &plan.claimed,
                expires_at_ms: receipt.expires_at_ms,
            });
        }
    }

    let expected_receipts = i64::try_from(receipt_rows.len())
        .map_err(|_| DispatchError::Rejected("batch receipt count exceeds i64".to_owned()))?;
    let max_skew_window = CLAIM_RECEIPT_TTL_MS + CLAIM_REQUEST_CLOCK_SKEW_MS;

    let inserted_receipts: i64 = sqlx::query_scalar(
        "WITH upd AS ( \
             UPDATE runtime_dispatch d \
             SET status = inp.status, \
                 lease_owner = inp.lease_owner, \
                 lease_until = inp.lease_until, \
                 attempt_count = d.attempt_count + inp.attempt_inc, \
                 lease_epoch = inp.lease_epoch, \
                 worker_assignment = inp.worker_assignment, \
                 credential_bindings = inp.credential_bindings, \
                 credential_receipts = inp.credential_receipts, \
                 retry_not_before = NULL \
             FROM ( \
                 SELECT \
                     entry.value->>'run_id' AS run_id, \
                     entry.value->>'status' AS status, \
                     entry.value->>'lease_owner' AS lease_owner, \
                     (entry.value->>'lease_until')::bigint AS lease_until, \
                     (entry.value->>'attempt_inc')::bigint AS attempt_inc, \
                     (entry.value->>'lease_epoch')::bigint AS lease_epoch, \
                     CASE WHEN entry.value->'worker_assignment' = 'null'::jsonb \
                          THEN NULL ELSE entry.value->'worker_assignment' END AS worker_assignment, \
                     entry.value->'credential_bindings' AS credential_bindings, \
                     entry.value->'credential_receipts' AS credential_receipts \
                 FROM jsonb_array_elements($1::jsonb) WITH ORDINALITY AS entry(value, ordinal) \
             ) inp \
             WHERE d.run_id = inp.run_id \
         ), \
         ops AS ( \
             INSERT INTO runtime_dispatch_operation (run_id, operation, recorded_at_ms) \
             SELECT \
                 entry.value->>'run_id', \
                 entry.value->'operation', \
                 FLOOR(EXTRACT(EPOCH FROM clock_timestamp()) * 1000)::bigint \
             FROM jsonb_array_elements($2::jsonb) WITH ORDINALITY AS entry(value, ordinal) \
             ORDER BY entry.ordinal \
         ), \
         rc AS ( \
             INSERT INTO runtime_dispatch_claim_request \
                 (lease_owner, request_id, requested_run, run_id, lease_epoch, claimed, expires_at_ms) \
             SELECT \
                 r.lease_owner, r.request_id, r.requested_run, r.run_id, \
                 r.lease_epoch, r.claimed, r.expires_at_ms \
             FROM ( \
                 SELECT \
                     entry.value->>'lease_owner' AS lease_owner, \
                     entry.value->>'request_id' AS request_id, \
                     entry.value->>'requested_run' AS requested_run, \
                     entry.value->>'run_id' AS run_id, \
                     (entry.value->>'lease_epoch')::bigint AS lease_epoch, \
                     entry.value->'claimed' AS claimed, \
                     (entry.value->>'expires_at_ms')::bigint AS expires_at_ms \
                 FROM jsonb_array_elements($3::jsonb) WITH ORDINALITY AS entry(value, ordinal) \
             ) r \
             JOIN runtime_dispatch d ON d.run_id = r.run_id \
             CROSS JOIN runtime_dispatch_claim_retention retention \
             CROSS JOIN (SELECT FLOOR(EXTRACT(EPOCH FROM clock_timestamp()) * 1000)::bigint AS now_ms) clock \
             WHERE NOT d.claim_receipts_retired \
               AND r.expires_at_ms > GREATEST(clock.now_ms, retention.expired_through_ms) \
               AND r.expires_at_ms <= clock.now_ms + $4 \
             ON CONFLICT (lease_owner, request_id) DO NOTHING \
             RETURNING 1 \
         ) \
         SELECT (SELECT COUNT(*) FROM rc)::bigint",
    )
    .bind(Json(&update_rows))
    .bind(Json(&op_rows))
    .bind(Json(&receipt_rows))
    .bind(max_skew_window)
    .fetch_one(&mut *tx)
    .await
    .map_err(store_error)?;

    drop(update_rows);
    drop(op_rows);
    drop(receipt_rows);

    if inserted_receipts != expected_receipts {
        tx.rollback().await.map_err(store_error)?;
        return Ok(BatchTxOutcome::ReceiptConflictFallback);
    }
    // Never commit a non-receipt lease whose caller already cancelled mid-TX
    // (receipt-bearing claims remain durably replayable on client retry).
    if plans
        .iter()
        .any(|p| waiters[p.waiter_idx].receipt.is_none() && waiters[p.waiter_idx].reply.is_closed())
    {
        tx.rollback().await.map_err(store_error)?;
        return Ok(BatchTxOutcome::ReceiptConflictFallback);
    }

    tx.commit().await.map_err(store_error)?;
    for plan in plans {
        winners_out[plan.match_idx] = Some(plan.claimed);
    }
    Ok(BatchTxOutcome::Committed {
        winners: winners_out,
    })
}

async fn execute_batch_claim(ctx: &ClaimSequencerContext, mut active: Vec<PendingClaim>) {
    let shard = active[0].shard;
    let replays_receipts = active[0].receipt.is_some();
    let all_local = active
        .iter()
        .all(|item| matches!(item.audience, OwnedAudience::Local));

    // Collect union of worker owners for any Placed waiters to fetch live
    // in-flight counts in one query alongside clock + untrustworthy check.
    let mut placed_owners: Vec<String> = Vec::new();
    let mut seen_owners = HashSet::new();
    for item in &active {
        if let OwnedAudience::Placed {
            requester, workers, ..
        } = &item.audience
        {
            let req_owner = requester.identity.lease_owner();
            if seen_owners.insert(req_owner.clone()) {
                placed_owners.push(req_owner);
            }
            for w in workers {
                let owner = w.identity.lease_owner();
                if seen_owners.insert(owner.clone()) {
                    placed_owners.push(owner);
                }
            }
        }
    }

    let scan_phase = async {
        let _permit = ctx
            .discovery
            .acquire()
            .await
            .map_err(DispatchError::unavailable)?;
        let (raw_now_ms, has_untrustworthy, in_flight_json): (i64, bool, Json<Vec<(String, i64)>>) =
            sqlx::query_as(
                "WITH clock AS MATERIALIZED ( \
                     SELECT FLOOR(EXTRACT(EPOCH FROM clock_timestamp()) * 1000)::bigint AS now_ms \
                 ) \
                 SELECT clock.now_ms, \
                        EXISTS ( \
                            SELECT 1 FROM runtime_dispatch \
                            WHERE status = 'running' AND lease_epoch = $1 \
                              AND lease_until IS NOT NULL AND lease_until <= clock.now_ms \
                              AND (active_attempt_epoch IS NULL OR cancel_requested <> 0) \
                        ), \
                        COALESCE(( \
                            SELECT jsonb_agg(jsonb_build_array(lease_owner, cnt)) \
                            FROM ( \
                                SELECT lease_owner, COUNT(*) AS cnt \
                                FROM runtime_dispatch \
                                WHERE lease_owner = ANY($2::text[]) \
                                  AND status = 'running' \
                                  AND lease_until > clock.now_ms \
                                GROUP BY lease_owner \
                            ) counts \
                        ), '[]'::jsonb) \
                 FROM clock",
            )
            .bind(i64::MAX)
            .bind(&placed_owners)
            .fetch_one(&ctx.pool)
            .await
            .map_err(store_error)?;

        let now_ms = if has_untrustworthy {
            let dispatch = active[0].tracing_dispatch.clone();
            refuse_untrustworthy_expired_leases(&ctx.pool)
                .with_subscriber(dispatch)
                .await?;
            crate::postgres_helpers::postgres_now_ms(&ctx.pool).await?
        } else {
            crate::clock::millis_from_db(raw_now_ms)
                .map_err(|error| DispatchError::Rejected(error.to_string()))?
        };

        let mut live_in_flight: HashMap<String, u32> =
            HashMap::with_capacity(in_flight_json.0.len());
        for (owner, cnt) in in_flight_json.0 {
            live_in_flight.insert(owner, u32::try_from(cnt).unwrap_or(u32::MAX));
        }

        let runs = sqlx::query(runnable_runs_sql(all_local, shard.is_some()))
            .bind(crate::clock::db_millis(now_ms))
            .bind(RUNNABLE_SCAN_LIMIT)
            .bind(None::<i32>)
            .bind(None::<i32>)
            .bind(None::<i64>)
            .bind(None::<sqlx::types::time::OffsetDateTime>)
            .bind(None::<&str>)
            .bind(None::<Json<&Vec<String>>>)
            .bind(replays_receipts)
            .bind(shard.map(i16::from))
            .fetch_all(&ctx.pool)
            .await
            .map_err(store_error)?;

        Ok::<_, DispatchError>((now_ms, live_in_flight, runs))
    };

    let (now_ms, mut live_in_flight, raw_rows) =
        match tokio::time::timeout(std::time::Duration::from_secs(30), scan_phase).await {
            Ok(Ok(data)) => data,
            Ok(Err(error)) => {
                let msg = error.to_string();
                for item in active {
                    let _ = item
                        .reply
                        .send(Err(DispatchError::Unavailable(msg.clone())));
                }
                return;
            }
            Err(_) => {
                for item in active {
                    let _ = item.reply.send(Err(DispatchError::Unavailable(
                        "candidate discovery deadline exceeded".into(),
                    )));
                }
                return;
            }
        };

    if raw_rows.is_empty() {
        for item in active {
            let _ = item.reply.send(Ok(None));
        }
        return;
    }

    let more = raw_rows.len() == RUNNABLE_SCAN_LEN;
    let mut candidates = Vec::with_capacity(raw_rows.len());
    for row in &raw_rows {
        match decode_candidate_row(row) {
            Ok(decoded) => candidates.push(decoded),
            Err(error) => {
                // Corrupt row decode falls back per-waiter to preserve exact errors.
                let _ = error;
                fallback_all_single(ctx, active).await;
                return;
            }
        }
    }

    // Fair round-robin matching with strict distinct-thread & distinct-run
    // enforcement and dynamic live in-flight balancing.
    let waiter_count = active.len();
    let mut waiter_matched = vec![false; waiter_count];
    let mut seen_threads: HashSet<&str> = HashSet::with_capacity(waiter_count);
    let mut seen_runs: HashSet<&str> = HashSet::with_capacity(waiter_count);
    let mut matched_pairs: Vec<(usize, String)> = Vec::with_capacity(waiter_count);

    for (cand_idx, cand) in candidates.iter().enumerate() {
        if matched_pairs.len() >= waiter_count {
            break;
        }
        if seen_threads.contains(cand.thread_id.as_str())
            || seen_runs.contains(cand.run_id.as_str())
        {
            continue;
        }
        let start = cand_idx % waiter_count;
        for offset in 0..waiter_count {
            let w_idx = (start + offset) % waiter_count;
            if waiter_matched[w_idx] {
                continue;
            }
            match tracing::dispatcher::with_default(&active[w_idx].tracing_dispatch, || {
                candidate_admissible_for_waiter(
                    cand,
                    &active[w_idx],
                    &live_in_flight,
                    now_ms,
                    &ctx.reported,
                )
            }) {
                Ok(true) => {
                    waiter_matched[w_idx] = true;
                    seen_threads.insert(cand.thread_id.as_str());
                    seen_runs.insert(cand.run_id.as_str());
                    let entry = live_in_flight
                        .entry(active[w_idx].owner.clone())
                        .or_insert(0);
                    *entry = entry.saturating_add(1);
                    matched_pairs.push((w_idx, cand.run_id.clone()));
                    break;
                }
                Ok(false) => {}
                Err(_) => {
                    fallback_all_single(ctx, active).await;
                    return;
                }
            }
        }
    }

    if matched_pairs.is_empty() {
        if more {
            fallback_all_single(ctx, active).await;
        } else {
            for item in active {
                let _ = item.reply.send(Ok(None));
            }
        }
        return;
    }

    let tx_outcome = match claim_exact_batch_transaction(&ctx.pool, &active, &matched_pairs).await {
        Ok(outcome) => outcome,
        Err(_) => {
            fallback_all_single(ctx, active).await;
            return;
        }
    };

    let winners = match tx_outcome {
        BatchTxOutcome::ReceiptConflictFallback => {
            fallback_all_single(ctx, active).await;
            return;
        }
        BatchTxOutcome::Committed { winners } => winners,
    };

    let mut per_waiter_winner: Vec<Option<Claimed>> = (0..waiter_count).map(|_| None).collect();
    let mut any_race_loss = false;
    for ((w_idx, _), outcome) in matched_pairs.iter().zip(winners) {
        match outcome {
            Some(claimed) => per_waiter_winner[*w_idx] = Some(claimed),
            None => any_race_loss = true,
        }
    }

    let mut fallback_waiters = Vec::new();
    for (item, maybe_claimed) in active.drain(..).zip(per_waiter_winner) {
        if let Some(claimed) = maybe_claimed {
            let _ = item.reply.send(Ok(Some(claimed)));
        } else if more || any_race_loss {
            fallback_waiters.push(item);
        } else {
            let _ = item.reply.send(Ok(None));
        }
    }

    if !fallback_waiters.is_empty() {
        fallback_all_single(ctx, fallback_waiters).await;
    }
}

async fn fallback_all_single(ctx: &ClaimSequencerContext, waiters: Vec<PendingClaim>) {
    for item in waiters {
        if item.reply.is_closed() {
            continue;
        }
        let dispatch = item.tracing_dispatch.clone();
        let result = execute_single_claim(ctx, &item)
            .with_subscriber(dispatch)
            .await;
        let _ = item.reply.send(result);
    }
}

#[cfg(kani)]
/// @obligation ingress.single_owner
#[kani::proof]
#[kani::unwind(8)]
fn partition_claim_batch_preserves_coherence_conservation_and_progress() {
    let len: usize = kani::any();
    kani::assume(len <= 6);
    let max_batch: usize = kani::any();
    kani::assume(max_batch >= 1 && max_batch <= 4);

    let keys: [(Option<u8>, bool); 6] = kani::any();
    let (selected, active_count) = partition_claim_mask(&keys, len, max_batch);

    let mut counted = 0usize;
    let mut i = 0usize;
    while i < len {
        if selected[i] {
            counted += 1;
        }
        i += 1;
    }
    assert_eq!(counted, active_count);

    if len > 0 {
        assert!(active_count >= 1);
        assert!(selected[0]);
    }
    assert!(active_count <= max_batch);

    let mut j = 0usize;
    while j < len {
        if selected[j] {
            assert_eq!(keys[j], keys[0]);
        }
        j += 1;
    }
}

#[cfg(kani)]
/// @obligation ingress.single_owner
#[kani::proof]
#[kani::unwind(8)]
fn match_claims_to_waiters_preserves_unique_threads_runs_and_eligibility() {
    let w_len: usize = kani::any();
    let c_len: usize = kani::any();
    kani::assume(w_len <= 4 && c_len <= 5);

    let cand_keys: [(u8, u8); 5] = kani::any();
    let eligible: [[bool; 5]; 4] = kani::any();

    let (assigned, matched_count) = match_claims_matrix(w_len, c_len, &cand_keys, &eligible);

    let mut counted = 0usize;
    let mut w = 0usize;
    while w < w_len {
        if let Some(c) = assigned[w] {
            assert!(c < c_len);
            assert!(eligible[w][c]);
            counted += 1;
            let mut w2 = w + 1;
            while w2 < w_len {
                if let Some(c2) = assigned[w2] {
                    assert_ne!(c, c2);
                    assert_ne!(cand_keys[c].0, cand_keys[c2].0);
                    assert_ne!(cand_keys[c].1, cand_keys[c2].1);
                }
                w2 += 1;
            }
        }
        w += 1;
    }
    assert_eq!(counted, matched_count);
    assert!(matched_count <= w_len);
    assert!(matched_count <= c_len);
}

#[cfg(test)]
mod tests {
    use super::{match_claims_matrix, partition_claim_batch, partition_claim_mask};

    #[test]
    fn partition_claim_batch_groups_matching_shard_and_receipt_mode() {
        let items = vec![
            (Some(3u8), true, "w1"),
            (Some(4u8), true, "w2"),
            (Some(3u8), false, "w3"),
            (Some(3u8), true, "w4"),
            (None, true, "w5"),
        ];
        let (active, deferred) = partition_claim_batch(items, 32, |&(s, r, _)| (s, r));
        assert_eq!(active, vec![(Some(3), true, "w1"), (Some(3), true, "w4")]);
        assert_eq!(
            deferred,
            vec![
                (Some(4), true, "w2"),
                (Some(3), false, "w3"),
                (None, true, "w5"),
            ]
        );
    }

    #[test]
    fn partition_claim_mask_matches_invariants() {
        let keys = [
            (Some(1u8), false),
            (Some(2u8), false),
            (Some(1u8), false),
            (Some(1u8), true),
        ];
        let (mask, count) = partition_claim_mask(&keys, 4, 2);
        assert_eq!(count, 2);
        assert_eq!(mask, [true, false, true, false]);
    }

    #[test]
    fn match_claims_matrix_enforces_unique_thread_and_round_robin_fairness() {
        // Two runs on thread 1 (c=0, c=1) + one run on thread 2 (c=2).
        let cand_keys = [(1u8, 10u8), (1u8, 11u8), (2u8, 12u8), (3u8, 13u8)];
        let eligible = [[true; 4]; 3];
        let (assigned, count) = match_claims_matrix(3, 3, &cand_keys, &eligible);
        assert_eq!(count, 2, "second run on thread 1 must be skipped");
        assert_eq!(assigned[0], Some(0));
        // c=2 starts rotation at 2 % 3 = 2 -> waiter 2 gets c=2.
        assert_eq!(assigned[2], Some(2));
        assert_eq!(assigned[1], None);
    }
}
