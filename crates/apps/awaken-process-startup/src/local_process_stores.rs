// @formal surface exclude=test_only
// @formal owner crates/apps/awaken-process-startup/src/process_stores.rs
// @formal reason: This module is reached only through cfg(any(test, feature = "test-support")).
// @formal reason: Its original colocated/test-support callers assemble fixture stores and delegate
// @formal reason: opening to process_stores; the feature branch is not a strict cfg(test) guarantee.
// @formal reason: This classifies fixture wiring, not proof of storage or startup authority.
//! Local and ephemeral stores for product-process startup.

#[cfg_attr(not(test), expect(clippy::wildcard_imports))]
use super::*;
use crate::process_stores::ControlStores;
#[cfg(any(test, feature = "test-support"))]
use crate::process_stores::EnvironmentStore;

/// Ephemeral deployment stores: everything in process memory (dev / e2e default).
#[cfg(any(test, feature = "test-support"))]
pub(super) async fn in_memory_process_stores() -> ProcessStores {
    // The ephemeral process's one wall clock.
    let clock = awaken_time::system_clock();
    let credentials = Arc::new(awaken_credential_vault::repo::InMemoryCredentialRepo::new());
    let sessions = Arc::new(
        awaken_session_store::SqliteManagedSessionRepository::open_in_memory()
            .await
            .expect("open ephemeral managed Session repository"),
    );
    let admin = Arc::new(
        awaken_admin_config_api::SqliteAdminStore::open_in_memory()
            .await
            .expect("open ephemeral admin store"),
    );
    let data_subjects = Arc::new(awaken_data_subject_store::InMemoryDataSubjectRepo::new());
    let captured_content =
        Arc::new(awaken_captured_content_store::InMemoryCapturedContentStore::new(clock.clone()));
    let config = Arc::new(
        awaken_config_store::SqliteConfigStore::open_in_memory()
            .await
            .expect("open config store"),
    );
    let work = Arc::new(awaken_work_store::InMemoryWorkQueue::new(clock.clone()));
    ProcessStores {
        agent_governance: None,
        workspace_root: None,
        platform_workspace: awaken_deployment_config::mint_local_workspace(),
        clock: clock.clone(),
        control: Some(ControlStores {
            catalog: Arc::new(awaken_model_catalog::repo::InMemoryCatalogRepo::new()),
            credentials,
            secrets: Arc::new(awaken_credential_vault::InMemorySecretStore::new()),
            profiles: admin.clone(),
            mcp_config: admin.clone(),
            telemetry_config: admin.clone(),
            permission_config: admin.clone(),
            resources: admin.clone(),
            webhooks: admin,
            config: config.clone(),
            agent_governance: awaken_control::AgentGovernanceStores::new(config,None),
            data_subjects: data_subjects.clone(),
            erasure_jobs: data_subjects,
            environments: EnvironmentStore::InMemory(Arc::new(awaken_env_store::InMemoryEnvRegistry::new(clock.clone()))),
            sandbox_policies: Arc::new(
                awaken_sandbox_policy_store::InMemorySandboxExecutionPolicyStore::default(),
            ),
        }),
        coordinator: Some(CoordinatorStores {
            claimed_persistence: crate::process_stores::independent_session_persistence(
                sessions.clone(),
                awaken_environment_application::execution::session_worker_leases(work.clone()),
            ),
            resources: crate::process_stores::ProcessResources::ephemeral(clock.clone()).await,
            sessions: sessions.clone(),
            conditional_sessions: None,
            application_access: Arc::new(
                awaken_coordinator::application_access_store::ApplicationAccessStore::open_in_memory(
                    clock.clone(),
                )
                .await
                .expect("open ephemeral application access repository"),
            ),
            deployments: sessions.clone(),
            memory_extractions: sessions.clone(),
            dream_process_store: sessions,
            capture_sink: captured_content.clone(),
            captured_content_eraser: captured_content.clone(),
            captured_content_sweeper: Some(
                crate::process_stores::CapturedContentSweeper::InMemory(captured_content),
            ),
            environment_work: work.into(),
        }),
    }
}

#[cfg(test)]
pub(super) async fn in_memory_control_stores() -> ProcessStores {
    let mut stores = in_memory_process_stores().await;
    stores.coordinator = None;
    stores
}

