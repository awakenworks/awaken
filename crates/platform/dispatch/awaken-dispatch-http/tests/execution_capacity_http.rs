//! End-to-end HTTP Worker dispatch tests proving [`ExecutionCapacityGate`]
//! enforces multi-tenant workspace quotas, fairness-key slicing, lease renew,
//! relinquish release, and fail-closed policy outage handling without spending
//! physical retry budget.
//!
//! Test Design Matrix:
//! - E1 Multi-tenant isolation & workspace cap: `ws-pro` (W=2) claims 2 runs,
//!   defers the 3rd with `attempt_count == 0`, while `ws-team` claims freely.
//! - E2 Fairness-key anti-starvation: `ws-fair` (W=3, K=1) admits `proj-a` #1,
//!   defers `proj-a` #2 (`FairnessKeyLimit`), and immediately admits `proj-b` #1.
//! - E3 Renew & relinquish slot lifecycle: renewing extends slot expiry without
//!   changing fencing token; relinquishing immediately frees the slot so a
//!   waiting run claims cleanly once backoff passes.
//! - E4 Policy outage fail-closed: an unavailable policy returns HTTP 503 and
//!   relinquishes the dispatch claim so the Run never leaks leased.
//! - E5 Hard-denied policy (Free/Abuse): defers claims and leaves slot ledger empty.
//! - E6 Cross-Pod Coordinator lifecycle: Pod A claims, Pod B (empty local cache)
//!   renews and relinquishes via durable `workspace_for_run` resolution.
//! - E7 `POST /settle` immediately releases slots and `POST /renew` `Lost` cleans up.
//! - E8 Work-conserving idle burst + smooth cross-key handback over HTTP.
//! - E9 `SlotStore` outage returns 503 fail-closed and relinquishes dispatch claim.
//! - E10 `POST /claim_run` endpoint enforces workspace capacity.
//! - E11 `fairness_key` normalization edge cases (None / blank / whitespace) over HTTP.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use async_trait::async_trait;
use awaken_agent_contract::agent::message::{Id as MessageId, Message, Role};
use awaken_agent_contract::agent::run::Id as RunId;
use awaken_agent_contract::agent::thread::Id as ThreadId;
use awaken_agent_contract::{ExecutionScopeRef, ScopeId};
use awaken_dispatch::{
    DispatchEnqueue, DispatchReads, MemoryDispatchStore, MemoryExecutionSlotStore, RunDispatch,
};
use awaken_dispatch_contract::{
    CapacityDenyReason, CapacityPolicyError, DEFAULT_FAIRNESS_KEY, ExecutionSlotStore,
    SlotAcquireOutcome, SlotAcquireRequest, SlotRenewOutcome, SlotStoreError,
    StaticWorkspaceCapacityPolicy, WorkspaceCapacityPolicy, WorkspaceCapacitySource,
    WorkspaceSlotSnapshot,
};
use awaken_dispatch_http::{
    ExecutionCapacityGate, WorkerDispatchService, dispatch_transport_router_with_service,
};
use awaken_dispatch_testkit::worker_dispatch::worker_dispatch_dependencies;
use awaken_dispatch_testkit::worker_http::{fixed_identity, ready_workers};
use awaken_lease_contract::fence::Epoch;
use awaken_lease_testkit::ManualClock;
use awaken_runtime_contract::activation::RunActivation;
use awaken_runtime_contract::resolved::{CatalogFingerprint, ModelBinding, ResolvedSpec};
use awaken_runtime_contract::snapshot::{
    AgentId, ExecutableAgentSnapshot, ExecutableAgentSnapshotId,
};
use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use serde_json::{Value, json};
use tower::ServiceExt;

