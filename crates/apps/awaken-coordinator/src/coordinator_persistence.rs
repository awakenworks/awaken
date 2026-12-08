// @formal surface requirement=store.backends.schema_and_adapter_conformance
// @formal reason: This source implements the repository-controlled store product boundary and is
// @formal reason: classified against its product requirement; this link is not a formal-proof claim.
//! Coordinator-owned PostgreSQL persistence selection.
//!
//! The migration command and both standalone/AllInOne startup reuse this one
//! component boundary. Operational migration applies bundles without publishing
//! process globals; Local startup may migrate and connect; Server startup only
//! verifies ledgers before connecting.

use super::postgres_pools::{database_url, open_postgres_pools, postgres_components};
use super::runtime_authority::SchemaAccess;
use super::worker_registry::WorkerDirectoryHandle;
use awaken_deployment_config::CoordinatorStorage;
use awaken_scoped_migration::{
    Dialect, MigrationError, MigrationReleaseBaseline, MigrationReleaseProfile,
    current_release_profiles,
};

#[derive(Clone)]
pub struct CoordinatorPersistence {
    pub worker_directory: WorkerDirectoryHandle,
    pub agent_sessions: Option<std::sync::Arc<dyn awaken_session_application::SessionStore>>,
    pub conditional_sessions:
        Option<std::sync::Arc<dyn awaken_session_contract::SessionConditionalPublication>>,
    pub summary_index: Option<std::sync::Arc<dyn awaken_session_contract::SessionSummaryIndex>>,
    pub runtime_authority: std::sync::Arc<dyn awaken_dispatch_erasure::RuntimeAuthority>,
    /// Process-owned PostgreSQL authority pool shared by guarded writes and
    /// hosted adapters. Dependency reads use a separate bounded pool selected
    /// at startup. `None` is the explicit non-PostgreSQL case.
    pub postgres_pool: Option<sqlx::PgPool>,
    /// Authoritative committed-run recovery view. Hosted compositions reuse
    /// this handle instead of opening a second commit projection.
    pub run_recovery: Option<
        std::sync::Arc<dyn awaken_agent_contract::thread::read::recovery::RunRecoverySource>,
    >,
    /// Authoritative committed-run lifecycle view over the same projection.
    pub run_lifecycle: Option<
        std::sync::Arc<dyn awaken_agent_contract::thread::read::lifecycle::RunLifecycleFeed>,
    >,
}

/// Describe the configured PostgreSQL Coordinator authorities without opening them.
pub fn postgres_migration_profiles(
    storage: &CoordinatorStorage,
    baseline: Option<&MigrationReleaseBaseline>,
) -> Result<Vec<MigrationReleaseProfile>, MigrationError> {
    let dialect = Dialect::Postgres;
    let components = postgres_components(storage);
    let mut profiles = Vec::new();
    if components.dispatch {
        let registry =
            awaken_worker_registry::PostgresWorkerDirectory::postgres_migration_profiles(baseline)?;
        let dispatch =
            awaken_dispatch::PostgresDispatchStore::postgres_migration_profiles(baseline)?;
        profiles.extend(registry);
        profiles.extend(dispatch);
    }
    if components.commit {
        use awaken_store_postgres::{
            COMMIT_PG_COMPATIBLE_VERSIONS, COMMIT_PG_MIGRATION_TARGET, commit_bundle,
            commit_pg_bundle,
        };
        profiles.extend(current_release_profiles(
            &[commit_bundle()?],
            dialect,
            baseline,
        )?);
        let postgres = commit_pg_bundle()?;
        if let Some(baseline) = baseline {
            baseline.validate_bundle_knowledge(&postgres, dialect)?;
        }
        profiles.push(postgres.release_profile(
            dialect,
            COMMIT_PG_MIGRATION_TARGET,
            COMMIT_PG_COMPATIBLE_VERSIONS,
        )?);
    }
    Ok(profiles)
}

