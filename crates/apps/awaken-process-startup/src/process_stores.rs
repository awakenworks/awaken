// @formal entrypoint assembly_role.process_role_projects_exact_startup_authority
// @formal entrypoint assembly_role.worker_never_acquires_service_startup_or_migration_authority
// @formal entrypoint service_lifecycle.startup_wiring_fails_closed_for_unknown_missing_or_extra_authority
// @formal entrypoint service_lifecycle.startup_wiring_is_exact_for_every_service_role
// @formal entrypoint service_lifecycle.startup_wiring_requires_every_role_owned_component
//! Role-owned store groups used by product-process startup.
//!
//! These types make acquisition authority explicit: a split process receives
//! either Control or Coordinator stores, while AllInOne receives both canonical
//! groups.

use std::sync::Arc;

use awaken_service_lifecycle::StartupComponent;

use crate::config;
use crate::postgres_pools;

mod resource_backend;

#[derive(Clone)]
pub(super) struct ProcessResources {
    pub(super) application: awaken_resource_application::ResourcesApplication,
    pub(super) invalidator: std::sync::Arc<awaken_resource_contract::LocalInvalidator>,
}

pub(super) struct ProcessStores {
    /// Explicit deployment metadata shared with split Coordinator admission;
    /// the native IAM owner still decides every operation.
    pub(super) agent_governance: Option<awaken_control::AgentGovernanceConfig>,
    /// Durable installation root used to persist the platform Workspace id.
    pub(super) workspace_root: Option<std::path::PathBuf>,
    /// The one installation Workspace coordinate resolved by store startup and
    /// passed unchanged to IAM, Control, and Coordinator adapters.
    pub(super) platform_workspace: String,
    pub(super) control: Option<ControlStores>,
    pub(super) coordinator: Option<CoordinatorStores>,
    /// The process's one wall clock. Chosen once by the process composition,
    /// used by every store opened here and handed to every component built
    /// over these stores, so no two owners judge time on different clocks.
    pub(super) clock: Arc<dyn awaken_time::WallClock>,
}

pub(super) struct ControlStores {
    pub(super) catalog: Arc<dyn awaken_model_catalog::repo::CatalogRepo>,
    pub(super) credentials: Arc<dyn awaken_credential_vault::repo::ManagedCredentialRepository>,
    pub(super) secrets: Arc<dyn awaken_credential_vault::SecretStore>,
    pub(super) mcp_config: Arc<dyn awaken_agent_config::mcp_config::McpConfigurationRepository>,
    /// Workspace narrowing of the content-capture ceiling (ADR-0050 D3).
    pub(super) telemetry_config: Arc<dyn awaken_config_resolver::WorkspaceTelemetryRepository>,
    /// Workspace permission evaluation configuration (`/v1/config/permission`).
    pub(super) permission_config: Arc<dyn awaken_config_resolver::WorkspacePermissionRepository>,
    pub(super) profiles: Arc<dyn awaken_config_resolver::InferenceProfileStore>,
    pub(super) resources: Arc<dyn awaken_config_resolver::AgentInputBindingRepository>,
    /// Authored webhook endpoints are an id-addressed config resource beside
    /// profiles/MCP: one admin store implements these distinct Control ports.
    pub(super) webhooks: Arc<dyn awaken_config_resolver::WebhookStore>,
    /// Rich Agent drafts and immutable publications, scoped per Workspace.
    pub(super) config: Arc<dyn awaken_agent_config::ScopedConfigRegistry>,
    pub(super) agent_governance: awaken_control::AgentGovernanceStores,
    /// Control-owned subject aggregate and consent facts.
    pub(super) data_subjects: Arc<dyn awaken_data_subject_application::DataSubjectRepo>,
    /// Durable Control erasure process checkpoints over the same adapter.
    pub(super) erasure_jobs: Arc<dyn awaken_data_subject_application::ErasureJobRepo>,
    pub(super) environments: EnvironmentStore,
    pub(super) sandbox_policies: Arc<dyn awaken_provisioning_contract::SandboxExecutionPolicyStore>,
}

/// One physical Environment authority selected by the process composition root.
pub(super) enum EnvironmentStore {
    Sqlite(Arc<awaken_env_store::SqliteEnvRegistry>),
    Postgres(Arc<awaken_env_store::PostgresEnvRegistry>),
    #[cfg(any(test, feature = "test-support"))]
    InMemory(Arc<awaken_env_store::InMemoryEnvRegistry>),
}

impl EnvironmentStore {
    pub(super) fn application(
        &self,
        registrar: Arc<dyn awaken_executable_environment_contract::ExecutableEnvironmentRegistrar>,
        sandbox_policies: Arc<dyn awaken_provisioning_contract::SandboxExecutionPolicyStore>,
    ) -> awaken_environment_application::EnvironmentApplication {
        match self {
            Self::Sqlite(store) => awaken_environment_application::EnvironmentApplication::new(
                store.clone(),
                registrar,
                sandbox_policies,
            ),
            Self::Postgres(store) => awaken_environment_application::EnvironmentApplication::new(
                store.clone(),
                registrar,
                sandbox_policies,
            ),
            #[cfg(any(test, feature = "test-support"))]
            Self::InMemory(store) => awaken_environment_application::EnvironmentApplication::new(
                store.clone(),
                registrar,
                sandbox_policies,
            ),
        }
    }
}