#[cfg(test)]
pub(super) async fn in_memory_split_coordinator() -> (ProcessStores, ControlServices) {
    let mut stores = in_memory_process_stores().await;
    let control = stores
        .control
        .take()
        .expect("fixture starts with Control stores");
    let audit = Arc::new(ManagementAuditPlane::new(control.config.clone()));
    let credentials = Arc::new(
        awaken_protocol_managed::VaultState::new(
            control.secrets.clone(),
            control.credentials.clone(),
            stores.clock.clone(),
            None,
        )
        .with_probe(Arc::new(ExtMcpProbe)),
    );
    let webhooks = awaken_webhook::lifecycle::config_plane_lifecycle_delivery(
        Arc::new(
            awaken_control::webhook_authoring::ConfigPlaneSubscriptionSource::new(
                control.webhooks,
                control.secrets,
            ),
        ),
        None,
    );
    let narrowing = Arc::new(awaken_control::RepositoryTelemetryNarrowing::new(
        control.telemetry_config,
    ));
    let consent = Arc::new(
        awaken_data_subject_application::RepoDataSubjectResolver::new(
            control.data_subjects,
            control.erasure_jobs,
            stores.clock.clone(),
        ),
    );
    let repository_credentials = Arc::new(awaken_control::CredentialRevisionValidator::new(
        control.credentials,
        stores.clock.clone(),
    ));
    (
        stores,
        ControlServices {
            audit,
            credentials: credentials.application().credential_access(),
            repository_credentials,
            webhooks,
            capture_policy: awaken_data_governance_contract::CapturePolicySources {
                consent,
                narrowing,
            },
        },
    )
}

/// Keep the Managed Session aggregate durable whenever the runtime itself is
/// durable, even when the rest of the process startup intentionally remains
/// ephemeral. A restarted runtime can only rehydrate a governed Session when its
/// configuration and owner fence survive beside the committed thread facts.
#[cfg(test)]
pub(super) async fn process_stores_for_runtime_storage(
    storage_dir: Option<&std::path::Path>,
) -> ProcessStores {
    let mut stores = in_memory_process_stores().await;
    let Some(dir) = storage_dir else {
        return stores;
    };
    std::fs::create_dir_all(dir).expect("create runtime storage directory");
    let sessions = Arc::new(
        awaken_session_store::SqliteManagedSessionRepository::open(
            &dir.join("sessions.db").to_string_lossy(),
        )
        .await
        .expect("open sessions.db under runtime storage directory"),
    );
    stores.workspace_root = Some(dir.to_path_buf());
    stores.platform_workspace = awaken_installation_workspace::provision_at(
        dir,
        awaken_deployment_config::mint_local_workspace,
    );
    let coordinator = stores
        .coordinator
        .as_mut()
        .expect("test startup owns Coordinator");
    coordinator.sessions = sessions.clone();
    coordinator.claimed_persistence = crate::process_stores::independent_session_persistence(
        sessions.clone(),
        coordinator
            .claimed_persistence
            .prepare_session_persistence(None)
            .expect("fixture has its actual source pair")
            .leases()
            .expect("fixture has its actual Work owner"),
    );
    coordinator.application_access = Arc::new(
        awaken_coordinator::application_access_store::ApplicationAccessStore::open_sqlite_for_test(
            &dir.join("sessions.db").to_string_lossy(),
            stores.clock.clone(),
        )
        .await
        .expect("open application access under runtime storage directory"),
    );
    coordinator.deployments = sessions.clone();
    coordinator.memory_extractions = sessions.clone();
    coordinator.dream_process_store = sessions;
    stores
}

/// Local SQLite is a backend selection, not a second store process.
pub(super) async fn open_local_process_stores(
    dir: &std::path::Path,
    key: &[u8; 32],
) -> Result<ProcessStores, String> {
    // The local process's one wall clock, shared by Resources and every store.
    let clock = awaken_time::system_clock();
    let mut postgres_pools = crate::postgres_pools::ProcessPostgresPools::new(1);
    let resources = crate::process_stores::ProcessResources::open(
        config::ResourceStoreBackend::Embedded(dir.to_path_buf()),
        PostgresSchemaMode::Migrate,
        clock.clone(),
        &mut postgres_pools,
    )
    .await?;
    open_process_stores(ProcessStoreOpenOptions {
        agent_sessions: None,
        conditional_sessions: None,
        captured_content: None,
        control: awaken_control::ControlStoreConfig::local(dir),
        agent_governance: None,
        coordinator: config::CoordinatorStoreConfig {
            sessions: awaken_control::StoreBackend::Sqlite(dir.join("sessions.db")),
            captured_content: awaken_control::StoreBackend::Sqlite(dir.join("captured_content.db")),
        },
        resources: Some(resources),
        postgres_pools: &mut postgres_pools,
        workspace_root: dir.to_path_buf(),
        platform_workspace: None,
        publish_local_workspace: true,
        seal_key: Some(key),
        role: config::Role::AllInOne,
        postgres_schema: PostgresSchemaMode::Migrate,
        clock,
    })
    .await
}