/// Apply every configured Coordinator-owned Postgres bundle without starting
/// runtime services or connecting a wake transport.
pub async fn migrate_postgres_schema(storage: &CoordinatorStorage) -> Result<(), String> {
    let Some(url) = database_url(storage)? else {
        return Ok(());
    };
    let pool = awaken_sql_storage::postgres_pool_options()
        .max_connections(storage.postgres_max_connections.get())
        .connect(url)
        .await
        .map_err(|error| error.to_string())?;
    migrate_postgres_schema_with_pool(storage, pool).await
}

/// Agent truth roles selected from one object engine. Other bounded contexts
/// retain their own independent persistence selection.
#[derive(Clone)]
pub struct ObjectAgentPersistence {
    sessions: std::sync::Arc<awaken_session_store::ObjectManagedSessionRepository>,
    runtime: std::sync::Arc<dyn awaken_dispatch_erasure::RuntimeAuthority>,
    claim_routes: std::sync::Arc<awaken_store_s3::S3ComponentStore>,
}
impl ObjectAgentPersistence {
    pub fn sessions(&self) -> std::sync::Arc<dyn awaken_session_application::SessionStore> {
        self.sessions.clone()
    }
    pub fn session_persistence(
        &self,
        clock: std::sync::Arc<dyn awaken_time::WallClock>,
    ) -> awaken_session_application::SessionPersistence {
        awaken_session_application::SessionPersistence::conditional(self.sessions.clone(), clock)
    }

    pub fn runtime_authority(
        &self,
    ) -> std::sync::Arc<dyn awaken_dispatch_erasure::RuntimeAuthority> {
        self.runtime.clone()
    }

    pub fn install_claim_route_maintenance(
        &self,
        lifecycle: &awaken_service_lifecycle::ServiceLifecycle,
    ) {
        let routes = self.claim_routes.clone();
        lifecycle.spawn("s3-claim-route-maintenance", move |cancellation| async move {
            tokio::select! {
                biased;
                () = cancellation.cancelled() => Ok(()),
                () = routes.maintain_claim_requests() => Err("S3 claim route maintenance exited unexpectedly".into()),
            }
        });
    }
}
/// One concrete production selection for Session roots, Run scheduling,
/// committed Thread truth, range history and claim-scoped streaming ports.
pub fn object_agent_persistence(
    storage: awaken_store_s3::S3Storage,
    default_scope: &str,
) -> Result<ObjectAgentPersistence, String> {
    awaken_store_s3::SessionKey::new(default_scope, "_").map_err(|error| error.to_string())?;
    let sessions = std::sync::Arc::new(awaken_session_store::ObjectManagedSessionRepository::new(
        std::sync::Arc::new(
            storage
                .component_store("managed_session")
                .map_err(|error| error.to_string())?,
        ),
    ));
    let claim_routes = std::sync::Arc::new(
        storage
            .component_store("dispatch")
            .map_err(|error| error.to_string())?,
    );
    let runtime = std::sync::Arc::new(super::runtime_authority::ObjectRuntimeAuthority::new(
        storage,
        claim_routes.clone(),
        default_scope,
    ));
    Ok(ObjectAgentPersistence {
        sessions,
        runtime,
        claim_routes,
    })
}

/// Operational migration reuses the composition's one bounded pool. Scope SQL
/// stays in the existing adapters and no wake/runtime global is initialized.
pub async fn migrate_postgres_schema_with_pool(
    storage: &CoordinatorStorage,
    pool: sqlx::PgPool,
) -> Result<(), String> {
    if database_url(storage)?.is_none() {
        return Ok(());
    }
    let components = postgres_components(storage);
    if components.dispatch {
        super::worker_registry::open_postgres_pools(pool.clone(), pool.clone(), false).await?;
    }
    super::runtime_authority::migrate_with_pool(storage, pool).await
}

