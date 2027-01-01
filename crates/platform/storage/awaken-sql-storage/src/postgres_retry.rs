// @formal surface obligation=ingress.commit_epoch_atomic_remote_custom
// @formal reason: Shared PostgreSQL 40001/40P01 pre-commit abort retry primitive; never retries unknown transport commit outcomes.
//! Canonical PostgreSQL retryable-transaction primitive (`SQLSTATE 40001` and
//! `SQLSTATE 40P01`) and global row-lock ordering contract.
//!
//! # Global Row-Lock Ordering Contract
//! Any PostgreSQL transaction that acquires `FOR UPDATE` row locks across more
//! than one durable table MUST acquire them in this canonical order to prevent
//! cyclic deadlocks (`SQLSTATE 40P01`):
//!
//! 1. `runtime_dispatch` (dispatch claim / reservation fence)
//! 2. `managed_session` (Session root CAS / receipt fence)
//! 3. `work_queue_item` (Environment / Session Work lease)
//! 4. `thread_head` (committed Thread append)
//!
//! # Repeatable-Read Policy
//! Writable `SET TRANSACTION ISOLATION LEVEL REPEATABLE READ` transactions that
//! execute `FOR UPDATE` or `UPDATE` statements MUST execute inside
//! [`retry_pg_transaction`] (or `PgTransactionOwner::begin_repeatable_read`
//! with its bounded retry loop) so concurrent lease heartbeats (`40001`) or
//! transient deadlocks (`40P01`) never surface as spurious 500s.

/// PostgreSQL `serialization_failure` (e.g. `REPEATABLE READ` + `FOR UPDATE`
/// encountering a concurrently committed row update).
pub const PG_SQLSTATE_SERIALIZATION_FAILURE: &str = "40001";

/// PostgreSQL `deadlock_detected`.
pub const PG_SQLSTATE_DEADLOCK_DETECTED: &str = "40P01";

/// Bounded attempts for a fresh PostgreSQL transaction after a definite
/// pre-commit `40001` or `40P01` server abort.
pub const PG_RETRYABLE_TX_ATTEMPTS: usize = 4;

/// Returns `true` when `code` is a PostgreSQL SQLSTATE proving the server
/// aborted the current transaction before commit due to concurrency conflict
/// (`40001` serialization failure or `40P01` deadlock).
#[must_use]
pub fn is_pg_retryable_tx_code(code: &str) -> bool {
    matches!(
        code,
        PG_SQLSTATE_SERIALIZATION_FAILURE | PG_SQLSTATE_DEADLOCK_DETECTED
    )
}

/// Returns `true` when `error` is a PostgreSQL `40001` or `40P01` database
/// error. Transport/IO errors return `false` so unknown commit outcomes are
/// never misclassified as uncommitted conflicts.
#[must_use]
pub fn is_pg_retryable_tx_error(error: &sqlx::Error) -> bool {
    error
        .as_database_error()
        .and_then(|database| database.code())
        .is_some_and(|code| is_pg_retryable_tx_code(code.as_ref()))
}

/// Outcome of one transaction attempt inside [`retry_pg_transaction`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PgTxAttemptError<E> {
    /// PostgreSQL aborted the uncommitted transaction (`40001` or `40P01`).
    RetryableConflict(String),
    /// Non-retryable failure (stale claim fence, validation error, outage, etc.).
    Terminal(E),
}

impl<E> PgTxAttemptError<E> {
    pub fn map_terminal<U>(self, map: impl FnOnce(E) -> U) -> PgTxAttemptError<U> {
        match self {
            Self::RetryableConflict(detail) => PgTxAttemptError::RetryableConflict(detail),
            Self::Terminal(error) => PgTxAttemptError::Terminal(map(error)),
        }
    }
}

/// Classify a `sqlx::Error` from a statement or commit inside a retryable
/// transaction boundary.
pub fn classify_pg_tx_error<E>(
    error: sqlx::Error,
    map_terminal: impl FnOnce(sqlx::Error) -> E,
) -> PgTxAttemptError<E> {
    if is_pg_retryable_tx_error(&error) {
        PgTxAttemptError::RetryableConflict(error.to_string())
    } else {
        PgTxAttemptError::Terminal(map_terminal(error))
    }
}

#[cfg(feature = "failpoints")]
fn eval_pg_retry_failpoint(attempt: usize) -> Option<String> {
    fail::fail_point!("pg_retry_before_attempt", |action| {
        action
            .filter(|code| is_pg_retryable_tx_code(code.trim()))
            .map(|code| {
                format!(
                    "failpoint-injected PostgreSQL SQLSTATE {} (attempt={attempt})",
                    code.trim()
                )
            })
    });
    None
}

