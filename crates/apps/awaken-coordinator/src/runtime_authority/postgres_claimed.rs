// @formal surface obligation=background_task.terminal_observer_reads_authoritative_committed_state_not_process_projection
// @formal surface obligation=remote_worker.committed_truth_is_coordinator_owned
// @formal surface obligation=remote_worker.stale_epoch_never_mutates_truth
// @formal reason: Coordinator-side runtime authority implementation.
//! Library-embedding `PgTransactionResource` claimed read/commit factories (`awaken-flow` /
//! `awaken-cloud`); bypassed by `WorkerClaimPersistence::Postgres` in served binaries.
use std::sync::Arc;

use awaken_dispatch_contract::ClaimedRunCommit;
use awaken_dispatch_erasure::{LocalCommitAdapter, RuntimeAuthorityError};
use awaken_runtime_contract::runs::RunError;
use awaken_store_postgres::PostgresCommitCoordinator;

use super::{PostgresClaimedRunCommit, PostgresQueries, bind_postgres_claimed_run_commits};

/// Bind the original atomic writer to the actual Dispatch and commit owners.
/// An equal database URL on another process pool is not the same source pair.
pub fn postgres_claimed_run_commits(
    dispatch: &awaken_dispatch::PostgresDispatchStore,
    commit: Arc<PostgresCommitCoordinator>,
) -> Result<Arc<dyn ClaimedRunCommit<RunError>>, RuntimeAuthorityError> {
    bind_postgres_claimed_run_commits(dispatch, commit)
        .map(|writer| writer as Arc<dyn ClaimedRunCommit<RunError>>)
}

/// Prepare the original PostgreSQL read source from the exact retained guard.
/// Both cold RuntimeAuthority and an already-open LocalCommit query policy
/// delegate here; neither opens another projection or chooses another backend.
pub fn postgres_claimed_recovery_source(
    store: Arc<PostgresCommitCoordinator>,
    guard: &dyn awaken_dispatch_contract::ClaimedBackendResource,
) -> Result<
    Arc<dyn awaken_agent_contract::thread::read::recovery::RunRecoverySource>,
    RuntimeAuthorityError,
> {
    postgres_retained_read_source(store, guard.resource_handle().clone()).map(|source| {
        source as Arc<dyn awaken_agent_contract::thread::read::recovery::RunRecoverySource>
    })
}

/// Prepare the same original store/query policy without opening or hydrating
/// an execution projection. Compositions owning their actual Runtime authority
/// reuse this factory; no downstream query or connection selection is needed.
pub fn postgres_claimed_queries_source(
    store: Arc<PostgresCommitCoordinator>,
    resource: Arc<dyn std::any::Any + Send + Sync>,
) -> Result<Arc<dyn awaken_dispatch_erasure::CommittedRunQueries>, RuntimeAuthorityError> {
    let reads = postgres_retained_read_source(store.clone(), Some(resource))?;
    Ok(Arc::new(LocalCommitAdapter::with_queries(
        store,
        PostgresQueries::Claimed(reads),
    )))
}

pub(super) fn postgres_retained_read_source(
    store: Arc<PostgresCommitCoordinator>,
    resource: Option<Arc<dyn std::any::Any + Send + Sync>>,
) -> Result<Arc<awaken_store_postgres::ClaimedPostgresReads>, RuntimeAuthorityError> {
    let resource = awaken_sql_storage::PgTransactionResource::from_optional(resource)
        .map_err(|error| RuntimeAuthorityError::misconfigured(error.to_string()))?
        .ok_or_else(|| {
            RuntimeAuthorityError::misconfigured(
                "PostgreSQL claimed reads require their original transaction resource",
            )
        })?;
    store
        .claimed_read_source(resource)
        .map_err(|error| RuntimeAuthorityError::misconfigured(error.to_string()))
}

pub(super) fn prepare_postgres_claimed_recovery(
    store: Arc<PostgresCommitCoordinator>,
    guard: &dyn awaken_dispatch_contract::ClaimedBackendResource,
) -> Result<Arc<dyn awaken_agent_contract::thread::read::recovery::RunRecoverySource>, RunError> {
    if !guard.has_resource() {
        return Ok(store);
    }
    postgres_claimed_recovery_source(store, guard)
        .map_err(awaken_dispatch_erasure::runtime_authority_error)
}

#[allow(dead_code)]
fn _keep_type_referenced(_: &PostgresClaimedRunCommit) {}
