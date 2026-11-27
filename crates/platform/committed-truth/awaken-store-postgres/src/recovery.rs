// @formal surface obligation=checkpoint.crash_preserves_durable_truth
// @formal reason: The original PG recovery SQL and decoder, shared by the pool wrapper and a caller-owned connection.
//! One PostgreSQL recovery query/decoding implementation.
// SQL source: only the existing fixed namespace/column lists or closed test identifiers
// enter format expressions; business values remain SQL bind parameters (main SQLx 0.9).
#[cfg_attr(not(test), expect(clippy::wildcard_imports))]
use super::*;

/// A call-scoped view of the original selected store, not a projection cache.
pub struct ClaimedPostgresReads {
    pub(super) store: std::sync::Arc<PostgresCommitCoordinator>,
    pub(super) resource: std::sync::Arc<awaken_sql_storage::PgTransactionResource>,
}

#[async_trait]
impl RunRecoverySource for ClaimedPostgresReads {
    async fn load_recovery(
        &self,
        _session: &ThreadId,
        thread_id: &ThreadId,
        claimed_run_id: &RunId,
        cached: Option<awaken_agent_contract::thread::read::recovery::ThreadPrefixRef>,
    ) -> Result<awaken_agent_contract::thread::read::recovery::LoadedRunRecovery, RecoveryError>
    {
        let mut connection = self
            .resource
            .borrow_same_source(&self.store.pool)
            .await
            .map_err(recovery_reject)?;
        let mut savepoint = sqlx::Connection::begin(&mut *connection)
            .await
            .map_err(recovery_reject)?;
        let loaded = match load_postgres_recovery_on(
            &mut savepoint,
            thread_id,
            claimed_run_id,
            cached,
        )
        .await
        {
            Ok(loaded) => loaded,
            Err(cause) => {
                if let Err(rollback) = savepoint.rollback().await {
                    return Err(recovery_reject(format!(
                        "recovery read failed: {cause}; rollback failed: {rollback}"
                    )));
                }
                return Err(cause);
            }
        };
        savepoint.commit().await.map_err(recovery_reject)?;
        Ok(loaded)
    }

    async fn recovery_snapshot(
        &self,
        thread_id: &ThreadId,
        claimed_run_id: &RunId,
    ) -> Result<RunRecoverySnapshot, RecoveryError> {
        match self
            .load_recovery(thread_id, thread_id, claimed_run_id, None)
            .await?
        {
            awaken_agent_contract::thread::read::recovery::LoadedRunRecovery::Full {
                snapshot,
                ..
            } => Ok(*snapshot),
            awaken_agent_contract::thread::read::recovery::LoadedRunRecovery::Reuse { .. } => Err(
                RecoveryError::Rejected("missing requested full snapshot".into()),
            ),
        }
    }
}
