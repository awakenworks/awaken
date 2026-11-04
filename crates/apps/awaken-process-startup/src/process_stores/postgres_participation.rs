// @formal surface requirement=assembly.binary_roles.role_assembly
// @formal reason: Store assembly selects exact pool affinity once and composes original claim, Work, Root and recovery kernels.
//! Library-embedding `PgTransactionResource` Session persistence participant factories;
//! bypassed by `WorkerClaimPersistence::Postgres` in served binaries.
use std::sync::Arc;

use super::{ClaimedLeaseFactory, ClaimedRepositoryFactory, combine_session_persistence_sources};

pub(super) fn postgres_participation(
    resource: Option<Arc<dyn std::any::Any + Send + Sync>>,
) -> Result<
    Option<Arc<awaken_sql_storage::PgTransactionResource>>,
    awaken_runtime_contract::runs::RunError,
> {
    awaken_sql_storage::PgTransactionResource::from_optional(resource).map_err(
        |error| match error {
            awaken_sql_storage::PgTransactionResourceError::Unsupported => {
                awaken_runtime_contract::runs::RunError::classified(
                    "session_persistence_source_misconfigured",
                    error.to_string(),
                )
            }
            _ => awaken_runtime_contract::runs::RunError::unavailable(error.to_string()),
        },
    )
}

pub(super) fn postgres_repository_factory(
    original: Arc<awaken_session_store::PostgresManagedSessionRepository>,
) -> ClaimedRepositoryFactory {
    Arc::new(move |resource| match postgres_participation(resource)? {
        Some(resource) => original
            .clone()
            .claimed_repository(resource)
            .map_err(|error| {
                awaken_runtime_contract::runs::RunError::unavailable(error.to_string())
            }),
        None => Ok(original.clone() as Arc<dyn awaken_session_contract::SessionRepository>),
    })
}

pub(super) fn postgres_lease_factory(
    original: Arc<awaken_work_store::PostgresWorkQueue>,
) -> ClaimedLeaseFactory {
    Arc::new(move |resource| {
        let leases: Arc<dyn awaken_executable_environment_contract::SessionWorkerLeaseStore> =
            match postgres_participation(resource)? {
                Some(resource) => {
                    original
                        .clone()
                        .claimed_session_leases(resource)
                        .map_err(|error| {
                            awaken_runtime_contract::runs::RunError::unavailable(error.to_string())
                        })?
                }
                None => original.clone(),
            };
        Ok(awaken_environment_application::execution::session_worker_leases(leases))
    })
}

/// Compose the original claimed Session sources over already-selected stores.
///
/// This opens no store or pool. Native process openers and embedding consumers
/// share the same participant factories and complete-pair selection policy.
#[must_use]
pub fn postgres_session_persistence_sources(
    repository: Arc<awaken_session_store::PostgresManagedSessionRepository>,
    leases: Arc<awaken_work_store::PostgresWorkQueue>,
) -> Arc<dyn awaken_session_application_contract::SessionPersistenceSource> {
    combine_session_persistence_sources(
        postgres_repository_factory(repository),
        postgres_lease_factory(leases),
    )
}