/// Open only the durable runtime authority a scenario storage selects,
/// applying schemas first.
///
/// Scenario compositions inject their own in-memory `WorkerDirectory`;
/// opening and then discarding a production directory here would create a
/// second authority. Production startup uses [`open`] or [`open_existing`]
/// and therefore still receives the durable Worker registry with it.
#[cfg(any(test, feature = "test-support"))]
pub async fn open_durable_runtime_authority(
    storage: &CoordinatorStorage,
    clock: std::sync::Arc<dyn awaken_time::WallClock>,
) -> Result<std::sync::Arc<dyn awaken_dispatch_erasure::RuntimeAuthority>, String> {
    super::runtime_authority::DurableRuntimeAuthority::open(storage, SchemaAccess::Migrate, clock)
        .await
        .map(|authority| authority as std::sync::Arc<dyn awaken_dispatch_erasure::RuntimeAuthority>)
}

/// Open every Coordinator-owned runtime authority, applying schemas first.
/// This Local-mode path returns the one WorkerDirectory instance that must be
/// injected into every Worker-facing and observation-facing consumer.
pub async fn open(
    storage: &CoordinatorStorage,
    clock: std::sync::Arc<dyn awaken_time::WallClock>,
) -> Result<CoordinatorPersistence, String> {
    open_with(storage, SchemaAccess::Migrate, clock, None, None).await
}

/// Open Coordinator-owned authorities after verifying externally-applied
/// PostgreSQL ledgers. SQLite remains an explicitly durable single-node store.
pub async fn open_existing(
    storage: &CoordinatorStorage,
    clock: std::sync::Arc<dyn awaken_time::WallClock>,
) -> Result<CoordinatorPersistence, String> {
    open_with(storage, SchemaAccess::Verify, clock, None, None).await
}

/// Lifecycle maintenance installer optionally supplied with an external Agent persistence engine.
pub type AgentMaintenanceInstaller =
    std::sync::Arc<dyn Fn(&awaken_service_lifecycle::ServiceLifecycle) + Send + Sync>;

/// Neutral, substrate-independent Agent persistence selection.
///
/// External storage engines inject their paired Session store, optional
/// conditional-publication and summary-index ports, Runtime authority, optional
/// Worker directory, and optional lifecycle maintenance installer through this
/// bundle without coupling Coordinator startup to a concrete storage crate.
#[derive(Clone)]
pub struct ExternalAgentPersistence {
    pub sessions: std::sync::Arc<dyn awaken_session_application::SessionStore>,
    pub conditional_sessions:
        Option<std::sync::Arc<dyn awaken_session_contract::SessionConditionalPublication>>,
    pub summary_index: Option<std::sync::Arc<dyn awaken_session_contract::SessionSummaryIndex>>,
    pub runtime: std::sync::Arc<dyn awaken_dispatch_erasure::RuntimeAuthority>,
    pub worker_directory: Option<WorkerDirectoryHandle>,
    pub install_maintenance: Option<AgentMaintenanceInstaller>,
}

impl ExternalAgentPersistence {
    #[must_use]
    pub fn new(
        sessions: std::sync::Arc<dyn awaken_session_application::SessionStore>,
        runtime: std::sync::Arc<dyn awaken_dispatch_erasure::RuntimeAuthority>,
    ) -> Self {
        Self {
            sessions,
            conditional_sessions: None,
            summary_index: None,
            runtime,
            worker_directory: None,
            install_maintenance: None,
        }
    }

    #[must_use]
    pub fn with_conditional_sessions(
        mut self,
        conditional_sessions: std::sync::Arc<
            dyn awaken_session_contract::SessionConditionalPublication,
        >,
    ) -> Self {
        self.conditional_sessions = Some(conditional_sessions);
        self
    }

    #[must_use]
    pub fn with_summary_index(
        mut self,
        summary_index: std::sync::Arc<dyn awaken_session_contract::SessionSummaryIndex>,
    ) -> Self {
        self.summary_index = Some(summary_index);
        self
    }

    #[must_use]
    pub fn with_worker_directory(mut self, worker_directory: WorkerDirectoryHandle) -> Self {
        self.worker_directory = Some(worker_directory);
        self
    }

