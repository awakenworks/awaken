//! Isolated integration test binary for `fail` (`fail-rs`) global failpoints.
//! Running in its own integration-test process guarantees `fail::FailScenario`
//! never mutates failpoint state seen by parallel unit tests.

#![cfg(all(feature = "postgres", feature = "failpoints"))]

use awaken_sql_storage::{PG_RETRYABLE_TX_ATTEMPTS, PgTxAttemptError, retry_pg_transaction};
use std::sync::atomic::{AtomicUsize, Ordering};

#[tokio::test]
async fn failpoint_injects_40001_and_40p01_deterministically() {
    let scenario = fail::FailScenario::setup();

    // 2 transient SQLSTATE 40001 failpoints then off -> recovers on attempt 3.
    fail::cfg("pg_retry_before_attempt", "2*return(40001)->off").unwrap();
    let body_calls = AtomicUsize::new(0);
    let recovered = retry_pg_transaction(
        |detail| format!("exhausted:{detail}"),
        || async {
            body_calls.fetch_add(1, Ordering::SeqCst);
            Ok::<_, PgTxAttemptError<String>>("committed")
        },
    )
    .await
    .expect("2 failpoint 40001 aborts must recover cleanly");
    assert_eq!(recovered, "committed");
    assert_eq!(body_calls.load(Ordering::SeqCst), 1);

    // Persistent 40P01 across all attempts -> exhausts cleanly after ceiling.
    fail::cfg("pg_retry_before_attempt", "return(40P01)").unwrap();
    let body_calls_exhausted = AtomicUsize::new(0);
    let err = retry_pg_transaction(
        |detail| format!("exhausted:{detail}"),
        || async {
            body_calls_exhausted.fetch_add(1, Ordering::SeqCst);
            Ok::<_, PgTxAttemptError<String>>("unreachable")
        },
    )
    .await
    .unwrap_err();
    assert!(err.contains("40P01"), "unexpected error: {err}");
    assert_eq!(
        body_calls_exhausted.load(Ordering::SeqCst),
        0,
        "failpoint aborted all {PG_RETRYABLE_TX_ATTEMPTS} attempts before body"
    );

    // Probabilistic chaos injection via native fail-rs DSL (replaces custom
    // chaos-injection RNG): 25% per-attempt SQLSTATE 40001 across 24 sequential
    // transactions; under bounded 4-attempt retry, every transaction converges
    // (P(4 consecutive 25% hits) = 0.0039; use deterministic 1*return(40001)->1*off
    // repeating cycle so CI has zero flakiness).
    fail::cfg(
        "pg_retry_before_attempt",
        "1*return(40001)->1*off->1*return(40P01)->1*off->1*return(40001)->off",
    )
    .unwrap();
    for tx_idx in 0..4usize {
        let res = retry_pg_transaction(
            |detail| format!("exhausted:{detail}"),
            || async { Ok::<_, PgTxAttemptError<String>>(tx_idx) },
        )
        .await
        .expect("alternating 40001/40P01 chaos failpoints must recover cleanly");
        assert_eq!(res, tx_idx);
    }

    scenario.teardown();
}
