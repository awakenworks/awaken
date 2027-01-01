// @formal entrypoint credential.managed_creation_expired_owner_takeover_fences_abstract_transitions_and_conditionally_converges
// @formal entrypoint credential.managed_material_admission_predicate_requires_owner_and_namespace_match
// @formal entrypoint credential.managed_rollout_failure_or_busy_session_remains_pending
// @formal entrypoint credential_inventory.committed_material_is_preserved
// @formal entrypoint credential_inventory.orphans_are_reported_and_retained_without_an_atomic_claim
// @formal entrypoint credential_inventory.pending_intent_material_is_preserved
//! Canonical Control application component assembly.
//!
//! Process composition supplies concrete adapters through Control-owned ports.
//! Both a standalone Control process and an AllInOne process call this one
//! builder; neither process is allowed to reconstruct the Config Service,
//! management assistant, reconciler, vault state, or Control router itself.

use std::sync::Arc;
use std::time::Duration;

use crate::RuntimeCapabilitySource;
use awaken_admin_assistant::ResourceInventory;
use awaken_admin_config_api::{BrokeredCatalogDiscovery, CredentialProbe, ModelCatalogDiscovery};
use awaken_agent_config::{ModelSelection, ScopedConfigRegistry};
use awaken_config_resolver::{AgentInputBindingRepository, InferenceProfileStore, WebhookStore};
use awaken_config_service::{
    ConfigPlane, ConfigService, ConfigServiceReconciler, ManagementAuditPlane,
    ModelPublicationResolver, PluginPublicationResolver, PublicationBindingReconciler,
    RESERVED_ADMIN_SCOPE, ScopedToolCatalog, ToolCatalogSource,
};
use awaken_credential_vault::SecretStore;
use awaken_credential_vault::repo::CredentialRepo;
use awaken_data_governance_contract::CapturePolicy;
use awaken_data_subject_application::{
    DataSubjectApplication, DataSubjectRepo, ErasureJobRepo, ErasureTarget,
    RepoDataSubjectResolver, RepoOrganizationPrivacyResolver,
};
use awaken_environment_contract::EnvironmentAuthor;
use awaken_executable_agent_contract::ExecutableAgentRegistrar;
use awaken_executable_agent_contract::capability::PluginConfigurationSource;
use awaken_model_catalog::repo::CatalogRepo;
use awaken_protocol_managed::{ManagedAgentRepository, VaultState};
use awaken_runtime_contract::resolved::ToolDescriptor;
use awaken_session_configuration_contract::McpProbe;
use awaken_tool_contract::tool::RawTool;
use axum::Router;

use crate::{
    CatalogCapabilityReader, ConfigPlaneManagedAgentRepository, ConfigServiceDraftStore,
    ConfigServiceDraftValidator, ControlRouterInput, ManagementAuthz, RemoteManagementAuthz,
    control_router, seed_admin_assistant,
};

const CREDENTIAL_RECONCILIATION_INTERVAL: Duration = Duration::from_secs(60);
const CREDENTIAL_ROLLOUT_INTERVAL: Duration = Duration::from_secs(5);
const INITIAL_REGISTRATION_RECOVERY_TIMEOUT: Duration = Duration::from_secs(5);

/// Hosted tenant Workspaces are selected at authenticated request time. A
/// process-local coordinate cannot safely recover or refresh their reserved
/// Assistant registrations, so the fixed-workspace supervisor has no Agent
/// work in that composition. Request-time ensure remains the sole publisher.
struct RequestScopedPublicationReconciler;

#[async_trait::async_trait]
impl PublicationBindingReconciler for RequestScopedPublicationReconciler {
    async fn reconcile(&self) -> Result<usize, String> {
        Ok(0)
    }

    async fn reconcile_all(&self) -> Result<usize, String> {
        Ok(0)
    }
}

