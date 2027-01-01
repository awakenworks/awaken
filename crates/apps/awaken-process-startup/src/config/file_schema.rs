// @formal surface requirement=assembly.binary_roles.role_assembly
// @formal reason: Static owner: the closed external TOML shape consumed by the existing CLI configuration
// @formal reason: assembly. Dynamic path: deployment input is deserialized with unknown fields denied and
// @formal reason: then handed to the parent resolver; this schema owns no authorization, secret
// @formal reason: materialization, storage, or parallel runtime state. Evidence:
// @formal reason: assembly.binary_roles.role_assembly; this is a product-requirement classification, not a
// @formal reason: direct formal-proof claim.
//! Deserialized deployment-file schema.
//!
//! This module owns only the external TOML shape. Resolution, validation, and
//! defaults remain in the parent configuration application boundary.

use std::collections::BTreeMap;
use std::path::PathBuf;

use serde::Deserialize;

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct FileConfig {
    pub(super) data_dir: Option<PathBuf>,
    pub(super) data_layout: Option<String>,
    /// Deployment-owned installation identity. Presence means this process is
    /// resuming that exact installation rather than initializing an arbitrary
    /// empty data directory.
    pub(super) expected_platform_workspace_id: Option<String>,
    pub(super) bind: Option<String>,
    pub(super) internal_bind: Option<String>,
    pub(super) mode: Option<String>,
    pub(super) role: Option<String>,
    pub(super) worker_server: Option<String>,
    pub(super) worker_id: Option<String>,
    pub(super) worker_request_credential_file: Option<PathBuf>,
    pub(super) worker_trust_credentials_file: Option<PathBuf>,
    pub(super) worker_kubernetes: Option<super::KubernetesWorkerTransport>,
    pub(super) worker_kubernetes_identity_directory: Option<PathBuf>,
    pub(super) worker_credential_material_root: Option<PathBuf>,
    pub(super) credential_envelope_keys_file: Option<PathBuf>,
    pub(super) worker_credential_trust_domain: Option<String>,
    pub(super) worker_admin_listen: Option<String>,
    pub(super) worker_drain_grace_secs: Option<u64>,
    pub(super) worker_build_digest: Option<String>,
    pub(super) worker_zone: Option<String>,
    pub(super) worker_capabilities: Option<Vec<String>>,
    pub(super) worker_max_concurrent: Option<u32>,
    pub(super) worker_credential_probe_interval_secs: Option<u64>,
    pub(super) worker_credential_observation_ttl_secs: Option<u64>,
    pub(super) run_local_pool: Option<bool>,
    pub(super) no_browser: Option<bool>,
    pub(super) suite_hub_url: Option<String>,
    /// Exact browser origins allowed to call the Coordinator AI SDK ingress.
    /// Omitted or empty keeps cross-origin access disabled.
    pub(super) ai_sdk_browser_origins: Option<Vec<String>>,
    /// Exact browser origins allowed to call BOTH browser data-plane ingresses
    /// (AI SDK and AG-UI) in public hosted deployments. Control-plane and
    /// management routes remain closed.
    pub(super) browser_origins: Option<Vec<String>>,
    /// Optional public browser data-plane base URL (e.g. `https://client.awaken.dev`)
    /// prefixed onto `endpoints` returned by token issuance routes.
    pub(super) client_base_url: Option<String>,
    pub(super) runtime_database_url: Option<String>,
    pub(super) runtime_database_url_file: Option<PathBuf>,
    pub(super) postgres_max_connections: Option<u32>,
    pub(super) postgres_min_connections: Option<u32>,
    pub(super) log_filter: Option<String>,
    pub(super) log_format: Option<String>,
    pub(super) trace_file: Option<PathBuf>,
    pub(super) otlp_endpoint: Option<String>,
    pub(super) otlp_traces_endpoint: Option<String>,
    pub(super) otlp_protocol: Option<String>,
    pub(super) otlp_traces_protocol: Option<String>,
    pub(super) otlp_traces_sampler: Option<String>,
    pub(super) otlp_traces_sampler_arg: Option<String>,
    pub(super) otlp_headers: Option<BTreeMap<String, String>>,
    pub(super) otlp_timeout_ms: Option<u64>,
    pub(super) otel_service_name: Option<String>,
    pub(super) otel_service_version: Option<String>,
    pub(super) otel_metric_export_interval_ms: Option<u64>,
    pub(super) pyroscope_url: Option<String>,
    pub(super) profiling_app_name: Option<String>,
    pub(super) profiling_interval_secs: Option<u64>,
    pub(super) profiling_frequency_hz: Option<u32>,
    pub(super) management_database_url_file: Option<PathBuf>,
    pub(super) resource_database_url: Option<String>,
    pub(super) workspace_data: Option<super::workspace_data::Config>,
    pub(super) catalog_db: Option<String>,
    pub(super) credential_db: Option<String>,
    pub(super) config_db: Option<String>,
    pub(super) admin_db: Option<String>,
    pub(super) data_subject_db: Option<String>,
    pub(super) environment_db: Option<String>,
    pub(super) sessions_db: Option<String>,
    pub(super) captured_content_db: Option<String>,
    pub(super) identity_mode: Option<String>,
    pub(super) cloud_models: Option<String>,
    pub(super) org_id: Option<String>,
    pub(super) iam_workspaces: Option<Vec<String>>,
    pub(super) cloud_iam_url: Option<String>,
    pub(super) cloud_api_url: Option<String>,
    pub(super) cloud_iam_audience: Option<String>,
    pub(super) cloud_iam_issuer: Option<String>,
    pub(super) agent_governance: Option<awaken_control::AgentGovernanceConfig>,
    pub(super) cloud_oauth_client_id: Option<String>,
    pub(super) cloud_oauth_redirect_uri: Option<String>,
    pub(super) cloud_access_token: Option<String>,
    /// Workspace-bound Developer Key used only to exchange for short-lived
    /// model/tool grants. The key remains in the Coordinator process.
    pub(super) cloud_api_key_file: Option<PathBuf>,
    pub(super) cloud_iam_service_token: Option<String>,
    pub(super) coordinator_internal_url: Option<String>,
    pub(super) executable_agent_registration_token_file: Option<PathBuf>,
    pub(super) control_internal_url: Option<String>,
    pub(super) control_service_token_file: Option<PathBuf>,
    pub(super) mcp_bearer_token: Option<String>,
    pub(super) cloud_iam_service_token_file: Option<PathBuf>,
    pub(super) admin_listen: Option<String>,
    pub(super) control_seal_key: Option<String>,
    pub(super) control_seal_key_file: Option<PathBuf>,
    pub(super) sandbox_tier: Option<String>,
    pub(super) sandbox_workdir: Option<PathBuf>,
    pub(super) default_environment_id: Option<String>,
    pub(super) sandbox_dir: Option<PathBuf>,
    pub(super) sandbox_checkpoint_s3: Option<awaken_deployment_config::SandboxCheckpointS3Config>,
    pub(super) sandbox_checkpoint_local: Option<bool>,
    pub(super) sandbox_checkpoint_local_dir: Option<PathBuf>,
    pub(super) sandbox_trusted_host_enabled: Option<bool>,
    pub(super) sandbox_trusted_host_scoped_execution: Option<bool>,
    pub(super) sandbox_allow_local_fallback: Option<bool>,
    pub(super) sandbox_warm_pool_size: Option<usize>,
    pub(super) sandbox_warm_pool_total_size: Option<usize>,
    pub(super) sandbox_warm_pool_idle_ttl_secs: Option<u64>,
    pub(super) container_forward_proxy: Option<String>,
    pub(super) container_mcp_relay_bind: Option<String>,
    pub(super) container_mcp_relay_url: Option<String>,
    pub(super) k8s_namespace: Option<String>,
    pub(super) k8s_unschedulable_wait_secs: Option<u64>,
    pub(super) k8s_continuation_volume: Option<awaken_container_contract::K8sContinuationVolume>,
    pub(super) k8s_image_prewarm: Option<awaken_container_contract::K8sImagePrewarm>,
    pub(super) k8s_pod_bounds: Option<awaken_container_contract::K8sPodBounds>,
    pub(super) k8s_image_pull_secrets: Option<Vec<String>>,
    pub(super) container_hand_bin: Option<String>,
    pub(super) container_hand_residency: Option<String>,
    pub(super) container_hand_idle_secs: Option<u64>,
    pub(super) podman_bin: Option<String>,
    pub(super) package_image_registry: Option<String>,
    pub(super) package_registry_auth_file: Option<PathBuf>,
    pub(super) package_registry_insecure: Option<bool>,
    pub(super) package_build_host_network: Option<bool>,
    pub(super) k8s_kaniko_image: Option<String>,
    pub(super) k8s_package_push_secret: Option<String>,
    pub(super) package_image_builder: Option<String>,
    pub(super) package_local_cache_ttl_secs: Option<u64>,
    pub(super) sandbox_inherit_agent_stderr: Option<bool>,
    pub(super) sandbox_allowed_local_repository_roots: Option<Vec<PathBuf>>,
    pub(super) content_capture: Option<String>,
    pub(super) content_redaction: Option<String>,
    pub(super) acp_session_blob_root: Option<PathBuf>,
    pub(super) acp_clis: Option<Vec<String>>,
    pub(super) container_image: Option<String>,
    pub(super) dispatch_wake: Option<String>,
    pub(super) dispatch_wake_channel: Option<String>,
    pub(super) nats_url: Option<String>,
    pub(super) preview_nats_url: Option<String>,
    pub(super) preview_nats_subject: Option<String>,
    pub(super) dispatch_owner: Option<String>,
    pub(super) dispatch_poll_interval_ms: Option<u64>,
}

impl FileConfig {
    pub(super) fn local_repo_roots(&self) -> Vec<PathBuf> {
        self.sandbox_allowed_local_repository_roots
            .clone()
            .unwrap_or_default()
    }
}