fn scoped_dispatch(
    run: &str,
    thread: &str,
    workspace: &str,
    fairness_key: Option<&str>,
) -> RunDispatch {
    let activation = RunActivation::new(
        RunId(run.into()),
        ThreadId(thread.into()),
        ExecutableAgentSnapshot {
            id: ExecutableAgentSnapshotId("snap".into()),
            metadata: Default::default(),
            root_agent_id: AgentId("agent".into()),
            resolved_spec: ResolvedSpec {
                model_candidates: Vec::new(),
                catalog_fingerprint: CatalogFingerprint("fp".into()),
                instructions: "help".into(),
                max_steps: Some(4),
                delegation_limits: Default::default(),
                model_binding: awaken_runtime_contract::resolved::ResolvedModelCandidate::host(
                    ModelBinding::parse("prov", "model", "acp:test")
                        .expect("valid test model binding"),
                ),
                tool_descriptors: Vec::new(),
                plugin_ids: Vec::new(),
                plugin_config: Default::default(),
                context_policy: Default::default(),
                tool_presentation: Default::default(),
            },
            fingerprint: CatalogFingerprint("fp".into()),
        },
        vec![Message::text(MessageId("u1".into()), Role::User, "go")],
    );
    let mut dispatch = RunDispatch::new(activation);
    dispatch.placement.runtime_protocol_version = awaken_dispatch::CURRENT_RUNTIME_PROTOCOL_VERSION;
    dispatch.execution_scope = Some(ExecutionScopeRef(ScopeId(workspace.into())));
    if let Some(key) = fairness_key {
        dispatch = dispatch.with_fairness_key(key);
    }
    dispatch.with_worker_codec_requirements()
}

async fn post(router: &Router, worker: &str, uri: &str, mut body: Value) -> (StatusCode, Value) {
    if let Some(object) = body.as_object_mut() {
        object
            .entry("identity")
            .or_insert_with(|| json!(fixed_identity(worker)));
    }
    let request = Request::builder()
        .method("POST")
        .uri(uri)
        .header("content-type", "application/json")
        .header("x-awaken-worker-id", worker)
        .body(Body::from(serde_json::to_vec(&body).unwrap()))
        .unwrap();
    let resp = router.clone().oneshot(request).await.unwrap();
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, value)
}

fn build_router(
    store: Arc<MemoryDispatchStore>,
    clock: Arc<ManualClock>,
    policy: Arc<dyn WorkspaceCapacitySource>,
    slots: Arc<dyn ExecutionSlotStore>,
) -> Router {
    let deps = worker_dispatch_dependencies(store, ready_workers(&["worker-1"]), clock);
    let resolved = awaken_dispatch_testkit::resolve_worker_dispatch_dependencies(deps);
    let service = WorkerDispatchService::new(resolved).with_execution_capacity(
        ExecutionCapacityGate::new(policy, slots, "default").with_defer_ms(50),
    );
    dispatch_transport_router_with_service(Arc::new(service))
}

#[tokio::test]
async fn multi_tenant_workspace_caps_and_isolation_over_http() {
    // E1: ws-pro (W=2, K=2) allows 2 concurrent runs and defers the 3rd without
    // burning retry budget; ws-team (W=4) claims immediately despite ws-pro saturation.
    let clock = Arc::new(ManualClock::new(10_000));
    let store = Arc::new(MemoryDispatchStore::new(clock.clone()));
    let slots: Arc<dyn ExecutionSlotStore> = Arc::new(MemoryExecutionSlotStore::new(clock.clone()));
    let policy = Arc::new(StaticWorkspaceCapacityPolicy::new(
        WorkspaceCapacityPolicy::static_cap(2, Some(2)),
    ));
    policy.set_workspace_policy("ws-team", WorkspaceCapacityPolicy::static_cap(4, Some(4)));

    let router = build_router(store.clone(), clock.clone(), policy, slots.clone());

    for idx in 1..=3 {
        store
            .enqueue(scoped_dispatch(
                &format!("pro-{idx}"),
                &format!("t-pro-{idx}"),
                "ws-pro",
                Some("flow:project:core"),
            ))
            .await
            .unwrap();
    }

    // First two claims succeed and occupy 2 slots.
    let (s1, c1) = post(&router, "worker-1", "/v1/worker/dispatch/claim", json!({})).await;
    let (s2, c2) = post(&router, "worker-1", "/v1/worker/dispatch/claim", json!({})).await;
    assert_eq!(s1, StatusCode::OK);
    assert_eq!(s2, StatusCode::OK);
    assert!(!c1["claimed"].is_null());
    assert!(!c2["claimed"].is_null());
    assert_eq!(slots.snapshot("ws-pro").await.unwrap().active_total, 2);

    // Third claim hits ws-pro W=2 ceiling -> deferred (claimed: null), attempt_count == 0.
    let (s3, c3) = post(&router, "worker-1", "/v1/worker/dispatch/claim", json!({})).await;
    assert_eq!(s3, StatusCode::OK);
    assert!(c3["claimed"].is_null(), "expected deferral: {c3}");
    let pro3 = store
        .list_dispatches()
        .await
        .unwrap()
        .into_iter()
        .find(|row| row.run_id.0 == "pro-3")
        .unwrap();
    assert_eq!(pro3.state, awaken_dispatch::DispatchState::Pending);
    assert_eq!(
        pro3.attempt_count, 0,
        "capacity deferral must preserve retry budget"
    );

    // Enqueue ws-team run -> isolated tenant claims immediately.
    store
        .enqueue(scoped_dispatch(
            "team-1",
            "t-team-1",
            "ws-team",
            Some("flow:project:x"),
        ))
        .await
        .unwrap();
    let (s4, c4) = post(&router, "worker-1", "/v1/worker/dispatch/claim", json!({})).await;
    assert_eq!(s4, StatusCode::OK);
    assert_eq!(c4["claimed"]["request"]["activation"]["run_id"], "team-1");
    assert_eq!(slots.snapshot("ws-team").await.unwrap().active_total, 1);
}