    #[must_use]
    pub fn with_maintenance(mut self, installer: AgentMaintenanceInstaller) -> Self {
        self.install_maintenance = Some(installer);
        self
    }

    pub fn install_maintenance_tasks(
        &self,
        lifecycle: &awaken_service_lifecycle::ServiceLifecycle,
    ) {
        if let Some(installer) = &self.install_maintenance {
            installer(lifecycle);
        }
    }
}

impl From<ObjectAgentPersistence> for ExternalAgentPersistence {
    fn from(agent: ObjectAgentPersistence) -> Self {
        let sessions: std::sync::Arc<dyn awaken_session_application::SessionStore> =
            agent.sessions.clone();
        let conditional_sessions: std::sync::Arc<
            dyn awaken_session_contract::SessionConditionalPublication,
        > = agent.sessions.clone();
        let runtime = agent.runtime_authority();
        let maintenance_agent = agent;
        Self {
            sessions,
            conditional_sessions: Some(conditional_sessions),
            summary_index: None,
            runtime,
            worker_directory: None,
            install_maintenance: Some(std::sync::Arc::new(move |lifecycle| {
                maintenance_agent.install_claim_route_maintenance(lifecycle);
            })),
        }
    }
}

/// Select the paired Agent engine while retaining independent Worker directory persistence.
pub async fn open_object_coordinator_persistence(
    storage: &CoordinatorStorage,
    clock: std::sync::Arc<dyn awaken_time::WallClock>,
    agent: ObjectAgentPersistence,
    verify_existing_schema: bool,
) -> Result<CoordinatorPersistence, String> {
    open_external_coordinator_persistence(
        storage,
        clock,
        ExternalAgentPersistence::from(agent),
        verify_existing_schema,
    )
    .await
}

/// Open Coordinator persistence using a neutral external Agent persistence bundle.
pub async fn open_external_coordinator_persistence(
    storage: &CoordinatorStorage,
    clock: std::sync::Arc<dyn awaken_time::WallClock>,
    agent: ExternalAgentPersistence,
    verify_existing_schema: bool,
) -> Result<CoordinatorPersistence, String> {
    let schema = if verify_existing_schema {
        SchemaAccess::Verify
    } else {
        SchemaAccess::Migrate
    };
    open_with(storage, schema, clock, Some(agent), None).await
}

/// Open Coordinator persistence with an optional injected Worker directory override.
pub async fn open_with_worker_directory(
    storage: &CoordinatorStorage,
    clock: std::sync::Arc<dyn awaken_time::WallClock>,
    verify_existing_schema: bool,
    worker_directory: Option<WorkerDirectoryHandle>,
) -> Result<CoordinatorPersistence, String> {
    let schema = if verify_existing_schema {
        SchemaAccess::Verify
    } else {
        SchemaAccess::Migrate
    };
    open_with(storage, schema, clock, None, worker_directory).await
}

