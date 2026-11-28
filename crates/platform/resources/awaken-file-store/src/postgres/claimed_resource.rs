// @formal surface requirement=resource.files.resource_lifecycle
// @formal reason: PgTransactionResource claimed-scope binding for PgFileStore in library embedding;
// @formal reason: bypassed by WorkerClaimPersistence::Postgres in served binaries.
use std::sync::Arc;

use awaken_sql_storage::{
    PgConnectionBorrow, PgTransactionResource, PgTransactionResourceError, PostgresPoolRelation,
};
use sqlx::Postgres;

use super::PgFileStore;

pub(super) fn scope_error(error: PgTransactionResourceError) -> sqlx::Error {
    sqlx::Error::Protocol(error.to_string())
}

pub(super) fn prepare_claimed_store(
    store: Arc<PgFileStore>,
    resource: Option<Arc<dyn std::any::Any + Send + Sync>>,
) -> Result<Arc<PgFileStore>, PgTransactionResourceError> {
    let selected = PgTransactionResource::from_optional(resource)?;
    if let Some(existing) = &store.resource {
        existing.ensure_open()?;
        if selected
            .as_ref()
            .is_some_and(|next| !Arc::ptr_eq(existing, next))
        {
            return Err(PgTransactionResourceError::SourceMismatch);
        }
        return Ok(store);
    }
    let Some(resource) = selected else {
        return Ok(store);
    };
    // A known independent allocation keeps its own original transaction;
    // a same allocation may only borrow this resource. Both remain closed
    // after the original outer owner finishes.
    resource.source_relation(&store.pool)?;
    Ok(Arc::new(PgFileStore {
        pool: store.pool.clone(),
        resource: Some(resource),
    }))
}

pub(super) async fn borrow_claimed_connection<'a>(
    store: &'a PgFileStore,
    resource: &'a PgTransactionResource,
) -> Result<sqlx::Either<sqlx::pool::PoolConnection<Postgres>, PgConnectionBorrow<'a>>, sqlx::Error>
{
    if resource.source_relation(&store.pool).map_err(scope_error)?
        == PostgresPoolRelation::SameAllocation
    {
        return resource
            .borrow_same_source(&store.pool)
            .await
            .map(sqlx::Either::Right)
            .map_err(scope_error);
    }
    let connection = store.pool.acquire().await?;
    resource.ensure_open().map_err(scope_error)?;
    Ok(sqlx::Either::Left(connection))
}