/// Control-owned ports and immutable composition facts.
///
/// Execution repositories, dispatch queues, Runtime commit stores, resource
/// content databases, and Worker hosts are deliberately absent. Cross-domain
/// information enters through narrow read or command ports.
pub struct ControlDependencies {
    /// Process-owned cancellation/readiness boundary for every recurring
    /// Control task. The component registers tasks but never owns shutdown.
    pub service_lifecycle: awaken_service_lifecycle::ServiceLifecycle,
    pub execution_workspace: String,
    pub data_subject_org: String,
    pub enrollment_signing_key: [u8; 32],
    pub catalog: Arc<dyn CatalogRepo>,
    pub credentials: Arc<dyn awaken_credential_vault::repo::ManagedCredentialRepository>,
    pub secrets: Arc<dyn SecretStore>,
    pub mcp_config: Arc<dyn awaken_agent_config::mcp_config::McpConfigurationRepository>,
    /// Authored Workspace narrowing of the content-capture ceiling.
    pub telemetry_config: Arc<dyn awaken_config_resolver::WorkspaceTelemetryRepository>,
    /// Authored Workspace permission evaluation configuration (`/v1/config/permission`).
    pub permission_config: Arc<dyn awaken_config_resolver::WorkspacePermissionRepository>,
    pub profiles: Arc<dyn InferenceProfileStore>,
    pub webhook_store: Arc<dyn WebhookStore>,
    pub resource_store: Arc<dyn AgentInputBindingRepository>,
    pub config_store: Arc<dyn ScopedConfigRegistry>,
    pub agent_governance: crate::AgentGovernanceStores,
    pub executable_agent_registrar: Arc<dyn ExecutableAgentRegistrar>,
    /// Optional local lifecycle command edge. Present only in AllInOne
    /// composition; its execution-owned implementation stays outside Control.
    pub agent_archive_cascade: Option<Arc<dyn awaken_deployment_contract::AgentArchiveCascade>>,
    pub model_publication_resolver: Arc<dyn ModelPublicationResolver>,
    pub tool_configuration_compiler:
        Arc<dyn awaken_tool_contract::tool_configuration::ToolConfigurationCompiler>,
    /// Which visible tools can be selected implicitly by an authored glob.
    /// Exact capability declarations remain distinct from broad selection.
    pub pattern_selectable: fn(&awaken_runtime_contract::resolved::ToolDescriptor) -> bool,
    pub plugin_publication_resolvers: Vec<Arc<dyn PluginPublicationResolver>>,
    pub credential_probe: Arc<dyn CredentialProbe>,
    pub model_discovery: Arc<dyn ModelCatalogDiscovery>,
    pub brokered_catalog: Option<Arc<dyn BrokeredCatalogDiscovery>>,
    pub model_supply: awaken_admin_config_api::ModelSupplyCapabilityView,
    /// Whether the browser-serving origin can reach the canonical Managed
    /// runtime/resources, either through a local mount or hosted routing.
    pub managed_runtime_available: bool,
    pub mcp_probe: Option<Arc<dyn McpProbe>>,
    /// The OAuth refresh exchange credential validation attempts after an
    /// auth-refused probe. `None` reports no attempt.
    pub mcp_refresh_exchange:
        Option<Arc<dyn awaken_session_configuration_contract::CredentialRefreshExchange>>,
    pub assistant_model_selection: Option<ModelSelection>,
    pub global_tools: Vec<ToolDescriptor>,
    pub platform_plugins: Vec<PluginConfigurationSource>,
    pub runtimes: Arc<dyn RuntimeCapabilitySource>,
    pub resource_inventory: Option<Arc<dyn ResourceInventory>>,
    /// Read-only Resources preparation; no Skill publication/store capability.
    pub skill_bundle_preparer: Arc<dyn awaken_resource_contract::SkillBundlePreparer>,
    pub environment_author: Arc<dyn EnvironmentAuthor>,
    /// The canonical Environment application is also the Environment half of
    /// the shared static-registration recovery supervisor.
    pub environment_application: Arc<awaken_environment_application::EnvironmentApplication>,
    /// Control-owned Environment definition and policy authoring surface.
    pub environment_router: Router,
    /// Optional Cloud-only Tunnel application. The public wire stays in the
    /// Managed ACL and is merged here before the canonical management IAM and
    /// audit edge; an absent port means no Tunnel routes are mounted.
    pub managed_tunnel_application:
        Option<Arc<dyn awaken_protocol_managed::ManagedTunnelApplication>>,
    pub inference_geo_policy: Option<Arc<dyn awaken_protocol_managed::ManagedInferenceGeoPolicy>>,
    pub managed_request_limiter:
        Option<Arc<dyn awaken_tenancy::org_admission::OrgRequestAdmission>>,
    pub credential_material_delivery:
        Option<awaken_credential_contract::CredentialMaterialDelivery>,
    pub credential_execution_authority:
        Option<Arc<dyn awaken_credential_contract::CredentialExecutionAuthority>>,
    pub data_subjects: Arc<dyn DataSubjectRepo>,
    pub erasure_jobs: Arc<dyn ErasureJobRepo>,
    pub coordinator_content_eraser: Arc<dyn awaken_data_governance_contract::ContentEraser>,
    pub resource_content_eraser: Option<Arc<dyn awaken_data_governance_contract::ContentEraser>>,
    pub content_capture_ceiling: awaken_runtime_contract::ContentCapture,
    pub iam: Option<Arc<ManagementAuthz>>,
    pub local_browser_auth: Option<awaken_iam_host::LocalBrowserAuth>,
    pub remote_iam: Option<Arc<RemoteManagementAuthz>>,
    pub cloud_login: Option<Arc<dyn awaken_admin_config_api::CloudLoginApplication>>,
    /// The process's one wall clock. Every Control-owned aggregate that stamps
    /// time (Data Subjects and their erasure) reads this handle.
    pub clock: Arc<dyn awaken_time::WallClock>,
}

