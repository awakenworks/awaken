// @formal surface requirement=credential.lifecycle.credential_lifecycle
// @formal reason: Retained read-resource validation reuses the original PG type/lifetime checks
// @formal reason: and refuses unsupported resources before source I/O. Credential stores and Vault
// @formal reason: retain custody and policy; this product-boundary classification claims no proof.
//! Durable and encrypted adapters for Credential Vault ports.

#![forbid(unsafe_code)]

#[cfg(feature = "postgres")]
pub mod postgres;
#[cfg(any(feature = "sqlite", feature = "postgres"))]
mod rollout_receipts;
mod schema;
#[cfg(feature = "sealed-aead")]
pub mod sealed;
#[cfg(feature = "sqlite")]
pub mod sqlite;

#[cfg(feature = "postgres")]
pub use postgres::{PostgresCredentialRepo, PostgresSealedBlobStore};
pub use schema::{BUNDLE_ID, credential_bundle};
#[cfg(feature = "sealed-aead")]
pub use sealed::{SealedAeadSecretStore, generate_seal_key_hex, parse_seal_key};
#[cfg(feature = "sqlite")]
pub use sqlite::{SqliteCredentialRepo, SqliteSealedBlobStore};

#[cfg(feature = "postgres")]
/// Independent adapters still validate a retained resource before source I/O.
fn postgres_read_resource(
    resource: Option<std::sync::Arc<dyn std::any::Any + Send + Sync>>,
) -> Result<
    Option<std::sync::Arc<awaken_sql_storage::PgTransactionResource>>,
    awaken_credential_vault::CredentialError,
> {
    awaken_sql_storage::PgTransactionResource::from_optional(resource)
        .map_err(|error| awaken_credential_vault::CredentialError::Storage(error.to_string()))
}

/// The original SQLite sources are independent of the only supported retained
/// PG resource. Validate its type/lifetime without adding a SQL dependency to
/// builds that have not selected PG support.
#[cfg(feature = "sqlite")]
fn validate_independent_read(
    resource: Option<std::sync::Arc<dyn std::any::Any + Send + Sync>>,
) -> Result<(), awaken_credential_vault::CredentialError> {
    #[cfg(feature = "postgres")]
    let _ = postgres_read_resource(resource)?;
    #[cfg(not(feature = "postgres"))]
    if resource.is_some() {
        return Err(awaken_credential_vault::CredentialError::Storage(
            "unsupported retained credential read resource".into(),
        ));
    }
    Ok(())
}
