//! Actual PostgreSQL lifecycle cases using the existing storage fixture.

// SQL source: only the existing fixed namespace/column lists or closed test identifiers
// enter format expressions; business values remain SQL bind parameters (main SQLx 0.9).
use super::{Duration, Executor as _, fixture};
use crate::{
    PgTransactionCompletion, PgTransactionOwner, PgTransactionResourceError, PostgresPoolRelation,
};
use sqlx::Connection as _;

#[test]
fn optional_resource_never_treats_unknown_as_unscoped() {
    // O1 None -> explicit original unscoped source; O2 unknown Some -> typed
    // Unsupported before a pool/RPC can be selected. Actual closed known
    // resources are covered at real completion below, including foreign pools.
    use std::sync::Arc;
    assert!(
        crate::PgTransactionResource::from_optional(None)
            .unwrap()
            .is_none()
    );
    assert!(matches!(
        crate::PgTransactionResource::from_optional(Some(Arc::new(()))),
        Err(PgTransactionResourceError::Unsupported),
    ));
}

#[cfg(test)]
#[tokio::test]
#[ignore = "requires the original explicit PostgreSQL fixture"]
async fn neutral_resource_commits_completed_writes_and_closes_retained_views() {
    // T1 read-only scope -> RR observed, rollback/release completed, closed
    // views error before Same/Independent classification. T2 inner savepoint
    // rollback -> no row/commit intent. T3 completed write -> actual outer
    // commit, even if its domain's outward result is negative. T4 separately
    // allocated same-URL observer -> explicit SourceMismatch, never fallback.
    // These are technical transaction outcomes, not domain admission evidence.
    let (observer, pool) = fixture().await;
    let table = format!("awaken_resource_completion_{}", std::process::id());
    observer
        .execute(sqlx::AssertSqlSafe(format!(
            "CREATE TABLE {table} (value BIGINT PRIMARY KEY)"
        )))
        .await
        .unwrap();
    let owner = PgTransactionOwner::begin_repeatable_read(&pool)
        .await
        .unwrap();
    let resource = owner.resource();
    assert_eq!(
        resource.source_relation(&pool.clone()).unwrap(),
        PostgresPoolRelation::SameAllocation,
        "T1"
    );
    assert_eq!(
        resource.source_relation(&observer).unwrap(),
        PostgresPoolRelation::IndependentAllocation,
        "T4"
    );
    assert!(
        matches!(
            resource.borrow_same_source(&observer).await,
            Err(PgTransactionResourceError::SourceMismatch)
        ),
        "T4"
    );
    {
        let mut connection = resource.borrow_same_source(&pool).await.unwrap();
        let isolation: String = sqlx::query_scalar("SHOW transaction_isolation")
            .fetch_one(&mut *connection)
            .await
            .unwrap();
        assert_eq!(
            isolation, "repeatable read",
            "T1 before first adapter query"
        );
        let mut operation = connection.begin().await.unwrap();
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "INSERT INTO {table} VALUES (1)"
        )))
        .execute(&mut *operation)
        .await
        .unwrap();
        operation.rollback().await.unwrap();
    }
    assert_eq!(
        owner.finish().await.unwrap(),
        PgTransactionCompletion::ReadOnlyReleased,
        "T1/T2"
    );
    assert!(matches!(
        crate::PgTransactionResource::from_optional(Some(resource.clone())),
        Err(PgTransactionResourceError::Closed),
    ));
    assert!(
        matches!(
            resource.source_relation(&observer),
            Err(PgTransactionResourceError::Closed)
        ),
        "T1 no Closed->Independent fallback"
    );
    assert!(
        matches!(
            resource.borrow_same_source(&pool).await,
            Err(PgTransactionResourceError::Closed)
        ),
        "T1 retained clone closed"
    );
    let count: i64 =
        sqlx::query_scalar(sqlx::AssertSqlSafe(format!("SELECT COUNT(*) FROM {table}")))
            .fetch_one(&observer)
            .await
            .unwrap();
    assert_eq!(count, 0, "T2 inner rollback");

    let owner = PgTransactionOwner::begin_repeatable_read(&pool)
        .await
        .unwrap();
    let resource = owner.resource();
    {
        let mut connection = resource.borrow_same_source(&pool).await.unwrap();
        let mut operation = connection.begin().await.unwrap();
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "INSERT INTO {table} VALUES (2)"
        )))
        .execute(&mut *operation)
        .await
        .unwrap();
        operation.commit().await.unwrap();
        connection.record_completed_write().unwrap();
    }
    // A retained negative domain receipt is still a successfully completed
    // write. This primitive deliberately receives no outward Result to guess it.
    assert_eq!(
        owner.finish().await.unwrap(),
        PgTransactionCompletion::Committed,
        "T3"
    );
    let values: Vec<i64> =
        sqlx::query_scalar(sqlx::AssertSqlSafe(format!("SELECT value FROM {table}")))
            .fetch_all(&observer)
            .await
            .unwrap();
    assert_eq!(values, vec![2], "T3 actual observer sees outer commit");
    assert!(
        matches!(
            resource.borrow_same_source(&pool).await,
            Err(PgTransactionResourceError::Closed)
        ),
        "T3"
    );
    observer
        .execute(sqlx::AssertSqlSafe(format!("DROP TABLE {table}")))
        .await
        .unwrap();
    pool.close().await;
    observer.close().await;
}