#[tokio::test]
async fn fairness_key_anti_starvation_and_renew_relinquish_lifecycle() {
    // E2 + E3: W=3, K=1 -> proj-a gets 1 slot, proj-a #2 deferred, proj-b immediately gets slot;
    // renew keeps slot live; relinquish releases slot so proj-a #2 claims after backoff.
    let clock = Arc::new(ManualClock::new(20_000));
    let store = Arc::new(MemoryDispatchStore::new(clock.clone()));
    let slots: Arc<dyn ExecutionSlotStore> = Arc::new(MemoryExecutionSlotStore::new(clock.clone()));
    let policy = Arc::new(StaticWorkspaceCapacityPolicy::new(
        WorkspaceCapacityPolicy::static_cap(3, Some(1)),
    ));
    let router = build_router(store.clone(), clock.clone(), policy, slots.clone());

    store
        .enqueue(scoped_dispatch(
            "a1",
            "t-a1",
            "ws-fair",
            Some("flow:project:alpha"),
        ))
        .await
        .unwrap();
    store
        .enqueue(scoped_dispatch(
            "a2",
            "t-a2",
            "ws-fair",
            Some("flow:project:alpha"),
        ))
        .await
        .unwrap();
    store
        .enqueue(scoped_dispatch(
            "b1",
            "t-b1",
            "ws-fair",
            Some("flow:project:beta"),
        ))
        .await
        .unwrap();

    // Claim 1: a1 granted.
    let (_, c1) = post(&router, "worker-1", "/v1/worker/dispatch/claim", json!({})).await;
    assert_eq!(c1["claimed"]["request"]["activation"]["run_id"], "a1");
    let a1_epoch = c1["claimed"]["lease"]["epoch"].as_u64().unwrap();
    let a1_owner = c1["claimed"]["lease"]["owner"].as_str().unwrap().to_owned();

    // Claim 2: a2 deferred due to FairnessKeyLimit (K=1).
    let (_, c2) = post(&router, "worker-1", "/v1/worker/dispatch/claim", json!({})).await;
    assert!(c2["claimed"].is_null());

    // Claim 3: b1 immediately admitted despite a2 waiting!
    let (_, c3) = post(&router, "worker-1", "/v1/worker/dispatch/claim", json!({})).await;
    assert_eq!(c3["claimed"]["request"]["activation"]["run_id"], "b1");
    assert_eq!(slots.snapshot("ws-fair").await.unwrap().active_total, 2);

    // Renew a1 -> extends slot expiry without changing fencing token.
    let before_token = slots
        .snapshot("ws-fair")
        .await
        .unwrap()
        .grants
        .into_iter()
        .find(|g| g.run_id == "a1")
        .unwrap()
        .fencing_token;
    clock.advance(5_000);
    let (rs, rbody) = post(
        &router,
        "worker-1",
        "/v1/worker/dispatch/renew",
        json!({ "run_id": "a1", "lease_epoch": a1_epoch }),
    )
    .await;
    assert_eq!(rs, StatusCode::OK, "{rbody}");
    let after_a1 = slots
        .snapshot("ws-fair")
        .await
        .unwrap()
        .grants
        .into_iter()
        .find(|g| g.run_id == "a1")
        .unwrap();
    assert_eq!(after_a1.fencing_token, before_token);

    // Relinquish a1 -> immediately frees proj-a's slot.
    let (rels, relbody) = post(
        &router,
        "worker-1",
        "/v1/worker/dispatch/relinquish",
        json!({
            "claim": { "run_id": "a1", "owner": a1_owner, "epoch": a1_epoch },
            "retry_after_ms": 60_000,
            "attempt_failed": false
        }),
    )
    .await;
    assert_eq!(rels, StatusCode::OK, "{relbody}");
    assert_eq!(relbody["relinquished"], true);
    assert_eq!(slots.snapshot("ws-fair").await.unwrap().active_total, 1);

    // Advance past a2's 50ms deferral -> a2 now claims cleanly!
    clock.advance(100);
    let (_, c4) = post(&router, "worker-1", "/v1/worker/dispatch/claim", json!({})).await;
    assert_eq!(c4["claimed"]["request"]["activation"]["run_id"], "a2");
    assert_eq!(slots.snapshot("ws-fair").await.unwrap().active_total, 2);
}

