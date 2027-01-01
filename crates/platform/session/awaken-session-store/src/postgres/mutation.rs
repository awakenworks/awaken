// @formal surface requirement=store.backends.schema_and_adapter_conformance
// @formal reason: The original Session mutation and receipt SQL shares the caller's transaction;
// @formal reason: adapter conformance covers this boundary, not an independent durability proof.
// The original Session root SQL, with caller-owned or independently owned commit.
// No admitted claim or ambient transaction is stored in this adapter.
use super::{
    PostgresManagedSessionRepository, PostgresPredecessor, Row, SessionCommandReceiptKind,
    SessionMutation, SessionMutationPayload, SessionMutationResult, SessionRepositoryError,
    SessionRevision, aggregate_str, corrupt, db_revision, environment_phase_str, event_admissions,
    insert_session_revision, is_lease_renewal_idempotency_key, lease_renewal_idempotency_prefix,
    lifecycle_str, receipt_kind_value, replay, storage, validate_current_mutation,
    write_not_committed,
};

pub struct PostgresObservedSessionMutation {
    mutation: SessionMutation,
    predecessor: Option<Box<PostgresPredecessor>>,
}

impl PostgresObservedSessionMutation {
    pub fn new(
        mutation: SessionMutation,
        proof: Option<awaken_session_contract::SessionPredecessor>,
    ) -> Self {
        Self {
            mutation,
            predecessor: proof.and_then(|proof| proof.downcast().ok()),
        }
    }
}

impl From<SessionMutation> for PostgresObservedSessionMutation {
    fn from(mutation: SessionMutation) -> Self {
        Self::new(mutation, None)
    }
}

pub(super) fn root_lock_error(error: sqlx::Error) -> SessionRepositoryError {
    if awaken_sql_storage::is_pg_retryable_tx_error(&error) {
        // PostgreSQL rejected the snapshot or aborted a deadlock at the lock,
        // before this mutation staged any writes.
        return SessionRepositoryError::NotApplied(error.to_string());
    }
    storage(error)
}

impl PostgresManagedSessionRepository {
    /// Stage the original validated Session mutation on a caller's transaction.
    ///
    /// This method neither acquires a pool connection nor commits/rolls back.
    /// Its result is not a durable receipt until the caller commits. In
    /// particular an arbitrary error carries no `write_not_committed`
    /// certificate. A PostgreSQL serialization failure at the first root
    /// lock is a definite refusal before this mutation stages any writes.
    pub async fn commit_on(
        connection: &mut sqlx::PgConnection,
        owner_scope: &str,
        observed: impl Into<PostgresObservedSessionMutation> + Send,
    ) -> Result<SessionMutationResult, SessionRepositoryError> {
        let PostgresObservedSessionMutation {
            mutation,
            predecessor,
        } = observed.into();
        let next = mutation
            .validate()
            .map_err(|error| SessionRepositoryError::InvalidMutation(error.to_string()))?;
        Self::commit_validated_on(connection, owner_scope, mutation, next, predecessor)
            .await
            .map(|(result, _)| result)
    }

    pub(super) async fn commit_owned(
        &self,
        owner_scope: &str,
        observed: impl Into<PostgresObservedSessionMutation> + Send,
    ) -> Result<SessionMutationResult, SessionRepositoryError> {
        let PostgresObservedSessionMutation {
            mutation,
            predecessor,
        } = observed.into();
        let mut commit_outcome_unknown = false;
        async {
            // Preserve the original pre-check before checkout.
            let next = mutation
                .validate()
                .map_err(|error| SessionRepositoryError::InvalidMutation(error.to_string()))?;
            let mut transaction = self.pool.begin().await.map_err(storage)?;
            let (result, writes) = Self::commit_validated_on(
                &mut transaction,
                owner_scope,
                mutation,
                next,
                predecessor,
            )
            .await?;
            if !writes {
                // Exact replay/conflict retains the original rollback-on-drop.
                return Ok(result);
            }
            let committed = transaction.commit().await;
            commit_outcome_unknown = !matches!(&committed, Ok(()) | Err(sqlx::Error::Database(_)));
            committed.map_err(storage)?;
            Ok(result)
        }
        .await
        .map_err(|error| {
            if commit_outcome_unknown {
                error
            } else {
                write_not_committed(error)
            }
        })
    }

