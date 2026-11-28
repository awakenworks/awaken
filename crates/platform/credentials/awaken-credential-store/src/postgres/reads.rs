// @formal surface requirement=credential.lifecycle.credential_lifecycle
// @formal reason: Direct pool credential metadata and sealed-byte SQL read cores, with no
// @formal reason: credential write authority, policy, pool, key or retry algorithm.
//! Call-scoped access to the original credential metadata and sealed bytes.
// SQL source: only the existing fixed namespace/column lists or closed test identifiers
// enter format expressions; business values remain SQL bind parameters (main SQLx 0.9).
use super::{NS, PostgresCredentialRepo, PostgresSealedBlobStore, storage};
use awaken_credential_contract::CredentialSourceId;
use awaken_credential_vault::{CredentialError, CredentialSource, SecretRef};
use sqlx::{Row as _, types::Json};

#[async_trait::async_trait]
impl awaken_credential_vault::CredentialSourceRead for PostgresCredentialRepo {
    async fn get(&self, id: &CredentialSourceId) -> Result<CredentialSource, CredentialError> {
        source_on(&self.pool, id).await
    }
}

#[async_trait::async_trait]
impl awaken_credential_vault::SealedBlobRead for PostgresSealedBlobStore {
    async fn get_blob(&self, r: &SecretRef) -> Result<Vec<u8>, CredentialError> {
        blob_on(&self.pool, r).await
    }
}

pub(super) async fn source_on<'c>(
    executor: impl sqlx::Executor<'c, Database = sqlx::Postgres>,
    id: &CredentialSourceId,
) -> Result<CredentialSource, CredentialError> {
    let p = NS;
    let row = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT data FROM {p}_source WHERE id = $1"
    )))
    .bind(&id.0)
    .fetch_optional(executor)
    .await
    .map_err(storage)?;
    let row = row.ok_or_else(|| CredentialError::SourceNotFound(id.0.clone()))?;
    let Json(source): Json<CredentialSource> = row.try_get("data").map_err(storage)?;
    Ok(source)
}

pub(super) async fn blob_on<'c>(
    executor: impl sqlx::Executor<'c, Database = sqlx::Postgres>,
    r: &SecretRef,
) -> Result<Vec<u8>, CredentialError> {
    let p = NS;
    let row = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT sealed FROM {p}_secret WHERE secret_ref = $1 AND closed = 0"
    )))
    .bind(&r.0)
    .fetch_optional(executor)
    .await
    .map_err(storage)?;
    let row = row.ok_or_else(|| CredentialError::SecretNotFound(r.0.clone()))?;
    let blob: Vec<u8> = row.try_get("sealed").map_err(storage)?;
    Ok(blob)
}