#[cfg(test)]
#[tokio::test]
#[ignore = "requires the original explicit PostgreSQL fixture"]
async fn owner_abort_rolls_back_even_with_an_active_borrow_and_retained_clones() {
    // A1 owner dropped while a borrower/view survives -> tentative SQL cannot
    // commit; its borrower drops the transaction before unlocking. A2 caller
    // aborts finish while it waits on that borrow -> same rollback. Clones must
    // never prolong a transaction or silently acquire the original pool again.
    // The 5s deadline bounds test orchestration/observable pool return only.
    let (observer, pool) = fixture().await;
    let table = format!("awaken_resource_abort_{}", std::process::id());
    observer
        .execute(sqlx::AssertSqlSafe(format!(
            "CREATE TABLE {table} (value BIGINT PRIMARY KEY)"
        )))
        .await
        .unwrap();
    for abort_finish in [false, true] {
        let owner = PgTransactionOwner::begin_repeatable_read(&pool)
            .await
            .unwrap();
        let resource = owner.resource();
        let retained = resource.clone();
        let mut connection = resource.borrow_same_source(&pool).await.unwrap();
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "INSERT INTO {table} VALUES (1)"
        )))
        .execute(&mut *connection)
        .await
        .unwrap();
        connection.record_completed_write().unwrap();
        if abort_finish {
            let finishing = tokio::spawn(owner.finish());
            tokio::time::timeout(Duration::from_secs(5), async {
                while retained.source_relation(&pool).is_ok() {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("A2 finish must close new borrows before waiting");
            finishing.abort();
            assert!(finishing.await.unwrap_err().is_cancelled(), "A2");
        } else {
            drop(owner);
        }
        assert!(
            matches!(
                connection.record_completed_write(),
                Err(PgTransactionResourceError::Closed)
            ),
            "A1/A2 active borrow observes abort"
        );
        drop(connection);
        assert!(
            matches!(
                retained.borrow_same_source(&pool).await,
                Err(PgTransactionResourceError::Closed)
            ),
            "A1/A2 clone cannot reopen"
        );
        let mut returned = tokio::time::timeout(Duration::from_secs(5), pool.acquire())
            .await
            .expect("A1/A2 original connection must return")
            .unwrap();
        let count: i64 =
            sqlx::query_scalar(sqlx::AssertSqlSafe(format!("SELECT COUNT(*) FROM {table}")))
                .fetch_one(&mut *returned)
                .await
                .unwrap();
        assert_eq!(count, 0, "A1/A2 tentative write rolled back");
    }
    observer
        .execute(sqlx::AssertSqlSafe(format!("DROP TABLE {table}")))
        .await
        .unwrap();
    pool.close().await;
    observer.close().await;
}

#[cfg(test)]
#[tokio::test]
#[ignore = "requires the original explicit PostgreSQL fixture"]
async fn failed_outer_commit_is_not_success_and_retained_views_stay_closed() {
    // F1 deferred FK allows the inner owner operation and completed-write
    // intent, but actual outer commit fails -> error, zero durable row, closed
    // view. No callback/observer can treat savepoint release as durable commit.
    let (observer, pool) = fixture().await;
    let parent = format!("awaken_resource_parent_{}", std::process::id());
    let child = format!("awaken_resource_child_{}", std::process::id());
    observer
        .execute(sqlx::AssertSqlSafe(format!(
            "CREATE TABLE {parent} (id BIGINT PRIMARY KEY)"
        )))
        .await
        .unwrap();
    observer
        .execute(sqlx::AssertSqlSafe(format!(
            "CREATE TABLE {child} (id BIGINT REFERENCES {parent}(id) DEFERRABLE INITIALLY DEFERRED)"
        )))
        .await
        .unwrap();
    let owner = PgTransactionOwner::begin_repeatable_read(&pool)
        .await
        .unwrap();
    let resource = owner.resource();
    {
        let mut connection = resource.borrow_same_source(&pool).await.unwrap();
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "INSERT INTO {child} VALUES (7)"
        )))
        .execute(&mut *connection)
        .await
        .unwrap();
        connection.record_completed_write().unwrap();
    }
    assert!(
        matches!(
            owner.finish().await,
            Err(PgTransactionResourceError::Database(_))
        ),
        "F1 real commit failure"
    );
    assert!(
        matches!(
            resource.borrow_same_source(&pool).await,
            Err(PgTransactionResourceError::Closed)
        ),
        "F1"
    );
    let count: i64 =
        sqlx::query_scalar(sqlx::AssertSqlSafe(format!("SELECT COUNT(*) FROM {child}")))
            .fetch_one(&observer)
            .await
            .unwrap();
    assert_eq!(count, 0, "F1 no false durable row");
    observer
        .execute(sqlx::AssertSqlSafe(format!("DROP TABLE {child}, {parent}")))
        .await
        .unwrap();
    pool.close().await;
    observer.close().await;
}

