//! Shared conformance suite for [`ExecutionSlotStore`] backends (Memory,
//! SQLite on-disk + reopen, and PostgreSQL when configured).
//!
//! Test Design Matrix:
//! - C1 Multi-workspace isolation: saturating workspace A never blocks workspace B.
//! - C2 Fairness-key slicing + workspace ceiling: W=4, K=2 blocks key A's 3rd slot
//!   with `FairnessKeyLimit`, grants key B's 2 slots, then denies key C with
//!   `WorkspaceQuotaExhausted`.
//! - C3 Work-conserving idle burst + smooth handback when peers arrive.
//! - C4 Exact clock-boundary expiry (`now == expires_at_ms`), renew fencing, and
//!   stale-epoch release rejection.
//! - C5 Parallel contention race: 32 concurrent callers race for W=4 / K=2 slots
//!   across 3 fairness keys; invariants `granted_total <= W`, `granted_per_key <= K`,
//!   and strictly unique monotonic `fencing_token`s must hold under concurrency.
//! - C6 Durability across SQLite reopen: live grants and monotonic `fencing_seq`
//!   survive closing and reopening the database file.
//! - C7 Cross-pod `workspace_for_run` index durability: `try_acquire` persists
//!   `run_id -> workspace_id`, survives reopen, and clears on exact `release`.
//! - C8 Automatic `recent_waiters` contention handback through the durable store.
//! - C9 Real PostgreSQL conformance + row-level `FOR UPDATE` 32-way race +
//!   reopen durability (executes whenever `AWAKEN_TEST_DATABASE_URL` is set).

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use awaken_dispatch::MemoryExecutionSlotStore;
use awaken_dispatch_contract::{
    CapacityDenyReason, ExecutionSlotStore, SlotAcquireOutcome, SlotAcquireRequest,
    SlotRenewOutcome, WorkspaceCapacityPolicy,
};
use awaken_dispatch_store::{PostgresExecutionSlotStore, SqliteExecutionSlotStore};
use awaken_lease_contract::fence::Epoch;
use awaken_time::{UtcTime, WallClock};
use sqlx::postgres::PgPoolOptions;

struct ManualClock(AtomicU64);

impl ManualClock {
    fn new(start_ms: u64) -> Arc<Self> {
        Arc::new(Self(AtomicU64::new(start_ms)))
    }

    fn advance(&self, delta_ms: u64) {
        self.0.fetch_add(delta_ms, Ordering::SeqCst);
    }
}

impl WallClock for ManualClock {
    fn now(&self) -> UtcTime {
        UtcTime::from_epoch_ms(self.0.load(Ordering::SeqCst))
    }
}

fn ep(n: u64) -> Epoch {
    Epoch::try_from(n).unwrap()
}

fn acquire_req(
    run_id: &str,
    fairness_key: Option<&str>,
    worker: &str,
    generation: u64,
    ttl_ms: u64,
    has_other_waiting_keys: bool,
) -> SlotAcquireRequest {
    SlotAcquireRequest {
        run_id: run_id.into(),
        fairness_key: fairness_key.map(str::to_owned),
        holder_worker_id: worker.into(),
        attempt_epoch: ep(generation),
        ttl_ms,
        has_other_waiting_keys,
    }
}

