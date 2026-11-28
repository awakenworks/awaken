// @formal surface requirement=credential.lifecycle.credential_lifecycle
// @formal reason: Private same-source PgTransactionResource credential read adapters for
// @formal reason: library embedding; bypassed by WorkerClaimPersistence::Postgres in served binaries.
use super::reads::{blob_on, source_on};
use super::{PostgresCredentialRepo, PostgresSealedBlobStore, storage};
use awaken_credential_contract::CredentialSourceId;
use awaken_credential_vault::{CredentialError, CredentialSource, SecretRef};
use sqlx::Connection as _;
use std::sync::Arc;

pub(super) struct PostgresCredentialRepoRead {
    pub(super) owner: Arc<PostgresCredentialRepo>,
    pub(super) resource: Arc<awaken_sql_storage::PgTransactionResource>,
}

pub(super) struct PostgresSealedBlobStoreRead {
    pub(super) owner: Arc<PostgresSealedBlobStore>,
    pub(super) resource: Arc<awaken_sql_storage::PgTransactionResource>,
}

async fn finish_read<T>(
    savepoint: sqlx::Transaction<'_, sqlx::Postgres>,
    result: Result<T, CredentialError>,
) -> Result<T, CredentialError> {
    if result.is_ok() {
        savepoint.commit().await.map_err(storage)?;
    } else if let Err(rollback) = savepoint.rollback().await {
        return Err(CredentialError::Storage(format!(
            "credential read failed: {}; rollback failed: {rollback}",
            result.as_ref().err().expect("negative read"),
        )));
    }
    result
}

#[async_trait::async_trait]
impl awaken_credential_vault::CredentialSourceRead for PostgresCredentialRepoRead {
    async fn get(&self, id: &CredentialSourceId) -> Result<CredentialSource, CredentialError> {
        let mut connection = self
            .resource
            .borrow_same_source(&self.owner.pool)
            .await
            .map_err(storage)?;
        let mut savepoint = connection.begin().await.map_err(storage)?;
        let result = source_on(&mut *savepoint, id).await;
        finish_read(savepoint, result).await
    }
}

#[async_trait::async_trait]
impl awaken_credential_vault::SealedBlobRead for PostgresSealedBlobStoreRead {
    async fn get_blob(&self, r: &SecretRef) -> Result<Vec<u8>, CredentialError> {
        let mut connection = self
            .resource
            .borrow_same_source(&self.owner.pool)
            .await
            .map_err(storage)?;
        let mut savepoint = connection.begin().await.map_err(storage)?;
        let result = blob_on(&mut *savepoint, r).await;
        finish_read(savepoint, result).await
    }
}

pub(super) fn prepare_source_read(
    owner: Arc<PostgresCredentialRepo>,
    resource: Option<Arc<dyn std::any::Any + Send + Sync>>,
) -> Result<Arc<dyn awaken_credential_vault::CredentialSourceRead>, CredentialError> {
    let Some(resource) = crate::postgres_read_resource(resource)? else {
        return Ok(owner);
    };
    match resource.source_relation(&owner.pool).map_err(storage)? {
        awaken_sql_storage::PostgresPoolRelation::SameAllocation => {
            Ok(std::sync::Arc::new(PostgresCredentialRepoRead {
                owner,
                resource,
            }))
        }
        awaken_sql_storage::PostgresPoolRelation::IndependentAllocation => Ok(owner),
    }
}

pub(super) fn prepare_blob_read(
    owner: Arc<PostgresSealedBlobStore>,
    resource: Option<Arc<dyn std::any::Any + Send + Sync>>,
) -> Result<Arc<dyn awaken_credential_vault::SealedBlobRead>, CredentialError> {
    let Some(resource) = crate::postgres_read_resource(resource)? else {
        return Ok(owner);
    };
    match resource.source_relation(&owner.pool).map_err(storage)? {
        awaken_sql_storage::PostgresPoolRelation::SameAllocation => {
            Ok(std::sync::Arc::new(PostgresSealedBlobStoreRead {
                owner,
                resource,
            }))
        }
        awaken_sql_storage::PostgresPoolRelation::IndependentAllocation => Ok(owner),
    }
}
