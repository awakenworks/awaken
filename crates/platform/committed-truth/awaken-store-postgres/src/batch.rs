// @formal entrypoint store_history.commits_form_one_dense_stable_global_order
//! Coalesced multi-thread PostgreSQL group commit preserving dense global
//! commit order and per-item admission isolation.
use std::collections::HashSet;

use awaken_agent_contract::agent::awaiting::ResumeTicket;
use awaken_agent_contract::agent::message::Message;
use awaken_agent_contract::agent::run::RunState;
use awaken_agent_contract::agent::state::Command as StateCommand;
use awaken_agent_contract::agent::thread::Id as ThreadId;
use awaken_agent_contract::audit::record::Record as EventRecord;
use awaken_agent_contract::thread::commit::coordinator::Error;
use awaken_agent_contract::thread::commit::operation::{
    CommitOperation, CommitPayloadHash, CommitReceipt, admit_commit_operation_append,
    applied_commit_receipt, replay_commit_operation_receipt, require_commit_operation_identity,
    require_commit_operation_payload_hash,
};
use awaken_agent_contract::thread::read::lifecycle::encode_run_lifecycle_cursor;
use awaken_store_schema::StoredU64;
use sqlx::Row;
use sqlx::types::Json;
use sqlx::{Postgres, Transaction};

use super::{
    CommitWaitingAction, CommitWriteStrategy, PostgresCommitFailure, RunArchive, decode_authority,
    encode_authority, reject, replay,
};

/// One claimed commit operation and its optional activation/session archive
/// submitted into a coalesced PostgreSQL group-commit transaction.
pub struct BatchCommitItem {
    pub operation: CommitOperation,
    pub archive: Option<RunArchive>,
}

/// Whether `operation` fits within the single-statement CTE payload bounds
/// required by [`super::PostgresCommitCoordinator::commit_operations_batch_in_transaction`].
#[must_use]
pub fn supports_batch_commit(operation: &CommitOperation) -> bool {
    CommitWriteStrategy::select(
        true,
        operation.commit.messages.len(),
        operation.commit.state.len(),
        operation.commit.events.len(),
    ) == CommitWriteStrategy::SingleCte
}

/// Allocation-free pure core for dense batch sequence allocation: validates
/// `last` and returns `(first_seq, last_seq)` for `count` contiguous entries,
/// or `None` if `last < 0` or `last + count > i64::MAX`.
pub(crate) fn dense_batch_sequence_span(last: i64, count: usize) -> Option<(u64, u64)> {
    let base = StoredU64::try_from(last).ok()?;
    if count == 0 {
        return Some((base.domain_value(), base.domain_value()));
    }
    let count_u64 = u64::try_from(count).ok()?;
    let end = base.checked_add(count_u64).ok()?;
    let first = base.checked_add(1).ok()?;
    Some((first.domain_value(), end.domain_value()))
}

pub(crate) fn dense_batch_commit_sequences(last: i64, count: usize) -> Result<Vec<u64>, Error> {
    let Some((first, end)) = dense_batch_sequence_span(last, count) else {
        return Err(Error::Rejected(
            "batch commit sequence range exceeds backend bounds".to_owned(),
        ));
    };
    if count == 0 {
        return Ok(Vec::new());
    }
    Ok((first..=end).collect())
}

#[derive(serde::Serialize)]
struct BatchCommitRow<'a> {
    sequence: i64,
    thread_id: &'a str,
    run_id: &'a str,
    phase: RunState,
    thread_version: i64,
    operation_ordinal: i64,
    payload_hash: &'a str,
}

#[derive(serde::Serialize)]
struct BatchMessageRow<'a> {
    commit_sequence: i64,
    thread_id: &'a str,
    data: &'a Message,
}

#[derive(serde::Serialize)]
struct BatchStateRow<'a> {
    commit_sequence: i64,
    thread_id: &'a str,
    data: &'a StateCommand,
}