    pub(super) async fn commit_validated_on(
        connection: &mut sqlx::PgConnection,
        owner_scope: &str,
        mutation: SessionMutation,
        next: SessionRevision,
        predecessor: Option<Box<PostgresPredecessor>>,
    ) -> Result<(SessionMutationResult, bool), SessionRepositoryError> {
        let receipt_kind = mutation.receipt_kind();
        let session_id = mutation.payload.session_id().to_string();
        if let Some(replay) =
            Self::mutation_replay(&mut *connection, owner_scope, &mutation, next).await?
        {
            return Ok((replay, false));
        }
        let current = sqlx::query(
            "SELECT revision, scope_id, aggregate_json,
                    managed_session_is_compact(aggregate_json) AS expand_after_lock
         FROM managed_session WHERE session_id = $1 FOR UPDATE",
        )
        .bind(&session_id)
        .fetch_optional(&mut *connection)
        .await
        .map_err(root_lock_error)?;
        let Some(current) = current else {
            let tombstone = sqlx::query(
                "SELECT deleted_revision FROM managed_session_tombstone WHERE session_id = $1",
            )
            .bind(&session_id)
            .fetch_optional(&mut *connection)
            .await
            .map_err(storage)?;
            let revision = tombstone.map_or(0, |row| row.get::<i64, _>("deleted_revision"));
            let revision = u64::try_from(revision)
                .map_err(|_| corrupt("negative deleted Session revision"))?;
            return Ok((
                SessionMutationResult::Conflict {
                    current_revision: SessionRevision(revision),
                },
                false,
            ));
        };
        let current_revision = SessionRevision(
            u64::try_from(current.get::<i64, _>("revision"))
                .map_err(|_| corrupt("negative managed Session revision"))?,
        );
        let current_owner: String = current.get("scope_id");
        if current_owner != owner_scope || current_revision != mutation.expected_revision {
            return Ok((SessionMutationResult::Conflict { current_revision }, false));
        }
        if let Some(replay) =
            Self::mutation_replay(&mut *connection, owner_scope, &mutation, next).await?
        {
            return Ok((replay, false));
        }
        let compact: bool = current.try_get("expand_after_lock").map_err(storage)?;
        let marker: &str = current.try_get("aggregate_json").map_err(storage)?;
        let predecessor = predecessor.filter(|observed| {
            compact
                && observed.owner == owner_scope
                && observed.marker == marker
                && observed.root.revision == current_revision
                && observed.root.session_id.as_str() == session_id
        });
        let previous = match predecessor {
            Some(observed) => crate::CurrentMutationRow::Observed(Box::new(observed.root)),
            None => crate::CurrentMutationRow::Encoded(
                super::expand_locked_session_row(connection, &session_id, &current).await?,
            ),
        };
        let (mut deleted_admissions, private_content, durable_current) =
            validate_current_mutation(&mutation, previous)?;
        if matches!(&mutation.payload, SessionMutationPayload::Delete(_)) {
            let noops = sqlx::query_as::<_, (String, String, i64)>(
                "SELECT idempotency_key, payload_hash, committed_revision \
                 FROM managed_session_idempotency \
                 WHERE session_id = $1 AND receipt_kind = $2",
            )
            .bind(&session_id)
            .bind(receipt_kind_value(SessionCommandReceiptKind::EventNoOp))
            .fetch_all(&mut *connection)
            .await
            .map_err(storage)?;
            if !noops.is_empty() {
                deleted_admissions = Some(event_admissions::merge_noops(
                    deleted_admissions
                        .as_deref()
                        .expect("delete encoded its root receipts"),
                    current_revision,
                    noops,
                )?);
            }
        }
        match &mutation.payload {
            SessionMutationPayload::Replace(replacement) => {
                let mut replacement = replacement.clone();
                replacement.revision = next;
                let old_revision = db_revision(current_revision)?;
                let next_revision = db_revision(next)?;
                let phase = environment_phase_str(replacement.environment.step().phase());
                let write = if compact {
                    let (document, fields, added) = awaken_session_contract::session_storage_patch(
                        &durable_current,
                        &replacement,
                    )
                    .map_err(corrupt)?;
                    sqlx::query(
                        "UPDATE managed_session SET aggregate_json = managed_session_pack($1, $3, $2, $6, $7),
                            revision = $3, environment_phase = $8 WHERE session_id = $1 AND scope_id = $4 AND revision = $5",
                    )
                    .bind(replacement.session_id.as_str())
                    .bind(document)
                    .bind(next_revision)
                    .bind(owner_scope)
                    .bind(old_revision)
                    .bind(fields)
                    .bind(added)
                    .bind(phase)
                    .execute(&mut *connection)
                    .await
                } else {
                    sqlx::query(
                        "UPDATE managed_session SET
                    aggregate_json = managed_session_write_document($1, $3, $2), revision = $3,
                    environment_phase = $6
                 WHERE session_id = $1 AND scope_id = $4 AND revision = $5",
                    )
                    .bind(replacement.session_id.as_str())
                    .bind(aggregate_str(&replacement)?)
                    .bind(next_revision)
                    .bind(owner_scope)
                    .bind(old_revision)
                    .bind(phase)
                    .execute(&mut *connection)
                    .await
                };
                let affected = write.map_err(storage)?.rows_affected();
                if affected != 1 {
                    return Ok((SessionMutationResult::Conflict { current_revision }, false));
                }
                Self::sync_session_indexes(
                    &mut *connection,
                    owner_scope,
                    Some(&durable_current),
                    &replacement,
                )
                .await?;
                insert_session_revision(&mut *connection, owner_scope, &replacement).await?;
            }
            SessionMutationPayload::Delete(tombstone) => {
                let affected = sqlx::query(
                    "DELETE FROM managed_session
                 WHERE session_id = $1 AND scope_id = $2 AND revision = $3",
                )
                .bind(&session_id)
                .bind(owner_scope)
                .bind(db_revision(current_revision)?)
                .execute(&mut *connection)
                .await
                .map_err(storage)?
                .rows_affected();
                if affected != 1 {
                    return Ok((SessionMutationResult::Conflict { current_revision }, false));
                }
                sqlx::query(
                    "DELETE FROM managed_session_idempotency \
                     WHERE session_id = $1 AND starts_with(idempotency_key, $2)",
                )
                .bind(&session_id)
                .bind(lease_renewal_idempotency_prefix(&session_id))
                .execute(&mut *connection)
                .await
                .map_err(storage)?;
                replay::delete_run_archives(&mut *connection, owner_scope, &session_id).await?;
                sqlx::query(
                    "INSERT INTO managed_session_tombstone
                    (session_id, scope_id, deleted_revision, deleted_at, event_admissions_json, private_content)
                 VALUES ($1, $2, $3, $4, $5, $6)",
                )
                .bind(tombstone.session_id.as_str())
                .bind(owner_scope)
                .bind(db_revision(tombstone.deleted_revision)?)
                .bind(&tombstone.deleted_at)
                .bind(deleted_admissions)
                .bind(i64::from(private_content))
                .execute(&mut *connection)
                .await
                .map_err(storage)?;
            }
            SessionMutationPayload::EventNoOp { .. } => {}
        }
        let superseded_lease_revisions: Vec<i64> =
            if is_lease_renewal_idempotency_key(&mutation.idempotency.key, &session_id) {
                sqlx::query_scalar(
                    "DELETE FROM managed_session_idempotency \
                     WHERE session_id = $1 AND starts_with(idempotency_key, $2) \
                     RETURNING committed_revision",
                )
                .bind(&session_id)
                .bind(lease_renewal_idempotency_prefix(&session_id))
                .fetch_all(&mut *connection)
                .await
                .map_err(storage)?
            } else {
                Vec::new()
            };
        let revision_prune_plan = LeaseRevisionPrunePlan::from_commit(
            is_lease_renewal_idempotency_key(&mutation.idempotency.key, &session_id),
            compact,
            next,
            &superseded_lease_revisions,
        );
        if let LeaseRevisionPrunePlan::PruneSuperseded {
            keep_current_revision,
            candidate_revisions,
        } = revision_prune_plan
        {
            sqlx::query(
                "DELETE FROM managed_session_revision r \
                 WHERE r.scope_id = $1 AND r.session_id = $2 \
                   AND r.revision = ANY($3) \
                   AND r.revision <> $4 \
                   AND NOT EXISTS ( \
                       SELECT 1 FROM managed_session_replay_point rp \
                       WHERE rp.scope_id = r.scope_id \
                         AND rp.session_id = r.session_id \
                         AND rp.revision = r.revision \
                   )",
            )
            .bind(owner_scope)
            .bind(&session_id)
            .bind(&candidate_revisions)
            .bind(db_revision(keep_current_revision)?)
            .execute(&mut *connection)
            .await
            .map_err(storage)?;
        }
        sqlx::query(
            "INSERT INTO managed_session_idempotency
            (session_id, idempotency_key, payload_hash, committed_revision, receipt_kind)
         VALUES ($1, $2, $3, $4, $5)",
        )
        .bind(&session_id)
        .bind(&mutation.idempotency.key)
        .bind(&mutation.idempotency.payload_hash)
        .bind(db_revision(next)?)
        .bind(receipt_kind_value(receipt_kind))
        .execute(&mut *connection)
        .await
        .map_err(storage)?;
        for fact in mutation.lifecycle_facts {
            sqlx::query(
                "INSERT INTO managed_lifecycle_outbox (fact_id, data) VALUES ($1, $2)
             ON CONFLICT (fact_id) DO NOTHING",
            )
            .bind(&fact.id)
            .bind(lifecycle_str(&fact))
            .execute(&mut *connection)
            .await
            .map_err(storage)?;
        }
        Ok((
            if receipt_kind == SessionCommandReceiptKind::EventNoOp {
                SessionMutationResult::AcknowledgedNoOp {
                    observed_revision: next,
                }
            } else {
                SessionMutationResult::Applied { new_revision: next }
            },
            true,
        ))
    }
}

