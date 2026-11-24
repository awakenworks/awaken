use crate::tests::{
    FaultingSessionRepository, NoopRuntime, application_with_persistence, create, persisted,
};
use crate::{SessionActivityError, SessionPersistence};
use awaken_session_types::SessionId;
use std::sync::Arc;
use {
    crate::SessionStore, awaken_session_contract::LifecycleOutbox as _,
    awaken_session_contract::SessionRepositoryReads as _,
};

#[tokio::test]
async fn activity_settlement_owner_survives_app_drop_and_root_cas_faults() {
    // Causes: C1 retain the existing Lifecycle after dropping its App; C2 the
    // same real SQLite CAS fails before commit or reports Conflict after commit;
    // C3 retry the original epoch and then advance the same selected Clock.
    // Effects: E1 C1 still settles without App/Runtime discovery; E2 precommit
    // failure preserves the exact root/outbox; E3 response-loss retry converges
    // to one close; E4 later exact replay preserves its original interval/fact.
    // | Rule | C2 | first result | durable effect | exact retry |
    // |---|---|---|---|---|
    // | L1 | precommit unavailable | typed Unavailable | unchanged | one close |
    // | L2 | committed response loss | original bounded readback succeeds | one close | stutter |
    // Fixture scope: original persisted() legacy data enters the real SQLite
    // Store. This is command ownership/retry, not public Create or physical Run
    // qualification. Clock assertions retain stamps, not callback/read counts.
    // Both one-shot faults must be consumed; this does not force three-conflict
    // exhaustion or count Notify callbacks. Durable Outbox remains authority.
    for fault in ["before", "after"] {
        let id = SessionId::from(format!("lifecycle-settlement-{fault}"));
        let inner = Arc::new(
            awaken_session_store::SqliteManagedSessionRepository::open_in_memory()
                .await
                .unwrap(),
        );
        let faulting = Arc::new(FaultingSessionRepository::new(inner.clone()));
        create(inner.as_ref(), persisted(id.as_str(), false, "idle")).await;
        let repository: Arc<dyn SessionStore> = faulting.clone();
        let clock = Arc::new(awaken_lease_testkit::ManualClock::new(100));
        let app = Arc::new(application_with_persistence(
            Arc::new(NoopRuntime),
            SessionPersistence::new(repository, clock.clone()),
        ));
        let active = app
            .activities
            .begin_activity(&id)
            .await
            .expect("L1/L2 real activity");
        let before = inner.get(&id).await.unwrap();
        let before_outbox = serde_json::to_value(inner.pending_lifecycle().await.unwrap()).unwrap();
        let original_interval = before
            .running_interval
            .as_ref()
            .unwrap()
            .interval_id
            .clone();
        let owner = app.lifecycle();
        let original_app = Arc::downgrade(&app);
        drop(app);
        assert!(original_app.upgrade().is_none(), "C1 no App back-reference");
        if fault == "before" {
            faulting.fail_once("settle-activity");
        } else {
            faulting.commit_then_conflict_once("settle-activity");
        }
        clock.set(500);
        let first = owner
            .settle_activity_observed(&id, active.activity_epoch, None)
            .await;
        let closed = if fault == "before" {
            let error = first.expect_err("L1 original precommit refusal");
            assert!(
                matches!(&error, SessionActivityError::Unavailable(_)),
                "L1: {error}"
            );
            assert!(
                error.to_string().contains("injected root-CAS outage"),
                "L1 exact fault"
            );
            assert_eq!(
                inner.get(&id).await.unwrap(),
                before,
                "L1/E2 root unchanged"
            );
            assert_eq!(
                serde_json::to_value(inner.pending_lifecycle().await.unwrap()).unwrap(),
                before_outbox,
                "L1/E2 no durable fact before successful CAS"
            );
            owner
                .settle_activity_observed(&id, active.activity_epoch, None)
                .await
                .expect("L1 exact retry")
        } else {
            first.expect("L2 original committed-response-loss readback")
        };
        assert!(
            faulting.fail_operation_once.lock().unwrap().is_none(),
            "L1 fault reached"
        );
        assert!(
            faulting.conflict_operation_once.lock().unwrap().is_none(),
            "L2 fault reached"
        );
        assert_eq!(closed.execution.as_str(), "idle", "E1/E3");
        assert!(closed.active_activity_epochs.is_empty(), "E3");
        assert!(closed.running_interval.is_none(), "E3");
        assert_eq!(closed.revision.0, before.revision.0 + 1, "E3 one root CAS");
        assert_eq!(closed.closed_runtime_intervals.len(), 1, "E3");
        assert_eq!(
            closed.closed_runtime_intervals[0].interval_id, original_interval,
            "E3"
        );
        assert_eq!(
            closed.closed_runtime_intervals[0].ended_at_unix_ms, 500,
            "same Clock"
        );
        let facts = inner.pending_lifecycle().await.unwrap();
        assert_eq!(
            facts
                .iter()
                .filter(|f| f.object_id == id.as_str() && f.runtime_interval.is_some())
                .count(),
            1,
            "E3 one outbox interval fact"
        );
        let durable_facts = serde_json::to_value(facts).unwrap();
        clock.set(900);
        assert_eq!(
            owner
                .settle_activity_observed(&id, active.activity_epoch, None)
                .await
                .unwrap(),
            closed,
            "E4 exact replay"
        );
        assert_eq!(
            serde_json::to_value(inner.pending_lifecycle().await.unwrap()).unwrap(),
            durable_facts,
            "E4 unchanged durable fact after later Clock"
        );
    }
}