/// Execute `attempt_fn` with bounded exponential backoff on definite PostgreSQL
/// `SQLSTATE 40001` / `40P01` aborts. Non-retryable terminal errors (such as
/// fenced/expired claims) return immediately on attempt 1 without retrying.
pub async fn retry_pg_transaction<T, E, F, Fut>(
    exhausted: impl Fn(String) -> E,
    mut attempt_fn: F,
) -> Result<T, E>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<T, PgTxAttemptError<E>>>,
{
    for attempt in 0..PG_RETRYABLE_TX_ATTEMPTS {
        #[cfg(feature = "failpoints")]
        if let Some(detail) = eval_pg_retry_failpoint(attempt) {
            if attempt + 1 < PG_RETRYABLE_TX_ATTEMPTS {
                // awaken-allow(wait): bounded backoff after failpoint-injected
                // SQLSTATE 40001/40P01 abort before retrying in a fresh snapshot.
                tokio::time::sleep(std::time::Duration::from_millis(5 << attempt)).await;
                continue;
            }
            return Err(exhausted(detail));
        }
        match attempt_fn().await {
            Ok(value) => return Ok(value),
            Err(PgTxAttemptError::RetryableConflict(detail)) => {
                if attempt + 1 < PG_RETRYABLE_TX_ATTEMPTS {
                    // awaken-allow(wait): bounded backoff after PostgreSQL
                    // SQLSTATE 40001/40P01 aborts an uncommitted transaction
                    // before retrying in a fresh snapshot.
                    tokio::time::sleep(std::time::Duration::from_millis(5 << attempt)).await;
                    continue;
                }
                return Err(exhausted(detail));
            }
            Err(PgTxAttemptError::Terminal(error)) => return Err(error),
        }
    }
    unreachable!("PG_RETRYABLE_TX_ATTEMPTS is non-zero")
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn retryable_sqlstate_classification_matches_only_40001_and_40p01() {
        assert!(is_pg_retryable_tx_code("40001"));
        assert!(is_pg_retryable_tx_code("40P01"));
        assert!(!is_pg_retryable_tx_code("23505"));
        assert!(!is_pg_retryable_tx_code("57014"));
        assert!(!is_pg_retryable_tx_code("08006"));
    }

    #[tokio::test]
    async fn retry_pg_transaction_recovers_bounded_conflicts_and_never_retries_terminal() {
        let calls = AtomicUsize::new(0);
        let value = retry_pg_transaction(
            |detail| format!("exhausted:{detail}"),
            || async {
                if calls.fetch_add(1, Ordering::SeqCst) < 3 {
                    Err(PgTxAttemptError::RetryableConflict("40P01".into()))
                } else {
                    Ok(42usize)
                }
            },
        )
        .await
        .expect("3 transient conflicts recover on 4th attempt");
        assert_eq!(value, 42);
        assert_eq!(calls.load(Ordering::SeqCst), PG_RETRYABLE_TX_ATTEMPTS);

        let term_calls = AtomicUsize::new(0);
        let err = retry_pg_transaction(
            |detail| format!("exhausted:{detail}"),
            || async {
                term_calls.fetch_add(1, Ordering::SeqCst);
                Err::<usize, _>(PgTxAttemptError::Terminal("fenced".into()))
            },
        )
        .await
        .unwrap_err();
        assert_eq!(err, "fenced");
        assert_eq!(term_calls.load(Ordering::SeqCst), 1);
    }

    proptest! {
        #[test]
        fn proptest_retry_bounds_and_liveness(conflicts in 0usize..8usize) {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            rt.block_on(async {
                let calls = AtomicUsize::new(0);
                let result = retry_pg_transaction(
                    |detail| format!("exhausted:{detail}"),
                    || async {
                        let idx = calls.fetch_add(1, Ordering::SeqCst);
                        if idx < conflicts {
                            Err(PgTxAttemptError::RetryableConflict("40001".into()))
                        } else {
                            Ok(idx)
                        }
                    },
                )
                .await;
                if conflicts < PG_RETRYABLE_TX_ATTEMPTS {
                    prop_assert_eq!(result, Ok(conflicts));
                    prop_assert_eq!(calls.load(Ordering::SeqCst), conflicts + 1);
                } else {
                    prop_assert!(result.is_err());
                    prop_assert_eq!(calls.load(Ordering::SeqCst), PG_RETRYABLE_TX_ATTEMPTS);
                }
                Ok(())
            })?;
        }
    }
}
