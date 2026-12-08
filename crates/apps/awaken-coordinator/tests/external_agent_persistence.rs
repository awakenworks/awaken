//! Integration tests for neutral [`ExternalAgentPersistence`] and injected
//! [`WorkerDirectoryHandle`] startup seams in `awaken-coordinator`.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use awaken_coordinator::{
    ExternalAgentPersistence, open_coordinator_persistence_with_worker_directory,
    open_external_coordinator_persistence,
};
use awaken_deployment_config::{CoordinatorStorage, DeploymentConfig};
use awaken_dispatch_erasure::{AnyCoordinatorDispatch, ReferenceAuthority};
use awaken_service_lifecycle::ServiceLifecycle;
use awaken_session_contract::{SessionSummaryIndex, SessionSummaryQuery};
use awaken_session_store::SqliteManagedSessionRepository;
use awaken_worker_registry::{MemoryWorkerDirectory, WorkerDirectory, WorkerRegistration};

fn volatile_storage_without_dir() -> CoordinatorStorage {
    DeploymentConfig::ephemeral().coordinator_storage()
}

fn reference_runtime(
    clock: Arc<dyn awaken_time::WallClock>,
) -> Arc<dyn awaken_dispatch_erasure::RuntimeAuthority> {
    let dispatch = awaken_dispatch::MemoryDispatchStore::new(clock.clone());
    let erased = Arc::new(AnyCoordinatorDispatch::from_durable_store(dispatch, None));
    Arc::new(ReferenceAuthority::with_dispatch(clock, erased))
}

#[tokio::test]
async fn open_external_coordinator_persistence_wires_all_injected_ports_without_pg_or_sqlite_registry()
 {
    // Cause/effect: CoordinatorStorage has NO storage_dir and NO database_url
    // (which normally fails closed when opening SQLite/PG worker registry),
    // yet ExternalAgentPersistence supplies every neutral port + worker_directory
    // + summary_index + lifecycle maintenance installer.
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("ext-sessions.db");
    let sessions = Arc::new(
        SqliteManagedSessionRepository::open(db.to_str().unwrap())
            .await
            .unwrap(),
    );
    let clock = awaken_time::system_clock();
    let runtime = reference_runtime(clock.clone());
    let worker_dir: Arc<dyn WorkerDirectory> = Arc::new(MemoryWorkerDirectory::new());

    let started = Arc::new(AtomicBool::new(false));
    let cancelled = Arc::new(AtomicBool::new(false));
    let started_hook = started.clone();
    let cancelled_hook = cancelled.clone();

    let external = ExternalAgentPersistence::new(sessions.clone(), runtime.clone())
        .with_summary_index(sessions.clone())
        .with_worker_directory(worker_dir.clone())
        .with_maintenance(Arc::new(move |lifecycle: &ServiceLifecycle| {
            let started = started_hook.clone();
            let cancelled = cancelled_hook.clone();
            lifecycle.spawn("test-external-maintenance", move |token| async move {
                started.store(true, Ordering::SeqCst);
                token.cancelled().await;
                cancelled.store(true, Ordering::SeqCst);
                Ok(())
            });
        }));

    let opened = open_external_coordinator_persistence(
        &volatile_storage_without_dir(),
        clock,
        external.clone(),
        false,
    )
    .await
    .expect("injected worker_directory bypasses SQLite storage_dir requirement");

    assert!(opened.postgres_pool.is_none(), "no Postgres pool opened");
    assert!(opened.agent_sessions.is_some(), "sessions handle preserved");
    let summary_index: Arc<dyn SessionSummaryIndex> = opened
        .summary_index
        .expect("summary_index handle preserved");
    let empty_page = summary_index
        .list_summaries(&SessionSummaryQuery::for_workspace("ws-1", 10))
        .await
        .unwrap();
    assert!(empty_page.items().is_empty());

    // Verify injected worker_directory is the exact active handle.
    let registered = opened
        .worker_directory
        .register(
            WorkerRegistration {
                worker_id: "w-ext".into(),
                incarnation_id: "inc-1".into(),
                manifest: awaken_worker_contract::WorkerManifest {
                    runtime_protocol: awaken_worker_contract::VersionRange::exact(
                        awaken_worker_contract::CURRENT_RUNTIME_PROTOCOL_VERSION,
                    ),
                    ..Default::default()
                },
                create_ledger: None,
            },
            10,
            100,
        )
        .await
        .unwrap();
    assert_eq!(
        worker_dir.current("w-ext").await.unwrap(),
        Some(registered),
        "writes hit the exact injected WorkerDirectory"
    );

    // Verify lifecycle maintenance task runs and cancels cleanly on shutdown.
    let lifecycle = ServiceLifecycle::new();
    external.install_maintenance_tasks(&lifecycle);
    tokio::task::yield_now().await;
    assert!(started.load(Ordering::SeqCst), "maintenance task spawned");
    lifecycle
        .shutdown(std::time::Duration::from_secs(5))
        .await
        .expect("clean lifecycle shutdown");
    assert!(
        cancelled.load(Ordering::SeqCst),
        "maintenance task cancelled cleanly"
    );
}

#[tokio::test]
async fn open_with_worker_directory_injects_directory_without_storage_dir_when_storage_has_dir_for_runtime()
 {
    let dir = tempfile::tempdir().unwrap();
    let mut storage = volatile_storage_without_dir();
    storage.storage_dir = Some(dir.path().to_path_buf());
    let worker_dir: Arc<dyn WorkerDirectory> = Arc::new(MemoryWorkerDirectory::new());

    let opened = open_coordinator_persistence_with_worker_directory(
        &storage,
        awaken_time::system_clock(),
        false,
        Some(worker_dir.clone()),
    )
    .await
    .expect("open with injected worker_directory");

    assert!(opened.postgres_pool.is_none());
    assert!(
        !dir.path().join("worker_registry.db").exists(),
        "injected WorkerDirectory does not create SQLite worker_registry.db"
    );
    opened
        .worker_directory
        .register(
            WorkerRegistration {
                worker_id: "w-override".into(),
                incarnation_id: "inc-2".into(),
                manifest: awaken_worker_contract::WorkerManifest {
                    runtime_protocol: awaken_worker_contract::VersionRange::exact(
                        awaken_worker_contract::CURRENT_RUNTIME_PROTOCOL_VERSION,
                    ),
                    ..Default::default()
                },
                create_ledger: None,
            },
            10,
            100,
        )
        .await
        .unwrap();
    assert!(worker_dir.current("w-override").await.unwrap().is_some());
}