/// Port views over one admin aggregate; no independently opened MCP database.
pub(super) struct AdminStoreViews {
    pub(super) mcp: Arc<dyn awaken_agent_config::mcp_config::McpConfigurationRepository>,
    pub(super) telemetry: Arc<dyn awaken_config_resolver::WorkspaceTelemetryRepository>,
    pub(super) permission: Arc<dyn awaken_config_resolver::WorkspacePermissionRepository>,
    pub(super) profiles: Arc<dyn awaken_config_resolver::InferenceProfileStore>,
    pub(super) resources: Arc<dyn awaken_config_resolver::AgentInputBindingRepository>,
    pub(super) webhooks: Arc<dyn awaken_config_resolver::WebhookStore>,
}
impl AdminStoreViews {
    fn from_store<T>(store: T) -> Self
    where
        T: awaken_agent_config::mcp_config::McpConfigurationRepository
            + awaken_config_resolver::WorkspaceTelemetryRepository
            + awaken_config_resolver::WorkspacePermissionRepository
            + awaken_config_resolver::InferenceProfileStore
            + awaken_config_resolver::AgentInputBindingRepository
            + awaken_config_resolver::WebhookStore
            + 'static,
    {
        let store = Arc::new(store);
        Self {
            mcp: store.clone(),
            telemetry: store.clone(),
            permission: store.clone(),
            profiles: store.clone(),
            resources: store.clone(),
            webhooks: store,
        }
    }
}
pub(super) async fn open_admin_store_views(
    backend: &awaken_control::StoreBackend,
    mode: PostgresSchemaMode,
) -> Result<AdminStoreViews, String> {
    ensure_store_parent(backend)?;
    match backend {
        awaken_control::StoreBackend::Sqlite(path) => {
            let store = awaken_admin_config_api::SqliteAdminStore::open(&path.to_string_lossy())
                .await
                .map_err(|error| format!("open admin SQLite {}: {error}", path.display()))?;
            Ok(AdminStoreViews::from_store(store))
        }
        awaken_control::StoreBackend::Postgres(url) => {
            // Schema mode remains deployment authority.
            let store = match mode {
                PostgresSchemaMode::Migrate => {
                    awaken_admin_config_api::PostgresAdminStore::connect(url).await
                }
                PostgresSchemaMode::Verify => {
                    awaken_admin_config_api::PostgresAdminStore::connect_existing(url).await
                }
            }
            .map_err(|error| format!("connect admin Postgres: {error}"))?;
            Ok(AdminStoreViews::from_store(store))
        }
    }
}

pub(super) type ClaimedRepositoryFactory = Arc<
    dyn Fn(
            Option<Arc<dyn std::any::Any + Send + Sync>>,
        ) -> Result<
            Arc<dyn awaken_session_contract::SessionRepository>,
            awaken_runtime_contract::runs::RunError,
        > + Send
        + Sync,
>;
pub(super) type ClaimedLeaseFactory = Arc<
    dyn Fn(
            Option<Arc<dyn std::any::Any + Send + Sync>>,
        ) -> Result<
            Arc<dyn awaken_session_application_contract::SessionWorkerLeases>,
            awaken_runtime_contract::runs::RunError,
        > + Send
        + Sync,
>;

mod postgres_participation;
pub use postgres_participation::postgres_session_persistence_sources;
use postgres_participation::{
    postgres_lease_factory, postgres_participation, postgres_repository_factory,
};

struct CoordinatorSessionSources {
    repository: ClaimedRepositoryFactory,
    leases: ClaimedLeaseFactory,
}

fn combine_session_persistence_sources(
    repository: ClaimedRepositoryFactory,
    leases: ClaimedLeaseFactory,
) -> Arc<dyn awaken_session_application_contract::SessionPersistenceSource> {
    Arc::new(CoordinatorSessionSources { repository, leases })
}

/// Non-PG fixture stores still provide their exact original pair. A live known
/// PG resource is independent of these owners; unknown/closed resources fail
/// before either source can perform I/O, just as in the concrete openers.
#[cfg(any(test, feature = "test-support"))]
pub fn independent_session_persistence(
    repository: Arc<dyn awaken_session_contract::SessionRepository>,
    leases: Arc<dyn awaken_session_application_contract::SessionWorkerLeases>,
) -> Arc<dyn awaken_session_application_contract::SessionPersistenceSource> {
    combine_session_persistence_sources(
        Arc::new(move |resource| {
            let _ = postgres_participation(resource)?;
            Ok(repository.clone())
        }),
        Arc::new(move |resource| {
            let _ = postgres_participation(resource)?;
            Ok(leases.clone())
        }),
    )
}
impl awaken_session_application_contract::SessionPersistenceSource for CoordinatorSessionSources {
    fn prepare_session_persistence(
        &self,
        resource: Option<Arc<dyn std::any::Any + Send + Sync>>,
    ) -> Result<
        awaken_session_application_contract::ClaimedSessionPersistence,
        awaken_runtime_contract::runs::RunError,
    > {
        let guarded = resource.is_some();
        let repository = (self.repository)(resource.clone())?;
        let leases = (self.leases)(resource)?;
        let selected = awaken_session_application_contract::ClaimedSessionPersistence::session(
            repository, leases,
        );
        // This is the actual validated technical call scope, not a Thread
        // cursor or lifecycle inference. Independent Root sources in this
        // guarded scope also conservatively omit this one lossy diagnostic.
        Ok(if guarded {
            selected.defer_root_observation()
        } else {
            selected
        })
    }
}