/// The complete Control application component exported to a process assembly.
///
/// The router is the public Control surface. The remaining handles are explicit
/// local adapters used only when AllInOne replaces network boundaries with
/// in-process calls.
pub struct ControlComponent {
    pub router: Router,
    pub management_audit: ManagementAuditPlane,
    pub publication_reconciler: Arc<dyn PublicationBindingReconciler>,
    pub registration_supervisor: Arc<crate::StaticRegistrationSupervisor>,
    /// Compile-time witness proving the initial static registration recovery
    /// pass completed (or reached its bounded startup timeout) before this
    /// Control component was returned.
    pub initial_registration_pass: crate::InitialRegistrationPassProof,
    pub admin_tools: Vec<Arc<dyn RawTool>>,
    pub vault_state: Arc<VaultState>,
    pub repository_credentials: Arc<dyn awaken_resource_contract::RepositoryCredentialValidator>,
    /// The Control-owned consent source and Workspace capture narrowing (over
    /// the repository `/v1/config/telemetry` authors), exposed locally to
    /// AllInOne. A split Coordinator consumes their authenticated HTTP projection.
    pub capture_policy: awaken_data_governance_contract::CapturePolicySources,
    /// The same Control-owned resolver projected through the authenticated
    /// private boundary for hosted compliance orchestration.
    pub data_subject_resolver: Arc<dyn awaken_data_governance_contract::DataSubjectResolver>,
    /// The one organization-level privacy process manager, projected through
    /// the same private Control boundary as subject erasure.
    pub organization_privacy: Arc<dyn awaken_data_governance_contract::OrganizationPrivacyResolver>,
}