struct FlakyPolicy {
    fail: AtomicBool,
    hard_deny: AtomicBool,
}

#[async_trait]
impl WorkspaceCapacitySource for FlakyPolicy {
    async fn resolve(
        &self,
        _workspace_id: &str,
    ) -> Result<WorkspaceCapacityPolicy, CapacityPolicyError> {
        if self.fail.load(Ordering::SeqCst) {
            return Err(CapacityPolicyError::SourceUnreachable(
                "billing DB unreachable".into(),
            ));
        }
        if self.hard_deny.load(Ordering::SeqCst) {
            return Ok(WorkspaceCapacityPolicy::denied(
                CapacityDenyReason::FeatureNotEntitled,
            ));
        }
        Ok(WorkspaceCapacityPolicy::static_cap(2, Some(2)))
    }
}

#[tokio::test]
async fn policy_outage_fails_closed_and_hard_deny_leaves_ledger_empty() {
    // E4 + E5: Outage returns 503 and relinquishes claim; hard deny defers with 0 slots held.
    let clock = Arc::new(ManualClock::new(30_000));
    let store = Arc::new(MemoryDispatchStore::new(clock.clone()));
    let slots: Arc<dyn ExecutionSlotStore> = Arc::new(MemoryExecutionSlotStore::new(clock.clone()));
    let policy = Arc::new(FlakyPolicy {
        fail: AtomicBool::new(true),
        hard_deny: AtomicBool::new(false),
    });
    let router = build_router(store.clone(), clock.clone(), policy.clone(), slots.clone());

    store
        .enqueue(scoped_dispatch("r1", "t1", "ws-outage", None))
        .await
        .unwrap();

    // E4: Policy outage -> 503 Service Unavailable AND claim relinquished back to Pending.
    let (s1, _) = post(&router, "worker-1", "/v1/worker/dispatch/claim", json!({})).await;
    assert_eq!(s1, StatusCode::SERVICE_UNAVAILABLE);
    let row = store.list_dispatches().await.unwrap().pop().unwrap();
    assert_eq!(row.state, awaken_dispatch::DispatchState::Pending);
    assert_eq!(slots.snapshot("ws-outage").await.unwrap().active_total, 0);

    // E5: Policy returns FeatureNotEntitled (Free plan) -> deferred, 0 slots held.
    policy.fail.store(false, Ordering::SeqCst);
    policy.hard_deny.store(true, Ordering::SeqCst);
    let (s2, b2) = post(&router, "worker-1", "/v1/worker/dispatch/claim", json!({})).await;
    assert_eq!(s2, StatusCode::OK);
    assert!(b2["claimed"].is_null());
    assert_eq!(slots.snapshot("ws-outage").await.unwrap().active_total, 0);
}

