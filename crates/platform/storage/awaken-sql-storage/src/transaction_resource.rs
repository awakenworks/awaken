// @formal surface obligation=ingress.commit_epoch_atomic_remote_custom
// @formal reason: Neutral technical lifetime/completion for the original claim owner; no claim policy
// @formal reason: or domain data lives here. Real PostgreSQL lifecycle cases, not scalar proofs, own SQL behavior.
//! Explicit storage-owner access to one PostgreSQL transaction.
//!
//! No domain identity or SQL execution/routing API lives here. A resource only
//! lends its already acquired connection to a source-matched storage adapter.

use std::ops::{Deref, DerefMut};
use std::sync::{
    Arc,
    atomic::{AtomicU8, Ordering},
};

use sqlx::pool::PoolConnection;
use sqlx::postgres::PgTransactionManager;
use sqlx::{PgConnection, PgPool, Postgres};
use sqlx_core::transaction::TransactionManager as _;
use tokio::sync::{Mutex, MutexGuard};

const OPEN: u8 = 0;
const CLOSING: u8 = 1;
const CLOSED: u8 = 2;
const ABORTED: u8 = 3;

/// Actual SQLx pool allocation, not equal configuration or database identity.
#[must_use]
pub fn postgres_pools_share_allocation(left: &PgPool, right: &PgPool) -> bool {
    std::ptr::eq(left.options(), right.options())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PostgresPoolRelation {
    SameAllocation,
    IndependentAllocation,
}

#[derive(Debug, thiserror::Error)]
pub enum PgTransactionResourceError {
    #[error("unsupported PostgreSQL transaction resource")]
    Unsupported,
    #[error("PostgreSQL transaction resource is closed or aborted")]
    Closed,
    #[error("PostgreSQL transaction resource belongs to another pool allocation")]
    SourceMismatch,
    #[error(transparent)]
    Database(#[from] sqlx::Error),
    #[error("PostgreSQL outer completion requires transaction depth 1, observed {0}")]
    InvalidTransactionDepth(usize),
    #[error("PostgreSQL completion failed: {cause}; connection close also failed: {close}")]
    CompletionClose {
        cause: Box<PgTransactionResourceError>,
        close: sqlx::Error,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PgTransactionCompletion {
    Committed,
    ReadOnlyReleased,
}

struct ConnectionState {
    connection: Option<PoolConnection<Postgres>>,
    completed_write: bool,
}

/// A borrowed view cannot finish this transaction or reopen it after closure.
pub struct PgTransactionResource {
    pool: PgPool,
    phase: AtomicU8,
    state: Mutex<ConnectionState>,
}

/// The sole completion owner. Dropping it aborts even while views are retained.
pub struct PgTransactionOwner {
    resource: Arc<PgTransactionResource>,
}

impl PgTransactionOwner {
    /// Select isolation before the first query. The resource is read/write so
    /// original storage owners may explicitly participate in its transaction.
    pub async fn begin_repeatable_read(pool: &PgPool) -> Result<Self, PgTransactionResourceError> {
        let connection = pool.acquire().await?;
        let owner = Self {
            resource: Arc::new(PgTransactionResource {
                pool: pool.clone(),
                phase: AtomicU8::new(OPEN),
                state: Mutex::new(ConnectionState {
                    connection: Some(connection),
                    completed_write: false,
                }),
            }),
        };
        {
            let mut connection = owner.resource.borrow_same_source(pool).await?;
            // Reuse SQLx's original transaction algorithm. The resource owns
            // cancellation/close, so failure during BEGIN cannot return a dirty
            // connection while retained views still exist.
            PgTransactionManager::begin(&mut connection, None).await?;
            // awaken-allow(writable-repeatable-read): PgTransactionOwner callers retry SQLSTATE 40001/40P01 in a fresh owner.
            sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ")
                .execute(&mut *connection)
                .await?;
        }
        Ok(owner)
    }

    #[must_use]
    pub fn resource(&self) -> Arc<PgTransactionResource> {
        self.resource.clone()
    }

    /// Finish completed owner writes, including a durable negative receipt.
    /// The outward domain Result is deliberately not an input to this decision.
    /// An error from COMMIT is uncertainty, never a certificate of non-commit.
    pub async fn finish(self) -> Result<PgTransactionCompletion, PgTransactionResourceError> {
        self.resource
            .phase
            .compare_exchange(OPEN, CLOSING, Ordering::AcqRel, Ordering::Acquire)
            .map_err(|_| PgTransactionResourceError::Closed)?;
        let mut state = self.resource.state.lock().await;
        let connection = state
            .connection
            .take()
            .ok_or(PgTransactionResourceError::Closed)?;
        let write = state.completed_write;
        drop(state);
        let mut finishing = FinishingConnection(Some(connection));
        let depth = PgTransactionManager::get_transaction_depth(finishing.connection());
        let result = if depth != 1 {
            Err(PgTransactionResourceError::InvalidTransactionDepth(depth))
        } else if write {
            // An aborted PostgreSQL transaction can answer COMMIT with a
            // ROLLBACK command tag, which SQLx's manager does not classify.
            // Prove usability before the sole actual outer commit; no adapter
            // query can interleave while this owned connection is finishing.
            match sqlx::query("SELECT 1")
                .execute(finishing.connection())
                .await
            {
                Ok(_) => PgTransactionManager::commit(finishing.connection())
                    .await
                    .map(|()| PgTransactionCompletion::Committed)
                    .map_err(Into::into),
                Err(error) => Err(PgTransactionResourceError::Database(error)),
            }
        } else {
            PgTransactionManager::rollback(finishing.connection())
                .await
                .map(|()| PgTransactionCompletion::ReadOnlyReleased)
                .map_err(Into::into)
        };
        match result {
            Ok(completion) => {
                self.resource.phase.store(CLOSED, Ordering::Release);
                finishing.return_to_pool();
                Ok(completion)
            }
            Err(cause) => {
                // An anomalous depth, poisoned transaction or uncertain COMMIT
                // must not re-enter the pool with ambiguous SQLx state.
                let close = finishing.take().close().await;
                self.resource.phase.store(CLOSED, Ordering::Release);
                match close {
                    Ok(()) => Err(cause),
                    Err(close) => Err(PgTransactionResourceError::CompletionClose {
                        cause: Box::new(cause),
                        close,
                    }),
                }
            }
        }
    }
}

fn discard_connection(mut connection: Option<PoolConnection<Postgres>>) {
    if let Some(connection) = connection.as_mut() {
        connection.close_on_drop();
    }
    drop(connection);
}

/// Only the technical outer completion owns this value. Cancellation closes
/// the real connection instead of returning an in-flight transaction to a pool.
struct FinishingConnection(Option<PoolConnection<Postgres>>);
impl FinishingConnection {
    fn connection(&mut self) -> &mut PgConnection {
        self.0.as_mut().expect("finishing connection remains owned")
    }
    fn take(&mut self) -> PoolConnection<Postgres> {
        self.0.take().expect("finishing connection remains owned")
    }
    fn return_to_pool(mut self) {
        drop(self.0.take());
    }
}
impl Drop for FinishingConnection {
    fn drop(&mut self) {
        discard_connection(self.0.take());
    }
}

impl Drop for PgTransactionOwner {
    fn drop(&mut self) {
        self.resource.abort();
    }
}

impl PgTransactionResource {
    /// Decode the one opaque storage resource and validate its lifetime before
    /// an independent source is selected. None retains ordinary unscoped I/O;
    /// unknown or closed never means permission to fall back to a pool/RPC.
    pub fn from_optional(
        resource: Option<Arc<dyn std::any::Any + Send + Sync>>,
    ) -> Result<Option<Arc<Self>>, PgTransactionResourceError> {
        resource
            .map(|resource| {
                let resource = resource
                    .downcast::<Self>()
                    .map_err(|_| PgTransactionResourceError::Unsupported)?;
                resource.ensure_open()?;
                Ok(resource)
            })
            .transpose()
    }

    pub fn ensure_open(&self) -> Result<(), PgTransactionResourceError> {
        if self.phase.load(Ordering::Acquire) == OPEN {
            Ok(())
        } else {
            Err(PgTransactionResourceError::Closed)
        }
    }

    /// Closed is an error before source classification: a stale view cannot
    /// reinterpret a closed resource as permission to acquire an independent pool.
    pub fn source_relation(
        &self,
        pool: &PgPool,
    ) -> Result<PostgresPoolRelation, PgTransactionResourceError> {
        self.ensure_open()?;
        Ok(if postgres_pools_share_allocation(&self.pool, pool) {
            PostgresPoolRelation::SameAllocation
        } else {
            PostgresPoolRelation::IndependentAllocation
        })
    }

    /// Trusted storage adapters receive only the held connection. An independent
    /// source is explicit, never an instruction to perform fallback I/O.
    pub async fn borrow_same_source(
        &self,
        pool: &PgPool,
    ) -> Result<PgConnectionBorrow<'_>, PgTransactionResourceError> {
        if self.source_relation(pool)? != PostgresPoolRelation::SameAllocation {
            return Err(PgTransactionResourceError::SourceMismatch);
        }
        let state = self.state.lock().await;
        self.ensure_open()?;
        if state.connection.is_none() {
            return Err(PgTransactionResourceError::Closed);
        }
        Ok(PgConnectionBorrow {
            resource: self,
            state,
        })
    }

    fn abort(&self) {
        let old = self
            .phase
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |phase| {
                if phase == CLOSED || phase == ABORTED {
                    None
                } else {
                    Some(ABORTED)
                }
            });
        if old.is_err() {
            return;
        }
        if let Ok(mut state) = self.state.try_lock() {
            discard_connection(state.connection.take());
        }
        // An active borrow observes ABORTED on Drop and removes the transaction
        // before unlocking. No spawned cleanup task or ambient lookup is needed.
    }
}

pub struct PgConnectionBorrow<'a> {
    resource: &'a PgTransactionResource,
    state: MutexGuard<'a, ConnectionState>,
}

impl PgConnectionBorrow<'_> {
    /// Called only after an original owner's complete SQL operation succeeds.
    /// Savepoint release alone is not the durable outer completion boundary.
    pub fn record_completed_write(&mut self) -> Result<(), PgTransactionResourceError> {
        self.resource.ensure_open()?;
        self.state.completed_write = true;
        Ok(())
    }
}