/// Build the one authoritative Control application component.
pub async fn build_control_component(dependencies: ControlDependencies) -> ControlComponent {
    let ControlDependencies {
        service_lifecycle,
        execution_workspace,
        data_subject_org,
        enrollment_signing_key,
        catalog,
        credentials,
        secrets,
        profiles,
        mcp_config,
        telemetry_config,
        permission_config,
        webhook_store,
        resource_store,
        config_store,
        agent_governance,
        executable_agent_registrar,
        agent_archive_cascade,
        model_publication_resolver,
        tool_configuration_compiler,
        pattern_selectable,
        plugin_publication_resolvers,
        credential_probe,
        model_discovery,
        brokered_catalog,
        model_supply,
        managed_runtime_available,
        mcp_probe,
        mcp_refresh_exchange,
        assistant_model_selection,
        global_tools,
        platform_plugins,
        runtimes,
        resource_inventory,
        skill_bundle_preparer,
        environment_author,
        environment_application,
        environment_router,
        managed_tunnel_application,
        inference_geo_policy,
        managed_request_limiter,
        credential_material_delivery,
        credential_execution_authority,
        data_subjects,
        erasure_jobs,
        coordinator_content_eraser,
        resource_content_eraser,
        content_capture_ceiling,
        iam,
        local_browser_auth,
        remote_iam,
        cloud_login,
        clock,
    } = dependencies;
    let request_scoped_execution_workspace = remote_iam.is_some();

    let mut vault_state = VaultState::new(
        secrets.clone(),
        credentials.clone(),
        clock.clone(),
        credential_material_delivery,
    );
    if let Some(probe) = mcp_probe {
        vault_state = vault_state.with_probe(probe);
    }
    if let Some(exchange) = mcp_refresh_exchange {
        vault_state = vault_state.with_refresh_exchange(exchange);
    }
    let vault_state = Arc::new(vault_state);
    let mut mcp_catalog =
        crate::mcp_catalog::McpCatalogService::new(mcp_config.clone(), vault_state.clone());
    match awaken_mcp_catalog_store::ObjectStdioCatalogStore::from_environment() {
        Ok(Some(store)) => mcp_catalog.install_stdio_tool_catalog(
            store,
            environment_application.clone(),
            clock.clone(),
        ),
        Ok(None) => {}
        Err(_) => tracing::warn!("MCP preview object store configuration is unavailable"),
    }
    mcp_catalog.supervise(&service_lifecycle);

    recover_and_supervise_credentials(
        secrets.clone(),
        credentials.clone(),
        credentials.clone(),
        vault_state.clone(),
        clock.clone(),
        &service_lifecycle,
    )
    .await;
    recover_and_supervise_webhooks(secrets.clone(), webhook_store.clone(), &service_lifecycle)
        .await;

    let tool_catalog = scoped_tool_catalog(global_tools.clone());
    let credential_validator = publication_credential_validator(credentials.clone(), clock.clone());
    let state_machine_validator = platform_plugins.iter().find_map(|source| match source {
        PluginConfigurationSource::Exact {
            capability,
            validate,
        } if capability.id == "state_machine" => *validate,
        _ => None,
    });
    let mut config_service = ConfigService::new(
        model_publication_resolver.clone(),
        executable_agent_registrar,
        tool_configuration_compiler.clone(),
        platform_plugins.clone(),
        pattern_selectable,
    )
    .with_credential_reference_validator(credential_validator.clone())
    .with_resources(resource_store.clone());
    for resolver in plugin_publication_resolvers {
        config_service = config_service.with_plugin_publication_resolver(resolver);
    }
    let config_service = Arc::new(config_service);
    let config_plane = ConfigPlane::new(config_service, config_store, tool_catalog);
    if !request_scoped_execution_workspace
        && let Some(selection) = assistant_model_selection.clone()
        && let Err(error) =
            seed_admin_assistant(&config_plane, &execution_workspace, selection).await
    {
        eprintln!("admin assistant not seeded (configure a model, then republish): {error}");
    }

    let publication_reconciler: Arc<dyn PublicationBindingReconciler> =
        if request_scoped_execution_workspace {
            Arc::new(RequestScopedPublicationReconciler)
        } else {
            Arc::new(ConfigServiceReconciler::new(
                config_plane.clone(),
                RESERVED_ADMIN_SCOPE,
                execution_workspace.clone(),
                vec![awaken_admin_assistant::ADMIN_ASSISTANT_AGENT_ID.to_string()],
            ))
        };
    if let Err(error) = environment_application
        .bootstrap_default_environment()
        .await
    {
        tracing::error!(%error, "failed to bootstrap default environment");
    }
    let registration_supervisor = crate::StaticRegistrationSupervisor::start(
        publication_reconciler.clone(),
        environment_application.registration_delivery(),
        &service_lifecycle,
    );
    let initial_registration_pass = registration_supervisor
        .wait_for_initial_pass(INITIAL_REGISTRATION_RECOVERY_TIMEOUT)
        .await;
    if !initial_registration_pass.completed() {
        tracing::warn!(
            timeout_secs = INITIAL_REGISTRATION_RECOVERY_TIMEOUT.as_secs(),
            "Initial static registration recovery pass did not finish before startup timeout; continuing in background"
        );
    }
    let capability_reader = Arc::new(if request_scoped_execution_workspace {
        CatalogCapabilityReader::request_scoped(
            catalog.clone(),
            &global_tools,
            &PluginConfigurationSource::capabilities(&platform_plugins),
            config_plane.clone(),
            resource_inventory,
        )
    } else {
        CatalogCapabilityReader::new(
            catalog.clone(),
            &global_tools,
            &PluginConfigurationSource::capabilities(&platform_plugins),
            config_plane.clone(),
            execution_workspace.clone(),
            resource_inventory,
        )
    });
    let draft_store = Arc::new(if request_scoped_execution_workspace {
        ConfigServiceDraftStore::request_scoped(config_plane.clone(), resource_store.clone())
    } else {
        ConfigServiceDraftStore::new(
            config_plane.clone(),
            execution_workspace.clone(),
            resource_store.clone(),
        )
    });
    let draft_reconciler = draft_store.clone();
    service_lifecycle.spawn(
        "control-agent-resource-binding-reconciliation",
        move |cancel| async move {
            draft_reconciler
                .run_resource_effect_reconciliation(cancel)
                .await
        },
    );
    let admin_tools = awaken_admin_assistant::admin_tools(
        capability_reader.clone(),
        Arc::new(if request_scoped_execution_workspace {
            ConfigServiceDraftValidator::request_scoped(config_plane.clone())
        } else {
            ConfigServiceDraftValidator::new(config_plane.clone(), execution_workspace.clone())
        }),
        draft_store,
        environment_author,
        Arc::new(awaken_admin_assistant::TracingAuditSink),
        skill_bundle_preparer,
        Arc::new(crate::admin_assistant::CanonicalDeploymentSchedulePreviewer::new(clock.clone())),
    );
    let agent_repository: Arc<dyn ManagedAgentRepository> =
        Arc::new(if request_scoped_execution_workspace {
            ConfigPlaneManagedAgentRepository::request_scoped(config_plane.clone(), clock.clone())
        } else {
            ConfigPlaneManagedAgentRepository::new(
                config_plane.clone(),
                execution_workspace.clone(),
                clock.clone(),
            )
        });
    let data_subject_application = Arc::new(
        DataSubjectApplication::new(
            data_subjects.clone(),
            enrollment_signing_key.to_vec(),
            clock.clone(),
        )
        .expect("a derived 32-byte enrollment signing key is valid"),
    );
    let telemetry_policy =
        crate::TelemetryPolicyService::new(telemetry_config, content_capture_ceiling);
    let permission_config = crate::PermissionConfigService::new(
        permission_config,
        catalog.clone(),
        credentials.clone(),
        secrets.clone(),
    )
    .with_metrics(crate::shared_permission_metrics());
    let (capture_policy, data_subject_resolver, organization_privacy) = privacy_ports(
        data_subjects,
        erasure_jobs,
        coordinator_content_eraser,
        resource_content_eraser,
        &telemetry_policy,
        clock.clone(),
    );
    let router = control_router(ControlRouterInput {
        credential_execution_authority,
        catalog,
        credentials,
        secrets,
        profiles,
        mcp_catalog,
        telemetry_policy,
        permission_config,
        webhook_store,
        resource_store,
        probe: credential_probe,
        model_discovery,
        brokered_catalog,
        model_supply,
        managed_runtime_available,
        vault_state: vault_state.clone(),
        agent_repository: agent_repository.clone(),
        agent_archive_cascade,
        plane: config_plane.clone(),
        agent_governance,
        assistant_model_selection,
        model_publication_resolver,
        capability_reader,
        state_machine_validator,
        global_tools,
        plugins: PluginConfigurationSource::capabilities(&platform_plugins),
        runtimes,
        platform_workspace: execution_workspace,
        data_subject_application,
        data_subject_resolver: data_subject_resolver.clone(),
        data_subject_capture_policy: CapturePolicy::new(
            content_capture_ceiling,
            capture_policy.clone(),
        ),
        data_subject_org,
        environment_router,
        managed_tunnel_application,
        inference_geo_policy,
        managed_request_limiter,
        iam,
        local_browser_auth,
        remote_iam,
        cloud_login,
        clock,
    });

    ControlComponent {
        repository_credentials: credential_validator,
        router,
        management_audit: config_plane.management_audit_plane(),
        publication_reconciler,
        registration_supervisor,
        initial_registration_pass,
        admin_tools,
        vault_state,
        capture_policy,
        data_subject_resolver,
        organization_privacy,
    }
}

