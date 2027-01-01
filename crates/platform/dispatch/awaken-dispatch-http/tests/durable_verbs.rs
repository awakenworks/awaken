//! The durable-ingress operational verbs, end-to-end through their HTTP surface.
//!
//! The store-level dispatch state machine (manual quarantine / supersede) is proven
//! in `awaken-dispatch`; this pins the **host routing layer** — that
//! `ExecutorComponents::{list_dispatches, quarantine_retry_exhausted, dead_letters, requeue_dead_letter,
//! purge_dead_letters, superseded}`
//! reach the process-shared dispatch queue and project it onto the wire shape the
//! `durable_ops_router_with_session_admission` returns.
//!
//! Its own test binary: it flips the process-global `SESSION_DEPLOYMENT_INGRESS=durable` and
//! installs the one-shot shared dispatch store, so it must not share a process with
//! the direct-ingress unit tests. One test drives the whole lifecycle sequentially
//! over a single injected in-memory store — no cross-test races on the global state.

use std::sync::Arc;

use awaken_agent_contract::agent::message::{Id as MessageId, Message, Role};
use awaken_agent_contract::agent::run::Id as RunId;
use awaken_agent_contract::agent::thread::Id as ThreadId;
use awaken_dispatch::{MemoryDispatchStore, RunDispatch, SubmitOptions};
use awaken_dispatch_http::durable_ops_router_with_session_admission;
use awaken_dispatch_testkit::ConformanceClock as _;
use awaken_runtime_contract::activation::RunActivation;
use awaken_runtime_contract::llm::{
    AssistantOutput, ChatRequest, ChatResponse, LlmExecutor, Result as LlmResult,
};
use awaken_runtime_contract::resolved::{CatalogFingerprint, ModelBinding, ResolvedSpec};
use awaken_runtime_contract::snapshot::{
    AgentId, ExecutableAgentSnapshot, ExecutableAgentSnapshotId,
};
use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use serde_json::{Value, json};
use tower::ServiceExt;

/// A model that never actually runs — the operational verbs don't infer.
struct OkModel;

#[async_trait::async_trait]
impl LlmExecutor for OkModel {
    async fn infer(&self, _request: ChatRequest) -> LlmResult<ChatResponse> {
        Ok(ChatResponse {
            output: AssistantOutput::text("ok"),
            usage: None,
            stop_reason: None,
        })
    }
}