#[tokio::test]
async fn cross_pod_coordinator_renew_and_relinquish_resolve_workspace_durably() {
    // E6: Two independent Coordinator pods share dispatch + slot stores.
    // Pod A claims; Pod B (empty in-memory cache) renews & relinquishes.
    let clock = Arc::new(ManualClock::new(40_000));
    let store = Arc::new(MemoryDispatchStore::new(clock.clone()));
    let slots: Arc<dyn ExecutionSlotStore> = Arc::new(MemoryExecutionSlotStore::new(clock.clone()));
    let policy = Arc::new(StaticWorkspaceCapacityPolicy::new(
        WorkspaceCapacityPolicy::static_cap(1, Some(1)),
    ));

    let pod_a = build_router(store.clone(), clock.clone(), policy.clone(), slots.clone());
    let pod_b = build_router(store.clone(), clock.clone(), policy.clone(), slots.clone());

    store
        .enqueue(scoped_dispatch(
            "xp-1",
            "t-xp-1",
            "ws-multi-pod",
            Some("proj-a"),
        ))
        .await
        .unwrap();
    store
        .enqueue(scoped_dispatch(
            "xp-2",
            "t-xp-2",
            "ws-multi-pod",
            Some("proj-a"),
        ))
        .await
        .unwrap();

    // Pod A claims xp-1.
    let (s1, c1) = post(&pod_a, "worker-1", "/v1/worker/dispatch/claim", json!({})).await;
    assert_eq!(s1, StatusCode::OK);
    assert_eq!(c1["claimed"]["request"]["activation"]["run_id"], "xp-1");
    let epoch = c1["claimed"]["lease"]["epoch"].as_u64().unwrap();
    let owner = c1["claimed"]["lease"]["owner"].as_str().unwrap().to_owned();
    let initial_expiry = slots.snapshot("ws-multi-pod").await.unwrap().grants[0].expires_at_ms;

    // Pod B (never saw claim!) handles /renew -> MUST advance slot deadline.
    clock.advance(5_000);
    let (rs, rbody) = post(
        &pod_b,
        "worker-1",
        "/v1/worker/dispatch/renew",
        json!({ "run_id": "xp-1", "lease_epoch": epoch }),
    )
    .await;
    assert_eq!(rs, StatusCode::OK, "{rbody}");
    let renewed_expiry = slots.snapshot("ws-multi-pod").await.unwrap().grants[0].expires_at_ms;
    assert!(
        renewed_expiry > initial_expiry,
        "cross-pod renew must extend durable slot expiry ({renewed_expiry} > {initial_expiry})"
    );

    // Pod B handles /relinquish -> MUST immediately release slot so Pod A claims xp-2.
    let (rels, relbody) = post(
        &pod_b,
        "worker-1",
        "/v1/worker/dispatch/relinquish",
        json!({
            "claim": { "run_id": "xp-1", "owner": owner, "epoch": epoch },
            "retry_after_ms": 60_000,
            "attempt_failed": false
        }),
    )
    .await;
    assert_eq!(rels, StatusCode::OK, "{relbody}");
    assert_eq!(relbody["relinquished"], true);
    assert_eq!(
        slots.snapshot("ws-multi-pod").await.unwrap().active_total,
        0
    );

    let (s2, c2) = post(&pod_a, "worker-1", "/v1/worker/dispatch/claim", json!({})).await;
    assert_eq!(s2, StatusCode::OK);
    assert_eq!(c2["claimed"]["request"]["activation"]["run_id"], "xp-2");
    assert_eq!(
        slots.snapshot("ws-multi-pod").await.unwrap().active_total,
        1
    );
}

