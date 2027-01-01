//! SQL storage primitives every SQL store shares: the exact unsigned BIGINT codec and,
//! with the `postgres` feature, the PostgreSQL checkout policy.
//!
//! The exact unsigned BIGINT codec is driver-independent. Every SQL storage
//! context uses its one implementation and retains its own error projection.
//! Every PostgreSQL adapter's
//! pool is built from `postgres_pool_options`, so a transaction-poisoned or
//! dead connection is retired before another borrower sees it.

mod stored_u64;

pub use stored_u64::{StoredU64, StoredU64Error};

#[cfg(feature = "postgres")]
mod postgres_retry;
#[cfg(feature = "postgres")]
pub use postgres_retry::{
    PG_RETRYABLE_TX_ATTEMPTS, PG_SQLSTATE_DEADLOCK_DETECTED, PG_SQLSTATE_SERIALIZATION_FAILURE,
    PgTxAttemptError, classify_pg_tx_error, is_pg_retryable_tx_code, is_pg_retryable_tx_error,
    retry_pg_transaction,
};
#[cfg(feature = "postgres")]
mod transaction_resource;
#[cfg(feature = "postgres")]
pub use transaction_resource::{
    PgConnectionBorrow, PgTransactionCompletion, PgTransactionOwner, PgTransactionResource,
    PgTransactionResourceError, PostgresPoolRelation, postgres_pools_share_allocation,
};

/// Default OLTP PostgreSQL session timeout guards (milliseconds).
#[cfg(feature = "postgres")]
pub const DEFAULT_OLTP_STATEMENT_TIMEOUT_MS: u64 = 15_000;
/// Default OLTP PostgreSQL lock timeout guard (milliseconds).
#[cfg(feature = "postgres")]
pub const DEFAULT_OLTP_LOCK_TIMEOUT_MS: u64 = 5_000;
/// Default OLTP PostgreSQL idle-in-transaction timeout guard (milliseconds).
#[cfg(feature = "postgres")]
pub const DEFAULT_OLTP_IDLE_IN_TX_TIMEOUT_MS: u64 = 30_000;
/// Slow SQL warning threshold (milliseconds).
#[cfg(feature = "postgres")]
pub const DEFAULT_SLOW_STATEMENT_WARN_MS: u64 = 200;

/// Apply server-side `USERSET` OLTP timeout guards (`lock_timeout < statement_timeout <
/// idle_in_transaction_session_timeout`) so runaway queries or wedged transactions
/// cannot pin pool connections or block VACUUM indefinitely.
#[cfg(feature = "postgres")]
#[must_use]
pub fn apply_oltp_session_guards(
    options: sqlx::postgres::PgConnectOptions,
) -> sqlx::postgres::PgConnectOptions {
    options.options([
        (
            "statement_timeout",
            DEFAULT_OLTP_STATEMENT_TIMEOUT_MS.to_string(),
        ),
        ("lock_timeout", DEFAULT_OLTP_LOCK_TIMEOUT_MS.to_string()),
        (
            "idle_in_transaction_session_timeout",
            DEFAULT_OLTP_IDLE_IN_TX_TIMEOUT_MS.to_string(),
        ),
    ])
}

/// Shared PostgreSQL checkout policy. Compositions select capacity; every
/// adapter receives a clone of that pool rather than another transport owner.
#[cfg(feature = "postgres")]
#[expect(
    clippy::disallowed_methods,
    reason = "the one PostgreSQL checkout policy: the builder and its connection hooks (ADR-0087)"
)]
pub fn postgres_pool_options() -> sqlx::postgres::PgPoolOptions {
    sqlx::postgres::PgPoolOptions::new()
        .acquire_timeout(std::time::Duration::from_secs(5))
        .idle_timeout(std::time::Duration::from_secs(5))
        .max_lifetime(std::time::Duration::from_secs(900))
        .test_before_acquire(false)
        .after_connect(|connection, _metadata| Box::pin(verify_postgres_checkout(connection)))
        .before_acquire(|connection, _metadata| {
            Box::pin(async move { verify_postgres_checkout(connection).await.map(|()| true) })
        })
}

#[cfg(feature = "postgres")]
async fn verify_postgres_checkout(
    connection: &mut sqlx::postgres::PgConnection,
) -> Result<(), sqlx::Error> {
    // Construction and recycled checkout share this unchanged health budget.
    // The probe owns SQL state/error semantics independently of this deadline.
    match tokio::time::timeout(
        std::time::Duration::from_millis(500),
        probe_postgres_checkout_state(connection),
    )
    .await
    {
        Ok(result) => result,
        Err(_) => Err(sqlx::Error::PoolTimedOut),
    }
}

#[cfg(feature = "postgres")]
async fn probe_postgres_checkout_state(
    connection: &mut sqlx::postgres::PgConnection,
) -> Result<(), sqlx::Error> {
    // SQLx 0.8.6 can cancel BEGIN before increasing its client-side depth.
    // Its ping drains ReadyForQuery but accepts a server transaction left open.
    // PostgreSQL permits transaction control in a top-level DO only outside
    // an explicit transaction block. This simple-protocol, no-data statement
    // therefore proves both transport liveness and clean server state in one
    // round trip. An open/aborted transaction rejects it; SQLx retires that
    // connection before another borrower can execute against the stale prefix.
    // Fresh connections run the same check so missing plpgsql USAGE fails at
    // connection construction rather than silently causing repeated reconnects.
    sqlx::Executor::execute(
        connection,
        "DO $awaken_pool$ BEGIN ROLLBACK; END $awaken_pool$",
    )
    .await
    .map(|_| ())
}

#[cfg(all(test, feature = "postgres"))]
mod postgres_tests;
