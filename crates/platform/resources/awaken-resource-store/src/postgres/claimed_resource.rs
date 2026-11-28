// @formal surface requirement=resource.files.resource_lifecycle
// @formal reason: PgTransactionResource claimed-scope binding for PostgresResourceStore in library
// @formal reason: embedding; bypassed by WorkerClaimPersistence::Postgres in served binaries.
use std::sync::Arc;

use awaken_resource_contract::{ResourcePurgeError, ResourceReferenceIndex};
use awaken_sql_storage::{
    PgConnectionBorrow, PgTransactionResource, PgTransactionResourceError, PostgresPoolRelation,
};
use sqlx::Postgres;

use super::{PostgresResourceStore, storage};

pub(super) async fn borrow_claimed_reference_connection<'a>(
    store: &'a PostgresResourceStore,
    resource: &'a PgTransactionResource,
) -> Result<
    sqlx::Either<sqlx::pool::PoolConnection<Postgres>, PgConnectionBorrow<'a>>,
    ResourcePurgeError,
> {
    if resource.source_relation(&store.pool).map_err(storage)?
        == PostgresPoolRelation::SameAllocation
    {
        return resource
            .borrow_same_source(&store.pool)
            .await
            .map(sqlx::Either::Right)
            .map_err(storage);
    }
    let connection = store.pool.acquire().await.map_err(storage)?;
    resource.ensure_open().map_err(storage)?;
    Ok(sqlx::Either::Left(connection))
}

pub(super) fn prepare_claimed_reference_index(
    store: Arc<PostgresResourceStore>,
    resource: Option<Arc<dyn std::any::Any + Send + Sync>>,
) -> Result<Arc<dyn ResourceReferenceIndex>, ResourcePurgeError> {
    let selected = PgTransactionResource::from_optional(resource).map_err(storage)?;
    if let Some(existing) = &store.claimed_resource {
        existing.ensure_open().map_err(storage)?;
        if selected
            .as_ref()
            .is_some_and(|next| !Arc::ptr_eq(existing, next))
        {
            return Err(storage(PgTransactionResourceError::SourceMismatch));
        }
        return Ok(store);
    }
    let Some(resource) = selected else {
        return Ok(store);
    };
    resource.source_relation(&store.pool).map_err(storage)?;
    Ok(Arc::new(PostgresResourceStore {
        pool: store.pool.clone(),
        claimed_resource: Some(resource),
    }))
}