fn activation(run: &str, thread: &str) -> RunActivation {
    RunActivation::new(
        RunId(run.into()),
        ThreadId(thread.into()),
        ExecutableAgentSnapshot {
            id: ExecutableAgentSnapshotId("snap".into()),
            metadata: Default::default(),
            root_agent_id: AgentId("agent".into()),
            resolved_spec: ResolvedSpec {
                model_candidates: Vec::new(),
                catalog_fingerprint: CatalogFingerprint("fp".into()),
                instructions: "be helpful".into(),
                max_steps: Some(8),
                delegation_limits: Default::default(),
                model_binding: awaken_runtime_contract::resolved::ResolvedModelCandidate::host(
                    ModelBinding::new("prov", "model", "acp:test"),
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
    )
}

async fn call(router: &Router, method: &str, uri: &str) -> (StatusCode, Value) {
    let req = Request::builder()
        .method(method)
        .uri(uri)
        .body(Body::empty())
        .unwrap();
    let resp = router.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, value)
}

async fn call_json(
    router: &Router,
    method: &str,
    uri: &str,
    payload: Value,
) -> (StatusCode, Value) {
    let req = Request::builder()
        .method(method)
        .uri(uri)
        .header("content-type", "application/json")
        .body(Body::from(payload.to_string()))
        .unwrap();
    let resp = router.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, value)
}

// Fixture decision rules V0-V2. V0 reuses the original Host's selected roles
// and the same Dispatch store; V1 composes the existing real Session application
// through its testkit, never a fake command application or another Dispatch
// queue; V2 cold monitoring/repair keeps using only DurableRunOperations. The
// supplied clock is the original router clock, also used by the application
// fixture. These cases do not execute the command roles; real command admission
// remains covered by the existing Session application and Coordinator HTTP cases.
async fn durable_router(
    host: Arc<awaken_session_executor::ExecutorComponents>,
    clock: Arc<dyn awaken_time::WallClock>,
) -> Router {
    let sessions = awaken_protocol_managed_testkit::session_application_from_parts(
        host.session_execution_roles(),
        awaken_protocol_managed_testkit::ephemeral_session_repository().await,
        awaken_protocol_managed_testkit::environment_fixture(clock.clone()).execution,
        clock.clone(),
        {
            let probe = std::sync::Arc::new(
                awaken_session_application::ExecutionObservationProbe::default(),
            );
            awaken_session_application::SessionExecutionAdmission::new(
                host.coordination()
                    .coordinator_dispatch()
                    .expect("original Host dispatch observation"),
                probe.clone(),
                host.dispatch().preparation_placement(),
            )
        },
        Arc::new(awaken_ext_builtin_tools::WebToolConfigurationCompiler),
    );
    let (workspace, projected_agent) = host.capabilities().session_run_projection_callbacks();
    let admission = Arc::new(awaken_session_application::SessionRunApplication::new(
        host.session_runs().clone(),
        sessions.run_admissions(),
        sessions.coordination(),
        workspace,
        projected_agent,
    ));
    durable_ops_router_with_session_admission(
        host.session_runs().clone(),
        admission.clone(),
        admission,
        clock,
    )
}

fn contains_id(list: &Value, key: &str, id: &str) -> bool {
    list[key]
        .as_array()
        .is_some_and(|a| a.iter().any(|v| v == id))
}

#[tokio::test(flavor = "multi_thread")]
async fn durable_operational_verbs_drive_the_dispatch_lifecycle() {
    // Cause/effect decision table: C1 durable queue and its canonical Session
    // Runtime composition are configured, C2 run lease
    // expired, C3 retry budget exhausted, C4 dead letter present, C5 newer Run
    // submitted. R1 C1 -> list succeeds; R2 C2+C3 -> explicit quarantine creates dead letter;
    // R3 C4 -> purge removes it; R4 C5 -> stale run is superseded. The single
    // sequence also proves every Coordinator HTTP effect reaches the same queue.
    // Inject one in-memory dispatch store we also keep a handle to, so we can drive
    // the queue deterministically and then assert the host verbs route to it.
    let clock = awaken_dispatch_testkit::ManualStoreClock::new(0);
    let mem = Arc::new(MemoryDispatchStore::new(clock.clock()));
    let any = Arc::new(awaken_dispatch::AnyCoordinatorDispatch::from_durable_dispatch(mem.clone()));
    let host = (awaken_session_executor_testkit::volatile_dependencies(Arc::new(OkModel), "stub")
        .await
        .with_ephemeral_dispatch(any))
    .build()
    .expect("validated Host dependencies");
    let router = durable_router(host, awaken_time::system_clock()).await;
    let thread = "t-dur";
    let base = format!("/v1/durable/threads/{thread}");

    // Manual quarantine → dead-letter → purge, plus list_dispatches.
    // A fresh run, claimed under a 1ms lease → Leased.
    mem.enqueue(RunDispatch::new(activation("run-A", thread)))
        .await
        .unwrap();
    clock.set(0);
    assert!(
        mem.claim("worker", 1, &Default::default())
            .await
            .unwrap()
            .is_some(),
        "the run is claimable"
    );

    // list_dispatches (host verb → ingress → store) shows the Leased row.
    let (s, v) = call(&router, "GET", &format!("{base}/dispatches")).await;
    assert_eq!(s, StatusCode::OK);
    assert!(
        v["dispatches"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["run_id"] == "run-A" && r["status"] == "Leased"),
        "dispatches shows run-A Leased: {v}"
    );

    // Explicit operator quarantine as-of a clock past the 1ms lease.
    let (s, v) = call(
        &router,
        "POST",
        &format!("{base}/quarantine-retry-exhausted?max_attempts=0&now_ms=1000"),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["quarantined"], 1, "one crashed dispatch quarantined: {v}");

    // dead-letters lists it; an operator can requeue the exact repaired run
    // with a fresh retry budget.
    let (_, v) = call(&router, "GET", &format!("{base}/dead-letters")).await;
    assert!(
        contains_id(&v, "dead_letters", "run-A"),
        "dead-letters: {v}"
    );
    let (s, v) = call(
        &router,
        "POST",
        "/v1/durable/threads/a-different-thread/dead-letters/run-A/requeue",
    )
    .await;
    assert_eq!(s, StatusCode::CONFLICT);
    assert!(
        v["error"]
            .as_str()
            .is_some_and(|message| message.contains("not dead-lettered")),
        "a run cannot be recovered through another Thread: {v}"
    );
    let (s, v) = call(
        &router,
        "POST",
        &format!("{base}/dead-letters/run-A/requeue"),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v, json!({ "run_id": "run-A", "requeued": true }));
    clock.set(1000);
    assert!(
        mem.claim("worker", 1, &Default::default())
            .await
            .unwrap()
            .is_some(),
        "the requeued run is claimable with a fresh budget"
    );
    let (_, v) = call(
        &router,
        "POST",
        &format!("{base}/quarantine-retry-exhausted?max_attempts=0&now_ms=2000"),
    )
    .await;
    assert_eq!(v["quarantined"], 1);

    // Purge removes the newly dead-lettered row; then the list is empty.
    let (_, v) = call(&router, "POST", &format!("{base}/dead-letters/purge")).await;
    assert_eq!(v["purged"], 1, "purged the dead-letter: {v}");
    let (_, v) = call(&router, "GET", &format!("{base}/dead-letters")).await;
    assert!(
        v["dead_letters"].as_array().unwrap().is_empty(),
        "dead-letters empty after purge: {v}"
    );

    // The process queue is shared, but a Thread-addressed operations route must
    // never project another Thread's rows into its monitoring response.
    mem.enqueue(RunDispatch::new(activation("run-other", "other-thread")))
        .await
        .unwrap();
    let (s, v) = call(&router, "GET", &format!("{base}/dispatches")).await;
    assert_eq!(s, StatusCode::OK);
    assert!(
        v["dispatches"]
            .as_array()
            .is_some_and(|rows| rows.iter().all(|row| row["run_id"] != "run-other")),
        "Thread monitoring leaked a row from another Thread: {v}"
    );

    // ── supersede → superseded ───────────────────────────────────────────────
    // The store is clean; a newer submission on the thread marks the older pending
    // run superseded (never claimed again, ADR-0022).
    mem.enqueue(RunDispatch::new(activation("run-B", thread)))
        .await
        .unwrap();
    mem.enqueue_with(
        RunDispatch::new(activation("run-C", thread)),
        SubmitOptions {
            supersede: true,
            ..Default::default()
        },
    )
    .await
    .unwrap();

    let (s, v) = call(&router, "GET", &format!("{base}/superseded")).await;
    assert_eq!(s, StatusCode::OK);
    assert!(
        contains_id(&v, "superseded", "run-B"),
        "the superseded older run is reported: {v}"
    );
}

#[tokio::test]
async fn monitoring_reads_committed_dispatches_without_materializing_a_session() {
    /* Cause/effect decision table. Causes: C1 one durable Dispatch store is
     * configured; C2 the Thread has no materialized Runtime projection; C3 queue rows belong to the requested or another Thread; C4
     * requested rows are DeadLetter, Superseded, or Pending. Effects: E1 all
     * three monitoring GETs read committed queue truth without SessionCtx; E2
     * each response excludes the other Thread; E3 each specialized projection
     * selects only its state. Constraints: monitoring is read-only and may not
     * resolve publication, realize an Environment, or mutate the queue. Decision rules:
     * R1 C1+C2+C3+C4 => dispatches 200 with only requested rows; R2 same causes
     * => dead-letters 200 with only DeadLetter; R3 => superseded 200 with only
     * Superseded. The non-durable C1=false => 400 rule remains below. */
    let clock = awaken_dispatch_testkit::ManualStoreClock::new(0);
    let mem = Arc::new(MemoryDispatchStore::new(clock.clock()));
    let any = Arc::new(awaken_dispatch::AnyCoordinatorDispatch::from_durable_dispatch(mem.clone()));
    let host = (awaken_session_executor_testkit::volatile_dependencies(Arc::new(OkModel), "stub")
        .await
        .with_ephemeral_dispatch(any))
    .build()
    .expect("validated Host dependencies");
    let thread = "cold-monitor";
    mem.enqueue(RunDispatch::new(activation("run-dead", thread)))
        .await
        .unwrap();
    clock.set(0);
    assert!(
        mem.claim("worker", 1, &Default::default())
            .await
            .unwrap()
            .is_some()
    );
    assert_eq!(mem.quarantine_retry_exhausted(0, 1_000).await.unwrap(), 1);
    mem.enqueue(RunDispatch::new(activation("run-old", thread)))
        .await
        .unwrap();
    mem.enqueue_with(
        RunDispatch::new(activation("run-new", thread)),
        SubmitOptions {
            supersede: true,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    mem.enqueue(RunDispatch::new(activation("run-other", "other-thread")))
        .await
        .unwrap();

    let router = durable_router(host, awaken_time::system_clock()).await;
    let base = format!("/v1/durable/threads/{thread}");
    let (status, body) = call(&router, "GET", &format!("{base}/dispatches")).await;
    assert_eq!(status, StatusCode::OK, "R1: {body}");
    let rows = body["dispatches"].as_array().expect("R1 dispatch rows");
    assert_eq!(rows.len(), 3, "R1: {body}");
    assert!(
        rows.iter().all(|row| row["run_id"] != "run-other"),
        "R1: {body}"
    );

    let (status, body) = call(&router, "GET", &format!("{base}/dead-letters")).await;
    assert_eq!(status, StatusCode::OK, "R2: {body}");
    assert_eq!(body, json!({ "dead_letters": ["run-dead"] }), "R2");

    let (status, body) = call(&router, "GET", &format!("{base}/superseded")).await;
    assert_eq!(status, StatusCode::OK, "R3: {body}");
    assert_eq!(body, json!({ "superseded": ["run-old"] }), "R3");
}

#[tokio::test]
async fn every_dispatch_read_and_repair_verb_requires_the_one_durable_capability() {
    /* Cause/effect decision table. Causes: C1 typed durable ingress installed;
     * C2 operation is read-only (dispatches/superseded/dead-letters) or repair
     * (requeue). Effects: E1 read-only operations query the one process Dispatch
     * store while repair uses durable ingress; E2 reject 400 before either path.
     * D1 C1=T,C2=*=>E1
     * is covered by the lifecycle test above. D2 C1=F,C2=read=>E2; D3
     * C1=F,C2=repair=>E2. This prevents monitoring from becoming a parallel
     * authority/capability path. */
    let router = durable_router(
        awaken_session_executor_testkit::volatile_host(Arc::new(OkModel), "stub").await,
        awaken_time::system_clock(),
    )
    .await;
    for (method, path) in [
        ("GET", "/v1/durable/threads/direct/dispatches"),
        ("GET", "/v1/durable/threads/direct/superseded"),
        ("GET", "/v1/durable/threads/direct/dead-letters"),
        (
            "POST",
            "/v1/durable/threads/direct/dead-letters/run/requeue",
        ),
    ] {
        let (status, body) = call(&router, method, path).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{method} {path}: {body}");
        assert!(
            body["error"]
                .as_str()
                .is_some_and(|message| message.contains("durable ingress")),
            "{method} {path}: {body}",
        );
    }
}

use awaken_dispatch_contract::{
    DispatchAdministration as _, DispatchClaims as _, DispatchControlReads as _,
    DispatchEnqueue as _, DispatchExecution as _, DispatchMaintenance as _,
};

struct QuarantineBackedOps {
    inner: Arc<dyn awaken_session_execution_contract::DurableRunOperations>,
    dispatch: Arc<awaken_dispatch::AnyCoordinatorDispatch>,
    directory: Arc<dyn awaken_worker_contract::WorkerDirectory>,
}

#[async_trait::async_trait]
impl awaken_session_execution_contract::DurableRunOperations for QuarantineBackedOps {
    async fn cancel(
        &self,
        thread: &str,
        run_id: &str,
    ) -> Result<(), awaken_session_execution_contract::ApplicationError> {
        self.inner.cancel(thread, run_id).await
    }
    async fn pause(
        &self,
        thread: &str,
        run_id: Option<&str>,
    ) -> Result<String, awaken_session_execution_contract::ApplicationError> {
        self.inner.pause(thread, run_id).await
    }
    async fn resume(
        &self,
        thread: &str,
        text: String,
    ) -> Result<String, awaken_session_execution_contract::ApplicationError> {
        self.inner.resume(thread, text).await
    }
    async fn wake(
        &self,
        thread: &str,
        run_id: &str,
    ) -> Result<(), awaken_session_execution_contract::ApplicationError> {
        self.inner.wake(thread, run_id).await
    }
    async fn deliver(
        &self,
        thread: &str,
        allow: bool,
    ) -> Result<String, awaken_session_execution_contract::ApplicationError> {
        self.inner.deliver(thread, allow).await
    }
    async fn messages(
        &self,
        thread: &str,
    ) -> Result<Vec<Message>, awaken_session_execution_contract::ApplicationError> {
        self.inner.messages(thread).await
    }
    async fn superseded(
        &self,
        thread: &str,
    ) -> Result<Vec<String>, awaken_session_execution_contract::ApplicationError> {
        self.inner.superseded(thread).await
    }
    async fn dispatches(
        &self,
        thread: &str,
    ) -> Result<
        Vec<awaken_session_execution_contract::DurableDispatchStatus>,
        awaken_session_execution_contract::ApplicationError,
    > {
        self.inner.dispatches(thread).await
    }
    async fn reconcile(
        &self,
        thread: &str,
    ) -> Result<Vec<String>, awaken_session_execution_contract::ApplicationError> {
        self.inner.reconcile(thread).await
    }
    async fn quarantine_retry_exhausted(
        &self,
        thread: &str,
        max_attempts: u64,
        now_ms: u64,
    ) -> Result<usize, awaken_session_execution_contract::ApplicationError> {
        self.inner
            .quarantine_retry_exhausted(thread, max_attempts, now_ms)
            .await
    }
    async fn dead_letters(
        &self,
        thread: &str,
    ) -> Result<Vec<String>, awaken_session_execution_contract::ApplicationError> {
        self.inner.dead_letters(thread).await
    }
    async fn requeue_dead_letter(
        &self,
        thread: &str,
        run_id: &str,
    ) -> Result<bool, awaken_session_execution_contract::ApplicationError> {
        self.inner.requeue_dead_letter(thread, run_id).await
    }
    async fn purge_dead_letters(
        &self,
        thread: &str,
    ) -> Result<usize, awaken_session_execution_contract::ApplicationError> {
        self.inner.purge_dead_letters(thread).await
    }
}

#[async_trait::async_trait]
impl awaken_session_execution_contract::OperatorQuarantineOperations for QuarantineBackedOps {
    async fn retire_quarantined_attempt(
        &self,
        thread: &str,
        expected_claim: &awaken_worker_contract::RunClaim,
        operator_evidence_ref: &str,
        now_ms: u64,
    ) -> Result<bool, awaken_session_execution_contract::ApplicationError> {
        awaken_dispatch::retire_quarantined_physical_attempt(
            self.dispatch.as_ref(),
            self.directory.as_ref(),
            &ThreadId(thread.to_owned()),
            expected_claim,
            operator_evidence_ref,
            now_ms,
        )
        .await
    }
}

#[tokio::test]
async fn retire_quarantined_attempt_http_enforces_cas_validation_and_idempotency() {
    use awaken_worker_contract::{WorkerDirectory as _, WorkerRegistration};

    let clock = awaken_dispatch_testkit::ManualStoreClock::new(1_000);
    let mem = Arc::new(MemoryDispatchStore::new(clock.clock()));
    let any = Arc::new(awaken_dispatch::AnyCoordinatorDispatch::from_durable_dispatch(mem.clone()));
    let host = (awaken_session_executor_testkit::volatile_dependencies(Arc::new(OkModel), "stub")
        .await
        .with_ephemeral_dispatch(any.clone()))
    .build()
    .expect("validated Host dependencies");

    // 1. Input validation and default fail-closed runtime (SessionRuns).
    let default_router = durable_router(host.clone(), clock.clock()).await;
    let route = "/v1/durable/threads/t-quarantine/runs/run-q/retire-quarantined-attempt";
    for bad_payload in [
        json!({ "expected_epoch": 1, "evidence_ref": "op:1" }),
        json!({ "expected_owner": "   ", "expected_epoch": 1, "evidence_ref": "op:1" }),
        json!({ "expected_owner": "w:1:i", "evidence_ref": "op:1" }),
        json!({ "expected_owner": "w:1:i", "expected_epoch": 0, "evidence_ref": "op:1" }),
        json!({ "expected_owner": "w:1:i", "expected_epoch": 1 }),
        json!({ "expected_owner": "w:1:i", "expected_epoch": 1, "evidence_ref": "  " }),
    ] {
        let (status, body) = call_json(&default_router, "POST", route, bad_payload).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "invalid body: {body}");
    }
    let (status, body) = call_json(
        &default_router,
        "POST",
        route,
        json!({ "expected_owner": "w:1:i", "expected_epoch": 1, "evidence_ref": "op:1" }),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CONFLICT,
        "default runtime fails closed: {body}"
    );

    // 2. End-to-end HTTP retirement backed by canonical retire_quarantined_physical_attempt.
    let directory = Arc::new(awaken_worker_registry::MemoryWorkerDirectory::new());
    let mut manifest = awaken_dispatch_testkit::worker_http::current_dispatch_codec_manifest();
    manifest.runtime_protocol.min = awaken_dispatch::CURRENT_RUNTIME_PROTOCOL_VERSION;
    manifest.runtime_protocol.max = awaken_dispatch::CURRENT_RUNTIME_PROTOCOL_VERSION;
    let registered = directory
        .register(
            WorkerRegistration {
                worker_id: "worker-q".into(),
                incarnation_id: "inc-q".into(),
                manifest,
                create_ledger: None,
            },
            1_000,
            500,
        )
        .await
        .unwrap();
    let owner = registered.snapshot.identity.lease_owner();

    let sessions = awaken_protocol_managed_testkit::session_application_from_parts(
        host.session_execution_roles(),
        awaken_protocol_managed_testkit::ephemeral_session_repository().await,
        awaken_protocol_managed_testkit::environment_fixture(clock.clock()).execution,
        clock.clock(),
        {
            let probe = std::sync::Arc::new(
                awaken_session_application::ExecutionObservationProbe::default(),
            );
            awaken_session_application::SessionExecutionAdmission::new(
                host.coordination()
                    .coordinator_dispatch()
                    .expect("original Host dispatch observation"),
                probe,
                host.dispatch().preparation_placement(),
            )
        },
        Arc::new(awaken_ext_builtin_tools::WebToolConfigurationCompiler),
    );
    let (workspace, projected_agent) = host.capabilities().session_run_projection_callbacks();
    let admission = Arc::new(awaken_session_application::SessionRunApplication::new(
        host.session_runs().clone(),
        sessions.run_admissions(),
        sessions.coordination(),
        workspace,
        projected_agent,
    ));
    let ops = Arc::new(QuarantineBackedOps {
        inner: host.session_runs().clone(),
        dispatch: any,
        directory: directory.clone(),
    });
    let router =
        durable_ops_router_with_session_admission(ops, admission.clone(), admission, clock.clock());

    mem.enqueue(RunDispatch::new(activation("run-q", "t-quarantine")))
        .await
        .unwrap();
    let claimed = mem
        .claim(&owner, 200, &Default::default())
        .await
        .unwrap()
        .expect("claimed");
    let claim = awaken_worker_contract::RunClaim::from(&claimed.lease);
    assert_eq!(
        mem.begin_attempt(&claim, None).await.unwrap(),
        awaken_dispatch_contract::AttemptAdmission::Applied
    );

    // Live lease -> 409 Conflict.
    let (status, body) = call_json(
        &router,
        "POST",
        route,
        json!({
            "expected_owner": owner,
            "expected_epoch": claim.epoch,
            "evidence_ref": "operator:ticket-1"
        }),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "live lease must fail: {body}");

    // Lease expired at 1300, but worker TTL (1500) still live -> 409 Conflict.
    assert!(mem.cancel(&claim.run_id).await.unwrap().is_some());
    clock.set(1_300);
    let (status, body) = call_json(
        &router,
        "POST",
        route,
        json!({
            "expected_owner": owner,
            "expected_epoch": claim.epoch,
            "evidence_ref": "operator:ticket-1"
        }),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CONFLICT,
        "live worker must fail: {body}"
    );

    // Past worker TTL (2000), wrong epoch (literal 99) -> 409 Conflict.
    clock.set(2_000);
    let (status, body) = call_json(
        &router,
        "POST",
        route,
        json!({
            "expected_owner": owner,
            "expected_epoch": 99,
            "evidence_ref": "operator:ticket-1"
        }),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CONFLICT,
        "wrong epoch must fail: {body}"
    );

    // Exact CAS match -> 200 OK with retired=true.
    let (status, body) = call_json(
        &router,
        "POST",
        route,
        json!({
            "expected_owner": owner,
            "expected_epoch": claim.epoch,
            "evidence_ref": "operator:ticket-1"
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "exact retirement succeeds: {body}");
    assert_eq!(body["retired"], json!(true));
    assert_eq!(body["run_id"], json!("run-q"));
    assert_eq!(body["thread_id"], json!("t-quarantine"));
    assert!(
        mem.load_physical_attempt(&claim.run_id)
            .await
            .unwrap()
            .is_none(),
        "occupied slot retired"
    );

    // Exact replay -> 200 OK with retired=false.
    let (status, body) = call_json(
        &router,
        "POST",
        route,
        json!({
            "expected_owner": owner,
            "expected_epoch": claim.epoch,
            "evidence_ref": "operator:ticket-1"
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "idempotent replay succeeds: {body}");
    assert_eq!(body["retired"], json!(false));

    // Conflicting evidence replay -> 409 Conflict.
    let (status, body) = call_json(
        &router,
        "POST",
        route,
        json!({
            "expected_owner": owner,
            "expected_epoch": claim.epoch,
            "evidence_ref": "operator:ticket-different"
        }),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CONFLICT,
        "conflicting replay must fail: {body}"
    );
}