fn publication_credential_validator(
    credentials: Arc<dyn CredentialRepo>,
    clock: Arc<dyn awaken_time::WallClock>,
) -> Arc<crate::CredentialRevisionValidator> {
    Arc::new(crate::CredentialRevisionValidator::new(credentials, clock))
}

/// The Control-owned privacy ports one component exports: the Run-boundary
/// capture policy (subject consent + Workspace narrowing), the subject erasure
/// resolver and the organization privacy process manager over it.
fn privacy_ports(
    data_subjects: Arc<dyn DataSubjectRepo>,
    erasure_jobs: Arc<dyn ErasureJobRepo>,
    coordinator_content_eraser: Arc<dyn awaken_data_governance_contract::ContentEraser>,
    resource_content_eraser: Option<Arc<dyn awaken_data_governance_contract::ContentEraser>>,
    telemetry_policy: &crate::TelemetryPolicyService,
    clock: Arc<dyn awaken_time::WallClock>,
) -> (
    awaken_data_governance_contract::CapturePolicySources,
    Arc<dyn awaken_data_governance_contract::DataSubjectResolver>,
    Arc<dyn awaken_data_governance_contract::OrganizationPrivacyResolver>,
) {
    let resolver = RepoDataSubjectResolver::new(data_subjects.clone(), erasure_jobs, clock)
        .with_target(ErasureTarget::Coordinator, coordinator_content_eraser);
    let resolver = Arc::new(match resource_content_eraser {
        Some(eraser) => resolver.with_target(ErasureTarget::Resources, eraser),
        None => resolver,
    });
    let capture_policy = awaken_data_governance_contract::CapturePolicySources {
        consent: resolver.clone(),
        narrowing: telemetry_policy.narrowing_source(),
    };
    let organization_privacy = Arc::new(RepoOrganizationPrivacyResolver::new(
        data_subjects,
        resolver.clone(),
    ));
    (capture_policy, resolver, organization_privacy)
}