async fn open_with(
    storage: &CoordinatorStorage,
    schema: SchemaAccess,
    clock: std::sync::Arc<dyn awaken_time::WallClock>,
    agent: Option<ExternalAgentPersistence>,
    worker_directory_override: Option<WorkerDirectoryHandle>,
) -> Result<CoordinatorPersistence, String> {
    let components = postgres_components(storage);
    let injected_worker_directory = match (
        agent
            .as_ref()
            .and_then(|item| item.worker_directory.clone()),
        worker_directory_override,
    ) {
        (Some(_), Some(_)) => {
            return Err(
                "select either ExternalAgentPersistence::worker_directory or CoordinatorServiceAdapters::worker_directory"
                    .to_owned(),
            );
        }
        (Some(dir), None) | (None, Some(dir)) => Some(dir),
        (None, None) => None,
    };
    let (postgres_pool, postgres_read_pool) = open_postgres_pools(storage).await?;
    let agent_sessions = agent.as_ref().map(|agent| agent.sessions.clone());
    let conditional_sessions = agent
        .as_ref()
        .and_then(|agent| agent.conditional_sessions.clone());
    let summary_index = agent.as_ref().and_then(|agent| agent.summary_index.clone());
    let runtime_authority: std::sync::Arc<dyn awaken_dispatch_erasure::RuntimeAuthority> =
        if let Some(agent) = agent {
            agent.runtime
        } else {
            super::runtime_authority::DurableRuntimeAuthority::open_with_postgres_pools(
                storage,
                schema,
                postgres_pool.clone(),
                postgres_read_pool.clone(),
                clock,
            )
            .await?
        };
    let run_recovery = runtime_authority.shared_recovery_source();
    let run_lifecycle = runtime_authority.shared_lifecycle_feed();
    if agent_sessions.is_none() {
        debug_assert_eq!(
            run_recovery.is_some() && run_lifecycle.is_some(),
            components.exposes_committed_run_feeds()
        );
    }
    let worker_directory = if let Some(directory) = injected_worker_directory {
        directory
    } else if components.dispatch {
        super::worker_registry::open_postgres_pools(
            postgres_pool
                .clone()
                .expect("Postgres dispatch opened the process pool"),
            postgres_read_pool.expect("Postgres dispatch opened the dependency read pool"),
            matches!(schema, SchemaAccess::Verify),
        )
        .await?
    } else {
        let storage_dir = storage.storage_dir.as_deref().ok_or_else(|| {
            "Coordinator SQLite Worker registry requires runtime.storage_dir; refusing volatile Worker identity and generation state"
                .to_owned()
        })?;
        super::worker_registry::open_sqlite(storage_dir).await?
    };
    Ok(CoordinatorPersistence {
        agent_sessions,
        conditional_sessions,
        summary_index,
        worker_directory,
        runtime_authority,
        postgres_pool,
        run_recovery,
        run_lifecycle,
    })
}

#[cfg(test)]
mod tests {
    use super::super::postgres_pools::PostgresComponents;
    use super::*;
    use awaken_deployment_config::{DispatchBackend, StoreKind};
    use awaken_worker_registry::WorkerRegistration;

    use crate::runtime_authority::tests::test_storage;

    #[test]
    fn backend_selection_maps_to_one_coordinator_schema_manifest() {
        // Cause/effect decision table:
        // Cause/effect graph: C1 dispatch uses Postgres; C2 commit uses
        // Postgres. Either cause requires E1 one authority pool plus one
        // dependency-read pool; neither cause yields E0 no pool. Dispatch,
        // commit writes, checkpoint/wake and Worker registry writes clone the
        // authority handle. Registry/commit observations share the read pool,
        // so held authority transactions cannot exhaust their own read quota.
        //
        // E2 is the hosted committed-run read pair, which exists exactly when
        // C2 does; hosted compositions receive E1/E2 from PreparedProcess and
        // therefore never reopen dispatch, commit, or Worker-directory stores.
        //
        // | Rule | C1 dispatch | C2 commit | Pool effect | Feed effect |
        // |---|---|---|---|---|
        // | R1 | no | no | E0 none | E0 none |
        // | R2 | yes | no | E1 pair | E0 none |
        // | R3 | no | yes | E1 pair | E2 pair |
        // | R4 | yes | yes | E1 pair | E2 pair |
        // E3: the same component decision projects the exact schema contexts
        // offline, even when no database URL is available to open a pool.
        let contexts = |storage: &CoordinatorStorage| {
            let mut contexts = postgres_migration_profiles(storage, None)
                .unwrap()
                .into_iter()
                .map(|profile| profile.context().to_owned())
                .collect::<Vec<_>>();
            contexts.sort_unstable();
            contexts
        };
        let mut storage = test_storage();
        assert_eq!(
            postgres_components(&storage),
            PostgresComponents {
                dispatch: false,
                commit: false,
            },
            "R1"
        );
        assert!(!postgres_components(&storage).requires_process_pool(), "R1");
        assert!(
            !postgres_components(&storage).exposes_committed_run_feeds(),
            "R1"
        );

        assert_eq!(contexts(&storage), Vec::<String>::new(), "R1/E3");

        storage.dispatch_backend = DispatchBackend::Postgres;
        assert_eq!(
            postgres_components(&storage),
            PostgresComponents {
                dispatch: true,
                commit: false,
            },
            "R2"
        );
        assert!(postgres_components(&storage).requires_process_pool(), "R2");
        assert!(
            !postgres_components(&storage).exposes_committed_run_feeds(),
            "R2"
        );

        assert_eq!(
            contexts(&storage),
            [
                "awaken.run_dispatch",
                "awaken.run_dispatch.converged",
                "awaken.worker_registry",
                "awaken.worker_registry.converged"
            ],
            "R2/E3"
        );

        storage.dispatch_backend = DispatchBackend::Sqlite;
        storage.store = StoreKind::Postgres;
        assert_eq!(
            postgres_components(&storage),
            PostgresComponents {
                dispatch: false,
                commit: true,
            },
            "R3"
        );
        assert!(postgres_components(&storage).requires_process_pool(), "R3");
        assert!(
            postgres_components(&storage).exposes_committed_run_feeds(),
            "R3"
        );

        assert_eq!(
            contexts(&storage),
            ["awaken.runtime_commit", "awaken.runtime_commit_pg"],
            "R3/E3"
        );

        storage.dispatch_backend = DispatchBackend::Postgres;
        assert_eq!(
            postgres_components(&storage),
            PostgresComponents {
                dispatch: true,
                commit: true,
            },
            "R4"
        );
        assert!(postgres_components(&storage).requires_process_pool(), "R4");
        assert!(
            postgres_components(&storage).exposes_committed_run_feeds(),
            "R4"
        );
        assert_eq!(
            contexts(&storage),
            [
                "awaken.run_dispatch",
                "awaken.run_dispatch.converged",
                "awaken.runtime_commit",
                "awaken.runtime_commit_pg",
                "awaken.worker_registry",
                "awaken.worker_registry.converged"
            ],
            "R4/E3"
        );
    }