/// Compile-time exhaustive plan coupling lease-renewal idempotency pruning with
/// `managed_session_revision` pruning so superseded lease-renewal snapshots can
/// never accumulate unboundedly while strictly preserving the current head
/// revision (and replay points in SQL).
#[must_use]
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum LeaseRevisionPrunePlan {
    NoOp,
    PruneSuperseded {
        keep_current_revision: SessionRevision,
        candidate_revisions: Vec<i64>,
    },
}

impl LeaseRevisionPrunePlan {
    pub(crate) fn from_commit(
        is_lease_renewal: bool,
        compact_storage: bool,
        current_revision: SessionRevision,
        superseded_revisions: &[i64],
    ) -> Self {
        if !is_lease_renewal || compact_storage {
            return Self::NoOp;
        }
        let current_i64 = i64::try_from(current_revision.0).ok();
        let candidate_revisions: Vec<i64> = superseded_revisions
            .iter()
            .copied()
            .filter(|rev| *rev > 0 && Some(*rev) != current_i64)
            .collect();
        if candidate_revisions.is_empty() {
            Self::NoOp
        } else {
            Self::PruneSuperseded {
                keep_current_revision: current_revision,
                candidate_revisions,
            }
        }
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod lease_prune_plan_tests {
    use super::LeaseRevisionPrunePlan;
    use awaken_session_types::SessionRevision;

    #[test]
    fn lease_revision_prune_plan_decision_table_covers_all_axes() {
        // Cause-Effect Decision Table:
        // C1=is_lease_renewal, C2=compact_storage, C3=has_valid_non_head_candidates.
        // R1: !C1 || C2 => NoOp.
        // R2: C1 && !C2 && !C3 (empty, <=0, or only head) => NoOp.
        // R3: C1 && !C2 && C3 => PruneSuperseded strictly excluding head and <=0.
        for is_lease in [false, true] {
            for compact in [false, true] {
                let plan = LeaseRevisionPrunePlan::from_commit(
                    is_lease,
                    compact,
                    SessionRevision(10),
                    &[-1, 0, 5, 8, 10],
                );
                if !is_lease || compact {
                    assert_eq!(plan, LeaseRevisionPrunePlan::NoOp);
                } else {
                    assert_eq!(
                        plan,
                        LeaseRevisionPrunePlan::PruneSuperseded {
                            keep_current_revision: SessionRevision(10),
                            candidate_revisions: vec![5, 8],
                        }
                    );
                }
            }
        }
        assert_eq!(
            LeaseRevisionPrunePlan::from_commit(true, false, SessionRevision(10), &[0, -5, 10]),
            LeaseRevisionPrunePlan::NoOp
        );
    }
}