/// Retention-sweep view over the Coordinator's captured-content store so
/// expired records are pruned periodically (GDPR Art. 5(e) storage limitation).
#[derive(Clone)]
pub(super) enum CapturedContentSweeper {
    Sqlite(Arc<awaken_captured_content_store::SqliteCapturedContentStore>),
    Postgres(Arc<awaken_captured_content_store::PgCapturedContentStore>),
    #[cfg(any(test, feature = "test-support"))]
    InMemory(Arc<awaken_captured_content_store::InMemoryCapturedContentStore>),
}

impl CapturedContentSweeper {
    pub(super) async fn sweep_expired(&self, ttl_millis: i64, now_ms: i64) -> usize {
        match self {
            Self::Sqlite(store) => store.sweep_expired(ttl_millis, now_ms).await,
            Self::Postgres(store) => store.sweep_expired(ttl_millis, now_ms).await,
            #[cfg(any(test, feature = "test-support"))]
            Self::InMemory(store) => store.sweep_expired(ttl_millis, now_ms),
        }
    }
}

pub(super) struct CoordinatorStores {
    /// Resources is a sibling component. Coordinator mounts its ports but never
    /// opens or receives Control's Resource-authoring/admin store.
    pub(super) resources: ProcessResources,
    /// Durable home for the Managed Session aggregate and lifecycle outbox.
    pub(super) sessions: Arc<dyn awaken_session_application::SessionStore>,
    pub(super) conditional_sessions:
        Option<Arc<dyn awaken_session_contract::SessionConditionalPublication>>,
    /// Coordinator-owned short-lived application capabilities. It shares the
    /// selected Session database but has its own aggregate table and ledger.
    pub(super) application_access:
        Arc<awaken_coordinator::application_access_store::ApplicationAccessStore>,
    /// Coordinator-owned Deployment and DeploymentRun view over the same physical
    /// repository as Session.
    pub(super) deployments: Arc<dyn awaken_deployment_contract::DeploymentRepository>,
    /// The same physical Session store viewed through the Dream process-store port.
    pub(super) dream_process_store: Arc<dyn awaken_session_dream_contract::DreamProcessStore>,
    /// Same Session application repository viewed through the extraction-work
    /// interface; kept separate from MemoryRepository and IAM.
    pub(super) memory_extractions: Arc<dyn awaken_ext_memory::MemoryExtractionRepository>,
    /// Coordinator-owned subject-tagged content write port.
    pub(super) capture_sink: Arc<dyn awaken_runtime_contract::CaptureSink>,
    /// A second view of the exact same captured-content adapter for Control's
    /// authenticated erasure command.
    pub(super) captured_content_eraser: Arc<dyn awaken_data_governance_contract::ContentEraser>,
    /// Periodic retention-sweep handle over the owned captured-content store.
    pub(super) captured_content_sweeper: Option<CapturedContentSweeper>,
    pub(super) environment_work: awaken_environment_application::execution::WorkQueue,
    pub(super) claimed_persistence:
        Arc<dyn awaken_session_application_contract::SessionPersistenceSource>,
}