#[tokio::test]
async fn settle_releases_slot_and_renew_lost_cleans_up_slot() {
    // E7: POST /settle (Awaiting) frees slot immediately even on another Pod;
    // POST /renew returning Lost releases any stale slot held for that epoch.
    let clock = Arc::new(ManualClock::new(50_000));
    let store = Arc::new(MemoryDispatchStore::new(clock.clone()));
    let slots: Arc<dyn ExecutionSlotStore> = Arc::new(MemoryExecutionSlotStore::new(clock.clone()));
    let policy = Arc::new(StaticWorkspaceCapacityPolicy::new(
        WorkspaceCapacityPolicy::static_cap(1, Some(1)),
    ));
    let pod_a = build_router(store.clone(), clock.clone(), policy.clone(), slots.clone());
    let pod_b = build_router(store.clone(), clock.clone(), policy.clone(), slots.clone());

    store
        .enqueue(scoped_dispatch(
            "st-1",
            "t-st-1",
            "ws-settle",
            Some("proj-s"),
        ))
        .await
        .unwrap();
    store
        .enqueue(scoped_dispatch(
            "st-2",
            "t-st-2",
            "ws-settle",
            Some("proj-s"),
        ))
        .await
        .unwrap();

    let (_, c1) = post(&pod_a, "worker-1", "/v1/worker/dispatch/claim", json!({})).await;
    assert_eq!(c1["claimed"]["request"]["activation"]["run_id"], "st-1");
    let epoch1 = c1["claimed"]["lease"]["epoch"].as_u64().unwrap();
    assert_eq!(slots.snapshot("ws-settle").await.unwrap().active_total, 1);

    // Settle st-1 on Pod B -> slot freed immediately.
    let (ss, sbody) = post(
        &pod_b,
        "worker-1",
        "/v1/worker/dispatch/settle",
        json!({
            "run_id": "st-1",
            "epoch": epoch1,
            "outcome": awaken_dispatch::DispatchOutcome::Awaiting,
            "consumed": []
        }),
    )
    .await;
    assert_eq!(ss, StatusCode::OK, "{sbody}");
    assert_eq!(sbody["settled"], true);
    assert_eq!(slots.snapshot("ws-settle").await.unwrap().active_total, 0);

    // st-2 claims immediately on Pod A.
    let (_, c2) = post(&pod_a, "worker-1", "/v1/worker/dispatch/claim", json!({})).await;
    assert_eq!(c2["claimed"]["request"]["activation"]["run_id"], "st-2");
    let epoch2 = c2["claimed"]["lease"]["epoch"].as_u64().unwrap();
    assert_eq!(slots.snapshot("ws-settle").await.unwrap().active_total, 1);

    // Force dispatch-lease loss via direct store relinquish while slot is still held,
    // then POST /renew -> returns Lost and releases slot cleanly.
    use awaken_dispatch::DispatchExecution as _;
    store
        .relinquish_claim(&awaken_dispatch::RunClaim {
            run_id: RunId("st-2".into()),
            owner: c2["claimed"]["lease"]["owner"].as_str().unwrap().to_owned(),
            epoch: epoch2,
        })
        .await
        .unwrap();
    let (rs, rbody) = post(
        &pod_b,
        "worker-1",
        "/v1/worker/dispatch/renew",
        json!({ "run_id": "st-2", "lease_epoch": epoch2 }),
    )
    .await;
    assert_eq!(rs, StatusCode::OK, "{rbody}");
    assert_eq!(rbody["outcome"], "lost");
    assert_eq!(slots.snapshot("ws-settle").await.unwrap().active_total, 0);
}