#[cfg(test)]
#[tokio::test]
#[ignore = "requires the original explicit PostgreSQL fixture"]
async fn poisoned_or_unclosed_nested_transaction_cannot_report_committed() {
    // P1 completed write + later SQL error outside an owner savepoint -> outer
    // transaction is aborted: finish must error, never misread PostgreSQL's
    // COMMIT/ROLLBACK command tag as a commit. P2 completed write + orphaned
    // nested savepoint -> depth is not the outer boundary: error and close the
    // real connection. Both retain closed views, zero rows, and pool max1 reuse.
    let (observer, pool) = fixture().await;
    let table = format!("awaken_resource_bad_completion_{}", std::process::id());
    observer
        .execute(sqlx::AssertSqlSafe(format!(
            "CREATE TABLE {table} (value BIGINT PRIMARY KEY)"
        )))
        .await
        .unwrap();
    for nested in [false, true] {
        let owner = PgTransactionOwner::begin_repeatable_read(&pool)
            .await
            .unwrap();
        let resource = owner.resource();
        {
            let mut connection = resource.borrow_same_source(&pool).await.unwrap();
            sqlx::query(sqlx::AssertSqlSafe(format!(
                "INSERT INTO {table} VALUES (1)"
            )))
            .execute(&mut *connection)
            .await
            .unwrap();
            connection.record_completed_write().unwrap();
            if nested {
                let savepoint = connection.begin().await.unwrap();
                // Deliberately violate this trusted adapter's completion duty.
                // The resource must close rather than commit only a SAVEPOINT.
                std::mem::forget(savepoint);
            } else {
                sqlx::query("SELECT 1 / 0")
                    .execute(&mut *connection)
                    .await
                    .unwrap_err();
            }
        }
        let error = owner.finish().await.unwrap_err();
        if nested {
            assert!(
                matches!(
                    error,
                    PgTransactionResourceError::InvalidTransactionDepth(2)
                ),
                "P2: {error}"
            );
        } else {
            assert!(
                matches!(error, PgTransactionResourceError::Database(_)),
                "P1: {error}"
            );
        }
        assert!(
            matches!(
                resource.source_relation(&pool),
                Err(PgTransactionResourceError::Closed)
            ),
            "P1/P2"
        );
        let mut returned = tokio::time::timeout(Duration::from_secs(5), pool.acquire())
            .await
            .expect("P1/P2 original max1 capacity returns")
            .unwrap();
        let count: i64 =
            sqlx::query_scalar(sqlx::AssertSqlSafe(format!("SELECT COUNT(*) FROM {table}")))
                .fetch_one(&mut *returned)
                .await
                .unwrap();
        assert_eq!(count, 0, "P1/P2 no durable write or false completion");
    }
    observer
        .execute(sqlx::AssertSqlSafe(format!("DROP TABLE {table}")))
        .await
        .unwrap();
    pool.close().await;
    observer.close().await;
}

