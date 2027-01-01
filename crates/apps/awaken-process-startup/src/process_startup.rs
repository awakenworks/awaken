//! Typed services selected before a Control or Coordinator process starts.

use std::path::PathBuf;
use std::sync::Arc;

pub use awaken_service_lifecycle::MiMalloc;
pub use awaken_service_lifecycle::block_on_service;

use super::{
    config, executable_agent_registration, executable_environment_registration,
    worker_observation_wiring,
};

#[derive(Default)]
pub(super) struct ProcessStartup {
    pub(super) session_diagnostics:
        Option<Arc<dyn awaken_session_application::replay::SessionReplayReads>>,
    pub(super) service_lifecycle: awaken_service_lifecycle::ServiceLifecycle,
    pub(super) deployment: Option<awaken_deployment_config::DeploymentConfig>,
    pub(super) default_environment_id: Option<String>,
    pub(super) work_release_persistence: crate::SessionWorkReleasePersistence,
    /// Exact Cargo-built companion for test-only process composition. Production
    /// leaves this absent and resolves the installed sibling executable.
    pub(super) namespace_hand_path: Option<PathBuf>,
    /// The Session execution a `LocalWorker` placement installs, supplied by
    /// the composition that co-locates execution. A Coordinator process,
    /// whose Sessions run on registered Workers, supplies none.
    pub(super) colocated_execution: Option<Box<dyn crate::ColocatedExecution>>,
    pub(super) content_capture_ceiling: awaken_runtime_contract::ContentCapture,
    /// The actual process-selected append-only trace sink, shared with execution.
    pub(super) trace_file_present: bool,
    pub(super) org_id: Option<String>,
    /// Domain-separated from the durable Control seal key by the Data Subject
    /// application. Required by every production role that owns Control.
    pub(super) enrollment_signing_key: Option<[u8; 32]>,
    pub(super) mcp_bearer_token: Option<String>,
    pub(super) ai_sdk_browser_cors: awaken_coordinator::AiSdkBrowserCors,
    pub(super) role: config::Role,
    pub(super) cloud_api_base_url: Option<String>,
    pub(super) cloud_developer_key_file: Option<PathBuf>,
    pub(super) model_supply: awaken_admin_config_api::ModelSupplyCapabilityView,
    pub(super) brokered_catalog: Option<Arc<dyn awaken_admin_config_api::BrokeredCatalogDiscovery>>,
    pub(super) cloud_login: Option<Arc<dyn awaken_admin_config_api::CloudLoginApplication>>,
    pub(super) local_acp_observations: Vec<awaken_acp_contract::AcpHostObservation>,
    pub(super) web_search_providers: Option<awaken_ext_builtin_tools::WebSearchProviderRegistry>,
    pub(super) web_search_publication_resolver:
        Option<Arc<dyn awaken_config_service::PluginPublicationResolver>>,
    pub(super) executable_agent_wiring:
        Option<executable_agent_registration::ExecutableAgentWiring>,
    pub(super) executable_environment_wiring:
        Option<executable_environment_registration::ExecutableEnvironmentWiring>,
    pub(super) worker_transport: Option<super::worker_transport_security::WorkerTransport>,
    pub(super) worker_placement_policy: Option<Arc<dyn awaken_dispatch::PlacementPolicy>>,
    pub(super) execution_capacity_policy:
        Option<Arc<dyn awaken_dispatch_contract::WorkspaceCapacitySource>>,
    pub(super) execution_slot_store: Option<Arc<dyn awaken_dispatch_contract::ExecutionSlotStore>>,
    pub(super) cloud_native_credential_realization:
        Option<awaken_credential_contract::CredentialRealizationProfile>,
    pub(super) repository_transport_authorizer:
        Option<Arc<dyn awaken_resource_worker_http::RepositoryTransportAuthorizer>>,
    pub(super) inference_materializer:
        Option<Arc<dyn awaken_inference_endpoint::InferenceExecutorMaterializer>>,
    pub(super) worker_directory: Option<awaken_coordinator::WorkerDirectoryHandle>,
    pub(super) runtime_authority: Option<Arc<dyn awaken_dispatch_erasure::RuntimeAuthority>>,
    pub(super) worker_observations: Option<worker_observation_wiring::WorkerObservationWiring>,
    pub(super) control_service_authenticator:
        Option<Arc<dyn awaken_service_auth_contract::ServiceRequestAuthenticator>>,
    pub(super) relay_destination_authenticator:
        Option<Arc<dyn awaken_service_auth_contract::ServiceRequestAuthenticator>>,
    pub(super) control_service: Option<super::ControlServices>,
    pub(super) additional_lifecycle_delivery:
        Option<Arc<dyn awaken_session_contract::LifecycleFactDelivery>>,
    pub(super) credential_material_resolver:
        Option<Arc<dyn awaken_credential_contract::CredentialMaterialResolver>>,
    pub(super) managed_services: super::ManagedServiceAdapters,
}

pub(super) fn local_model_supply(
    cloud_models_enabled: bool,
) -> awaken_admin_config_api::ModelSupplyCapabilityView {
    awaken_admin_config_api::ModelSupplyCapabilityView {
        cloud_models_enabled,
        ..Default::default()
    }
}
