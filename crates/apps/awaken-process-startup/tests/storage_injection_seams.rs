//! Integration tests for neutral storage injection seams in
//! `awaken-process-startup`:
//! - `CoordinatorServiceAdapters::external_agent_persistence`
//! - `CoordinatorServiceAdapters::worker_directory`
//! - `CoordinatorServiceAdapters::captured_content`
//! - Fail-closed mutual-exclusion rules across conflicting overrides.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use async_trait::async_trait;
use awaken_captured_content_store::InMemoryCapturedContentStore;
use awaken_coordinator::ExternalAgentPersistence;
use awaken_dispatch_erasure::{AnyCoordinatorDispatch, ReferenceAuthority};
use awaken_process_startup::config::{ResolvedDeployment, local_test_deployment_at};
use awaken_process_startup::{
    CapturedContentAdapters, CoordinatorServiceAdapters, ManagedServiceAdapters,
    migrate_deployment_schema, prepare_all_in_one_process_with_services,
};
use awaken_session_contract::{
    DeletedSessionEventAdmissions, IdempotencyRecord, LifecycleOutbox, ManagedLifecycleFact,
    PersistedSession, PreparedParticipantIntent, PreparedParticipantIntentClaim,
    PreparedParticipantIntentRecord, PreparedParticipantIntents, SessionCreateResult,
    SessionEnvironmentPhase, SessionMutation, SessionMutationResult, SessionPage, SessionPageQuery,
    SessionReconciliation, SessionRepository, SessionRepositoryError, SessionRepositoryReads,
    SessionScan, SessionScanCursor, SessionScanQuery,
};
use awaken_session_store::SqliteManagedSessionRepository;
use awaken_session_types::SessionId;
use awaken_worker_registry::{MemoryWorkerDirectory, WorkerDirectory};
use axum::body::Body;
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt as _;
use tower::ServiceExt as _;

struct CountingSessionStore {
    inner: Arc<SqliteManagedSessionRepository>,
    list_page_calls: AtomicUsize,
    scan_calls: AtomicUsize,
}

#[async_trait]
impl SessionRepositoryReads for CountingSessionStore {
    async fn get(
        &self,
        session_id: &SessionId,
    ) -> Result<PersistedSession, SessionRepositoryError> {
        self.inner.get(session_id).await
    }

    async fn get_shared(
        &self,
        session_id: &SessionId,
    ) -> Result<std::sync::Arc<PersistedSession>, SessionRepositoryError> {
        self.inner.get_shared(session_id).await
    }

    async fn get_shared_with_owner(
        &self,
        session_id: &SessionId,
    ) -> Result<(String, std::sync::Arc<PersistedSession>), SessionRepositoryError> {
        self.inner.get_shared_with_owner(session_id).await
    }

    async fn owner(&self, session_id: &SessionId) -> Result<String, SessionRepositoryError> {
        self.inner.owner(session_id).await
    }

    async fn workspace_content_is_public(
        &self,
        owner_scope: &str,
        session_id: &SessionId,
    ) -> Result<bool, SessionRepositoryError> {
        self.inner
            .workspace_content_is_public(owner_scope, session_id)
            .await
    }

    async fn scan(
        &self,
        query: SessionScanQuery<'_>,
    ) -> Result<SessionScan, SessionRepositoryError> {
        self.scan_calls.fetch_add(1, Ordering::SeqCst);
        self.inner.scan(query).await
    }

    async fn list_page(
        &self,
        query: &SessionPageQuery,
    ) -> Result<SessionPage, SessionRepositoryError> {
        self.list_page_calls.fetch_add(1, Ordering::SeqCst);
        self.inner.list_page(query).await
    }

    async fn deleted_event_admissions(
        &self,
        owner_scope: &str,
        session_id: &SessionId,
    ) -> Result<Option<DeletedSessionEventAdmissions>, SessionRepositoryError> {
        self.inner
            .deleted_event_admissions(owner_scope, session_id)
            .await
    }
}