impl Deref for PgConnectionBorrow<'_> {
    type Target = PgConnection;
    fn deref(&self) -> &Self::Target {
        self.state
            .connection
            .as_ref()
            .expect("an open borrow retains its transaction")
    }
}

impl DerefMut for PgConnectionBorrow<'_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.state
            .connection
            .as_mut()
            .expect("an open borrow retains its transaction")
    }
}

impl Drop for PgConnectionBorrow<'_> {
    fn drop(&mut self) {
        if self.resource.phase.load(Ordering::Acquire) == ABORTED {
            discard_connection(self.state.connection.take());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn pool_identity_is_allocation_not_equal_connection_options() {
        // I1 clone of the actual pool -> same allocation. I2 independent pool
        // built from exactly the same options -> independent, even before any
        // connection exists. No URL normalization or network probe decides it.
        let options = "postgres://resource.invalid/database"
            .parse::<sqlx::postgres::PgConnectOptions>()
            .unwrap();
        let pool = crate::postgres_pool_options()
            .max_connections(1)
            .connect_lazy_with(options.clone());
        let other = crate::postgres_pool_options()
            .max_connections(1)
            .connect_lazy_with(options);
        assert!(postgres_pools_share_allocation(&pool, &pool.clone()), "I1");
        assert!(!postgres_pools_share_allocation(&pool, &other), "I2");
        pool.close().await;
        other.close().await;
    }
}