async fn recover_and_supervise_credentials(
    secrets: Arc<dyn SecretStore>,
    credentials: Arc<dyn CredentialRepo>,
    managed: Arc<dyn awaken_credential_vault::repo::ManagedCredentialRepository>,
    vault_state: Arc<VaultState>,
    clock: Arc<dyn awaken_time::WallClock>,
    service_lifecycle: &awaken_service_lifecycle::ServiceLifecycle,
) {
    if let Err(error) = awaken_credential_vault::repo::recover_credential_mutations(
        secrets.as_ref(),
        credentials.as_ref(),
        clock.as_ref(),
    )
    .await
    {
        eprintln!("credential mutation recovery failed: {error}");
    }
    if let Err(error) = awaken_credential_vault::repo::recover_managed_credential_mutations(
        secrets.as_ref(),
        managed.as_ref(),
        clock.as_ref(),
    )
    .await
    {
        eprintln!("Managed credential mutation recovery failed: {error}");
    }
    if let Err(error) = awaken_credential_vault::repo::reconcile_managed_vault_deletions(
        secrets.as_ref(),
        managed.as_ref(),
        clock.as_ref(),
    )
    .await
    {
        eprintln!("Managed Vault deletion recovery failed: {error}");
    }
    report_credential_inventory(secrets.as_ref(), managed.as_ref()).await;

    let rollout_state = vault_state;
    service_lifecycle.spawn("control-credential-rollout", move |cancel| async move {
        let mut interval = tokio::time::interval(CREDENTIAL_ROLLOUT_INTERVAL);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                () = cancel.cancelled() => break,
                _ = interval.tick() => {}
                () = rollout_state.rollout_reconciliation_notified() => {}
            }
            if let Err(error) = rollout_state.application().reconcile_rollouts().await {
                eprintln!("Managed credential rollout reconciliation failed: {error}");
            }
        }
        Ok(())
    });

    service_lifecycle.spawn(
        "control-credential-reconciliation",
        move |cancel| async move {
            let mut interval = tokio::time::interval(CREDENTIAL_RECONCILIATION_INTERVAL);
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            interval.tick().await;
            loop {
                tokio::select! {
                    () = cancel.cancelled() => break,
                    _ = interval.tick() => {}
                }
                if let Err(error) = awaken_credential_vault::repo::recover_credential_mutations(
                    secrets.as_ref(),
                    credentials.as_ref(),
                    clock.as_ref(),
                )
                .await
                {
                    eprintln!("credential mutation reconciliation failed: {error}");
                }
                if let Err(error) =
                    awaken_credential_vault::repo::reconcile_ready_managed_credential_mutations(
                        secrets.as_ref(),
                        managed.as_ref(),
                        clock.as_ref(),
                    )
                    .await
                {
                    eprintln!("Managed credential mutation reconciliation failed: {error}");
                }
                if let Err(error) =
                    awaken_credential_vault::repo::reconcile_managed_vault_deletions(
                        secrets.as_ref(),
                        managed.as_ref(),
                        clock.as_ref(),
                    )
                    .await
                {
                    eprintln!("Managed Vault deletion reconciliation failed: {error}");
                }
                report_credential_inventory(secrets.as_ref(), managed.as_ref()).await;
            }
            Ok(())
        },
    );
}