/// Every typed port backed by the one canonical Managed Session repository.
/// Process assembly retains these views and never opens the shared store twice.
pub(super) struct SessionStoreViews {
    pub(super) claimed_repository: ClaimedRepositoryFactory,
    pub(super) sessions: Arc<dyn awaken_session_application::SessionStore>,
    pub(super) deployments: Arc<dyn awaken_deployment_contract::DeploymentRepository>,
    pub(super) memory_extractions: Arc<dyn awaken_ext_memory::MemoryExtractionRepository>,
    pub(super) dream_process_store: Arc<dyn awaken_session_dream_contract::DreamProcessStore>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum PostgresSchemaMode {
    Migrate,
    Verify,
}

pub(super) fn ensure_store_parent(backend: &awaken_control::StoreBackend) -> Result<(), String> {
    if let awaken_control::StoreBackend::Sqlite(path) = backend
        && let Some(parent) = path.parent()
    {
        std::fs::create_dir_all(parent)
            .map_err(|error| format!("create store directory {}: {error}", parent.display()))?;
    }
    Ok(())
}

/// Open the shared coordinator database's canonical schema owner before any
/// sibling WorkQueue/ApplicationAccess adapter can create its own ledger.
pub(super) async fn open_session_store_views(
    backend: &awaken_control::StoreBackend,
    postgres_schema: PostgresSchemaMode,
    postgres_pools: &mut crate::postgres_pools::ProcessPostgresPools,
) -> Result<SessionStoreViews, String> {
    use awaken_control::StoreBackend;

    ensure_store_parent(backend)?;
    match backend {
        StoreBackend::Sqlite(path) => {
            let repository = Arc::new(
                awaken_session_store::SqliteManagedSessionRepository::open(&path.to_string_lossy())
                    .await
                    .map_err(|error| format!("open sessions SQLite {}: {error}", path.display()))?,
            );
            let original = repository.clone();
            let claimed_repository: ClaimedRepositoryFactory = Arc::new(move |resource| {
                let _participation = postgres_participation(resource)?;
                // A SQLite owner is an actual independent source, not a
                // same-URL inference about PostgreSQL connection ownership.
                Ok(original.clone() as Arc<dyn awaken_session_contract::SessionRepository>)
            });
            Ok(SessionStoreViews {
                claimed_repository,
                sessions: repository.clone(),
                deployments: repository.clone(),
                memory_extractions: repository.clone(),
                dream_process_store: repository,
            })
        }
        StoreBackend::Postgres(url) => {
            let repository = Arc::new(
                match postgres_schema {
                    PostgresSchemaMode::Migrate => {
                        awaken_session_store::PostgresManagedSessionRepository::with_pool(
                            postgres_pools.get(url).await?,
                        )
                        .await
                    }
                    PostgresSchemaMode::Verify => {
                        awaken_session_store::PostgresManagedSessionRepository::with_existing_pool(
                            postgres_pools.get(url).await?,
                        )
                        .await
                    }
                }
                .map_err(|error| format!("connect sessions Postgres: {error}"))?,
            );
            let claimed_repository = postgres_repository_factory(repository.clone());
            Ok(SessionStoreViews {
                claimed_repository,
                sessions: repository.clone(),
                deployments: repository.clone(),
                memory_extractions: repository.clone(),
                dream_process_store: repository,
            })
        }
    }
}

pub(super) async fn open_environment_work(
    backend: &awaken_control::StoreBackend,
    postgres_schema: PostgresSchemaMode,
    clock: Arc<dyn awaken_time::WallClock>,
    postgres_pools: &mut crate::postgres_pools::ProcessPostgresPools,
) -> Result<
    (
        awaken_environment_application::execution::WorkQueue,
        ClaimedLeaseFactory,
    ),
    String,
> {
    use awaken_control::StoreBackend;
    ensure_store_parent(backend)?;
    match backend {
        StoreBackend::Sqlite(path) => {
            let queue = Arc::new(
                awaken_work_store::SqliteWorkQueue::open(&path.to_string_lossy(), clock)
                    .await
                    .map_err(|error| {
                        format!("open work queue SQLite {}: {error}", path.display())
                    })?,
            );
            let original = queue.clone();
            let factory: ClaimedLeaseFactory = Arc::new(move |resource| {
                let _participation = postgres_participation(resource)?;
                Ok(
                    awaken_environment_application::execution::session_worker_leases(
                        original.clone(),
                    ),
                )
            });
            Ok((queue.into(), factory))
        }
        StoreBackend::Postgres(url) => {
            let queue = Arc::new(
                match postgres_schema {
                    PostgresSchemaMode::Migrate => {
                        awaken_work_store::PostgresWorkQueue::with_pool(
                            postgres_pools.get(url).await?,
                            clock,
                        )
                        .await
                    }
                    PostgresSchemaMode::Verify => {
                        awaken_work_store::PostgresWorkQueue::with_existing_pool(
                            postgres_pools.get(url).await?,
                            clock,
                        )
                        .await
                    }
                }
                .map_err(|error| format!("connect work queue Postgres: {error}"))?,
            );
            let factory = postgres_lease_factory(queue.clone());
            Ok((queue.into(), factory))
        }
    }
}

pub(super) async fn open_application_access(
    backend: &awaken_control::StoreBackend,
    postgres_schema: PostgresSchemaMode,
    clock: Arc<dyn awaken_time::WallClock>,
    postgres_pools: &mut crate::postgres_pools::ProcessPostgresPools,
) -> Result<Arc<awaken_coordinator::application_access_store::ApplicationAccessStore>, String> {
    use awaken_control::StoreBackend;

    let store = match backend {
        StoreBackend::Sqlite(path) => {
            awaken_coordinator::application_access_store::ApplicationAccessStore::open_sqlite(
                &path.to_string_lossy(),
                clock,
            )
            .await
            .map_err(|error| format!("open application access SQLite: {error}"))?
        }
        StoreBackend::Postgres(url) => match postgres_schema {
            PostgresSchemaMode::Migrate => {
                awaken_coordinator::application_access_store::ApplicationAccessStore::with_postgres_pool(
                    postgres_pools.get(url).await?, clock,
                )
                .await
            }
            PostgresSchemaMode::Verify => {
                awaken_coordinator::application_access_store::ApplicationAccessStore::with_existing_postgres_pool(
                    postgres_pools.get(url).await?, clock,
                )
                .await
            }
        }
        .map_err(|error| format!("connect application access Postgres: {error}"))?,
    };
    Ok(Arc::new(store))
}

/// Open the canonical role-owned stores selected by
/// [`ControlStoreConfig`](awaken_control::ControlStoreConfig). The compatibility
/// bundle resolves backend addresses, but this function acquires only the group
/// owned by `role`; split Control and Coordinator never share authority stores.
pub(super) struct ProcessStoreOpenOptions<'a> {
    pub(super) agent_sessions: Option<Arc<dyn awaken_session_application::SessionStore>>,
    pub(super) conditional_sessions:
        Option<Arc<dyn awaken_session_contract::SessionConditionalPublication>>,
    pub(super) captured_content: Option<crate::CapturedContentAdapters>,
    pub(super) control: awaken_control::ControlStoreConfig,
    pub(super) agent_governance: Option<awaken_control::AgentGovernanceConfig>,
    pub(super) coordinator: config::CoordinatorStoreConfig,
    pub(super) resources: Option<ProcessResources>,
    pub(super) postgres_pools: &'a mut postgres_pools::ProcessPostgresPools,
    pub(super) workspace_root: std::path::PathBuf,
    /// Exact deployment coordinate already proven by installation admission.
    /// `None` lets the same local marker authority generate the first value.
    pub(super) platform_workspace: Option<String>,
    /// Whether this role owns persistence under `workspace_root`. Mixed
    /// local/PostgreSQL deployments publish the already-fenced remote coordinate
    /// through the same local marker after every owned store succeeds.
    pub(super) publish_local_workspace: bool,
    pub(super) seal_key: Option<&'a [u8; 32]>,
    pub(super) role: config::Role,
    pub(super) postgres_schema: PostgresSchemaMode,
    /// The process's one wall clock; see [`ProcessStores::clock`].
    pub(super) clock: Arc<dyn awaken_time::WallClock>,
}