#[tokio::test]
async fn work_conserving_idle_burst_and_smooth_handback_over_http() {
    // E8: W=3, K=1, allow_idle_burst=true.
    // proj-a bursts to all 3 slots when alone; proj-b arrives and records a
    // durable waiter signal; when proj-a frees 1 slot, proj-a's 4th run is
    // blocked by FairnessKeyLimit and proj-b smoothly wins the slot.
    let clock = Arc::new(ManualClock::new(60_000));
    let store = Arc::new(MemoryDispatchStore::new(clock.clone()));
    let slots: Arc<dyn ExecutionSlotStore> = Arc::new(MemoryExecutionSlotStore::new(clock.clone()));
    let mut burst_policy = WorkspaceCapacityPolicy::static_cap(3, Some(1));
    burst_policy.allow_idle_burst = true;
    let policy = Arc::new(StaticWorkspaceCapacityPolicy::new(burst_policy));
    let router = build_router(store.clone(), clock.clone(), policy, slots.clone());

    for idx in 1..=3 {
        store
            .enqueue(scoped_dispatch(
                &format!("ba-{idx}"),
                &format!("t-ba-{idx}"),
                "ws-burst-http",
                Some("proj-a"),
            ))
            .await
            .unwrap();
    }

    // proj-a bursts to all 3 slots.
    let (_, c1) = post(&router, "worker-1", "/v1/worker/dispatch/claim", json!({})).await;
    let (_, c2) = post(&router, "worker-1", "/v1/worker/dispatch/claim", json!({})).await;
    let (_, c3) = post(&router, "worker-1", "/v1/worker/dispatch/claim", json!({})).await;
    assert_eq!(c1["claimed"]["request"]["activation"]["run_id"], "ba-1");
    assert_eq!(c2["claimed"]["request"]["activation"]["run_id"], "ba-2");
    assert_eq!(c3["claimed"]["request"]["activation"]["run_id"], "ba-3");
    assert_eq!(
        slots.snapshot("ws-burst-http").await.unwrap().active_total,
        3
    );

    // proj-b arrives while workspace is saturated -> deferred, recording waiter.
    store
        .enqueue(scoped_dispatch(
            "bb-1",
            "t-bb-1",
            "ws-burst-http",
            Some("proj-b"),
        ))
        .await
        .unwrap();
    let (_, cb_defer) = post(&router, "worker-1", "/v1/worker/dispatch/claim", json!({})).await;
    assert!(cb_defer["claimed"].is_null());

    // proj-a finishes ba-1 via settle, and immediately enqueues ba-4.
    let ba1_epoch = c1["claimed"]["lease"]["epoch"].as_u64().unwrap();
    let (ss, sbody) = post(
        &router,
        "worker-1",
        "/v1/worker/dispatch/settle",
        json!({
            "run_id": "ba-1",
            "epoch": ba1_epoch,
            "outcome": awaken_dispatch::DispatchOutcome::Awaiting,
            "consumed": []
        }),
    )
    .await;
    assert_eq!(ss, StatusCode::OK, "{sbody}");
    assert_eq!(sbody["settled"], true);
    store
        .enqueue(scoped_dispatch(
            "ba-4",
            "t-ba-4",
            "ws-burst-http",
            Some("proj-a"),
        ))
        .await
        .unwrap();

    // Advance past bb-1's 50ms defer backoff (well within 10s waiter TTL).
    // Even if ba-4 is inspected first, it is deferred (FairnessKeyLimit) while
    // bb-1 claims the freed slot smoothly!
    clock.advance(100);
    let mut claimed_runs = Vec::new();
    for _ in 0..3 {
        let (_, resp) = post(&router, "worker-1", "/v1/worker/dispatch/claim", json!({})).await;
        if let Some(run_id) = resp["claimed"]["request"]["activation"]["run_id"].as_str() {
            claimed_runs.push(run_id.to_owned());
        }
    }
    assert_eq!(claimed_runs, vec!["bb-1".to_owned()]);
    let snap = slots.snapshot("ws-burst-http").await.unwrap();
    assert_eq!(snap.active_total, 3);
    assert_eq!(snap.active_by_key.get("proj-a"), Some(&2));
    assert_eq!(snap.active_by_key.get("proj-b"), Some(&1));
}

struct UnavailableSlotStore;

#[async_trait]
impl ExecutionSlotStore for UnavailableSlotStore {
    async fn try_acquire(
        &self,
        _workspace_id: &str,
        _request: &SlotAcquireRequest,
        _policy: &WorkspaceCapacityPolicy,
    ) -> Result<SlotAcquireOutcome, SlotStoreError> {
        Err(SlotStoreError::TransientFailure(
            "S3 slot backend timed out".into(),
        ))
    }

    async fn renew(
        &self,
        _workspace_id: &str,
        _run_id: &str,
        _attempt_epoch: Epoch,
        _ttl_ms: u64,
    ) -> Result<SlotRenewOutcome, SlotStoreError> {
        Err(SlotStoreError::TransientFailure(
            "S3 slot backend timed out".into(),
        ))
    }

    async fn release(
        &self,
        _workspace_id: &str,
        _run_id: &str,
        _attempt_epoch: Epoch,
    ) -> Result<bool, SlotStoreError> {
        Err(SlotStoreError::TransientFailure(
            "S3 slot backend timed out".into(),
        ))
    }

    async fn snapshot(&self, _workspace_id: &str) -> Result<WorkspaceSlotSnapshot, SlotStoreError> {
        Err(SlotStoreError::TransientFailure(
            "S3 slot backend timed out".into(),
        ))
    }

    async fn workspace_for_run(&self, _run_id: &str) -> Result<Option<String>, SlotStoreError> {
        Err(SlotStoreError::TransientFailure(
            "S3 slot backend timed out".into(),
        ))
    }
}

