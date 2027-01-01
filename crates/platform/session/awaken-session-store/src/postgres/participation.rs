// @formal surface obligation=session.owner_saved_atomically
// @formal reason: Original repository SQL/CAS cores participate in the claim owner's actual transaction;
// @formal reason: this private view adds no Session state, policy, pool, receipt or retry owner.
//! Call-scoped repository access over the original PostgreSQL owner.
use super::PostgresManagedSessionRepository;
use crate::{storage, write_not_committed};
use awaken_session_contract::{
    IdempotencyRecord, ManagedLifecycleFact, PersistedSession, SessionCreateResult,
    SessionEnvironmentPhase, SessionIdempotencyReceipt, SessionMutation, SessionMutationResult,
    SessionReconciliation, SessionRepository, SessionRepositoryError, SessionRepositoryReads,
    SessionScan,
};
use awaken_session_types::SessionId;
use awaken_sql_storage::{PgTransactionResource, PostgresPoolRelation};
use sqlx::Connection as _;
use std::sync::Arc;

impl PostgresManagedSessionRepository {
    /// Select only actual source identity. An independent repository keeps its
    /// original Arc; a closed resource is never an independent-source fallback.
    pub fn claimed_repository(
        self: Arc<Self>,
        resource: Arc<PgTransactionResource>,
    ) -> Result<Arc<dyn SessionRepository>, SessionRepositoryError> {
        match resource.source_relation(&self.pool).map_err(storage)? {
            PostgresPoolRelation::SameAllocation => Ok(Arc::new(ParticipatingRepository {
                repository: self,
                resource,
            })),
            PostgresPoolRelation::IndependentAllocation => Ok(self),
        }
    }
}

struct ParticipatingRepository {
    repository: Arc<PostgresManagedSessionRepository>,
    resource: Arc<PgTransactionResource>,
}

fn unsupported() -> SessionRepositoryError {
    SessionRepositoryError::AuthorityUnavailable(
        "operation is outside the selected claimed repository view".into(),
    )
}

// Only a completed savepoint may return a read. A read failure rolls back its
// own operation so it cannot poison a preceding completed owner write.
async fn finish_read<T>(
    savepoint: sqlx::Transaction<'_, sqlx::Postgres>,
    result: Result<T, SessionRepositoryError>,
) -> Result<T, SessionRepositoryError> {
    if result.is_ok() {
        savepoint.commit().await.map_err(storage)?;
    } else if let Err(rollback) = savepoint.rollback().await {
        return Err(SessionRepositoryError::AuthorityUnavailable(format!(
            "claimed repository read failed: {}; rollback failed: {rollback}",
            result.as_ref().err().expect("negative read")
        )));
    }
    result
}

#[async_trait::async_trait]
impl SessionRepositoryReads for ParticipatingRepository {
    async fn get(
        &self,
        session_id: &SessionId,
    ) -> Result<PersistedSession, SessionRepositoryError> {
        self.get_shared(session_id).await.map(|arc| (*arc).clone())
    }

    async fn get_shared(
        &self,
        session_id: &SessionId,
    ) -> Result<std::sync::Arc<PersistedSession>, SessionRepositoryError> {
        let mut connection = self
            .resource
            .borrow_same_source(&self.repository.pool)
            .await
            .map_err(storage)?;
        let mut savepoint = connection.begin().await.map_err(storage)?;
        let result = super::postgres_session_root_shared_on(&mut savepoint, session_id).await;
        finish_read(savepoint, result).await
    }

