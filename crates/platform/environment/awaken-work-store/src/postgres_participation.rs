// @formal surface obligation=work.lease_authority_snapshot_and_owner_mutations_are_atomic
// @formal reason: The original lease owner/clock and one SQL core participate in an actual source-matched transaction.
//! Call-scoped lease access to the original PostgreSQL Work queue.
use std::sync::Arc;

use crate::{PostgresWorkQueue, storage};
use awaken_executable_environment_contract::{SessionWorkerLeaseStore, WorkQueueError};
use awaken_session_types::SessionWorkLease;
use awaken_sql_storage::{PgTransactionResource, PostgresPoolRelation};
use sqlx::Connection as _;

impl PostgresWorkQueue {
    pub fn claimed_session_leases(
        self: Arc<Self>,
        resource: Arc<PgTransactionResource>,
    ) -> Result<Arc<dyn SessionWorkerLeaseStore>, WorkQueueError> {
        match resource.source_relation(&self.pool).map_err(storage)? {
            PostgresPoolRelation::SameAllocation => Ok(Arc::new(ParticipatingLeases {
                queue: self,
                resource,
            })),
            PostgresPoolRelation::IndependentAllocation => Ok(self),
        }
    }
}
struct ParticipatingLeases {
    queue: Arc<PostgresWorkQueue>,
    resource: Arc<PgTransactionResource>,
}

impl ParticipatingLeases {
    async fn renew_session_on(
        &self,
        env_id: &str,
        session_id: &awaken_session_types::SessionId,
        worker_owner: &str,
        exact: Option<&SessionWorkLease>,
    ) -> Result<Option<SessionWorkLease>, WorkQueueError> {
        let mut connection = self
            .resource
            .borrow_same_source(&self.queue.pool)
            .await
            .map_err(storage)?;
        let mut renewal = connection.begin().await.map_err(storage)?;
        let result = crate::postgres_session_leases::renew_existing_on(
            &mut renewal,
            self.queue.clock.as_ref(),
            env_id,
            session_id,
            worker_owner,
            exact,
        )
        .await;
        match result {
            Ok((lease, changed)) => {
                renewal.commit().await.map_err(storage)?;
                if changed {
                    connection.record_completed_write().map_err(storage)?;
                }
                Ok(lease)
            }
            Err(cause) => {
                if let Err(rollback) = renewal.rollback().await {
                    return Err(storage(format!(
                        "claimed Work renewal failed: {cause}; rollback failed: {rollback}"
                    )));
                }
                Err(cause)
            }
        }
    }
}

#[async_trait::async_trait]
impl SessionWorkerLeaseStore for ParticipatingLeases {
    async fn acquire_session(
        &self,
        env_id: &str,
        session_id: &awaken_session_types::SessionId,
        worker_owner: &str,
    ) -> Result<Option<SessionWorkLease>, WorkQueueError> {
        let mut connection = self
            .resource
            .borrow_same_source(&self.queue.pool)
            .await
            .map_err(storage)?;
        // Preserve the original two owner-completion points. Insertion may
        // complete even when acquisition later returns another owner or None.
        let mut insertion = connection.begin().await.map_err(storage)?;
        let inserted = match crate::backends::insert_postgres_work_tracked_on(
            &mut insertion,
            self.queue.clock.as_ref(),
            env_id,
            "session",
            Some(session_id.as_str()),
        )
        .await
        {
            Ok(inserted) => {
                insertion.commit().await.map_err(storage)?;
                inserted
            }
            Err(cause) => {
                if let Err(rollback) = insertion.rollback().await {
                    return Err(storage(format!(
                        "claimed Work insertion failed: {cause}; rollback failed: {rollback}"
                    )));
                }
                return Err(cause);
            }
        };
        if inserted.1 {
            connection.record_completed_write().map_err(storage)?;
        }
        let mut acquisition = connection.begin().await.map_err(storage)?;
        let result = match crate::postgres_session_leases::acquire_existing_on(
            &mut acquisition,
            self.queue.clock.as_ref(),
            inserted.0,
            env_id,
            session_id,
            worker_owner,
            crate::postgres_session_leases::Admission::Claim(crate::SessionWorkClaimant::Run),
        )
        .await
        {
            Ok(result) => result,
            Err(cause) => {
                if let Err(rollback) = acquisition.rollback().await {
                    return Err(storage(format!(
                        "claimed Work acquisition failed: {cause}; rollback failed: {rollback}"
                    )));
                }
                return Err(cause);
            }
        };
        let (lease, changed) = result;
        if changed {
            acquisition.commit().await.map_err(storage)?;
            connection.record_completed_write().map_err(storage)?;
        } else {
            acquisition.rollback().await.map_err(storage)?;
        }
        Ok(lease)
    }

    async fn renew_exact_session(
        &self,
        lease: &SessionWorkLease,
    ) -> Result<Option<SessionWorkLease>, WorkQueueError> {
        self.renew_session_on(
            lease.environment_id(),
            lease.session_id(),
            lease.owner(),
            Some(lease),
        )
        .await
    }