pub(super) async fn open_process_stores(
    options: ProcessStoreOpenOptions<'_>,
) -> Result<ProcessStores, String> {
    use awaken_control::StoreBackend;

    let ProcessStoreOpenOptions {
        control: cfg,
        agent_governance,
        agent_sessions,
        conditional_sessions,
        captured_content: injected_captured_content,
        coordinator: coordinator_cfg,
        resources,
        postgres_pools,
        workspace_root,
        platform_workspace: remote_platform_workspace,
        publish_local_workspace,
        seal_key: key,
        role,
        postgres_schema,
        clock,
    } = options;

    let path = |p: &std::path::Path| p.to_string_lossy().into_owned();

    let opens_control = role_owns_control_component(role);
    let catalog: Option<Arc<dyn awaken_model_catalog::repo::CatalogRepo>> = if opens_control {
        ensure_store_parent(&cfg.catalog)?;
        Some(match &cfg.catalog {
            StoreBackend::Sqlite(p) => Arc::new(
                awaken_model_catalog_store::SqliteCatalogRepo::open(&path(p))
                    .await
                    .map_err(|error| format!("open catalog SQLite {}: {error}", p.display()))?,
            ),
            StoreBackend::Postgres(url) => Arc::new(
                match postgres_schema {
                    PostgresSchemaMode::Migrate => {
                        awaken_model_catalog_store::PostgresCatalogRepo::with_pool(
                            postgres_pools.get(url).await?,
                        )
                        .await
                    }
                    PostgresSchemaMode::Verify => {
                        awaken_model_catalog_store::PostgresCatalogRepo::with_existing_pool(
                            postgres_pools.get(url).await?,
                        )
                        .await
                    }
                }
                .map_err(|error| format!("connect catalog Postgres: {error}"))?,
            ),
        })
    } else {
        None
    };

    // The credential repo and its sealed-secret blobs share the one credential backend.
    let (credentials, secrets) = if opens_control {
        ensure_store_parent(&cfg.credential)?;
        let key = key.ok_or_else(|| "Control stores require the Control seal key".to_owned())?;
        let triple: (
            Arc<dyn awaken_credential_vault::repo::ManagedCredentialRepository>,
            Arc<dyn awaken_credential_vault::SecretStore>,
        ) = match &cfg.credential {
            StoreBackend::Sqlite(p) => {
                let file = path(p);
                let (creds, blobs) = awaken_credential_store::sqlite::open_migrated_pair(&file)
                    .await
                    .map_err(|error| format!("open credential SQLite {}: {error}", p.display()))?;
                (
                    Arc::new(creds),
                    Arc::new(awaken_credential_store::SealedAeadSecretStore::over(
                        key,
                        Arc::new(blobs),
                    )),
                )
            }
            StoreBackend::Postgres(url) => {
                let (creds, blobs) = match postgres_schema {
                    PostgresSchemaMode::Migrate => {
                        awaken_credential_store::postgres::with_pool_pair(
                            postgres_pools.get(url).await?,
                        )
                        .await
                        .map_err(|error| format!("connect credential Postgres: {error}"))?
                    }
                    PostgresSchemaMode::Verify => {
                        awaken_credential_store::postgres::with_existing_pool_pair(
                            postgres_pools.get(url).await?,
                        )
                        .await
                        .map_err(|error| format!("connect credential Postgres: {error}"))?
                    }
                };
                (
                    Arc::new(creds),
                    Arc::new(awaken_credential_store::SealedAeadSecretStore::over(
                        key,
                        Arc::new(blobs),
                    )),
                )
            }
        };
        (Some(triple.0), Some(triple.1))
    } else {
        (None, None)
    };

    let admin_views = if opens_control {
        Some(open_admin_store_views(&cfg.admin, postgres_schema).await?)
    } else {
        None
    };

    // The Managed Session repository owns the shared coordinator database's
    // canonical schema. Open it before WorkQueue or ApplicationAccess can
    // create sibling ledgers in the same file/database, then retain every port
    // view over this exact repository rather than opening it again below.
    let mut session_views = if role_owns_managed_execution(role) {
        Some(
            open_session_store_views(&coordinator_cfg.sessions, postgres_schema, postgres_pools)
                .await?,
        )
    } else {
        None
    };

    if let Some(sessions) = agent_sessions {
        let views = session_views
            .as_mut()
            .ok_or("Agent Session override requires managed execution role")?;
        let override_sessions = sessions.clone();
        views.sessions = sessions;
        views.claimed_repository = Arc::new(move |resource| {
            let _ = postgres_participation(resource)?;
            Ok(override_sessions.clone())
        });
    }

    // A remote coordinate was already fenced by the PostgreSQL installation
    // gate. Local identity publication is deliberately deferred until every
    // role-owned store below has opened successfully.
    let mut platform_workspace = remote_platform_workspace;

    let environment_work = if role_owns_managed_execution(role) {
        Some(
            open_environment_work(
                &coordinator_cfg.sessions,
                postgres_schema,
                clock.clone(),
                postgres_pools,
            )
            .await?,
        )
    } else {
        None
    };

    let coordinator = if role_owns_managed_execution(role) {
        let application_access = open_application_access(
            &coordinator_cfg.sessions,
            postgres_schema,
            clock.clone(),
            postgres_pools,
        )
        .await?;
        let SessionStoreViews {
            claimed_repository,
            sessions,
            deployments,
            memory_extractions,
            dream_process_store,
        } = session_views
            .take()
            .expect("Managed Execution opens the canonical Session repository first");
        let (capture_sink, captured_content_eraser, captured_content_sweeper): (
            Arc<dyn awaken_runtime_contract::CaptureSink>,
            Arc<dyn awaken_data_governance_contract::ContentEraser>,
            Option<CapturedContentSweeper>,
        ) = if let Some(adapters) = injected_captured_content {
            (adapters.sink, adapters.eraser, None)
        } else {
            ensure_store_parent(&coordinator_cfg.captured_content)?;
            match &coordinator_cfg.captured_content {
                StoreBackend::Sqlite(p) => {
                    let store = Arc::new(
                        awaken_captured_content_store::SqliteCapturedContentStore::open(
                            &path(p),
                            clock.clone(),
                        )
                        .await
                        .map_err(|error| {
                            format!("open captured-content SQLite {}: {error}", p.display())
                        })?,
                    );
                    (
                        store.clone(),
                        store.clone(),
                        Some(CapturedContentSweeper::Sqlite(store)),
                    )
                }
                StoreBackend::Postgres(url) => {
                    let store = Arc::new(
                        match postgres_schema {
                            PostgresSchemaMode::Migrate => {
                                awaken_captured_content_store::PgCapturedContentStore::with_pool(
                                    postgres_pools.get(url).await?,
                                    clock.clone(),
                                )
                                .await
                            }
                            PostgresSchemaMode::Verify => {
                                awaken_captured_content_store::PgCapturedContentStore::with_existing_pool(
                                    postgres_pools.get(url).await?,
                                    clock.clone(),
                                )
                                .await
                            }
                        }
                        .map_err(|error| format!("connect captured-content Postgres: {error}"))?,
                    );
                    (
                        store.clone(),
                        store.clone(),
                        Some(CapturedContentSweeper::Postgres(store)),
                    )
                }
            }
        };
        let (environment_work, claimed_leases) =
            environment_work.expect("Coordinator role opens WorkQueue");
        Some(CoordinatorStores {
            resources: resources
                .ok_or_else(|| "Coordinator stores require Resources application".to_owned())?,
            sessions,
            conditional_sessions,
            application_access,
            deployments,
            memory_extractions,
            dream_process_store,
            capture_sink,
            captured_content_eraser,
            captured_content_sweeper,
            environment_work,
            claimed_persistence: combine_session_persistence_sources(
                claimed_repository,
                claimed_leases,
            ),
        })
    } else {
        None
    };

    let config: Option<(
        Arc<dyn awaken_agent_config::ScopedConfigRegistry>,
        awaken_control::AgentGovernanceStores,
    )> = if opens_control {
        ensure_store_parent(&cfg.config)?;
        Some(match &cfg.config {
            StoreBackend::Sqlite(p) => {
                let store = Arc::new(
                    awaken_config_store::SqliteConfigStore::open(&path(p))
                        .await
                        .map_err(|error| format!("open config SQLite {}: {error}", p.display()))?,
                );
                (
                    store.clone(),
                    awaken_control::AgentGovernanceStores::new(store, agent_governance.clone()),
                )
            }
            StoreBackend::Postgres(url) => {
                let store = Arc::new(
                    match postgres_schema {
                        PostgresSchemaMode::Migrate => {
                            awaken_config_store::PostgresConfigStore::with_pool(
                                postgres_pools.get(url).await?,
                            )
                            .await
                        }
                        PostgresSchemaMode::Verify => {
                            awaken_config_store::PostgresConfigStore::with_existing_pool(
                                postgres_pools.get(url).await?,
                            )
                            .await
                        }
                    }
                    .map_err(|error| format!("connect config Postgres: {error}"))?,
                );
                (
                    store.clone(),
                    awaken_control::AgentGovernanceStores::new(store, agent_governance.clone()),
                )
            }
        })
    } else {
        None
    };

    let data_subject = if opens_control {
        ensure_store_parent(&cfg.data_subject)?;
        let repo: Arc<dyn awaken_data_subject_application::DataSubjectRepo>;
        let jobs: Arc<dyn awaken_data_subject_application::ErasureJobRepo>;
        match &cfg.data_subject {
            StoreBackend::Sqlite(p) => {
                let store = Arc::new(
                    awaken_data_subject_store::SqliteDataSubjectRepo::open(&path(p))
                        .await
                        .map_err(|error| {
                            format!("open data-subject SQLite {}: {error}", p.display())
                        })?,
                );
                repo = store.clone();
                jobs = store;
            }
            StoreBackend::Postgres(url) => {
                let store = Arc::new(
                    match postgres_schema {
                        PostgresSchemaMode::Migrate => {
                            awaken_data_subject_store::PgDataSubjectRepo::with_pool(
                                postgres_pools.get(url).await?,
                            )
                            .await
                        }
                        PostgresSchemaMode::Verify => {
                            awaken_data_subject_store::PgDataSubjectRepo::with_existing_pool(
                                postgres_pools.get(url).await?,
                            )
                            .await
                        }
                    }
                    .map_err(|error| format!("connect data-subject Postgres: {error}"))?,
                );
                repo = store.clone();
                jobs = store;
            }
        }
        Some((repo, jobs))
    } else {
        None
    };

    let control_environment = if opens_control {
        ensure_store_parent(&cfg.environment)?;
        Some(match &cfg.environment {
            StoreBackend::Sqlite(environment_path) => (
                EnvironmentStore::Sqlite(Arc::new(
                    awaken_env_store::SqliteEnvRegistry::open(
                        &path(environment_path),
                        clock.clone(),
                    )
                    .await
                    .map_err(|error| format!("open environments SQLite: {error}"))?,
                )),
                Arc::new(
                    awaken_sandbox_policy_store::SqliteSandboxExecutionPolicyStore::open(&path(
                        environment_path,
                    ))
                    .await
                    .map_err(|error| format!("open sandbox policies SQLite: {error}"))?,
                )
                    as Arc<dyn awaken_provisioning_contract::SandboxExecutionPolicyStore>,
            ),
            StoreBackend::Postgres(url) => {
                let environments = match postgres_schema {
                    PostgresSchemaMode::Migrate => {
                        awaken_env_store::PostgresEnvRegistry::with_pool(
                            postgres_pools.get(url).await?,
                            clock.clone(),
                        )
                        .await
                    }
                    PostgresSchemaMode::Verify => {
                        awaken_env_store::PostgresEnvRegistry::with_existing_pool(
                            postgres_pools.get(url).await?,
                            clock.clone(),
                        )
                        .await
                    }
                }
                .map_err(|error| format!("connect environments Postgres: {error}"))?;
                let sandbox_policies = match postgres_schema {
                    PostgresSchemaMode::Migrate => {
                        awaken_sandbox_policy_store::PostgresSandboxExecutionPolicyStore::with_pool(
                            postgres_pools.get(url).await?,
                        )
                        .await
                    }
                    PostgresSchemaMode::Verify => {
                        awaken_sandbox_policy_store::PostgresSandboxExecutionPolicyStore::with_existing_pool(postgres_pools.get(url).await?).await
                    }
                }
                .map_err(|error| format!("connect sandbox policies Postgres: {error}"))?;
                (
                    EnvironmentStore::Postgres(Arc::new(environments)),
                    Arc::new(sandbox_policies)
                        as Arc<dyn awaken_provisioning_contract::SandboxExecutionPolicyStore>,
                )
            }
        })
    } else {
        None
    };

    // Publish or reuse the one local installation coordinate only after every
    // owned store has opened. A crash before this point leaves a store-first
    // state that only an explicit initialization retry may complete; a marker
    // created by Control/ACP remains insufficient evidence for Coordinator until
    // its canonical Session store has also opened.
    let platform_workspace = match platform_workspace.take() {
        Some(workspace) if publish_local_workspace => {
            awaken_installation_workspace::publish_at(&workspace_root, &workspace).map_err(
                |error| {
                    format!(
                        "publish platform Workspace identity under {}: {error}",
                        workspace_root.display()
                    )
                },
            )?
        }
        Some(workspace) => workspace,
        None => awaken_installation_workspace::provision_at(
            &workspace_root,
            awaken_deployment_config::mint_local_workspace,
        ),
    };
    Ok(ProcessStores {
        agent_governance,
        workspace_root: Some(workspace_root),
        platform_workspace,
        clock,
        control: if opens_control {
            let (environments, sandbox_policies) =
                control_environment.expect("Control role opens Environment stores");
            let admin = admin_views.expect("Control role opens admin store");
            let (data_subjects, erasure_jobs) =
                data_subject.expect("Control role opens Data Subject store");
            let (config, agent_governance) = config.expect("Control role opens Config store");
            Some(ControlStores {
                catalog: catalog.expect("Control role opens Catalog"),
                credentials: credentials.expect("Control role opens CredentialRepo"),
                secrets: secrets.expect("Control role opens SecretStore"),
                mcp_config: admin.mcp,
                telemetry_config: admin.telemetry,
                permission_config: admin.permission,
                profiles: admin.profiles,
                resources: admin.resources,
                webhooks: admin.webhooks,
                config,
                agent_governance,
                data_subjects,
                erasure_jobs,
                environments,
                sandbox_policies,
            })
        } else {
            None
        },
        coordinator,
    })
}

