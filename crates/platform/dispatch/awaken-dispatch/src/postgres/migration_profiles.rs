// @formal surface requirement=store.backends.schema_and_adapter_conformance
// @formal reason: Library-only PostgreSQL release profile exporter and PgTransactionResource
// @formal reason: claimed operator-read adapter (never invoked by served HTTP routes).
use awaken_agent_contract::RunId;
use awaken_dispatch_contract::{CommitEpochGuard, DispatchError};
use awaken_scoped_migration::{
    Dialect, MigrationError, MigrationReleaseBaseline, MigrationReleaseProfile,
    current_release_profiles,
};
use sqlx::PgPool;
use std::sync::Arc;

use super::{
    BUNDLE_ID, CONVERGED_BUNDLE_ID, observe_operator_input_on_connection,
    physical_attempt_on_connection, postgres_bundles,
};

/// Read the PostgreSQL profiles of the selected published and convergence histories.
pub(super) fn postgres_migration_profiles(
    baseline: Option<&MigrationReleaseBaseline>,
) -> Result<Vec<MigrationReleaseProfile>, MigrationError> {
    let v15_checksum = baseline
        .map(|baseline| baseline.history_anchor(BUNDLE_ID, 15))
        .transpose()?
        .flatten();
    let v7_checksum = baseline
        .map(|baseline| baseline.history_anchor(CONVERGED_BUNDLE_ID, 7))
        .transpose()?
        .flatten();
    let (published, converged) = postgres_bundles(v15_checksum, v7_checksum)?;
    current_release_profiles(&[published, converged], Dialect::Postgres, baseline)
}

pub(super) fn with_claimed_operator_reads(
    guard: CommitEpochGuard,
    resource: Arc<awaken_sql_storage::PgTransactionResource>,
    pool: PgPool,
    run: RunId,
) -> CommitEpochGuard {
    let physical = {
        let resource = resource.clone();
        let pool = pool.clone();
        let run = run.clone();
        Arc::new(move || {
            let resource = resource.clone();
            let pool = pool.clone();
            let run = run.clone();
            Box::pin(async move {
                let mut connection = resource
                    .borrow_same_source(&pool)
                    .await
                    .map_err(DispatchError::unavailable)?;
                physical_attempt_on_connection(&mut connection, &run).await
            })
                as std::pin::Pin<
                    Box<
                        dyn std::future::Future<
                                Output = Result<
                                    Option<awaken_dispatch_contract::dispatch::PhysicalAttempt>,
                                    DispatchError,
                                >,
                            > + Send,
                    >,
                >
        })
    };
    let observe = Arc::new(move |message: String| {
        let resource = resource.clone();
        let pool = pool.clone();
        let run = run.clone();
        Box::pin(async move {
            let mut connection = resource
                .borrow_same_source(&pool)
                .await
                .map_err(DispatchError::unavailable)?;
            observe_operator_input_on_connection(&mut connection, &run, &message).await
        })
            as std::pin::Pin<
                Box<
                    dyn std::future::Future<
                            Output = Result<
                                awaken_dispatch_contract::SessionOperatorInputObservation,
                                DispatchError,
                            >,
                        > + Send,
                >,
            >
    });
    guard.with_operator_input_reads(physical, observe)
}
