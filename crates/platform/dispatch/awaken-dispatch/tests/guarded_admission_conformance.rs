// @formal evidence session_execution.one_physical_attempt_per_thread
//! The guarded physical-admission decision table lives in
//! `awaken_store_conformance::physical_admission`; this file supplies each
//! Dispatch backend with the Registry it is paired with in production
//! (Memory/Memory, SQLite/SQLite, PostgreSQL/PostgreSQL on one process pool).

use std::sync::Arc;

use awaken_dispatch::{
    MemoryDispatchStore, PlacementRequirements, PostgresDispatchStore, RunClaim, RunDispatch,
    SqliteDispatchStore, WorkerSnapshot,
};
use awaken_dispatch_contract::{DispatchClaims, DispatchEnqueue};
use awaken_dispatch_testkit::worker_http::activation;
use awaken_lease_testkit::ManualClock;
use awaken_store_conformance::physical_admission::assert_guarded_admission_follows_standing;
use awaken_time::WallClockExt;
use awaken_worker_registry::{
    MemoryWorkerDirectory, PostgresWorkerDirectory, SqliteWorkerDirectory,
};

async fn claim_with<S: DispatchEnqueue + DispatchClaims + ?Sized>(
    store: &S,
    tag: String,
    worker: WorkerSnapshot,
) -> RunClaim {
    let request = RunDispatch::new(activation(&tag))
        .with_placement(PlacementRequirements::remote_required())
        .with_worker_codec_requirements();
    let run_id = request.run_id().clone();
    store.enqueue(request).await.unwrap();
    RunClaim::from(
        &store
            .claim_run_compatible(&run_id, &worker, 60_000)
            .await
            .unwrap()
            .expect("a Ready incarnation claims its Run")
            .lease,
    )
}

#[tokio::test]
async fn memory_guarded_admission_follows_incarnation_standing() {
    let clock = Arc::new(ManualClock::new(10_000_000));
    let store = Arc::new(MemoryDispatchStore::new(clock.clone()));
    let directory = MemoryWorkerDirectory::new();
    assert_guarded_admission_follows_standing(
        "memory",
        store.as_ref(),
        &directory,
        || {
            let clock = clock.clone();
            async move { clock.now_ms() }
        },
        |tag, worker| {
            let store = store.clone();
            async move { claim_with(store.as_ref(), tag, worker).await }
        },
    )
    .await;
}

#[tokio::test]
async fn sqlite_guarded_admission_follows_incarnation_standing() {
    sqlite_guarded_pair(SqliteTopology::PrivateDispatch).await;
}

#[tokio::test]
async fn sqlite_independent_files_guarded_admission_follows_incarnation_standing() {
    // R1: real, distinct Dispatch/Registry files => retain the original Registry
    // transaction around Dispatch's own transaction. All eighteen standing ×
    // binding rows must have the same result as the shared-file and private pair.
    sqlite_guarded_pair(SqliteTopology::IndependentFiles).await;
}

#[tokio::test]
async fn sqlite_shared_file_guarded_admission_follows_incarnation_standing() {
    // R2: the embedded composition opens two native owners on one file. Reuse
    // the Registry transaction for Dispatch. A Dispatch that opened its own
    // writer instead would wait on the transaction this admission holds until
    // the pool's busy timeout, then report `database is locked`: every row that
    // holds authority reads Rejected instead of Applied, so the table itself
    // fails. No wall-clock budget is needed for that, and one would only
    // measure the host's IO speed (this transcript commits on every row).
    sqlite_guarded_pair(SqliteTopology::SharedFile).await;
}

#[derive(Clone, Copy)]
enum SqliteTopology {
    PrivateDispatch,
    IndependentFiles,
    SharedFile,
}

async fn sqlite_guarded_pair(topology: SqliteTopology) {
    let clock = Arc::new(ManualClock::new(10_000_000));
    let temporary = tempfile::tempdir().unwrap();
    let registry_path = temporary.path().join(match topology {
        SqliteTopology::SharedFile => "shared-process.db",
        _ => "worker-registry.db",
    });
    let (store, label) = match topology {
        SqliteTopology::PrivateDispatch => (
            SqliteDispatchStore::open_in_memory(clock.clone())
                .await
                .unwrap(),
            "sqlite",
        ),
        SqliteTopology::IndependentFiles => (
            SqliteDispatchStore::open(
                temporary.path().join("dispatch.db").to_str().unwrap(),
                clock.clone(),
            )
            .await
            .unwrap(),
            "sqlite-independent-files",
        ),
        SqliteTopology::SharedFile => (
            SqliteDispatchStore::open(registry_path.to_str().unwrap(), clock.clone())
                .await
                .unwrap(),
            "sqlite-shared-file",
        ),
    };
    let store = Arc::new(store);
    let directory = SqliteWorkerDirectory::open(registry_path).await.unwrap();
    let transcript = assert_guarded_admission_follows_standing(
        label,
        store.as_ref(),
        &directory,
        || {
            let clock = clock.clone();
            async move { clock.now_ms() }
        },
        |tag, worker| {
            let store = store.clone();
            async move { claim_with(store.as_ref(), tag, worker).await }
        },
    );
    transcript.await;
}

#[tokio::test]
async fn sqlite_separate_files_keep_the_original_guarded_admission() {
    // S2 canonical separate-file production pairing -> the same original
    // standing/binding/epoch table, retaining Registry exclusion throughout.
    let clock = Arc::new(ManualClock::new(10_000_000));
    let files = tempfile::tempdir().unwrap();
    let store = Arc::new(
        SqliteDispatchStore::open(
            files.path().join("dispatch.db").to_str().unwrap(),
            clock.clone(),
        )
        .await
        .unwrap(),
    );
    let directory = SqliteWorkerDirectory::open(files.path().join("worker-registry.db"))
        .await
        .unwrap();
    assert_guarded_admission_follows_standing(
        "sqlite-separate-files",
        store.as_ref(),
        &directory,
        || {
            let clock = clock.clone();
            async move { clock.now_ms() }
        },
        |tag, worker| {
            let store = store.clone();
            async move { claim_with(store.as_ref(), tag, worker).await }
        },
    )
    .await;
}

#[tokio::test]
async fn postgres_guarded_admission_follows_incarnation_standing() {
    // The production pairing: Registry and Dispatch on one process pool, the
    // Registry transaction carried into the admission. Database time is the
    // store clock. An absent fixture is reported by the fixture, never passed.
    let Some(url) = awaken_reliability_testkit::postgres_fixture_url() else {
        return;
    };
    let pool = awaken_reliability_testkit::postgres_fixture_pool(&url).await;
    let directory = PostgresWorkerDirectory::with_pool(pool.clone())
        .await
        .unwrap();
    let store = Arc::new(
        PostgresDispatchStore::with_pool(pool.clone())
            .await
            .unwrap(),
    );
    assert_guarded_admission_follows_standing(
        "postgres",
        store.as_ref(),
        &directory,
        || {
            let pool = pool.clone();
            async move {
                let now: i64 = sqlx::query_scalar(
                    "SELECT FLOOR(EXTRACT(EPOCH FROM clock_timestamp()) * 1000)::bigint",
                )
                .fetch_one(&pool)
                .await
                .unwrap();
                u64::try_from(now).unwrap()
            }
        },
        |tag, worker| {
            let store = store.clone();
            async move { claim_with(store.as_ref(), tag, worker).await }
        },
    )
    .await;
    pool.close().await;
}