#[async_trait]
impl SessionReconciliation for CountingSessionStore {
    async fn reconciliation_scan(
        &self,
        cursor: Option<&SessionScanCursor>,
    ) -> Result<SessionScan, SessionRepositoryError> {
        self.inner.reconciliation_scan(cursor).await
    }
}

#[async_trait]
impl SessionRepository for CountingSessionStore {
    async fn create(
        &self,
        owner_scope: &str,
        root: PersistedSession,
        idempotency: IdempotencyRecord,
        outbox: Vec<ManagedLifecycleFact>,
    ) -> Result<SessionCreateResult, SessionRepositoryError> {
        self.inner
            .create(owner_scope, root, idempotency, outbox)
            .await
    }

    async fn replay_create(
        &self,
        owner_scope: &str,
        session_id: &SessionId,
        idempotency: &IdempotencyRecord,
    ) -> Result<Option<PersistedSession>, SessionRepositoryError> {
        self.inner
            .replay_create(owner_scope, session_id, idempotency)
            .await
    }

    async fn commit(
        &self,
        owner_scope: &str,
        mutation: SessionMutation,
    ) -> Result<SessionMutationResult, SessionRepositoryError> {
        self.inner.commit(owner_scope, mutation).await
    }

    async fn idempotency_receipt(
        &self,
        session_id: &SessionId,
        key: &str,
    ) -> Result<Option<awaken_session_contract::SessionIdempotencyReceipt>, SessionRepositoryError>
    {
        self.inner.idempotency_receipt(session_id, key).await
    }

    async fn count_environment_phase(
        &self,
        phase: SessionEnvironmentPhase,
    ) -> Result<u64, SessionRepositoryError> {
        self.inner.count_environment_phase(phase).await
    }
}

#[async_trait]
impl LifecycleOutbox for CountingSessionStore {
    async fn append_lifecycle(
        &self,
        fact: ManagedLifecycleFact,
    ) -> Result<(), SessionRepositoryError> {
        self.inner.append_lifecycle(fact).await
    }

    async fn pending_lifecycle(&self) -> Result<Vec<ManagedLifecycleFact>, SessionRepositoryError> {
        self.inner.pending_lifecycle().await
    }

    async fn complete_lifecycle(&self, fact_id: &str) -> Result<(), SessionRepositoryError> {
        self.inner.complete_lifecycle(fact_id).await
    }
}

#[async_trait]
impl PreparedParticipantIntents for CountingSessionStore {
    async fn record_creation_intent(
        &self,
        owner_scope: &str,
        session_id: &SessionId,
        repository_id: &str,
        lease_expires_at_unix_ms: u64,
    ) -> Result<PreparedParticipantIntentRecord, SessionRepositoryError> {
        self.inner
            .record_creation_intent(
                owner_scope,
                session_id,
                repository_id,
                lease_expires_at_unix_ms,
            )
            .await
    }

    async fn claim_creation_abort(
        &self,
        session_id: &SessionId,
    ) -> Result<PreparedParticipantIntentClaim, SessionRepositoryError> {
        self.inner.claim_creation_abort(session_id).await
    }

    async fn complete_creation_abort(
        &self,
        session_id: &SessionId,
    ) -> Result<(), SessionRepositoryError> {
        self.inner.complete_creation_abort(session_id).await
    }

    async fn recoverable_creation_intents(
        &self,
        now_unix_ms: u64,
        limit: usize,
    ) -> Result<Vec<PreparedParticipantIntent>, SessionRepositoryError> {
        self.inner
            .recoverable_creation_intents(now_unix_ms, limit)
            .await
    }
}

fn local_deployment(data_dir: std::path::PathBuf) -> ResolvedDeployment {
    local_test_deployment_at(data_dir, awaken_time::system_clock())
}

