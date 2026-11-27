// @formal surface obligation=remote_worker.committed_truth_is_coordinator_owned
// @formal reason: Original authoritative PostgreSQL query and decode cores; ordinary pool wrappers and
// @formal reason: the same-owner claimed view call these exact bodies, with no execution projection.
//! The original six authoritative reads, independent of connection acquisition.
// SQL source: only the existing fixed namespace/column lists or closed test identifiers
// enter format expressions; business values remain SQL bind parameters (main SQLx 0.9).
use super::{
    Message, NS, ResumeTicket, RunId, RunRecord, RunState, StateCommand, StoreError, ThreadId,
    TranscriptPage, TranscriptPageRequest, decode_resume_ticket,
};
use sqlx::{Row, types::Json};

pub(super) fn read_error(error: impl std::fmt::Display) -> StoreError {
    StoreError::Read(error.to_string())
}

pub(super) async fn run_record<'c>(
    executor: impl sqlx::Executor<'c, Database = sqlx::Postgres>,
    run_id: &RunId,
) -> Result<Option<RunRecord>, StoreError> {
    let row = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT thread_id, phase FROM {NS}_run_record WHERE run_id = $1"
    )))
    .bind(&run_id.0)
    .fetch_optional(executor)
    .await
    .map_err(|error| StoreError::Read(error.to_string()))?;
    row.map(|row| {
        let thread_id = ThreadId(
            row.try_get("thread_id")
                .map_err(|error| StoreError::Read(error.to_string()))?,
        );
        let Json(state): Json<RunState> = row
            .try_get("phase")
            .map_err(|error| StoreError::Read(error.to_string()))?;
        Ok(RunRecord {
            id: run_id.clone(),
            thread_id,
            state,
        })
    })
    .transpose()
}

pub(super) async fn latest_run_record<'c>(
    executor: impl sqlx::Executor<'c, Database = sqlx::Postgres>,
    thread_id: &ThreadId,
) -> Result<Option<RunRecord>, StoreError> {
    let row = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT latest.run_id, run.phase \
             FROM (\
                 SELECT run_id FROM {NS}_commit \
                 WHERE thread_id = $1 ORDER BY sequence DESC LIMIT 1\
             ) AS latest \
             JOIN {NS}_run_record AS run ON run.run_id = latest.run_id"
    )))
    .bind(&thread_id.0)
    .fetch_optional(executor)
    .await
    .map_err(|error| StoreError::Read(error.to_string()))?;
    row.map(|row| {
        let run_id = RunId(
            row.try_get("run_id")
                .map_err(|error| StoreError::Read(error.to_string()))?,
        );
        let Json(state): Json<RunState> = row
            .try_get("phase")
            .map_err(|error| StoreError::Read(error.to_string()))?;
        Ok(RunRecord {
            id: run_id,
            thread_id: thread_id.clone(),
            state,
        })
    })
    .transpose()
}

pub(super) async fn open_wait_for_thread<'c>(
    executor: impl sqlx::Executor<'c, Database = sqlx::Postgres>,
    thread_id: &ThreadId,
) -> Result<Option<(RunId, ResumeTicket)>, StoreError> {
    let row = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT latest.run_id, run.phase, waiting.ticket \
             FROM (\
                 SELECT run_id FROM {NS}_commit \
                 WHERE thread_id = $1 ORDER BY sequence DESC LIMIT 1\
             ) AS latest \
             JOIN {NS}_run_record AS run ON run.run_id = latest.run_id \
             JOIN {NS}_waiting AS waiting ON waiting.run_id = latest.run_id"
    )))
    .bind(&thread_id.0)
    .fetch_optional(executor)
    .await
    .map_err(|error| StoreError::Read(error.to_string()))?;
    let Some(row) = row else {
        return Ok(None);
    };
    let run_id = RunId(
        row.try_get("run_id")
            .map_err(|error| StoreError::Read(error.to_string()))?,
    );
    let Json(state): Json<RunState> = row
        .try_get("phase")
        .map_err(|error| StoreError::Read(error.to_string()))?;
    if !matches!(state, RunState::Awaiting) {
        tracing::error!(
            awaken.run.id = %run_id.0,
            awaken.thread.id = %thread_id.0,
            "quarantining a stale waiting row whose Run is not Awaiting"
        );
        return Ok(None);
    }
    let Json(ticket): Json<serde_json::Value> = row
        .try_get("ticket")
        .map_err(|error| StoreError::Read(error.to_string()))?;
    Ok(decode_resume_ticket(&run_id, thread_id, ticket).map(|ticket| (run_id, ticket)))
}

pub(super) async fn committed_messages<'c>(
    executor: impl sqlx::Executor<'c, Database = sqlx::Postgres>,
    thread_id: &ThreadId,
) -> Result<Vec<Message>, StoreError> {
    let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT data FROM {NS}_message WHERE thread_id = $1 ORDER BY id"
    )))
    .bind(&thread_id.0)
    .fetch_all(executor)
    .await
    .map_err(|error| StoreError::Read(error.to_string()))?;
    rows.into_iter()
        .map(|row| {
            let Json(message): Json<Message> = row
                .try_get("data")
                .map_err(|error| StoreError::Read(error.to_string()))?;
            Ok(message)
        })
        .collect()
}

pub(super) async fn committed_state<'c>(
    executor: impl sqlx::Executor<'c, Database = sqlx::Postgres>,
    thread_id: &ThreadId,
) -> Result<Vec<StateCommand>, StoreError> {
    let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT data FROM {NS}_state_command WHERE thread_id = $1 ORDER BY id"
    )))
    .bind(&thread_id.0)
    .fetch_all(executor)
    .await
    .map_err(|error| StoreError::Read(error.to_string()))?;
    rows.into_iter()
        .map(|row| {
            let Json(command): Json<StateCommand> = row
                .try_get("data")
                .map_err(|error| StoreError::Read(error.to_string()))?;
            Ok(command)
        })
        .collect()
}

pub(super) async fn transcript_page(
    connection: &mut sqlx::postgres::PgConnection,
    request: &TranscriptPageRequest,
) -> Result<TranscriptPage, StoreError> {
    let available: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT COUNT(*) FROM {NS}_message WHERE thread_id = $1"
    )))
    .bind(&request.thread_id.0)
    .fetch_one(&mut *connection)
    .await
    .map_err(read_error)?;
    let (snapshot, range) =
        request.resolve_append_only(u64::try_from(available).map_err(read_error)?)?;
    let offset = i64::try_from(range.start).map_err(read_error)?;
    let limit = i64::try_from(range.end - range.start).map_err(read_error)?;
    let rows: Vec<Json<Message>> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT data FROM {NS}_message WHERE thread_id = $1 ORDER BY id OFFSET $2 LIMIT $3"
    )))
    .bind(&request.thread_id.0)
    .bind(offset)
    .bind(limit)
    .fetch_all(&mut *connection)
    .await
    .map_err(read_error)?;
    let messages = rows.into_iter().map(|Json(message)| message).collect();
    Ok(TranscriptPage {
        snapshot,
        range,
        messages,
    })
}

mod claimed_resource;