#[derive(serde::Serialize)]
struct BatchWaitUpsertRow<'a> {
    run_id: &'a str,
    ticket: &'a ResumeTicket,
}

struct PreparedCandidate {
    index: usize,
    operation_ordinal: i64,
}

struct AdmittedCandidate {
    index: usize,
    operation_ordinal: i64,
    thread_version: u64,
    current_ordinal: u64,
}

pub(super) async fn persist_commit_operations_batch(
    mut tx: Transaction<'_, Postgres>,
    mut items: Vec<BatchCommitItem>,
) -> Result<Vec<Result<CommitReceipt, PostgresCommitFailure>>, PostgresCommitFailure> {
    if items.is_empty() {
        tx.rollback().await.map_err(reject)?;
        return Ok(Vec::new());
    }
    let mut seen_threads = HashSet::with_capacity(items.len());
    let mut seen_runs = HashSet::with_capacity(items.len());
    for item in &items {
        if !seen_threads.insert(&item.operation.commit.thread_id.0)
            || !seen_runs.insert(&item.operation.operation_id.run_id.0)
        {
            return Err(PostgresCommitFailure::Rejected(Error::Rejected(
                "batch commit requires pairwise distinct thread and run ids".to_owned(),
            )));
        }
    }

    let mut results: Vec<Option<Result<CommitReceipt, PostgresCommitFailure>>> =
        (0..items.len()).map(|_| None).collect();
    let mut candidates = Vec::with_capacity(items.len());

    for (index, item) in items.iter().enumerate() {
        let operation = &item.operation;
        if let Err(error) = operation.commit.validate() {
            results[index] = Some(Err(Error::Rejected(error.to_string()).into()));
            continue;
        }
        if let Err(error) = require_commit_operation_identity(operation) {
            results[index] = Some(Err(error.into()));
            continue;
        }
        let operation_ordinal = match i64::try_from(operation.operation_id.ordinal) {
            Ok(ordinal) => ordinal,
            Err(_) => {
                results[index] = Some(Err(Error::Rejected(
                    "commit operation ordinal exceeds backend range".to_owned(),
                )
                .into()));
                continue;
            }
        };
        if let Err(error) = CommitWaitingAction::from_commit(&operation.commit) {
            results[index] = Some(Err(error.into()));
            continue;
        }
        if !supports_batch_commit(operation) {
            results[index] = Some(Err(Error::Rejected(
                "commit payload exceeds batch single-CTE bounds".to_owned(),
            )
            .into()));
            continue;
        }
        candidates.push(PreparedCandidate {
            index,
            operation_ordinal,
        });
    }

    if candidates.is_empty() {
        tx.rollback().await.map_err(reject)?;
        return Ok(finalize_results(results));
    }

    // Query 1: Acquire all per-thread advisory locks in strictly ascending
    // 64-bit lock-key order (preventing cross-batch deadlocks) and read
    // current version, run ordinal, and any existing receipt in one round-trip.
    let thread_ids: Vec<&str> = candidates
        .iter()
        .map(|c| items[c.index].operation.commit.thread_id.0.as_str())
        .collect();
    let run_ids: Vec<&str> = candidates
        .iter()
        .map(|c| items[c.index].operation.operation_id.run_id.0.as_str())
        .collect();
    let ordinals: Vec<i64> = candidates.iter().map(|c| c.operation_ordinal).collect();

    let prelock_rows = sqlx::query(
        "WITH inp AS ( \
             SELECT idx, thread_id, run_id, operation_ordinal \
             FROM UNNEST($1::text[], $2::text[], $3::bigint[]) \
                  WITH ORDINALITY AS t(thread_id, run_id, operation_ordinal, idx) \
         ), \
         locked AS MATERIALIZED ( \
             SELECT pg_advisory_xact_lock(lock_key) \
             FROM ( \
                 SELECT DISTINCT hashtextextended(thread_id, 0) AS lock_key \
                 FROM inp \
                 ORDER BY lock_key \
             ) ordered_locks \
         ) \
         SELECT \
             (SELECT COUNT(*) FROM runtime_commit c WHERE c.thread_id = inp.thread_id) AS current_version, \
             (SELECT COUNT(*) FROM runtime_commit c WHERE c.run_id = inp.run_id) AS current_ordinal, \
             r.thread_id AS receipt_thread_id, \
             r.payload_hash AS receipt_payload_hash, \
             r.commit_sequence AS receipt_commit_sequence, \
             r.thread_version AS receipt_thread_version \
         FROM inp \
         CROSS JOIN (SELECT COUNT(*) FROM locked) _barrier \
         LEFT JOIN runtime_commit_receipt r \
           ON r.operation_run_id = inp.run_id AND r.operation_ordinal = inp.operation_ordinal \
         ORDER BY inp.idx",
    )
    .bind(&thread_ids)
    .bind(&run_ids)
    .bind(&ordinals)
    .fetch_all(&mut *tx)
    .await
    .map_err(reject)?;

    let mut admitted = Vec::with_capacity(candidates.len());
    for (candidate, row) in candidates.into_iter().zip(prelock_rows) {
        let operation = &items[candidate.index].operation;
        let existing = match row
            .try_get::<Option<String>, _>("receipt_thread_id")
            .map_err(reject)?
        {
            Some(thread_id) => Some((
                ThreadId(thread_id),
                CommitReceipt {
                    operation_id: operation.operation_id.clone(),
                    commit_sequence: decode_authority(
                        row.try_get::<i64, _>("receipt_commit_sequence")
                            .map_err(reject)?,
                    )?,
                    thread_version: decode_authority(
                        row.try_get::<i64, _>("receipt_thread_version")
                            .map_err(reject)?,
                    )?,
                    payload_hash: CommitPayloadHash(
                        row.try_get::<String, _>("receipt_payload_hash")
                            .map_err(reject)?,
                    ),
                    duplicate: true,
                },
            )),
            None => None,
        };
        match replay_commit_operation_receipt(
            operation,
            existing
                .as_ref()
                .map(|(thread_id, receipt)| (thread_id, receipt)),
        ) {
            Ok(Some(receipt)) => {
                results[candidate.index] = Some(Ok(receipt));
                continue;
            }
            Ok(None) => {}
            Err(error) => {
                results[candidate.index] = Some(Err(error.into()));
                continue;
            }
        }
        if let Err(error) = require_commit_operation_payload_hash(operation) {
            results[candidate.index] = Some(Err(Error::Rejected(error.to_string()).into()));
            continue;
        }
        let current_version =
            decode_authority(row.try_get::<i64, _>("current_version").map_err(reject)?)?;
        let current_ordinal =
            decode_authority(row.try_get::<i64, _>("current_ordinal").map_err(reject)?)?;
        match admit_commit_operation_append(operation, current_version, current_ordinal) {
            Ok(thread_version) => admitted.push(AdmittedCandidate {
                index: candidate.index,
                operation_ordinal: candidate.operation_ordinal,
                thread_version,
                current_ordinal,
            }),
            Err(error) => {
                results[candidate.index] = Some(Err(error.into()));
            }
        }
    }

    if admitted.is_empty() {
        tx.rollback().await.map_err(reject)?;
        return Ok(finalize_results(results));
    }

    // Query 2: Acquire the single dense global commit order lock ONCE for the
    // entire coalesced batch.
    sqlx::query("LOCK TABLE runtime_commit IN SHARE ROW EXCLUSIVE MODE")
        .execute(&mut *tx)
        .await
        .map_err(reject)?;

    // Query 3: Observe exact global tail and existing run phases for all
    // admitted runs in one round-trip.
    let admitted_run_ids: Vec<&str> = admitted
        .iter()
        .map(|c| items[c.index].operation.commit.run_id().0.as_str())
        .collect();
    let tail_rows: Vec<(i64, Option<Json<RunState>>)> = sqlx::query_as(
        "SELECT \
             (SELECT COALESCE(MAX(sequence), 0) FROM runtime_commit) AS last_seq, \
             r.phase \
         FROM UNNEST($1::text[]) WITH ORDINALITY AS inp(run_id, idx) \
         LEFT JOIN runtime_run_record r ON r.run_id = inp.run_id \
         ORDER BY inp.idx",
    )
    .bind(&admitted_run_ids)
    .fetch_all(&mut *tx)
    .await
    .map_err(reject)?;

    let last_seq = tail_rows.first().map_or(0, |(seq, _)| *seq);
    let mut writable = Vec::with_capacity(admitted.len());
    for (candidate, (_, existing_phase)) in admitted.into_iter().zip(tail_rows) {
        let commit = &items[candidate.index].operation.commit;
        let run_state = commit.run_state();
        if existing_phase
            .as_ref()
            .is_some_and(|Json(state)| !state.permits(&run_state))
        {
            results[candidate.index] = Some(Err(Error::Rejected(format!(
                "run {} is already terminal; refusing post-terminal commit",
                commit.run_id().0
            ))
            .into()));
            continue;
        }
        writable.push(candidate);
    }

    if writable.is_empty() {
        tx.rollback().await.map_err(reject)?;
        return Ok(finalize_results(results));
    }

    let sequences = dense_batch_commit_sequences(last_seq, writable.len())?;

    let mut commit_rows = Vec::with_capacity(writable.len());
    let mut message_rows = Vec::new();
    let mut state_rows = Vec::new();
    let mut event_rows = Vec::new();
    let mut wait_upsert_rows = Vec::new();
    let mut wait_clear_run_ids: Vec<&str> = Vec::new();

    for (candidate, &next) in writable.iter().zip(sequences.iter()) {
        let operation = &items[candidate.index].operation;
        let commit = &operation.commit;
        let next_i64 = encode_authority(next)?;
        let thread_version_i64 = encode_authority(candidate.thread_version)?;
        let run_id = commit.run_id();
        commit_rows.push(BatchCommitRow {
            sequence: next_i64,
            thread_id: &commit.thread_id.0,
            run_id: &run_id.0,
            phase: commit.run_state(),
            thread_version: thread_version_i64,
            operation_ordinal: candidate.operation_ordinal,
            payload_hash: &operation.payload_hash.0,
        });
        for message in &commit.messages {
            message_rows.push(BatchMessageRow {
                commit_sequence: next_i64,
                thread_id: &commit.thread_id.0,
                data: message,
            });
        }
        for command in &commit.state {
            state_rows.push(BatchStateRow {
                commit_sequence: next_i64,
                thread_id: &commit.thread_id.0,
                data: command,
            });
        }
        for (offset, draft) in commit.events.iter().enumerate() {
            let sequence = encode_run_lifecycle_cursor(next, offset)
                .map_err(|error| Error::Rejected(error.to_string()))?;
            let _ = encode_authority(sequence.0)?;
            event_rows.push(EventRecord {
                sequence: sequence.0,
                run_id: run_id.clone(),
                kind: draft.kind.clone(),
                payload: draft.payload.clone(),
            });
        }
        match CommitWaitingAction::from_commit(commit)? {
            CommitWaitingAction::Upsert(ticket) => {
                wait_upsert_rows.push(BatchWaitUpsertRow {
                    run_id: &run_id.0,
                    ticket,
                });
            }
            CommitWaitingAction::Clear => {
                wait_clear_run_ids.push(&run_id.0);
            }
        }
    }

    // Query 4: Write all 8 commit tables for the entire batch in one writable CTE.
    sqlx::query(
        "WITH commits_in AS ( \
             SELECT \
                 (entry.value->>'sequence')::bigint AS sequence, \
                 entry.value->>'thread_id' AS thread_id, \
                 entry.value->>'run_id' AS run_id, \
                 entry.value->'phase' AS phase, \
                 (entry.value->>'thread_version')::bigint AS thread_version, \
                 (entry.value->>'operation_ordinal')::bigint AS operation_ordinal, \
                 entry.value->>'payload_hash' AS payload_hash, \
                 entry.ordinal AS ord \
             FROM jsonb_array_elements($1::jsonb) WITH ORDINALITY AS entry(value, ordinal) \
         ), \
         c AS ( \
             INSERT INTO runtime_commit (sequence, thread_id, run_id, phase) \
             SELECT sequence, thread_id, run_id, phase \
             FROM commits_in \
             ORDER BY ord \
         ), \
         m AS ( \
             INSERT INTO runtime_message (commit_sequence, thread_id, data) \
             SELECT \
                 (entry.value->>'commit_sequence')::bigint, \
                 entry.value->>'thread_id', \
                 entry.value->'data' \
             FROM jsonb_array_elements($2::jsonb) WITH ORDINALITY AS entry(value, ordinal) \
             ORDER BY entry.ordinal \
         ), \
         s AS ( \
             INSERT INTO runtime_state_command (commit_sequence, thread_id, data) \
             SELECT \
                 (entry.value->>'commit_sequence')::bigint, \
                 entry.value->>'thread_id', \
                 entry.value->'data' \
             FROM jsonb_array_elements($3::jsonb) WITH ORDINALITY AS entry(value, ordinal) \
             ORDER BY entry.ordinal \
         ), \
         e AS ( \
             INSERT INTO runtime_event (sequence, run_id, kind, payload) \
             SELECT \
                 (entry.value->>'sequence')::bigint, \
                 entry.value->>'run_id', \
                 entry.value->'kind', \
                 entry.value->'payload' \
             FROM jsonb_array_elements($4::jsonb) WITH ORDINALITY AS entry(value, ordinal) \
             ORDER BY entry.ordinal \
         ), \
         r AS ( \
             INSERT INTO runtime_run_record (run_id, thread_id, phase) \
             SELECT run_id, thread_id, phase \
             FROM commits_in \
             ORDER BY ord \
             ON CONFLICT (run_id) DO UPDATE \
             SET thread_id = EXCLUDED.thread_id, phase = EXCLUDED.phase, updated_at = now() \
         ), \
         w_up AS ( \
             INSERT INTO runtime_waiting (run_id, ticket) \
             SELECT entry.value->>'run_id', entry.value->'ticket' \
             FROM jsonb_array_elements($5::jsonb) WITH ORDINALITY AS entry(value, ordinal) \
             ORDER BY entry.ordinal \
             ON CONFLICT (run_id) DO UPDATE SET ticket = EXCLUDED.ticket \
         ), \
         w_del AS ( \
             DELETE FROM runtime_waiting WHERE run_id = ANY($6::text[]) \
         ), \
         tv AS ( \
             INSERT INTO runtime_thread_version (thread_id, version) \
             SELECT thread_id, thread_version \
             FROM commits_in \
             ORDER BY ord \
             ON CONFLICT (thread_id) DO UPDATE SET version = EXCLUDED.version \
         ) \
         INSERT INTO runtime_commit_receipt \
             (operation_run_id, operation_ordinal, thread_id, payload_hash, \
              commit_sequence, thread_version) \
         SELECT run_id, operation_ordinal, thread_id, payload_hash, sequence, thread_version \
         FROM commits_in \
         ORDER BY ord",
    )
    .bind(Json(&commit_rows))
    .bind(Json(&message_rows))
    .bind(Json(&state_rows))
    .bind(Json(&event_rows))
    .bind(Json(&wait_upsert_rows))
    .bind(&wait_clear_run_ids)
    .execute(&mut *tx)
    .await
    .map_err(reject)?;

    // Drop borrowed rows before taking optional archives from `items`.
    drop(commit_rows);
    drop(message_rows);
    drop(state_rows);
    drop(event_rows);
    drop(wait_upsert_rows);
    drop(wait_clear_run_ids);

    // Optional Query 5: Coalesced archive insertion for any items carrying
    // activation or execution-segment metadata.
    let mut archives_to_write = Vec::new();
    for (candidate, &next) in writable.iter().zip(sequences.iter()) {
        if let Some(mut archive) = items[candidate.index].archive.take() {
            if candidate.current_ordinal != 0 {
                archive.activation = None;
            }
            archives_to_write.push((candidate.index, next, archive));
        }
    }
    if !archives_to_write.is_empty() {
        let entries: Vec<_> = archives_to_write
            .into_iter()
            .map(|(idx, seq, archive)| (&items[idx].operation.commit, seq, archive))
            .collect();
        replay::insert_archives_batch(&mut tx, entries).await?;
    }

    // One shared WAL fsync for the entire coalesced batch.
    tx.commit().await.map_err(|error| match error {
        sqlx::Error::Database(_) => PostgresCommitFailure::Rejected(reject(error)),
        _ => PostgresCommitFailure::OutcomeUnknown(error),
    })?;

    for (candidate, next) in writable.into_iter().zip(sequences) {
        let operation = &items[candidate.index].operation;
        let receipt = applied_commit_receipt(
            operation.operation_id.clone(),
            operation.payload_hash.clone(),
            next,
            candidate.thread_version,
        );
        results[candidate.index] = Some(Ok(receipt));
    }

    Ok(finalize_results(results))
}