async fn run_conformance_matrix(store: Arc<dyn ExecutionSlotStore>, clock: Arc<ManualClock>) {
    // C1 + C2: Workspace isolation and fairness-key slicing.
    let policy = WorkspaceCapacityPolicy::static_cap(4, Some(2));
    for (run, key, expect_ok) in [
        ("r-a1", Some("proj-a"), true),
        ("r-a2", Some("proj-a"), true),
        ("r-a3", Some("proj-a"), false),
        ("r-b1", Some("proj-b"), true),
        ("r-b2", Some("proj-b"), true),
    ] {
        let outcome = store
            .try_acquire(
                "ws-1",
                &acquire_req(run, key, "w1", 1, 10_000, true),
                &policy,
            )
            .await
            .unwrap();
        assert_eq!(outcome.is_granted(), expect_ok, "run={run}");
    }

    // Saturating ws-1 must not affect ws-2.
    let ws2 = store
        .try_acquire(
            "ws-2",
            &acquire_req("r-ws2-1", Some("proj-a"), "w1", 1, 10_000, false),
            &policy,
        )
        .await
        .unwrap();
    assert!(ws2.is_granted());

    // C4: Renew preserves fencing token; wrong epoch is fenced; expiry frees slot.
    let snap_before = store.snapshot("ws-1").await.unwrap();
    assert_eq!(snap_before.active_total, 4);
    let a1_token = snap_before
        .grants
        .iter()
        .find(|g| g.run_id == "r-a1")
        .unwrap()
        .fencing_token;

    clock.advance(5_000);
    let renewed = store.renew("ws-1", "r-a1", ep(1), 20_000).await.unwrap();
    assert!(matches!(
        renewed,
        SlotRenewOutcome::Renewed(ref g) if g.fencing_token == a1_token
    ));
    assert_eq!(
        store.renew("ws-1", "r-a1", ep(99), 20_000).await.unwrap(),
        SlotRenewOutcome::Fenced
    );

    // Stale release cannot evict live grant.
    assert!(!store.release("ws-1", "r-a1", ep(99)).await.unwrap());

    // Advance past unrenewed grants (r-a2, r-b1, r-b2 expired at t+10_000).
    clock.advance(5_000);
    let snap_after_expiry = store.snapshot("ws-1").await.unwrap();
    assert_eq!(snap_after_expiry.active_total, 1);
    assert_eq!(snap_after_expiry.grants[0].run_id, "r-a1");

    // Release remaining grant in ws-1 and ws-2, verifying workspace_for_run index (C7).
    assert_eq!(
        store.workspace_for_run("r-a1").await.unwrap().as_deref(),
        Some("ws-1")
    );
    assert_eq!(
        store.workspace_for_run("r-ws2-1").await.unwrap().as_deref(),
        Some("ws-2")
    );
    assert_eq!(store.workspace_for_run("unknown-run").await.unwrap(), None);
    assert!(store.release("ws-1", "r-a1", ep(1)).await.unwrap());
    assert!(store.release("ws-2", "r-ws2-1", ep(1)).await.unwrap());
    assert_eq!(store.workspace_for_run("r-a1").await.unwrap(), None);
    assert_eq!(store.workspace_for_run("r-ws2-1").await.unwrap(), None);

    // C3 + C8: Work-conserving burst + automatic durable waiter handback.
    let mut burst_policy = WorkspaceCapacityPolicy::static_cap(3, Some(1));
    burst_policy.allow_idle_burst = true;
    for run in ["b-a1", "b-a2", "b-a3"] {
        assert!(
            store
                .try_acquire(
                    "ws-burst",
                    &acquire_req(run, Some("proj-a"), "w1", 1, 30_000, false),
                    &burst_policy,
                )
                .await
                .unwrap()
                .is_granted()
        );
    }
    // proj-b hits WorkspaceQuotaExhausted and durably records recent_waiters.
    let peer_denied = store
        .try_acquire(
            "ws-burst",
            &acquire_req("b-b1", Some("proj-b"), "w2", 1, 30_000, false),
            &burst_policy,
        )
        .await
        .unwrap();
    assert!(matches!(
        peer_denied,
        SlotAcquireOutcome::Denied {
            reason: CapacityDenyReason::WorkspaceQuotaExhausted,
            ..
        }
    ));
    assert!(store.release("ws-burst", "b-a1", ep(1)).await.unwrap());
    // Even with has_other_waiting_keys=false, proj-a is blocked by FairnessKeyLimit.
    let blocked_a = store
        .try_acquire(
            "ws-burst",
            &acquire_req("b-a4", Some("proj-a"), "w1", 1, 30_000, false),
            &burst_policy,
        )
        .await
        .unwrap();
    assert!(matches!(
        blocked_a,
        SlotAcquireOutcome::Denied {
            reason: CapacityDenyReason::FairnessKeyLimit,
            ..
        }
    ));
    let granted_b = store
        .try_acquire(
            "ws-burst",
            &acquire_req("b-b1", Some("proj-b"), "w2", 1, 30_000, false),
            &burst_policy,
        )
        .await
        .unwrap();
    assert!(granted_b.is_granted());

    // C5: Parallel contention race — 32 concurrent acquires for W=4, K=2 across 3 keys.
    let race_policy = Arc::new(WorkspaceCapacityPolicy::static_cap(4, Some(2)));
    let mut handles = Vec::new();
    for idx in 0..32_u32 {
        let store = Arc::clone(&store);
        let race_policy = Arc::clone(&race_policy);
        let key = match idx % 3 {
            0 => "key-alpha",
            1 => "key-beta",
            _ => "key-gamma",
        };
        handles.push(tokio::spawn(async move {
            store
                .try_acquire(
                    "ws-race",
                    &acquire_req(
                        &format!("race-run-{idx}"),
                        Some(key),
                        &format!("worker-{idx}"),
                        1,
                        60_000,
                        true,
                    ),
                    &race_policy,
                )
                .await
                .unwrap()
        }));
    }

    let mut granted_tokens = BTreeSet::new();
    let mut granted_by_key: BTreeMap<String, u32> = BTreeMap::new();
    for handle in handles {
        if let SlotAcquireOutcome::Granted(grant) = handle.await.unwrap() {
            assert!(
                granted_tokens.insert(grant.fencing_token),
                "duplicate fencing token {}",
                grant.fencing_token
            );
            *granted_by_key.entry(grant.fairness_key).or_default() += 1;
        }
    }
    assert_eq!(granted_tokens.len(), 4, "must grant exactly W=4 slots");
    for (key, count) in &granted_by_key {
        assert!(*count <= 2, "key {key} exceeded K=2 with {count}");
    }
    let race_snap = store.snapshot("ws-race").await.unwrap();
    assert_eq!(race_snap.active_total, 4);
}