fn reference_runtime(
    clock: Arc<dyn awaken_time::WallClock>,
) -> Arc<dyn awaken_dispatch_erasure::RuntimeAuthority> {
    let dispatch = awaken_dispatch::MemoryDispatchStore::new(clock.clone());
    let erased = Arc::new(AnyCoordinatorDispatch::from_durable_store(dispatch, None));
    Arc::new(ReferenceAuthority::with_dispatch(clock, erased))
}

#[tokio::test]
async fn external_agent_persistence_and_captured_content_overrides_wire_end_to_end_without_opening_replaced_files()
 {
    let root = tempfile::tempdir().unwrap();
    let ext_dir = tempfile::tempdir().unwrap();
    let mut deployment = local_deployment(root.path().to_path_buf());
    deployment.run_local_pool = false;
    deployment.runtime.disable_local_pool = true;
    let key = [7_u8; 32];
    migrate_deployment_schema(&deployment, Some(&key))
        .await
        .expect("initialize local installation");

    let uncreated_capture_dir = ext_dir.path().join("must-not-be-created-capture");
    deployment.coordinator.captured_content =
        awaken_control::StoreBackend::Sqlite(uncreated_capture_dir.join("captured_content.db"));
    let uncreated_runtime_dir = ext_dir.path().join("must-not-be-created-runtime");
    deployment.runtime.storage_dir = Some(uncreated_runtime_dir.clone());

    let external_sessions_db = ext_dir.path().join("external-sessions.db");
    let external_sessions = Arc::new(
        SqliteManagedSessionRepository::open(external_sessions_db.to_str().unwrap())
            .await
            .unwrap(),
    );
    let counting_sessions = Arc::new(CountingSessionStore {
        inner: external_sessions,
        list_page_calls: AtomicUsize::new(0),
        scan_calls: AtomicUsize::new(0),
    });
    let worker_directory: Arc<dyn WorkerDirectory> = Arc::new(MemoryWorkerDirectory::new());
    let capture_store = Arc::new(InMemoryCapturedContentStore::new(
        awaken_time::system_clock(),
    ));

    let maintenance_started = Arc::new(AtomicBool::new(false));
    let maintenance_started_clone = maintenance_started.clone();
    let external = ExternalAgentPersistence::new(
        counting_sessions.clone(),
        reference_runtime(awaken_time::system_clock()),
    )
    .with_worker_directory(worker_directory)
    .with_maintenance(Arc::new(move |lifecycle| {
        let flag = maintenance_started_clone.clone();
        lifecycle.spawn("injected-maintenance", move |token| async move {
            flag.store(true, Ordering::SeqCst);
            token.cancelled().await;
            Ok(())
        });
    }));

    let prepared = prepare_all_in_one_process_with_services(
        &deployment,
        &key,
        ManagedServiceAdapters::default(),
        CoordinatorServiceAdapters::default()
            .with_external_agent_persistence(external)
            .with_captured_content(CapturedContentAdapters::from_shared(capture_store)),
    )
    .await
    .expect("prepare AllInOne with external persistence + captured_content override");

    assert!(
        !uncreated_capture_dir.exists(),
        "injected CapturedContentAdapters must not touch or create SQLite captured_content path"
    );
    assert!(
        !uncreated_runtime_dir.join("worker_registry.db").exists(),
        "injected WorkerDirectory must not create SQLite worker_registry.db"
    );

    // Hit GET /v1/sessions through the assembled public router with the
    // bootstrapped admin bearer token and prove the single injected
    // SessionRepository serves the query via list_page without scanning.
    counting_sessions.list_page_calls.store(0, Ordering::SeqCst);
    counting_sessions.scan_calls.store(0, Ordering::SeqCst);
    let admin_token = std::fs::read_to_string(root.path().join("identity").join("admin-token"))
        .expect("read bootstrapped admin-token");
    let req = Request::builder()
        .method("GET")
        .uri("/v1/sessions?limit=10")
        .header("authorization", format!("Bearer {}", admin_token.trim()))
        .body(Body::empty())
        .unwrap();
    let resp = prepared.public_router.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["data"].as_array().unwrap().len(), 0);
    assert_eq!(
        counting_sessions.list_page_calls.load(Ordering::SeqCst),
        1,
        "GET /v1/sessions routed through injected SessionRepository::list_page"
    );
    assert_eq!(
        counting_sessions.scan_calls.load(Ordering::SeqCst),
        0,
        "GET /v1/sessions must not scan the workspace"
    );

    tokio::task::yield_now().await;
    assert!(
        maintenance_started.load(Ordering::SeqCst),
        "external maintenance task installed onto ServiceLifecycle"
    );
    prepared
        .service_lifecycle
        .shutdown(std::time::Duration::from_secs(5))
        .await
        .expect("clean shutdown");
}

