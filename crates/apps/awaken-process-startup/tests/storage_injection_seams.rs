//! Integration tests for neutral storage and query-index injection seams in
//! `awaken-process-startup`:
//! - `CoordinatorServiceAdapters::external_agent_persistence`
//! - `CoordinatorServiceAdapters::worker_directory`
//! - `CoordinatorServiceAdapters::captured_content`
//! - `CoordinatorServiceAdapters::session_summary_index`
//! - Fail-closed mutual-exclusion rules across conflicting overrides.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use async_trait::async_trait;
use awaken_captured_content_store::InMemoryCapturedContentStore;
use awaken_coordinator::{AgentObjectStorageConfig, ExternalAgentPersistence};
use awaken_dispatch_erasure::{AnyCoordinatorDispatch, ReferenceAuthority};
use awaken_process_startup::config::{ResolvedDeployment, local_test_deployment_at};
use awaken_process_startup::{
    CapturedContentAdapters, CoordinatorServiceAdapters, ManagedServiceAdapters,
    migrate_deployment_schema, prepare_all_in_one_process_with_services,
};
use awaken_session_contract::{
    SessionRepositoryError, SessionSummaryIndex, SessionSummaryPage, SessionSummaryQuery,
};
use awaken_session_store::SqliteManagedSessionRepository;
use awaken_worker_registry::{MemoryWorkerDirectory, WorkerDirectory};
use axum::body::Body;
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt as _;
use tower::ServiceExt as _;

struct CountingSummaryIndex {
    inner: Arc<SqliteManagedSessionRepository>,
    calls: AtomicUsize,
}

#[async_trait]
impl SessionSummaryIndex for CountingSummaryIndex {
    async fn list_summaries(
        &self,
        query: &SessionSummaryQuery,
    ) -> Result<SessionSummaryPage, SessionRepositoryError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.inner.list_summaries(query).await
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

    // After installation init, redirect captured_content and runtime storage_dir
    // to directories that do NOT exist; injected CapturedContentAdapters and
    // ExternalAgentPersistence::worker_directory must prevent touching either.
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
    let summary_index = Arc::new(CountingSummaryIndex {
        inner: external_sessions.clone(),
        calls: AtomicUsize::new(0),
    });
    let worker_directory: Arc<dyn WorkerDirectory> = Arc::new(MemoryWorkerDirectory::new());
    let capture_store = Arc::new(InMemoryCapturedContentStore::new(
        awaken_time::system_clock(),
    ));

    let maintenance_started = Arc::new(AtomicBool::new(false));
    let maintenance_started_clone = maintenance_started.clone();
    let external = ExternalAgentPersistence::new(
        external_sessions,
        reference_runtime(awaken_time::system_clock()),
    )
    .with_summary_index(summary_index.clone())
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
    // bootstrapped admin bearer token and prove the injected SessionSummaryIndex
    // serves the query.
    let admin_token = std::fs::read_to_string(root.path().join("admin-token"))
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
        summary_index.calls.load(Ordering::SeqCst),
        1,
        "GET /v1/sessions routed through injected SessionSummaryIndex"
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
async fn startup_rejects_conflicting_agent_persistence_worker_directory_and_summary_index_overrides()
 {
    let root = tempfile::tempdir().unwrap();
    let ext_dir = tempfile::tempdir().unwrap();
    let mut deployment = local_deployment(root.path().to_path_buf());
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

    // Case 1: external_agent_persistence + agent_object_storage -> rejected.
    deployment.agent_object_storage = Some(AgentObjectStorageConfig {
        bucket: "test-bucket".into(),
        prefix: "test".into(),
        region: Some("us-east-1".into()),
        endpoint: Some("http://127.0.0.1:9000".into()),
        allow_http: true,
        default_scope: "ws-1".into(),
    });
    let external =
        ExternalAgentPersistence::new(sessions.clone(), reference_runtime(clock.clone()));
    let err1 = match prepare_all_in_one_process_with_services(
        &deployment,
        &key,
        ManagedServiceAdapters::default(),
        CoordinatorServiceAdapters::default().with_external_agent_persistence(external),
    )
    .await
    {
        Ok(_) => panic!(
            "Case 1 must reject conflicting external_agent_persistence and agent_object_storage"
        ),
        Err(error) => error,
    };
    assert!(
        err1.contains("select at most one of external_agent_persistence"),
        "unexpected Case 1 error: {err1}"
    );
    deployment.agent_object_storage = None;

    // Case 2: worker_directory supplied on BOTH ExternalAgentPersistence and CoordinatorServiceAdapters -> rejected.
    let worker_dir_a: Arc<dyn WorkerDirectory> = Arc::new(MemoryWorkerDirectory::new());
    let worker_dir_b: Arc<dyn WorkerDirectory> = Arc::new(MemoryWorkerDirectory::new());
    let external_with_wd =
        ExternalAgentPersistence::new(sessions.clone(), reference_runtime(clock.clone()))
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

    // Case 3: summary_index supplied on BOTH ExternalAgentPersistence and CoordinatorServiceAdapters -> rejected.
    let external_with_idx =
        ExternalAgentPersistence::new(sessions.clone(), reference_runtime(clock))
            .with_summary_index(sessions.clone());
    let err3 = match prepare_all_in_one_process_with_services(
        &deployment,
        &key,
        ManagedServiceAdapters::default(),
        CoordinatorServiceAdapters::default()
            .with_external_agent_persistence(external_with_idx)
            .with_session_summary_index(sessions),
    )
    .await
    {
        Ok(_) => panic!("Case 3 must reject duplicate session_summary_index override"),
        Err(error) => error,
    };
    assert!(
        err3.contains("summary_index"),
        "unexpected Case 3 error: {err3}"
    );
}