    #[tokio::test]
    async fn sqlite_worker_authority_is_durable_and_missing_storage_fails_closed() {
        // Cause/effect graph: dispatch backend + storage coordinate + schema
        // mode -> one WorkerDirectory adapter -> persisted incarnation truth.
        // Decision table (R0, the scenario reference authority, is owned by
        // awaken-cli's scenario runtime selection): R1 production
        // open + SQLite + no storage_dir -> startup error; R2 production open +
        // writable storage_dir -> durable registry; R3 reopen same directory ->
        // exact identity/generation survives. Postgres migrate/verify rules are
        // covered by worker-registry conformance and migration-ledger tests.
        let missing = test_storage();
        let missing_error = match open(&missing, awaken_time::system_clock()).await {
            Ok(_) => panic!("R1 must reject volatile authority"),
            Err(error) => error,
        };
        assert!(missing_error.contains("runtime.storage_dir"), "R1");

        let root = tempfile::tempdir().unwrap();
        let mut durable = test_storage();
        durable.storage_dir = Some(root.path().to_path_buf());
        let directory = open(&durable, awaken_time::system_clock())
            .await
            .expect("R2 durable registry");
        let registered = directory
            .worker_directory
            .register(
                WorkerRegistration {
                    worker_id: "worker-a".into(),
                    incarnation_id: "boot-a".into(),
                    manifest: awaken_worker_contract::WorkerManifest {
                        runtime_protocol: awaken_worker_contract::VersionRange::exact(
                            awaken_worker_contract::CURRENT_RUNTIME_PROTOCOL_VERSION,
                        ),
                        ..awaken_worker_contract::WorkerManifest::default()
                    },
                    create_ledger: None,
                },
                10,
                100,
            )
            .await
            .unwrap();
        drop(directory);

        let reopened = open_existing(&durable, awaken_time::system_clock())
            .await
            .expect("R3 reopen registry");
        assert_eq!(
            reopened.worker_directory.current("worker-a").await.unwrap(),
            Some(registered),
            "R3"
        );
    }
}
