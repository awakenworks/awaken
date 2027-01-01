// @formal surface requirement=dispatch.durable_ingress.claim_and_delivery
// @formal reason: Static owner: SQLite pending-row transition helpers. Dynamic path: durable pending work
// @formal reason: moves through eligibility, lease, consumption, and retry under the canonical ingress
// @formal reason: transaction. Evidence: dispatch.durable_ingress.claim_and_delivery and SQLite recovery
// @formal reason: tests; this is a product-requirement classification, not a direct proof claim.
// SQLite pending-row serialization and optimistic-revision helpers. These are
// the one helper set used by the parent adapter's Inbox/Outbox implementation.
async fn current_revision(
    tx: &mut SqliteConnection,
    prefix: &str,
    message_id: &str,
) -> Result<Option<(u64, bool)>, DispatchError> {
    sqlx::query_as::<_, (i64, String)>(sqlx::AssertSqlSafe(format!(
        "SELECT revision, payload FROM {prefix}_pending WHERE message_id = ?1"
    )))
    .bind(message_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(store_error)?
    .map(|(revision, payload)| {
        let payload: awaken_dispatch_contract::PendingInputPayload =
            serde_json::from_str(&payload).map_err(json_err)?;
        Ok((
            durable_u64("pending input revision", revision)?,
            matches!(
                payload,
                awaken_dispatch_contract::PendingInputPayload::Delivery(_)
            ),
        ))
    })
    .transpose()
}

type PendingForRunRow = (String, String, String, String, Option<i64>);

fn decode_pending_row(row: PendingForRunRow) -> Result<PendingInput, DispatchError> {
    let (message_id, run_id, thread_id, payload, available_at) = row;
    let input = PendingInput {
        message_id,
        run_id: RunId(run_id),
        thread_id: ThreadId(thread_id),
        payload: serde_json::from_str(&payload).map_err(json_err)?,
        available_at_ms: available_at
            .map(crate::clock::millis_from_db)
            .transpose()
            .map_err(|error| DispatchError::Rejected(error.to_string()))?,
    };
    input.validate()?;
    Ok(input)
}

async fn pending_for_run(
    tx: &mut SqliteConnection,
    prefix: &str,
    run_id: &str,
    now_ms: u64,
) -> Result<Vec<PendingInput>, DispatchError> {
    let rows = sqlx::query_as::<_, PendingForRunRow>(sqlx::AssertSqlSafe(format!(
        "SELECT message_id, run_id, thread_id, payload, available_at FROM {prefix}_pending \
         WHERE run_id = ?1 AND (available_at IS NULL OR available_at <= ?2) ORDER BY created_at"
    )))
    .bind(run_id)
    .bind(crate::clock::db_millis(now_ms))
    .fetch_all(&mut *tx)
    .await
    .map_err(store_error)?;
    rows.into_iter().map(decode_pending_row).collect()
}

/// Record `operation` at `recorded_at_ms`: the store clock's reading for the
/// transition it records, the same reading that transition was judged on.
async fn insert_operation(
    tx: &mut SqliteConnection,
    operation: impl Into<crate::dispatch::StoredDispatchOperation>,
    recorded_at_ms: u64,
) -> Result<(), DispatchError> {
    let operation = operation.into();
    let recorded_at_ms = crate::clock::db_millis(recorded_at_ms);
    sqlx::query(
        "INSERT INTO runtime_dispatch_operation \
         (run_id, operation, recorded_at_ms) VALUES (?1, ?2, ?3)",
    )
    .bind(&operation.run_id().0)
    .bind(json(&operation)?)
    .bind(recorded_at_ms)
    .execute(&mut *tx)
    .await
    .map_err(store_error)?;
    Ok(())
}

fn json<T: serde::Serialize>(value: &T) -> Result<String, DispatchError> {
    serde_json::to_string(value).map_err(json_err)
}

/// The one SQLite pending insert path, reused by direct delivery, Inbox append,
/// and outbox relay so exact retries and identity conflicts cannot diverge.
async fn append_pending_row(
    conn: &mut SqliteConnection,
    prefix: &str,
    input: &PendingInput,
) -> Result<bool, DispatchError> {
    input.validate()?;
    if !input.is_delivery() {
        let row = load_run_identity_evidence(conn, prefix, &input.run_id).await?;
        let source = decode_admission_observation(&input.run_id, &row)?;
        if crate::operator_input::operator_append(input, &source)?
            == crate::operator_input::OperatorAppend::Completed
        {
            return Ok(false);
        }
    }
    let changed = sqlx::query(sqlx::AssertSqlSafe(format!(
        "INSERT INTO {prefix}_pending \
         (message_id, run_id, thread_id, payload, available_at) \
         VALUES (?1,?2,?3,?4,?5) ON CONFLICT(message_id) DO NOTHING"
    )))
    .bind(&input.message_id)
    .bind(&input.run_id.0)
    .bind(&input.thread_id.0)
    .bind(json(&input.payload)?)
    .bind(input.available_at_ms.map(crate::clock::db_millis))
    .execute(&mut *conn)
    .await
    .map_err(store_error)?
    .rows_affected();
    if changed > 0 {
        return Ok(true);
    }
    match load_pending_input(conn, prefix, &input.message_id).await? {
        Some(existing) if existing == *input => Ok(false),
        Some(_) => Err(idempotency_conflict(&input.message_id, "pending-input")),
        None => Err(DispatchError::Rejected(format!(
            "pending-input `{}` vanished during idempotency validation",
            input.message_id
        ))),
    }
}

async fn load_pending_input(
    conn: &mut SqliteConnection,
    prefix: &str,
    message_id: &str,
) -> Result<Option<PendingInput>, DispatchError> {
    sqlx::query_as::<_, PendingForRunRow>(sqlx::AssertSqlSafe(format!(
        "SELECT message_id, run_id, thread_id, payload, available_at \
         FROM {prefix}_pending WHERE message_id = ?1"
    )))
    .bind(message_id)
    .fetch_optional(&mut *conn)
    .await
    .map_err(store_error)?
    .map(decode_pending_row)
    .transpose()
}

fn idempotency_conflict(message_id: &str, aggregate: &str) -> DispatchError {
    DispatchError::Conflict(format!(
        "idempotency key `{message_id}` was reused with another {aggregate} payload"
    ))
}

fn json_err(err: serde_json::Error) -> DispatchError {
    DispatchError::unavailable(err)
}

fn due_delivery_sql(alias: &str, now: &str) -> String {
    format!(
        "json_extract({alias}.payload, '$.kind') = 'delivery' AND ({alias}.available_at IS NULL OR {alias}.available_at <= {now})"
    )
}