#[tokio::test]
#[ignore = "requires a dedicated local PostgreSQL database with compact writes enabled"]
#[expect(
    clippy::disallowed_methods,
    reason = "the benchmark needs its explicitly prepared namespace"
)]
async fn postgres_activity_application_latency() {
    // P1 history size changes, current active membership and operation inputs
    // stay fixed. P2 each admitted operation is settled through the Lifecycle
    // with the exact epoch and emits one interval. P3 no provider/model timing
    // is included. An old revision can run this identical measurement source.
    use awaken_session_contract::SessionRuntimeInterval;
    use awaken_session_types::SessionRevision;
    use std::time::{Duration, Instant};

    let url =
        std::env::var("AWAKEN_SESSION_LATENCY_DATABASE_URL").expect("compact latency fixture URL");
    let repository = Arc::new(
        awaken_session_store::PostgresManagedSessionRepository::connect(&url)
            .await
            .unwrap(),
    );
    let clock = Arc::new(awaken_lease_testkit::ManualClock::new(0));
    let app = application_with_persistence(
        Arc::new(NoopRuntime),
        SessionPersistence::new(repository.clone(), clock.clone()),
    );
    for records in [256_u64, 1024, 10_000] {
        let id = SessionId::from(format!("activity-latency-{records}"));
        let mut root = persisted(id.as_str(), false, "idle");
        root.closed_runtime_intervals = (1..=records)
            .map(|record| SessionRuntimeInterval {
                interval_id: format!("fixture-{record}"),
                activity_epoch: record,
                started_at_unix_ms: record * 10,
                ended_at_unix_ms: record * 10 + 1,
                opened_revision: SessionRevision(0),
                closed_revision: SessionRevision(0),
                admitted_after_commit_cursor: None,
                observations: Vec::new(),
                usage: Default::default(),
                max_list_cost_minor: None,
            })
            .collect();
        create(repository.as_ref(), root).await;
        let mut admits = Vec::new();
        let mut settles = Vec::new();
        for sample in 0..25 {
            let started_at = 200_000 + sample * 1000;
            clock.set(started_at);
            let start = Instant::now();
            let (open, epoch) = app
                .activities
                .begin_activity_for_operation(&id, &format!("latency-{sample}"))
                .await
                .unwrap();
            let admit = start.elapsed();
            assert!(open.active_activity_epochs.contains(&epoch));
            clock.set(started_at + 100);
            let start = Instant::now();
            let closed = app
                .lifecycle()
                .settle_activity_observed(&id, epoch, None)
                .await
                .unwrap();
            let settle = start.elapsed();
            assert!(closed.active_activity_epochs.is_empty());
            assert_eq!(
                closed.closed_runtime_intervals.len(),
                usize::try_from(records + sample + 1).unwrap()
            );
            if sample >= 5 {
                admits.push(admit);
                settles.push(settle);
            }
        }
        let percentile = |times: &mut Vec<Duration>, percent: usize| {
            times.sort_unstable();
            times[(times.len() * percent).div_ceil(100) - 1].as_secs_f64() * 1000.0
        };
        println!(
            "activity_latency records={records} admit_p50_ms={:.2} admit_p95_ms={:.2} settle_p50_ms={:.2} settle_p95_ms={:.2}",
            percentile(&mut admits, 50),
            percentile(&mut admits, 95),
            percentile(&mut settles, 50),
            percentile(&mut settles, 95),
        );
    }
}
