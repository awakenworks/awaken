// @formal surface obligation=remote_worker.committed_truth_is_coordinator_owned
// @formal reason: Original authoritative PostgreSQL query and decode cores; ordinary pool wrappers and
// @formal reason: the same-owner claimed view call these exact bodies, with no execution projection.
//! `PgTransactionResource` claimed read view for library embedding (`awaken-flow` / `awaken-cloud`);
//! bypassed by `WorkerClaimPersistence::Postgres` in served binaries.
use crate::{
    ClaimedPostgresReads, Message, PostgresCommitCoordinator, RecoveryError, ResumeTicket, RunId,
    RunRecord, StateCommand, StoreError, ThreadId, TranscriptPage, TranscriptPageRequest,
    recovery_reject,
};

use super::{
    committed_messages, committed_state, latest_run_record, open_wait_for_thread, read_error,
    run_record, transcript_page,
};

impl PostgresCommitCoordinator {
    /// Select this original store for one explicitly retained transaction.
    /// Source identity is allocation-based; a closed resource is never a pool
    /// fallback. No execution projection is hydrated by this read source.
    pub fn claimed_read_source(
        self: std::sync::Arc<Self>,
        resource: std::sync::Arc<awaken_sql_storage::PgTransactionResource>,
    ) -> Result<std::sync::Arc<ClaimedPostgresReads>, RecoveryError> {
        if resource
            .source_relation(&self.pool)
            .map_err(recovery_reject)?
            != awaken_sql_storage::PostgresPoolRelation::SameAllocation
        {
            return Err(recovery_reject(
                "claimed Runtime recovery requires the original process pool allocation",
            ));
        }
        Ok(std::sync::Arc::new(crate::recovery::ClaimedPostgresReads {
            store: self,
            resource,
        }))
    }
}

impl ClaimedPostgresReads {
    // Technical read/savepoint lifecycle stays private to this original SQL
    // owner. Only the six fixed named queries below call it; no public SQL
    // callback/string executor or second query/decoding policy is exposed.
    async fn read<T: Send>(
        &self,
        query: impl for<'c> FnOnce(
            &'c mut sqlx::postgres::PgConnection,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = Result<T, StoreError>> + Send + 'c>,
        > + Send,
    ) -> Result<T, StoreError> {
        let mut connection = self
            .resource
            .borrow_same_source(&self.store.pool)
            .await
            .map_err(read_error)?;
        let mut savepoint = sqlx::Connection::begin(&mut *connection)
            .await
            .map_err(read_error)?;
        match query(&mut savepoint).await {
            Ok(value) => {
                savepoint.commit().await.map_err(read_error)?;
                Ok(value)
            }
            Err(cause) => {
                if let Err(rollback) = savepoint.rollback().await {
                    return Err(read_error(format!(
                        "claimed query failed: {cause}; rollback failed: {rollback}"
                    )));
                }
                Err(cause)
            }
        }
    }

    pub async fn authoritative_run_record(
        &self,
        run: &RunId,
    ) -> Result<Option<RunRecord>, StoreError> {
        let run = run.clone();
        self.read(move |connection| Box::pin(async move { run_record(connection, &run).await }))
            .await
    }
    pub async fn authoritative_latest_run_record(
        &self,
        thread: &ThreadId,
    ) -> Result<Option<RunRecord>, StoreError> {
        let thread = thread.clone();
        self.read(move |connection| {
            Box::pin(async move { latest_run_record(connection, &thread).await })
        })
        .await
    }
    pub async fn authoritative_open_wait_for_thread(
        &self,
        thread: &ThreadId,
    ) -> Result<Option<(RunId, ResumeTicket)>, StoreError> {
        let thread = thread.clone();
        self.read(move |connection| {
            Box::pin(async move { open_wait_for_thread(connection, &thread).await })
        })
        .await
    }
    pub async fn authoritative_committed_messages(
        &self,
        thread: &ThreadId,
    ) -> Result<Vec<Message>, StoreError> {
        let thread = thread.clone();
        self.read(move |connection| {
            Box::pin(async move { committed_messages(connection, &thread).await })
        })
        .await
    }
    pub async fn authoritative_committed_state(
        &self,
        thread: &ThreadId,
    ) -> Result<Vec<StateCommand>, StoreError> {
        let thread = thread.clone();
        self.read(move |connection| {
            Box::pin(async move { committed_state(connection, &thread).await })
        })
        .await
    }
    pub async fn authoritative_transcript_page(
        &self,
        request: &TranscriptPageRequest,
    ) -> Result<TranscriptPage, StoreError> {
        let request = request.clone();
        self.read(move |connection| {
            Box::pin(async move { transcript_page(connection, &request).await })
        })
        .await
    }
}