#[tokio::test]
async fn startup_rejects_conflicting_agent_persistence_and_worker_directory_overrides() {
    let root = tempfile::tempdir().unwrap();
    let ext_dir = tempfile::tempdir().unwrap();
    let deployment = local_deployment(root.path().to_path_buf());
    let key = [9_u8; 32];
    migrate_deployment_schema(&deployment, Some(&key))
        .await
        .expect("initialize local installation");

    let sessions_db = ext_dir.path().join("conflict-sessions.db");
    let sessions = Arc::new(
        SqliteManagedSessionRepository::open(sessions_db.to_str().unwrap())
            .await
            .unwrap(),
    );
    let clock = awaken_time::system_clock();

    // Case 1: worker_directory supplied on BOTH ExternalAgentPersistence and CoordinatorServiceAdapters -> rejected.
    let worker_dir_a: Arc<dyn WorkerDirectory> = Arc::new(MemoryWorkerDirectory::new());
    let worker_dir_b: Arc<dyn WorkerDirectory> = Arc::new(MemoryWorkerDirectory::new());
    let external_with_wd =
        ExternalAgentPersistence::new(sessions.clone(), reference_runtime(clock))
            .with_worker_directory(worker_dir_a);
    let err2 = match prepare_all_in_one_process_with_services(
        &deployment,
        &key,
        ManagedServiceAdapters::default(),
        CoordinatorServiceAdapters::default()
            .with_external_agent_persistence(external_with_wd)
            .with_worker_directory(worker_dir_b),
    )
    .await
    {
        Ok(_) => panic!("Case 2 must reject duplicate worker_directory override"),
        Err(error) => error,
    };
    assert!(
        err2.contains("worker_directory"),
        "unexpected Case 2 error: {err2}"
    );
}