#[tokio::test]
async fn slot_store_outage_claim_run_and_fairness_key_normalization_over_http() {
    // E9: SlotStore outage fails closed with 503 and relinquishes dispatch claim.
    let clock = Arc::new(ManualClock::new(70_000));
    let store = Arc::new(MemoryDispatchStore::new(clock.clone()));
    let policy = Arc::new(StaticWorkspaceCapacityPolicy::new(
        WorkspaceCapacityPolicy::static_cap(2, Some(1)),
    ));
    let outage_router = build_router(
        store.clone(),
        clock.clone(),
        policy.clone(),
        Arc::new(UnavailableSlotStore),
    );
    store
        .enqueue(scoped_dispatch("out-1", "t-out-1", "ws-slot-err", None))
        .await
        .unwrap();
    let (status, _) = post(
        &outage_router,
        "worker-1",
        "/v1/worker/dispatch/claim",
        json!({}),
    )
    .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    let row = store.list_dispatches().await.unwrap().pop().unwrap();
    assert_eq!(row.state, awaken_dispatch::DispatchState::Pending);
    assert_eq!(row.attempt_count, 0);

    // E10 + E11: claim_run enforces capacity; untagged (None) dispatches share
    // DEFAULT_FAIRNESS_KEY, explicit whitespace fairness_key fails closed, and
    // padded keys normalize identically.
    let slots: Arc<dyn ExecutionSlotStore> = Arc::new(MemoryExecutionSlotStore::new(clock.clone()));
    let router = build_router(store.clone(), clock.clone(), policy, slots.clone());
    store
        .enqueue(scoped_dispatch("cr-none-1", "t-cr-none-1", "ws-norm", None))
        .await
        .unwrap();
    store
        .enqueue(scoped_dispatch("cr-none-2", "t-cr-none-2", "ws-norm", None))
        .await
        .unwrap();
    store
        .enqueue(scoped_dispatch(
            "cr-blank",
            "t-cr-blank",
            "ws-norm",
            Some("   "),
        ))
        .await
        .unwrap();
    store
        .enqueue(scoped_dispatch(
            "cr-trim-1",
            "t-cr-t1",
            "ws-norm",
            Some("  proj:alpha  "),
        ))
        .await
        .unwrap();
    store
        .enqueue(scoped_dispatch(
            "cr-trim-2",
            "t-cr-t2",
            "ws-norm",
            Some("proj:alpha"),
        ))
        .await
        .unwrap();

    // claim_run on cr-none-1 succeeds under __default__.
    let (s1, b1) = post(
        &router,
        "worker-1",
        "/v1/worker/dispatch/claim_run",
        json!({ "run_id": "cr-none-1" }),
    )
    .await;
    assert_eq!(s1, StatusCode::OK);
    assert_eq!(
        b1["claimed"]["request"]["activation"]["run_id"],
        "cr-none-1"
    );

    // claim_run on cr-none-2 maps to the same __default__ key (K=1) -> deferred!
    let (s2, b2) = post(
        &router,
        "worker-1",
        "/v1/worker/dispatch/claim_run",
        json!({ "run_id": "cr-none-2" }),
    )
    .await;
    assert_eq!(s2, StatusCode::OK);
    assert!(b2["claimed"].is_null());

    // Explicit whitespace fairness_key is rejected fail-closed (503) and does
    // not occupy a slot.
    let (sb, _) = post(
        &router,
        "worker-1",
        "/v1/worker/dispatch/claim_run",
        json!({ "run_id": "cr-blank" }),
    )
    .await;
    assert_eq!(sb, StatusCode::SERVICE_UNAVAILABLE);

    // claim_run on padded "  proj:alpha  " succeeds under normalized "proj:alpha".
    let (s3, b3) = post(
        &router,
        "worker-1",
        "/v1/worker/dispatch/claim_run",
        json!({ "run_id": "cr-trim-1" }),
    )
    .await;
    assert_eq!(s3, StatusCode::OK);
    assert_eq!(
        b3["claimed"]["request"]["activation"]["run_id"],
        "cr-trim-1"
    );

    // claim_run on unpadded "proj:alpha" hits same key (K=1) & W=2 -> deferred!
    let (s4, b4) = post(
        &router,
        "worker-1",
        "/v1/worker/dispatch/claim_run",
        json!({ "run_id": "cr-trim-2" }),
    )
    .await;
    assert_eq!(s4, StatusCode::OK);
    assert!(b4["claimed"].is_null());

    let snap = slots.snapshot("ws-norm").await.unwrap();
    assert_eq!(snap.active_total, 2);
    assert_eq!(snap.active_by_key.get(DEFAULT_FAIRNESS_KEY), Some(&1));
    assert_eq!(snap.active_by_key.get("proj:alpha"), Some(&1));
}