#[cfg(test)]
#[tokio::test]
#[ignore = "requires the original explicit PostgreSQL fixture"]
async fn failed_savepoint_preserves_a_preceding_completed_owner_write() {
    // S1 owner A completes its write; owner B fails SQL in its own savepoint
    // and explicitly rolls it back. Effect: A commits at the real outer
    // boundary, B contributes no row, and retained views close. A failed inner
    // operation must not silently discard an already completed negative receipt
    // or Work lease. This test has no domain metadata or substitute authority.
    let (observer, pool) = fixture().await;
    let table = format!("awaken_resource_savepoint_{}", std::process::id());
    observer
        .execute(sqlx::AssertSqlSafe(format!(
            "CREATE TABLE {table} (value BIGINT PRIMARY KEY)"
        )))
        .await
        .unwrap();
    let owner = PgTransactionOwner::begin_repeatable_read(&pool)
        .await
        .unwrap();
    let resource = owner.resource();
    {
        let mut connection = resource.borrow_same_source(&pool).await.unwrap();
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "INSERT INTO {table} VALUES (1)"
        )))
        .execute(&mut *connection)
        .await
        .unwrap();
        connection.record_completed_write().unwrap();
        let mut savepoint = connection.begin().await.unwrap();
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "INSERT INTO {table} VALUES (2)"
        )))
        .execute(&mut *savepoint)
        .await
        .unwrap();
        sqlx::query("SELECT 1 / 0")
            .execute(&mut *savepoint)
            .await
            .unwrap_err();
        savepoint.rollback().await.unwrap();
    }
    assert_eq!(
        owner.finish().await.unwrap(),
        PgTransactionCompletion::Committed,
        "S1 actual outer commit"
    );
    let rows: Vec<i64> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT value FROM {table} ORDER BY value"
    )))
    .fetch_all(&observer)
    .await
    .unwrap();
    assert_eq!(rows, vec![1], "S1 preserve A only");
    assert!(
        matches!(
            resource.borrow_same_source(&pool).await,
            Err(PgTransactionResourceError::Closed)
        ),
        "S1"
    );
    observer
        .execute(sqlx::AssertSqlSafe(format!("DROP TABLE {table}")))
        .await
        .unwrap();
    pool.close().await;
    observer.close().await;
}