    async fn renew_session(
        &self,
        env_id: &str,
        session_id: &awaken_session_types::SessionId,
        worker_owner: &str,
    ) -> Result<Option<SessionWorkLease>, WorkQueueError> {
        self.renew_session_on(env_id, session_id, worker_owner, None)
            .await
    }
    /// A cancelled row's terminal-control renewal reads the Work row on the
    /// claim's own source connection after renewal found no lease. Read-only:
    /// no transaction is opened and no completed write is recorded.
    async fn observe_session_work(
        &self,
        env_id: &str,
        session_id: &awaken_session_types::SessionId,
    ) -> Result<awaken_session_types::SessionWorkRowState, WorkQueueError> {
        let mut connection = self
            .resource
            .borrow_same_source(&self.queue.pool)
            .await
            .map_err(storage)?;
        observe_postgres_session_work_on(&mut connection, env_id, session_id).await
    }
    async fn release_session(&self, _: &SessionWorkLease) -> Result<bool, WorkQueueError> {
        Err(storage(
            "release is outside the claimed RealizationRenewal lease view",
        ))
    }
    async fn release_owner(&self, _: &str) -> Result<usize, WorkQueueError> {
        Err(storage(
            "owner teardown is outside the claimed RealizationRenewal lease view",
        ))
    }
    async fn acquire_preparation_session(
        &self,
        _: &str,
        _: &awaken_session_types::SessionId,
        _: &str,
    ) -> Result<Option<SessionWorkLease>, WorkQueueError> {
        Err(storage(
            "Run-free preparation is outside the claimed RealizationRenewal lease view",
        ))
    }
    async fn release_preparation_session(
        &self,
        _: &str,
        _: &awaken_session_types::SessionId,
        _: &str,
    ) -> Result<bool, WorkQueueError> {
        Err(storage(
            "Run-free preparation is outside the claimed RealizationRenewal lease view",
        ))
    }
}

/// Classify a persisted Session Work state. An unrecognised durable state
/// fails closed as held; only an absent or stopped row is retired.
pub(crate) fn classify_session_work_row(
    state: Option<String>,
) -> awaken_session_types::SessionWorkRowState {
    match state {
        None => awaken_executable_environment_contract::session_work_row_state(None),
        Some(state) => match awaken_executable_environment_contract::WorkState::from_wire(&state) {
            Some(state) => {
                awaken_executable_environment_contract::session_work_row_state(Some(state))
            }
            None => awaken_session_types::SessionWorkRowState::Held,
        },
    }
}

/// Read the Session's Work row on the caller's transaction, after the same
/// Environment lock acquisition and renewal take. Read-only.
pub async fn observe_postgres_session_work_on(
    connection: &mut sqlx::PgConnection,
    env_id: &str,
    session_id: &awaken_session_types::SessionId,
) -> Result<awaken_session_types::SessionWorkRowState, WorkQueueError> {
    let state: Option<String> = sqlx::query_scalar(
        "SELECT state FROM work_queue_item WHERE environment_id = $1 AND data_type = 'session' \
         AND data_id = $2 ORDER BY seq ASC LIMIT 1",
    )
    .bind(env_id)
    .bind(session_id.as_str())
    .fetch_optional(&mut *connection)
    .await
    .map_err(storage)?;
    Ok(classify_session_work_row(state))
}

/// Renew an existing live Session Work lease using the caller's transaction.
pub async fn renew_postgres_session_work_on(
    connection: &mut sqlx::PgConnection,
    clock: &dyn awaken_time::WallClock,
    env_id: &str,
    session_id: &awaken_session_types::SessionId,
    worker_owner: &str,
) -> Result<Option<SessionWorkLease>, WorkQueueError> {
    crate::postgres_session_leases::renew_existing_on(
        connection,
        clock,
        env_id,
        session_id,
        worker_owner,
        None,
    )
    .await
    .map(|(lease, _)| lease)
}

/// Typed renewal failure on a caller-owned PostgreSQL transaction.
/// `SerializationConflict` proves PostgreSQL aborted the `REPEATABLE READ`
/// row lock or update (`SQLSTATE 40001`) before any mutation committed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PostgresSessionWorkError {
    SerializationConflict(String),
    Work(WorkQueueError),
}

impl PostgresSessionWorkError {
    pub fn into_work_error(self) -> WorkQueueError {
        match self {
            Self::SerializationConflict(detail) => WorkQueueError::Storage(detail.into()),
            Self::Work(error) => error,
        }
    }
}

/// Renew the asserted generation inside the caller's transaction, preserving
/// typed `SQLSTATE 40001` serialization conflicts.
pub async fn renew_exact_postgres_session_work_checked(
    connection: &mut sqlx::PgConnection,
    clock: &dyn awaken_time::WallClock,
    lease: &SessionWorkLease,
) -> Result<Option<SessionWorkLease>, PostgresSessionWorkError> {
    crate::postgres_session_leases::renew_existing_checked_on(
        connection,
        clock,
        lease.environment_id(),
        lease.session_id(),
        lease.owner(),
        Some(lease),
    )
    .await
    .map(|(lease, _)| lease)
}

/// Renew the asserted generation inside the caller's transaction.
pub async fn renew_exact_postgres_session_work_on(
    connection: &mut sqlx::PgConnection,
    clock: &dyn awaken_time::WallClock,
    lease: &SessionWorkLease,
) -> Result<Option<SessionWorkLease>, WorkQueueError> {
    renew_exact_postgres_session_work_checked(connection, clock, lease)
        .await
        .map_err(PostgresSessionWorkError::into_work_error)
}