/// One independently owned schema group selected by the deployment role. The
/// list is also the order in which AllInOne configures the same canonical groups.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum MigrationComponent {
    /// Every Control-owned authority, including Data Subject, Environment, and
    /// sandbox policy configuration.
    Control,
    /// Coordinator authorities and its rebuildable executable projections.
    Coordinator,
    /// The co-deployed but independently owned Resources application.
    Resources,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct MigrationManifest {
    role: config::Role,
}

impl MigrationManifest {
    /// Migration ownership is a projection of the canonical startup manifest,
    /// not a second per-role table. The co-located Worker deliberately has no database
    /// migration component.
    pub(super) const fn contains(self, component: &MigrationComponent) -> bool {
        let startup_component = match component {
            MigrationComponent::Control => StartupComponent::Control,
            MigrationComponent::Coordinator => StartupComponent::Coordinator,
            MigrationComponent::Resources => StartupComponent::Resources,
        };
        self.role.owns_startup_component(startup_component)
    }
}

pub(super) const fn migration_manifest(role: config::Role) -> MigrationManifest {
    MigrationManifest { role }
}

pub(super) const fn role_owns_control_component(role: config::Role) -> bool {
    role.owns_startup_component(StartupComponent::Control)
}

pub(super) const fn role_owns_managed_execution(role: config::Role) -> bool {
    role.owns_startup_component(StartupComponent::Coordinator)
}