async fn report_credential_inventory(
    secrets: &dyn SecretStore,
    credentials: &dyn awaken_credential_vault::repo::ManagedCredentialRepository,
) {
    match awaken_credential_vault::repo::inspect_credential_inventory(secrets, credentials).await {
        Ok(report) => {
            if !report.orphaned_detected.is_empty() {
                eprintln!(
                    "credential inventory detected unreferenced material (retained without an atomic orphan claim): {:?}",
                    report.orphaned_detected
                );
            }
            if !report.missing_material.is_empty() {
                eprintln!(
                    "credential inventory is missing referenced material: {:?}",
                    report.missing_material
                );
            }
        }
        Err(error) => eprintln!("credential inventory reconciliation failed: {error}"),
    }
}

async fn recover_and_supervise_webhooks(
    secrets: Arc<dyn SecretStore>,
    webhooks: Arc<dyn WebhookStore>,
    service_lifecycle: &awaken_service_lifecycle::ServiceLifecycle,
) {
    if let Err(error) =
        crate::webhook_authoring::recover_webhook_mutations(webhooks.as_ref(), secrets.as_ref())
            .await
    {
        eprintln!("webhook material mutation recovery failed: {error}");
    }
    report_webhook_inventory(webhooks.as_ref(), secrets.as_ref()).await;

    service_lifecycle.spawn("control-webhook-reconciliation", move |cancel| async move {
        let mut interval = tokio::time::interval(CREDENTIAL_RECONCILIATION_INTERVAL);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        interval.tick().await;
        loop {
            tokio::select! {
                () = cancel.cancelled() => break,
                _ = interval.tick() => {}
            }
            if let Err(error) = crate::webhook_authoring::recover_webhook_mutations(
                webhooks.as_ref(),
                secrets.as_ref(),
            )
            .await
            {
                eprintln!("webhook material mutation reconciliation failed: {error}");
            }
            report_webhook_inventory(webhooks.as_ref(), secrets.as_ref()).await;
        }
        Ok(())
    });
}

async fn report_webhook_inventory(webhooks: &dyn WebhookStore, secrets: &dyn SecretStore) {
    match crate::webhook_authoring::reconcile_webhook_inventory(webhooks, secrets).await {
        Ok(report) if !report.missing_material.is_empty() => eprintln!(
            "webhook inventory is missing referenced material: {:?}",
            report.missing_material
        ),
        Err(error) => eprintln!("webhook inventory reconciliation failed: {error}"),
        _ => {}
    }
}

fn scoped_tool_catalog(global_tools: Vec<ToolDescriptor>) -> Arc<dyn ToolCatalogSource> {
    Arc::new(ScopedToolCatalog::new(
        global_tools,
        RESERVED_ADMIN_SCOPE,
        awaken_admin_assistant::admin_tool_descriptors(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn hosted_registration_recovery_never_replays_a_process_local_assistant() {
        // Cause/effect decision rule: hosted IAM selects Workspace per request,
        // so there is no fixed execution Workspace (C1). Every startup,
        // freshness, and recovery operation on the hosted reconciler is an
        // intentional no-op (E1); an old local __admin_assistant publication
        // therefore cannot poison hosted readiness by being replayed. The local
        // fixed-workspace branch remains owned by ConfigServiceReconciler.
        let reconciler = RequestScopedPublicationReconciler;
        assert_eq!(reconciler.reconcile().await.unwrap(), 0, "C1 -> E1");
        assert_eq!(reconciler.reconcile_all().await.unwrap(), 0, "C1 -> E1");
        assert_eq!(
            reconciler.recover_registrations().await.unwrap(),
            0,
            "C1 -> E1"
        );
    }
}