    async fn get_shared_with_owner(
        &self,
        session_id: &SessionId,
    ) -> Result<(String, std::sync::Arc<PersistedSession>), SessionRepositoryError> {
        let mut connection = self
            .resource
            .borrow_same_source(&self.repository.pool)
            .await
            .map_err(storage)?;
        let mut savepoint = connection.begin().await.map_err(storage)?;
        let result = async {
            let (owner_scope, aggregate_json, revision): (String, String, i64) = sqlx::query_as(
                "SELECT scope_id, managed_session_expand(session_id, revision, aggregate_json), revision
                 FROM managed_session WHERE session_id = $1",
            )
            .bind(session_id.as_str())
            .fetch_optional(&mut *savepoint)
            .await
            .map_err(storage)?
            .ok_or(SessionRepositoryError::NotFound)?;
            let session = crate::row_codec::decode_shared(crate::row_codec::EncodedSessionRow {
                aggregate_json,
                revision,
            })
            .map_err(super::corrupt)?;
            Ok((owner_scope, session))
        }
        .await;
        finish_read(savepoint, result).await
    }
    async fn owner(&self, session_id: &SessionId) -> Result<String, SessionRepositoryError> {
        let mut connection = self
            .resource
            .borrow_same_source(&self.repository.pool)
            .await
            .map_err(storage)?;
        let mut savepoint = connection.begin().await.map_err(storage)?;
        let result = PostgresManagedSessionRepository::owner_on(&mut *savepoint, session_id).await;
        finish_read(savepoint, result).await
    }
    async fn workspace_content_is_public(
        &self,
        _: &str,
        _: &SessionId,
    ) -> Result<bool, SessionRepositoryError> {
        Err(unsupported())
    }
    async fn scan(
        &self,
        _: awaken_session_contract::SessionScanQuery<'_>,
    ) -> Result<SessionScan, SessionRepositoryError> {
        Err(unsupported())
    }
    async fn deleted_event_admissions(
        &self,
        _: &str,
        _: &SessionId,
    ) -> Result<
        Option<awaken_session_contract::DeletedSessionEventAdmissions>,
        SessionRepositoryError,
    > {
        Err(unsupported())
    }
}

#[async_trait::async_trait]
impl SessionReconciliation for ParticipatingRepository {
    async fn reconciliation_scan(
        &self,
        _: Option<&awaken_session_contract::SessionScanCursor>,
    ) -> Result<SessionScan, SessionRepositoryError> {
        Err(unsupported())
    }
}

#[async_trait::async_trait]
impl SessionRepository for ParticipatingRepository {
    async fn idempotency_receipt(
        &self,
        session_id: &SessionId,
        key: &str,
    ) -> Result<Option<SessionIdempotencyReceipt>, SessionRepositoryError> {
        let mut connection = self
            .resource
            .borrow_same_source(&self.repository.pool)
            .await
            .map_err(storage)?;
        let mut savepoint = connection.begin().await.map_err(storage)?;
        let result = PostgresManagedSessionRepository::idempotency_receipt_on(
            &mut savepoint,
            session_id,
            key,
        )
        .await;
        finish_read(savepoint, result).await
    }
    async fn commit(
        &self,
        owner_scope: &str,
        mutation: SessionMutation,
    ) -> Result<SessionMutationResult, SessionRepositoryError> {
        // Validate before borrowing, as on the original owned/borrowed paths.
        // The single Main kernel returns actual write completion independently
        // of the outward receipt kind (including a newly written EventNoOp).
        let next = mutation
            .validate()
            .map_err(|error| SessionRepositoryError::InvalidMutation(error.to_string()))?;
        let mut connection = self
            .resource
            .borrow_same_source(&self.repository.pool)
            .await
            .map_err(storage)?;
        let mut savepoint = connection.begin().await.map_err(storage)?;
        let (result, completed_write) = match PostgresManagedSessionRepository::commit_validated_on(
            &mut savepoint,
            owner_scope,
            mutation,
            next,
            None,
        )
        .await
        {
            Ok(operation) => operation,
            Err(cause) => {
                if let Err(rollback) = savepoint.rollback().await {
                    return Err(SessionRepositoryError::AuthorityUnavailable(format!(
                        "claimed repository mutation failed: {cause}; rollback failed: {rollback}"
                    )));
                }
                return Err(write_not_committed(cause));
            }
        };
        if completed_write {
            savepoint.commit().await.map_err(storage)?;
            connection.record_completed_write().map_err(storage)?;
        } else {
            savepoint.rollback().await.map_err(storage)?;
        }
        // A same-transaction CAS retry cannot observe a newer RR prefix.
        // Refuse/defer before another attempt rather than pretend to reload it.
        match result {
            SessionMutationResult::Conflict { .. } => Err(SessionRepositoryError::NotApplied(
                "claimed Session CAS requires a fresh outer observation".into(),
            )),
            result => Ok(result),
        }
    }
    async fn create(
        &self,
        _: &str,
        _: PersistedSession,
        _: IdempotencyRecord,
        _: Vec<ManagedLifecycleFact>,
    ) -> Result<SessionCreateResult, SessionRepositoryError> {
        Err(unsupported())
    }
    async fn replay_create(
        &self,
        _: &str,
        _: &SessionId,
        _: &IdempotencyRecord,
    ) -> Result<Option<PersistedSession>, SessionRepositoryError> {
        Err(unsupported())
    }
    async fn count_environment_phase(
        &self,
        _: SessionEnvironmentPhase,
    ) -> Result<u64, SessionRepositoryError> {
        Err(unsupported())
    }
}