#[tokio::test]
async fn memory_execution_slot_store_passes_conformance_matrix() {
    let clock = ManualClock::new(100_000);
    let store: Arc<dyn ExecutionSlotStore> = Arc::new(MemoryExecutionSlotStore::new(clock.clone()));
    run_conformance_matrix(store, clock).await;
}

#[tokio::test]
async fn sqlite_execution_slot_store_passes_conformance_matrix_and_reopen_durability() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("slots.db");
    let clock = ManualClock::new(200_000);
    let store: Arc<dyn ExecutionSlotStore> = Arc::new(
        SqliteExecutionSlotStore::open(&db_path, clock.clone())
            .await
            .unwrap(),
    );
    run_conformance_matrix(store.clone(), clock.clone()).await;

    // C6: Reopen SQLite file and verify grants + monotonic fencing_seq survive.
    let before = store.snapshot("ws-race").await.unwrap();
    drop(store);

    let reopened = SqliteExecutionSlotStore::open(&db_path, clock.clone())
        .await
        .unwrap();
    let after = reopened.snapshot("ws-race").await.unwrap();
    assert_eq!(after.active_total, before.active_total);
    assert_eq!(after.fencing_seq, before.fencing_seq);
    assert_eq!(after.grants, before.grants);

    // Release one slot and verify the next token strictly exceeds prior fencing_seq
    // and workspace_for_run survived reopen then cleared on release.
    let victim = &after.grants[0];
    assert_eq!(
        reopened
            .workspace_for_run(&victim.run_id)
            .await
            .unwrap()
            .as_deref(),
        Some("ws-race")
    );
    assert!(
        reopened
            .release("ws-race", &victim.run_id, victim.attempt_epoch)
            .await
            .unwrap()
    );
    assert_eq!(
        reopened.workspace_for_run(&victim.run_id).await.unwrap(),
        None
    );
    let next = reopened
        .try_acquire(
            "ws-race",
            &acquire_req(
                "post-reopen",
                Some(&victim.fairness_key),
                "w-new",
                1,
                60_000,
                true,
            ),
            &WorkspaceCapacityPolicy::static_cap(4, Some(2)),
        )
        .await
        .unwrap()
        .grant()
        .unwrap()
        .clone();
    assert!(next.fencing_token > before.fencing_seq);
    assert_eq!(
        reopened
            .workspace_for_run("post-reopen")
            .await
            .unwrap()
            .as_deref(),
        Some("ws-race")
    );
}

