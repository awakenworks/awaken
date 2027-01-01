// @formal evidence session_execution.one_physical_attempt_per_thread
//! The guarded physical-admission decision table lives in
//! `awaken_store_conformance::physical_admission`; this file supplies each
//! Dispatch backend with the Registry it is paired with in production
//! (Memory/Memory, SQLite/SQLite, PostgreSQL/PostgreSQL on one process pool).

use std::sync::Arc;

use awaken_dispatch::{
    MemoryDispatchStore, PlacementRequirements, RunClaim, RunDispatch, WorkerSnapshot,
};
use awaken_dispatch_contract::{DispatchClaims, DispatchEnqueue};
use awaken_dispatch_store::{PostgresDispatchStore, SqliteDispatchStore};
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

/// Shared cross-backend law for read-only `observe_commit_epoch`:
/// - Live matching claim returns `Some` matching `lock_commit_epoch` facts.
/// - Wrong owner or stale epoch returns `None`.
/// - Cancellation flag is reflected accurately.
/// - If a lease expires and a new owner reclaims between `observe_commit_epoch`
///   and `settle`, the stale owner's `settle` is strictly `SettleOutcome::Fenced`
///   and `observe_commit_epoch` for the stale claim immediately returns `None`.
async fn assert_observe_commit_epoch_parity_and_fenced_settle<S>(
    backend: &str,
    store: &S,
    clock: Option<&ManualClock>,
    run_tag: &str,
) where
    S: DispatchEnqueue
        + DispatchClaims
        + awaken_dispatch_contract::DispatchCommitAuthority
        + awaken_dispatch_contract::DispatchSettlement
        + awaken_dispatch_contract::DispatchAdministration
        + ?Sized,
{
    let request = RunDispatch::new(activation(run_tag));
    let run_id = request.run_id().clone();
    store.enqueue(request).await.unwrap();

    let claimed = store
        .claim_run(&run_id, "owner-a", 1_000, &Default::default())
        .await
        .unwrap()
        .expect("initial claim");
    let claim_a = RunClaim::from(&claimed.lease);

    // 1. Live claim observation matches locked guard facts.
    let observed = store
        .observe_commit_epoch(&claim_a)
        .await
        .unwrap()
        .expect("live claim must be observed");
    assert_eq!(observed.request.run_id(), &run_id, "{backend}: run_id");
    assert!(!observed.cancellation_requested, "{backend}: not cancelled");
    assert!(
        observed.permits_settlement(),
        "{backend}: permits_settlement"
    );

    // 2. Wrong owner and stale/future epoch return None.
    let wrong_owner = RunClaim {
        owner: "owner-other".into(),
        ..claim_a.clone()
    };
    assert!(
        store
            .observe_commit_epoch(&wrong_owner)
            .await
            .unwrap()
            .is_none(),
        "{backend}: wrong owner must return None"
    );
    let wrong_epoch = RunClaim {
        epoch: awaken_lease_contract::fence::Epoch::from_persisted(claim_a.epoch)
            .and_then(awaken_lease_contract::fence::Epoch::next)
            .expect("next epoch")
            .get(),
        ..claim_a.clone()
    };
    assert!(
        store
            .observe_commit_epoch(&wrong_epoch)
            .await
            .unwrap()
            .is_none(),
        "{backend}: mismatched epoch must return None"
    );

    // 3. Concurrent reclaim between observe_commit_epoch and settle:
    //    stale claim is strictly fenced by atomic settle CAS.
    if let Some(clock) = clock {
        clock.advance(2_000);
        let reclaimed = store
            .claim_run(&run_id, "owner-b", 60_000, &Default::default())
            .await
            .unwrap()
            .expect("owner-b reclaims expired lease");
        let claim_b = RunClaim::from(&reclaimed.lease);
        assert!(claim_b.epoch > claim_a.epoch, "{backend}: epoch advanced");

        // Stale owner's observe_commit_epoch now returns None and settle is Fenced!
        assert!(
            store
                .observe_commit_epoch(&claim_a)
                .await
                .unwrap()
                .is_none(),
            "{backend}: reclaimed claim must observe None for stale owner"
        );
        let stale_settle = store
            .settle(
                &run_id,
                claim_a.epoch,
                awaken_dispatch::DispatchOutcome::Done,
                &[],
            )
            .await
            .unwrap();
        assert_eq!(
            stale_settle,
            awaken_dispatch::SettleOutcome::Fenced,
            "{backend}: stale settle must be Fenced after reclaim"
        );

        // Cancel immediately revokes owner-b's lease: observe_commit_epoch returns
        // None and owner-b's settle is Fenced. Re-claiming under cancellation
        // produces claim_c with cancellation_requested == true.
        store.cancel(&run_id).await.unwrap();
        assert!(
            store
                .observe_commit_epoch(&claim_b)
                .await
                .unwrap()
                .is_none(),
            "{backend}: cancelled claim_b must be fenced immediately"
        );
        let cancelled_b_settle = store
            .settle(
                &run_id,
                claim_b.epoch,
                awaken_dispatch::DispatchOutcome::Done,
                &[],
            )
            .await
            .unwrap();
        assert_eq!(
            cancelled_b_settle,
            awaken_dispatch::SettleOutcome::Fenced,
            "{backend}: revoked claim_b settle must be Fenced"
        );
        let reclaimed_cancel = store
            .claim_run(&run_id, "owner-c", 60_000, &Default::default())
            .await
            .unwrap()
            .expect("owner-c claims cancelled run");
        let claim_c = RunClaim::from(&reclaimed_cancel.lease);
        let observed_c = store
            .observe_commit_epoch(&claim_c)
            .await
            .unwrap()
            .expect("owner-c cancellation claim is observable");
        assert!(
            observed_c.cancellation_requested,
            "{backend}: cancel flag must be observed on cancellation claim"
        );
        let live_settle = store
            .settle(
                &run_id,
                claim_c.epoch,
                awaken_dispatch::DispatchOutcome::Done,
                &[],
            )
            .await
            .unwrap();
        assert_eq!(
            live_settle,
            awaken_dispatch::SettleOutcome::Applied,
            "{backend}: live cancellation owner settles cleanly"
        );
    }
}

#[tokio::test]
async fn observe_commit_epoch_matches_across_memory_sqlite_and_postgres() {
    let mem_clock = Arc::new(ManualClock::new(10_000_000));
    let mem_store = MemoryDispatchStore::new(mem_clock.clone());
    assert_observe_commit_epoch_parity_and_fenced_settle(
        "memory",
        &mem_store,
        Some(mem_clock.as_ref()),
        "obs-mem-1",
    )
    .await;

    let files = tempfile::tempdir().unwrap();
    let sqlite_clock = Arc::new(ManualClock::new(10_000_000));
    let sqlite_store = SqliteDispatchStore::open(
        files.path().join("dispatch.db").to_str().unwrap(),
        sqlite_clock.clone(),
    )
    .await
    .unwrap();
    assert_observe_commit_epoch_parity_and_fenced_settle(
        "sqlite",
        &sqlite_store,
        Some(sqlite_clock.as_ref()),
        "obs-sqlite-1",
    )
    .await;

    if let Some(url) = awaken_reliability_testkit::postgres_fixture_url() {
        let pool = awaken_reliability_testkit::postgres_fixture_pool(&url).await;
        let pg_store = PostgresDispatchStore::with_pool(pool.clone())
            .await
            .unwrap();
        assert_observe_commit_epoch_parity_and_fenced_settle(
            "postgres", &pg_store, None, "obs-pg-1",
        )
        .await;
        pool.close().await;
    }
}
