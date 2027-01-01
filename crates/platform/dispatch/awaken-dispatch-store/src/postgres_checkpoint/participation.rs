// @formal surface requirement=dispatch.durable_ingress.claim_and_delivery
// @formal reason: The original checkpoint SQL/codec owner participates in the same actual resource;
// @formal reason: the view adds no checkpoint data, claim policy, pool, receipt or recovery algorithm.
//! Call-scoped checkpoint access on the original transaction.
use super::{
    Observed, PostgresStreamCheckpointStore, StreamCheckpoint, StreamCheckpointError,
    StreamCheckpointStore, UnknownCause, storage,
};
use awaken_dispatch::store_kernel::CheckpointSourcePreparation;
use awaken_dispatch_contract::CommitEpochGuard;
use awaken_sql_storage::{PgTransactionResource, PgTransactionResourceError, PostgresPoolRelation};
use sqlx::Connection as _;
use std::sync::Arc;

impl CheckpointSourcePreparation for PostgresStreamCheckpointStore {
    fn prepare_checkpoint(
        self: Arc<Self>,
        guard: &CommitEpochGuard,
    ) -> Result<Arc<dyn StreamCheckpointStore>, StreamCheckpointError> {
        let Some(resource) = PgTransactionResource::from_optional(guard.resource_handle().clone())
            .map_err(storage)?
        else {
            return Ok(self);
        };
        if resource.source_relation(&self.pool).map_err(storage)?
            != PostgresPoolRelation::SameAllocation
        {
            return Err(storage(PgTransactionResourceError::SourceMismatch));
        }
        Ok(Arc::new(ParticipatingCheckpoint {
            owner: self,
            resource,
        }))
    }
}
struct ParticipatingCheckpoint {
    owner: Arc<PostgresStreamCheckpointStore>,
    resource: Arc<PgTransactionResource>,
}

async fn finish_write(
    savepoint: sqlx::Transaction<'_, sqlx::Postgres>,
    result: Result<u64, StreamCheckpointError>,
) -> Result<bool, StreamCheckpointError> {
    match result {
        Ok(rows) => {
            savepoint.commit().await.map_err(storage)?;
            Ok(rows > 0)
        }
        Err(error) => {
            if let Err(rollback) = savepoint.rollback().await {
                return Err(StreamCheckpointError::Storage(format!(
                    "checkpoint operation failed: {error}; rollback failed: {rollback}"
                )));
            }
            Err(error)
        }
    }
}

#[async_trait::async_trait]
impl StreamCheckpointStore for ParticipatingCheckpoint {
    async fn get(&self, run_id: &str) -> Observed<StreamCheckpoint> {
        let result = async {
            let mut connection = self
                .resource
                .borrow_same_source(&self.owner.pool)
                .await
                .map_err(storage)?;
            let mut savepoint = connection.begin().await.map_err(storage)?;
            let observed = PostgresStreamCheckpointStore::get_on(&mut savepoint, run_id).await;
            if matches!(observed, Observed::Unknown(_)) {
                savepoint.rollback().await.map_err(storage)?;
            } else {
                savepoint.commit().await.map_err(storage)?;
            }
            Ok::<_, StreamCheckpointError>(observed)
        }
        .await;
        match result {
            Ok(observed) => observed,
            Err(error) => Observed::Unknown(UnknownCause::from(error)),
        }
    }
    async fn put(&self, checkpoint: StreamCheckpoint) -> Result<(), StreamCheckpointError> {
        let mut connection = self
            .resource
            .borrow_same_source(&self.owner.pool)
            .await
            .map_err(storage)?;
        let mut savepoint = connection.begin().await.map_err(storage)?;
        let result = PostgresStreamCheckpointStore::put_count_on(&mut savepoint, checkpoint).await;
        if finish_write(savepoint, result).await? {
            connection.record_completed_write().map_err(storage)?;
        }
        Ok(())
    }
    async fn delete(&self, run_id: &str) -> Result<(), StreamCheckpointError> {
        let mut connection = self
            .resource
            .borrow_same_source(&self.owner.pool)
            .await
            .map_err(storage)?;
        let mut savepoint = connection.begin().await.map_err(storage)?;
        let result = PostgresStreamCheckpointStore::delete_count_on(&mut savepoint, run_id).await;
        if finish_write(savepoint, result).await? {
            connection.record_completed_write().map_err(storage)?;
        }
        Ok(())
    }
}