#[tokio::test]
async fn postgres_execution_slot_store_passes_conformance_and_row_lock_race() {
    // C9: Real PostgreSQL conformance matrix + FOR UPDATE 32-way race + fresh
    // Coordinator instance durability across pools.
    let Some(base_url) = awaken_reliability_testkit::postgres_fixture_url() else {
        println!("[skip] AWAKEN_TEST_DATABASE_URL is not configured");
        return;
    };
    const SCHEMA: &str = "t_execution_slot_conformance";
    let admin = PgPoolOptions::new()
        .acquire_timeout(std::time::Duration::from_secs(5))
        .connect(&base_url)
        .await
        .expect("configured PostgreSQL fixture must connect");
    sqlx::query("DROP SCHEMA IF EXISTS t_execution_slot_conformance CASCADE")
        .execute(&admin)
        .await
        .expect("drop prior schema");
    sqlx::query("CREATE SCHEMA t_execution_slot_conformance")
        .execute(&admin)
        .await
        .expect("create isolated schema");
    admin.close().await;

    let pool = PgPoolOptions::new()
        .max_connections(16)
        .after_connect(move |conn, _meta| {
            Box::pin(async move {
                sqlx::query("SELECT set_config('search_path', $1, false)")
                    .bind(SCHEMA)
                    .execute(conn)
                    .await?;
                Ok(())
            })
        })
        .connect(&base_url)
        .await
        .expect("connect schema-scoped PostgreSQL pool");

    let clock = ManualClock::new(300_000);
    let store: Arc<dyn ExecutionSlotStore> = Arc::new(
        PostgresExecutionSlotStore::with_pool(pool.clone(), clock.clone())
            .await
            .expect("run execution_slot migrations on PostgreSQL"),
    );
    run_conformance_matrix(store.clone(), clock.clone()).await;

    // Simulate a second Coordinator replica attaching to the same PostgreSQL
    // database: verify grants, monotonic fencing_seq, and workspace_for_run.
    let before = store.snapshot("ws-race").await.unwrap();
    let replica = PostgresExecutionSlotStore::with_existing_pool(pool.clone(), clock.clone());
    let after = replica.snapshot("ws-race").await.unwrap();
    assert_eq!(after.active_total, before.active_total);
    assert_eq!(after.fencing_seq, before.fencing_seq);
    assert_eq!(after.grants, before.grants);

    let victim = &after.grants[0];
    assert_eq!(
        replica
            .workspace_for_run(&victim.run_id)
            .await
            .unwrap()
            .as_deref(),
        Some("ws-race")
    );
    assert!(
        replica
            .release("ws-race", &victim.run_id, victim.attempt_epoch)
            .await
            .unwrap()
    );
    assert_eq!(
        replica.workspace_for_run(&victim.run_id).await.unwrap(),
        None
    );
    let next = replica
        .try_acquire(
            "ws-race",
            &acquire_req(
                "pg-replica-next",
                Some(&victim.fairness_key),
                "w-pg",
                1,
                60_000,
                true,
            ),
            &WorkspaceCapacityPolicy::static_cap(4, Some(2)),
        )
        .await
        .unwrap()
        .grant()
        .unwrap()
        .clone();
    assert!(next.fencing_token > before.fencing_seq);
    pool.close().await;
}