#[tokio::test]
async fn coordinator_service_adapters_wire_execution_capacity_policy_and_slot_store_end_to_end() {
    use awaken_agent_contract::agent::message::{Id as MessageId, Message, Role};
    use awaken_agent_contract::agent::run::Id as RunId;
    use awaken_agent_contract::agent::thread::Id as ThreadId;
    use awaken_agent_contract::{ExecutionScopeRef, ScopeId};
    use awaken_dispatch::{MemoryExecutionSlotStore, RunDispatch};
    use awaken_dispatch_contract::{
        ExecutionSlotStore, StaticWorkspaceCapacityPolicy, WorkspaceCapacityPolicy,
    };
    use awaken_dispatch_testkit::worker_http::{fixed_identity, ready_workers};
    use awaken_runtime_contract::activation::RunActivation;
    use awaken_runtime_contract::resolved::{CatalogFingerprint, ModelBinding, ResolvedSpec};
    use awaken_runtime_contract::snapshot::{
        AgentId, ExecutableAgentSnapshot, ExecutableAgentSnapshotId,
    };
    use awaken_worker_transport_security::HeaderWorkerAuthenticator;

    let root = tempfile::tempdir().unwrap();
    let mut deployment = local_deployment(root.path().to_path_buf());
    deployment.run_local_pool = false;
    deployment.runtime.disable_local_pool = true;
    let key = [11_u8; 32];
    migrate_deployment_schema(&deployment, Some(&key))
        .await
        .expect("initialize local installation");

    let clock = awaken_time::system_clock();
    let slots: Arc<dyn ExecutionSlotStore> = Arc::new(MemoryExecutionSlotStore::new(clock));
    let policy = Arc::new(StaticWorkspaceCapacityPolicy::new(
        WorkspaceCapacityPolicy::static_cap(1, Some(1)),
    ));

    let prepared = prepare_all_in_one_process_with_services(
        &deployment,
        &key,
        ManagedServiceAdapters::default(),
        CoordinatorServiceAdapters::default()
            .with_worker_directory(ready_workers(&["worker-1"]))
            .with_worker_authenticator(Arc::new(HeaderWorkerAuthenticator))
            .with_execution_capacity_policy(policy)
            .with_execution_slot_store(slots.clone()),
    )
    .await
    .expect("prepare AllInOne with execution capacity adapters");

    let make_dispatch = |run: &str, thread: &str| {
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
                    max_steps: Some(2),
                    delegation_limits: Default::default(),
                    model_binding: awaken_runtime_contract::resolved::ResolvedModelCandidate::host(
                        ModelBinding::parse("prov", "model", "acp:test").unwrap(),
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
        let mut req = RunDispatch::new(activation).with_fairness_key("proj:assembled");
        req.placement.runtime_protocol_version = awaken_dispatch::CURRENT_RUNTIME_PROTOCOL_VERSION;
        req.execution_scope = Some(ExecutionScopeRef(ScopeId("ws-assembled".into())));
        req.with_worker_codec_requirements()
    };

    for (run, thread) in [("asm-1", "t-asm-1"), ("asm-2", "t-asm-2")] {
        let enqueue_req = Request::builder()
            .method("POST")
            .uri("/v1/worker/dispatch/enqueue")
            .header("content-type", "application/json")
            .header("x-awaken-worker-id", "worker-1")
            .body(Body::from(
                serde_json::to_vec(&serde_json::json!({
                    "request": make_dispatch(run, thread),
                }))
                .unwrap(),
            ))
            .unwrap();
        let enqueue_resp = prepared
            .private_router
            .clone()
            .oneshot(enqueue_req)
            .await
            .unwrap();
        assert_eq!(enqueue_resp.status(), StatusCode::OK);
    }

    let claim_body = serde_json::to_vec(&serde_json::json!({
        "identity": fixed_identity("worker-1"),
    }))
    .unwrap();

    let req1 = Request::builder()
        .method("POST")
        .uri("/v1/worker/dispatch/claim")
        .header("content-type", "application/json")
        .header("x-awaken-worker-id", "worker-1")
        .body(Body::from(claim_body.clone()))
        .unwrap();
    let resp1 = prepared.private_router.clone().oneshot(req1).await.unwrap();
    assert_eq!(resp1.status(), StatusCode::OK);
    let body1: serde_json::Value =
        serde_json::from_slice(&resp1.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(body1["claimed"]["request"]["activation"]["run_id"], "asm-1");
    assert_eq!(
        slots.snapshot("ws-assembled").await.unwrap().active_total,
        1
    );

    // Second claim must be deferred by the assembled ExecutionCapacityGate (W=1).
    let req2 = Request::builder()
        .method("POST")
        .uri("/v1/worker/dispatch/claim")
        .header("content-type", "application/json")
        .header("x-awaken-worker-id", "worker-1")
        .body(Body::from(claim_body))
        .unwrap();
    let resp2 = prepared.private_router.clone().oneshot(req2).await.unwrap();
    assert_eq!(resp2.status(), StatusCode::OK);
    let body2: serde_json::Value =
        serde_json::from_slice(&resp2.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert!(
        body2["claimed"].is_null(),
        "second claim must be deferred by W=1 capacity gate: {body2}"
    );
    assert_eq!(
        slots.snapshot("ws-assembled").await.unwrap().active_total,
        1
    );

    prepared
        .service_lifecycle
        .shutdown(std::time::Duration::from_secs(5))
        .await
        .expect("clean shutdown");
}