#[cfg(test)]
pub(super) const fn role_hosts_resources(role: config::Role) -> bool {
    role.owns_startup_component(StartupComponent::Resources)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn claimed_source_selection_preserves_the_actual_pair_and_refuses_unknown_resource() {
        // P1 original independent sources with no held resource -> the exact
        // original Root and Work Arcs. P2 unknown technical resource -> typed
        // refusal before participant I/O, never an ordinary-source fallback.
        // P3 P2 cannot mutate the selection: the next P1 still returns both
        // original Arcs. Closed PG resources are covered by the live resource
        // and PG participant cases; this table does not substitute a fake PG.
        let stores = crate::local_process_stores::in_memory_process_stores().await;
        let coordinator = stores.coordinator.unwrap();
        let original: Arc<dyn awaken_session_contract::SessionRepository> =
            coordinator.sessions.clone();
        let first = coordinator
            .claimed_persistence
            .prepare_session_persistence(None)
            .unwrap();
        assert!(
            Arc::ptr_eq(&first.repository().unwrap(), &original),
            "P1 Root"
        );
        let error = coordinator
            .claimed_persistence
            .prepare_session_persistence(Some(Arc::new(())))
            .err()
            .expect("P2 unknown resource");
        assert_eq!(error.code, "session_persistence_source_misconfigured", "P2");
        let after = coordinator
            .claimed_persistence
            .prepare_session_persistence(None)
            .unwrap();
        assert!(
            Arc::ptr_eq(&after.repository().unwrap(), &original),
            "P3 Root"
        );
        assert!(
            Arc::ptr_eq(&first.leases().unwrap(), &after.leases().unwrap()),
            "P3 Work"
        );
    }

    #[test]
    fn migration_manifest_follows_bounded_context_ownership() {
        // Cause/effect decision table:
        // R1 Control -> one Control migration unit, including every Control
        // authority schema.
        // R2 Coordinator -> Coordinator + co-deployed Resources; executable
        // Agent/Environment projections are internal to the Coordinator unit.
        // R3 Worker -> no authority schema and therefore no database access.
        // R4 AllInOne -> the same three canonical units; local executable
        // projections remain in memory and never become another manifest unit.
        let control = migration_manifest(config::Role::Control);
        assert!(control.contains(&MigrationComponent::Control), "R1");
        assert!(!control.contains(&MigrationComponent::Resources), "R1");
        assert!(!control.contains(&MigrationComponent::Coordinator), "R1");

        let coordinator = migration_manifest(config::Role::Coordinator);
        assert!(!coordinator.contains(&MigrationComponent::Control), "R2");
        assert!(coordinator.contains(&MigrationComponent::Resources), "R2");
        assert!(coordinator.contains(&MigrationComponent::Coordinator), "R2");

        let worker = migration_manifest(config::Role::Worker);
        assert!(!worker.contains(&MigrationComponent::Control), "R3");
        assert!(!worker.contains(&MigrationComponent::Resources), "R3");
        assert!(!worker.contains(&MigrationComponent::Coordinator), "R3");

        let all_in_one = migration_manifest(config::Role::AllInOne);
        assert!(all_in_one.contains(&MigrationComponent::Control), "R4");
        assert!(all_in_one.contains(&MigrationComponent::Resources), "R4");
        assert!(all_in_one.contains(&MigrationComponent::Coordinator), "R4");
    }

    #[tokio::test]
    async fn agent_session_override_replaces_both_sessions_and_claimed_repository() {
        let dir = tempfile::tempdir().expect("tempdir");
        let deployment = config::ResolvedDeployment::load(
            config::ConfigOverrides {
                data_dir: Some(dir.path().to_path_buf()),
                ..Default::default()
            },
            awaken_time::system_clock(),
        )
        .expect("load local deployment");
        let override_store: Arc<dyn awaken_session_application::SessionStore> = Arc::new(
            awaken_session_store::SqliteManagedSessionRepository::open_in_memory()
                .await
                .expect("open override session repository"),
        );
        let override_repo: Arc<dyn awaken_session_contract::SessionRepository> =
            override_store.clone();
        let clock = awaken_time::system_clock();
        let resources = ProcessResources::ephemeral(clock.clone()).await;
        let mut pools = postgres_pools::ProcessPostgresPools::new(4);
        let stores = open_process_stores(ProcessStoreOpenOptions {
            agent_sessions: Some(override_store.clone()),
            conditional_sessions: None,
            captured_content: None,
            control: deployment.control.clone(),
            agent_governance: None,
            coordinator: deployment.coordinator.clone(),
            resources: Some(resources),
            postgres_pools: &mut pools,
            workspace_root: dir.path().to_path_buf(),
            platform_workspace: None,
            publish_local_workspace: true,
            seal_key: None,
            role: config::Role::Coordinator,
            postgres_schema: PostgresSchemaMode::Migrate,
            clock,
        })
        .await
        .expect("open process stores with agent_sessions override");
        let coordinator = stores.coordinator.expect("coordinator stores");
        let direct_repo: Arc<dyn awaken_session_contract::SessionRepository> =
            coordinator.sessions.clone();
        let claimed = coordinator
            .claimed_persistence
            .prepare_session_persistence(None)
            .expect("prepare claimed persistence");
        assert!(
            Arc::ptr_eq(&direct_repo, &override_repo),
            "direct sessions store must use injected override"
        );
        assert!(
            Arc::ptr_eq(&claimed.repository().expect("claimed repo"), &override_repo),
            "claimed_persistence repository must use injected override without SQL split-brain"
        );
        assert!(
            coordinator.captured_content_sweeper.is_some(),
            "owned captured-content store must expose periodic retention sweeper"
        );
    }
}