fn finalize_results(
    results: Vec<Option<Result<CommitReceipt, PostgresCommitFailure>>>,
) -> Vec<Result<CommitReceipt, PostgresCommitFailure>> {
    results
        .into_iter()
        .map(|entry| {
            entry.unwrap_or_else(|| {
                Err(PostgresCommitFailure::Rejected(Error::Rejected(
                    "batch commit item missing resolution".to_owned(),
                )))
            })
        })
        .collect()
}

#[cfg(kani)]
/// @obligation store_history.commits_form_one_dense_stable_global_order
#[kani::proof]
fn dense_batch_commit_sequences_are_strictly_contiguous_and_nonwrapping() {
    let last: i64 = kani::any();
    let count: usize = kani::any();
    let count_i128 = i128::try_from(count).unwrap();
    match dense_batch_sequence_span(last, count) {
        Some((first, end)) => {
            assert!(last >= 0);
            if count == 0 {
                assert_eq!(i128::from(first), i128::from(last));
                assert_eq!(i128::from(end), i128::from(last));
            } else {
                assert_eq!(i128::from(first), i128::from(last) + 1);
                assert_eq!(i128::from(end), i128::from(last) + count_i128);
                assert!(i128::from(end) <= i128::from(i64::MAX));
                assert_eq!(i128::from(end) - i128::from(first) + 1, count_i128);
            }
        }
        None => {
            let would_overflow = i128::from(last) + count_i128 > i128::from(i64::MAX);
            assert!(last < 0 || would_overflow);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::dense_batch_commit_sequences;

    #[test]
    fn dense_batch_commit_sequences_allocates_contiguous_range_and_guards_bounds() {
        assert_eq!(
            dense_batch_commit_sequences(0, 0).unwrap(),
            Vec::<u64>::new()
        );
        assert_eq!(
            dense_batch_commit_sequences(0, 4).unwrap(),
            vec![1, 2, 3, 4]
        );
        assert_eq!(
            dense_batch_commit_sequences(41, 3).unwrap(),
            vec![42, 43, 44]
        );
        assert!(dense_batch_commit_sequences(-1, 1).is_err());
        assert!(dense_batch_commit_sequences(i64::MAX, 1).is_err());
        assert!(dense_batch_commit_sequences(i64::MAX - 1, 2).is_err());
        assert_eq!(
            dense_batch_commit_sequences(i64::MAX - 2, 2).unwrap(),
            vec![
                u64::try_from(i64::MAX - 1).unwrap(),
                u64::try_from(i64::MAX).unwrap()
            ]
        );
    }
}
