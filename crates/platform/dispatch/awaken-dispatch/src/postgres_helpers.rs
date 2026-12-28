// @formal surface obligation=ingress.pending_input_exactly_once
// @formal surface obligation=run_ingress.relinquish_requires_exact_current_claim_and_preserves_retry_budget
// @formal reason: PostgreSQL transactional pending-input idempotency and retry-exhaustion candidate
// @formal reason: selection.
//! Focused PostgreSQL transaction helpers shared by dispatch command paths.

use awaken_agent_contract::agent::run::Id as RunId;
use awaken_agent_contract::agent::thread::Id as ThreadId;
use sqlx::types::Json;
use sqlx::{Executor, PgPool, Postgres, Row};

use crate::{DispatchError, PendingInput, RunClaim, WorkerIdentity};

pub(super) async fn postgres_now_ms<'e, E>(executor: E) -> Result<u64, DispatchError>
where
    E: Executor<'e, Database = Postgres>,
{
    let now: i64 =
        sqlx::query_scalar("SELECT FLOOR(EXTRACT(EPOCH FROM clock_timestamp()) * 1000)::bigint")
            .fetch_one(executor)
            .await
            .map_err(store_error)?;
    crate::clock::millis_from_db(now).map_err(|error| DispatchError::Rejected(error.to_string()))
}

pub(super) async fn current_worker_claim(
    pool: &PgPool,
    _prefix: &str,
    identity: &WorkerIdentity,
    run_id: &RunId,
    _now_ms: u64,
) -> Result<Option<RunClaim>, DispatchError> {
    let owner = identity.lease_owner();
    let epoch = sqlx::query_scalar::<_, i64>(
        "SELECT lease_epoch FROM runtime_dispatch WHERE run_id = $1 AND status = 'running' \
         AND lease_owner = $2 AND lease_until IS NOT NULL \
         AND lease_until > FLOOR(EXTRACT(EPOCH FROM clock_timestamp()) * 1000)::bigint \
         AND cancel_requested = 0",
    )
    .bind(&run_id.0)
    .bind(&owner)
    .fetch_optional(pool)
    .await
    .map_err(store_error)?;
    epoch
        .map(|epoch| {
            Ok(RunClaim {
                run_id: run_id.clone(),
                owner,
                epoch: crate::stored_claim_epoch(epoch)?,
            })
        })
        .transpose()
}

pub(super) async fn retry_exhausted_candidate(
    tx: &mut sqlx::Transaction<'_, Postgres>,
    _prefix: &str,
    now_ms: u64,
    max_attempts: i64,
) -> Result<Option<String>, DispatchError> {
    sqlx::query_scalar::<_, String>(
        "SELECT run_id FROM runtime_dispatch \
         WHERE status = 'running' AND lease_until IS NOT NULL \
         AND lease_until <= $1 AND attempt_count >= $2 \
         AND active_attempt_epoch IS NULL \
         ORDER BY created_at LIMIT 1",
    )
    .bind(crate::clock::db_millis(now_ms))
    .bind(max_attempts)
    .fetch_optional(&mut **tx)
    .await
    .map_err(store_error)
}

/// The one PostgreSQL pending insert path, reused by direct delivery, Inbox
/// append, and outbox relay so retry/conflict semantics stay transactional.
pub(super) async fn append_pending_transaction(
    tx: &mut sqlx::Transaction<'_, Postgres>,
    prefix: &str,
    input: &PendingInput,
) -> Result<bool, DispatchError> {
    input.validate()?;
    if !input.is_delivery() {
        crate::postgres_identity::lock_run_identity(tx, &input.run_id.0).await?;
        // Done settlement owns this same dispatch row lock. Lock before reading
        // identity so late relay either precedes its cleanup or sees completion.
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT run_id FROM {prefix}_dispatch WHERE run_id = $1 FOR UPDATE"
        )))
        .bind(&input.run_id.0)
        .fetch_optional(&mut **tx)
        .await
        .map_err(store_error)?;
        let row =
            crate::postgres_identity::load_run_identity_evidence(tx, prefix, &input.run_id).await?;
        let source = crate::postgres_identity::decode_admission_observation(&input.run_id, &row)?;
        if crate::operator_input::operator_append(input, &source)?
            == crate::operator_input::OperatorAppend::Completed
        {
            return Ok(false);
        }
    }
    // Atomic upsert avoids the TOCTOU window where a concurrent ack/delete
    // removes the pending row between `ON CONFLICT DO NOTHING` and a second
    // `SELECT` during idempotency validation.
    let row = sqlx::query(sqlx::AssertSqlSafe(format!(
        "INSERT INTO {prefix}_pending \
         (message_id, run_id, thread_id, payload, available_at) \
         VALUES ($1, $2, $3, $4, $5) \
         ON CONFLICT (message_id) DO UPDATE SET message_id = {prefix}_pending.message_id \
         RETURNING (xmax = 0) AS inserted, message_id, run_id, thread_id, payload, available_at"
    )))
    .bind(&input.message_id)
    .bind(&input.run_id.0)
    .bind(&input.thread_id.0)
    .bind(Json(&input.payload))
    .bind(input.available_at_ms.map(crate::clock::db_millis))
    .fetch_one(&mut **tx)
    .await
    .map_err(store_error)?;
    let inserted: bool = row.try_get("inserted").map_err(store_error)?;
    if inserted {
        return Ok(true);
    }
    let existing = decode_pending_row(&row)?;
    if existing == *input {
        Ok(false)
    } else {
        Err(idempotency_conflict(&input.message_id, "pending-input"))
    }
}

pub(super) async fn load_pending_input<'e, E>(
    executor: E,
    prefix: &str,
    message_id: &str,
) -> Result<Option<PendingInput>, DispatchError>
where
    E: Executor<'e, Database = Postgres>,
{
    let row = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT message_id, run_id, thread_id, payload, available_at \
         FROM {prefix}_pending WHERE message_id = $1"
    )))
    .bind(message_id)
    .fetch_optional(executor)
    .await
    .map_err(store_error)?;
    row.map(|row| decode_pending_row(&row)).transpose()
}

pub(super) fn decode_pending_row(
    row: &sqlx::postgres::PgRow,
) -> Result<PendingInput, DispatchError> {
    let Json(payload): Json<awaken_dispatch_contract::PendingInputPayload> =
        row.try_get("payload").map_err(store_error)?;
    let input = PendingInput {
        message_id: row.try_get("message_id").map_err(store_error)?,
        run_id: RunId(row.try_get("run_id").map_err(store_error)?),
        thread_id: ThreadId(row.try_get("thread_id").map_err(store_error)?),
        payload,
        available_at_ms: row
            .try_get::<Option<i64>, _>("available_at")
            .map_err(store_error)?
            .map(crate::clock::millis_from_db)
            .transpose()
            .map_err(|error| DispatchError::Rejected(error.to_string()))?,
    };
    input.validate()?;
    Ok(input)
}

pub(super) fn idempotency_conflict(message_id: &str, aggregate: &str) -> DispatchError {
    DispatchError::Conflict(format!(
        "idempotency key `{message_id}` was reused with another {aggregate} payload"
    ))
}

fn store_error(error: sqlx::Error) -> DispatchError {
    DispatchError::unavailable(error)
}

pub(super) fn due_delivery_sql(alias: &str, now: &str) -> String {
    format!(
        "{alias}.payload ->> 'kind' = 'delivery' AND ({alias}.available_at IS NULL OR {alias}.available_at <= {now})"
    )
}
