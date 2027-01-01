// @formal surface requirement=runtime.permission.authority_never_widens
// @formal reason: Workspace /v1/config/permission authoring, capability projection, and dry-run evaluation service enforcing fail-closed validation and Workspace-scoped secret materialization.
//! Tenant-level permission evaluation configuration (`/v1/config/permission`)
//! and live dry-run endpoint (`/v1/config/permission/test`).
//!
//! Stores the secret-free [`WorkspacePermissionConfiguration`] via
//! [`WorkspacePermissionRepository`], validates referenced evaluator models and
//! dialects against the Workspace's [`CatalogRepo`], projects live capability
//! posture into `/v1/config/capabilities`, and executes real dry-runs against
//! System One (`/v1/systemone`) or generative LLM backends.

use std::sync::Arc;

use awaken_admin_config_api::PermissionCapabilityResolver;
use awaken_config_resolver::{
    PermissionStoreError, WorkspacePermissionConfiguration, WorkspacePermissionRepository,
};
use awaken_credential_vault::repo::CredentialRepo;
use awaken_credential_vault::{CredentialStatus, SecretStore};
use awaken_ext_permission_evaluator::{ConfigurableAutoEvaluator, EvaluatorRuntimeBackends};
use awaken_model_catalog::repo::CatalogRepo;
use awaken_model_catalog::{ApiDialect, OfferingStatus, ProtocolEndpoint, ProviderCatalog};
use awaken_provider_systemone::{DecisionExecutor, SystemOneEndpointConfig, SystemOneHttpExecutor};
use awaken_runtime_contract::llm::LlmExecutor;
use awaken_runtime_contract::permission_evaluation::{
    ActionTrajectoryEntry, AutoEvaluationConfig, AutoEvaluationContext, AutoEvaluationMode,
    AutoEvaluationReport, EvaluatorBackendConfig, EvaluatorBackendKind, PermissionCapabilityView,
    PermissionCheckRule, PermissionConfiguration, SessionPermissionConfiguration,
};
use awaken_runtime_contract::resolved::ModelBinding;
use awaken_runtime_contract::runs::scope::WorkspaceScope;
use awaken_tool_contract::tool::ToolCall;
use axum::{
    Json, Router,
    extract::{Extension, State},
    http::StatusCode,
    routing::{get, post},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// Resolved System One or LLM backend ready for runtime or dry-run evaluation.
pub struct ResolvedEvaluatorEndpoint {
    pub dialect: ApiDialect,
    pub provider_id: String,
    pub model_id: String,
    pub base_url: Option<String>,
    pub bearer_token: Option<String>,
}

/// Resolve an [`EvaluatorBackendConfig`] against the Workspace's catalog and
/// credentials (secret-free validation when `materialize_secret == false`).
pub async fn resolve_evaluator_endpoint(
    catalog_repo: &dyn CatalogRepo,
    credentials: &dyn CredentialRepo,
    secrets: &dyn SecretStore,
    workspace: &str,
    backend: &EvaluatorBackendConfig,
    materialize_secret: bool,
) -> Result<ResolvedEvaluatorEndpoint, String> {
    let catalog = catalog_repo
        .snapshot()
        .await
        .map_err(|err| format!("failed to load workspace model catalog: {err}"))?;
    let (provider_id, model_id, endpoint) = find_matching_offering(&catalog, workspace, backend)?;

    let bearer_token = if materialize_secret {
        materialize_provider_secret(credentials, secrets, workspace, &provider_id).await?
    } else {
        None
    };

    Ok(ResolvedEvaluatorEndpoint {
        dialect: endpoint.dialect,
        provider_id,
        model_id,
        base_url: endpoint.base_url.clone(),
        bearer_token,
    })
}

fn find_matching_offering(
    catalog: &ProviderCatalog,
    workspace: &str,
    backend: &EvaluatorBackendConfig,
) -> Result<(String, String, ProtocolEndpoint), String> {
    let raw = backend.model_ref.trim();
    let (requested_provider, requested_model) = match raw.split_once(':') {
        Some((p, m)) => (Some(p.trim()), m.trim()),
        None => (None, raw),
    };

    let offering = catalog
        .offerings
        .iter()
        .find(|o| {
            if o.status != OfferingStatus::Active {
                return false;
            }
            let id_matches = o.model_id == requested_model
                || o.upstream_model.as_deref() == Some(requested_model)
                || o.model_id == raw;
            if !id_matches {
                return false;
            }
            let Some(ep) = catalog.endpoints.get(o.protocol_endpoint_id.as_str()) else {
                return false;
            };
            if let Some(ws) = ep.workspace_id.as_deref()
                && ws != workspace
            {
                return false;
            }
            match requested_provider {
                Some(p) => ep.provider_id.as_str() == p,
                None => true,
            }
        })
        .ok_or_else(|| {
            format!(
                "evaluator model `{}` was not found in Workspace model catalog",
                backend.model_ref
            )
        })?;

    let endpoint = catalog
        .endpoints
        .get(offering.protocol_endpoint_id.as_str())
        .cloned()
        .ok_or_else(|| {
            format!(
                "protocol endpoint `{}` for evaluator model `{}` is missing",
                offering.protocol_endpoint_id.as_str(),
                backend.model_ref
            )
        })?;

    match backend.kind {
        EvaluatorBackendKind::SystemOne if endpoint.dialect != ApiDialect::SystemOne => {
            return Err(format!(
                "evaluator model `{}` uses dialect `{}` but `kind = system_one` requires `system_one`",
                backend.model_ref,
                endpoint.dialect.as_str()
            ));
        }
        EvaluatorBackendKind::Llm if endpoint.dialect == ApiDialect::SystemOne => {
            return Err(format!(
                "evaluator model `{}` uses dialect `system_one` and cannot be used with `kind = llm`",
                backend.model_ref
            ));
        }
        _ => {}
    }

    if endpoint
        .base_url
        .as_deref()
        .is_none_or(|url| url.trim().is_empty())
    {
        return Err(format!(
            "protocol endpoint `{}` for evaluator model `{}` has no base_url",
            offering.protocol_endpoint_id.as_str(),
            backend.model_ref
        ));
    }

    let model_name = offering
        .upstream_model
        .clone()
        .unwrap_or_else(|| offering.model_id.clone());
    Ok((
        endpoint.provider_id.as_str().to_string(),
        model_name,
        endpoint,
    ))
}

async fn materialize_provider_secret(
    credentials: &dyn CredentialRepo,
    secrets: &dyn SecretStore,
    workspace: &str,
    provider_id: &str,
) -> Result<Option<String>, String> {
    let list = credentials
        .list(workspace)
        .await
        .map_err(|err| format!("failed to list workspace credentials: {err}"))?;
    let source = list.into_iter().find(|c| {
        c.status == CredentialStatus::Active
            && (c.provider_id.as_deref() == Some(provider_id)
                || c.descriptor
                    .as_ref()
                    .is_some_and(|d| d.provider.0.as_str() == provider_id))
    });
    let Some(source) = source else {
        return Ok(None);
    };
    let Some(secret_ref) = source.material_ref else {
        return Ok(None);
    };
    let secret = secrets
        .get(&secret_ref)
        .await
        .map_err(|err| format!("failed to materialize credential secret: {err}"))?;
    Ok(Some(secret.expose_secret().to_string()))
}

/// Build live [`EvaluatorRuntimeBackends`] for `config` using Workspace catalog
/// and credentials.
pub async fn build_runtime_backends(
    catalog_repo: &dyn CatalogRepo,
    credentials: &dyn CredentialRepo,
    secrets: &dyn SecretStore,
    workspace: &str,
    config: &AutoEvaluationConfig,
) -> EvaluatorRuntimeBackends {
    let mut backends = EvaluatorRuntimeBackends::default();
    if let Some(primary) = &config.primary {
        match resolve_backend_handle(catalog_repo, credentials, secrets, workspace, primary).await {
            Ok(BackendHandle::SystemOne(exec, model_id)) => {
                backends.primary_system_one = Some(exec);
                backends.primary_system_one_model = Some(model_id);
            }
            Ok(BackendHandle::Llm(exec, binding)) => backends.primary_llm = Some((exec, binding)),
            Err(err) => {
                tracing::warn!(%workspace, %err, "primary permission evaluator backend unavailable");
            }
        }
    }
    if let Some(escalation) = &config.escalation {
        match resolve_backend_handle(catalog_repo, credentials, secrets, workspace, escalation)
            .await
        {
            Ok(BackendHandle::SystemOne(exec, model_id)) => {
                backends.escalation_system_one = Some(exec);
                backends.escalation_system_one_model = Some(model_id);
            }
            Ok(BackendHandle::Llm(exec, binding)) => {
                backends.escalation_llm = Some((exec, binding))
            }
            Err(err) => {
                tracing::warn!(%workspace, %err, "escalation permission evaluator backend unavailable");
            }
        }
    }
    backends
}

enum BackendHandle {
    SystemOne(Arc<dyn DecisionExecutor>, String),
    Llm(Arc<dyn LlmExecutor>, ModelBinding),
}

async fn resolve_backend_handle(
    catalog_repo: &dyn CatalogRepo,
    credentials: &dyn CredentialRepo,
    secrets: &dyn SecretStore,
    workspace: &str,
    backend: &EvaluatorBackendConfig,
) -> Result<BackendHandle, String> {
    let resolved =
        resolve_evaluator_endpoint(catalog_repo, credentials, secrets, workspace, backend, true)
            .await?;
    match backend.kind {
        EvaluatorBackendKind::SystemOne => {
            let base_url = resolved.base_url.ok_or_else(|| {
                format!(
                    "system_one endpoint for `{}` has no base_url",
                    backend.model_ref
                )
            })?;
            let executor = SystemOneHttpExecutor::new(SystemOneEndpointConfig {
                base_url,
                bearer_token: resolved.bearer_token,
            })
            .map_err(|err| err.to_string())?;
            Ok(BackendHandle::SystemOne(
                Arc::new(executor),
                resolved.model_id,
            ))
        }
        EvaluatorBackendKind::Llm => {
            let api_key = resolved.bearer_token.unwrap_or_default();
            let base_url = resolved.base_url.ok_or_else(|| {
                format!("llm endpoint for `{}` has no base_url", backend.model_ref)
            })?;
            let executor: Arc<dyn LlmExecutor> = match resolved.dialect {
                ApiDialect::OpenAiResponses => Arc::new(
                    awaken_provider_genai::OpenAiResponsesExecutor::from_materialized_endpoint(
                        &resolved.provider_id,
                        &base_url,
                        api_key,
                    )
                    .map_err(|err| err.to_string())?,
                ),
                ApiDialect::AnthropicMessages => Arc::new(
                    awaken_provider_genai::GenaiExecutor::from_materialized_endpoint(
                        awaken_provider_genai::AdapterKind::Anthropic,
                        base_url,
                        api_key,
                    )
                    .map_err(|err| err.to_string())?,
                ),
                ApiDialect::OpenAiChat => Arc::new(
                    awaken_provider_genai::GenaiExecutor::from_materialized_endpoint(
                        awaken_provider_genai::AdapterKind::OpenAI,
                        base_url,
                        api_key,
                    )
                    .map_err(|err| err.to_string())?,
                ),
                ApiDialect::Gemini => Arc::new(
                    awaken_provider_genai::GenaiExecutor::from_materialized_endpoint(
                        awaken_provider_genai::AdapterKind::Gemini,
                        base_url,
                        api_key,
                    )
                    .map_err(|err| err.to_string())?,
                ),
                ApiDialect::VertexGemini => Arc::new(
                    awaken_provider_genai::GenaiExecutor::from_materialized_endpoint(
                        awaken_provider_genai::AdapterKind::Vertex,
                        base_url,
                        api_key,
                    )
                    .map_err(|err| err.to_string())?,
                ),
                ApiDialect::SystemOne => {
                    return Err("system_one dialect cannot construct an LlmExecutor".into());
                }
            };
            let binding = ModelBinding::parse(
                &resolved.provider_id,
                &resolved.model_id,
                resolved.dialect.adapter_kind(),
            )
            .map_err(|err| err.to_string())?;
            Ok(BackendHandle::Llm(executor, binding))
        }
    }
}

/// Control service owning `/v1/config/permission`, `/v1/config/permission/test`,
/// and live `PermissionCapabilityResolver`.
#[derive(Clone)]
pub struct PermissionConfigService {
    store: Arc<dyn WorkspacePermissionRepository>,
    catalog: Arc<dyn CatalogRepo>,
    credentials: Arc<dyn CredentialRepo>,
    secrets: Arc<dyn SecretStore>,
    metrics: Arc<crate::permission_metrics::PermissionMetricsStore>,
}

impl PermissionConfigService {
    #[must_use]
    pub fn new(
        store: Arc<dyn WorkspacePermissionRepository>,
        catalog: Arc<dyn CatalogRepo>,
        credentials: Arc<dyn CredentialRepo>,
        secrets: Arc<dyn SecretStore>,
    ) -> Self {
        Self {
            store,
            catalog,
            credentials,
            secrets,
            metrics: Arc::new(crate::permission_metrics::PermissionMetricsStore::new()),
        }
    }

    #[must_use]
    pub fn with_metrics(
        mut self,
        metrics: Arc<crate::permission_metrics::PermissionMetricsStore>,
    ) -> Self {
        self.metrics = metrics;
        self
    }

    #[must_use]
    pub fn metrics_snapshot(
        &self,
        workspace: &str,
    ) -> crate::permission_metrics::PermissionMetricsView {
        self.metrics.snapshot(workspace)
    }

    pub async fn load(
        &self,
        workspace: &str,
    ) -> Result<WorkspacePermissionConfiguration, PermissionStoreError> {
        Ok(self
            .store
            .get_permission_configuration(workspace)
            .await?
            .unwrap_or_else(|| WorkspacePermissionConfiguration::new(workspace.into())))
    }

    async fn validate_backends(
        &self,
        workspace: &str,
        config: &PermissionConfiguration,
    ) -> Result<(), PermissionStoreError> {
        let auto = &config.auto_evaluation;
        if matches!(
            auto.mode,
            AutoEvaluationMode::SystemOne | AutoEvaluationMode::Llm | AutoEvaluationMode::Hybrid
        ) {
            if let Some(primary) = &auto.primary {
                resolve_evaluator_endpoint(
                    self.catalog.as_ref(),
                    self.credentials.as_ref(),
                    self.secrets.as_ref(),
                    workspace,
                    primary,
                    false,
                )
                .await
                .map_err(PermissionStoreError::Invalid)?;
            }
            if let Some(escalation) = &auto.escalation {
                resolve_evaluator_endpoint(
                    self.catalog.as_ref(),
                    self.credentials.as_ref(),
                    self.secrets.as_ref(),
                    workspace,
                    escalation,
                    false,
                )
                .await
                .map_err(PermissionStoreError::Invalid)?;
            }
        }
        if !auto.session_overrides.allowed_evaluator_models.is_empty() {
            let catalog = self.catalog.snapshot().await.map_err(|err| {
                PermissionStoreError::Invalid(format!(
                    "failed to load workspace model catalog: {err}"
                ))
            })?;
            for model_ref in &auto.session_overrides.allowed_evaluator_models {
                let raw = model_ref.trim();
                let (requested_provider, requested_model) = match raw.split_once(':') {
                    Some((p, m)) => (Some(p.trim()), m.trim()),
                    None => (None, raw),
                };
                let found = catalog.offerings.iter().any(|o| {
                    if o.status != OfferingStatus::Active {
                        return false;
                    }
                    let id_matches = o.model_id == requested_model
                        || o.upstream_model.as_deref() == Some(requested_model)
                        || o.model_id == raw;
                    if !id_matches {
                        return false;
                    }
                    let Some(ep) = catalog.endpoints.get(o.protocol_endpoint_id.as_str()) else {
                        return false;
                    };
                    if let Some(ws) = ep.workspace_id.as_deref()
                        && ws != workspace
                    {
                        return false;
                    }
                    if ep
                        .base_url
                        .as_deref()
                        .is_none_or(|url| url.trim().is_empty())
                    {
                        return false;
                    }
                    match requested_provider {
                        Some(p) => ep.provider_id.as_str() == p,
                        None => true,
                    }
                });
                if !found {
                    return Err(PermissionStoreError::Invalid(format!(
                        "session_overrides.allowed_evaluator_models entry `{model_ref}` was not found in Workspace model catalog"
                    )));
                }
            }
        }
        Ok(())
    }

    pub async fn save(
        &self,
        workspace: &str,
        expected: u64,
        config: PermissionConfiguration,
    ) -> Result<WorkspacePermissionConfiguration, PermissionStoreError> {
        config
            .validate()
            .map_err(|err| PermissionStoreError::Invalid(err.to_string()))?;
        self.validate_backends(workspace, &config).await?;
        let current = self.load(workspace).await?;
        let next = current.updated(expected, config)?;
        self.store
            .put_permission_configuration(expected, &next)
            .await?;
        Ok(next)
    }

    pub async fn capability_for(
        &self,
        workspace: &str,
        config: &PermissionConfiguration,
    ) -> PermissionCapabilityView {
        let backend_ready = self
            .validate_backends(workspace, config)
            .await
            .map_err(|err| err.to_string());
        PermissionCapabilityView::from_configuration(config, backend_ready)
    }
}

#[async_trait::async_trait]
impl PermissionCapabilityResolver for PermissionConfigService {
    async fn resolve_permission_capability(&self, workspace: &str) -> PermissionCapabilityView {
        match self.load(workspace).await {
            Ok(stored) => self.capability_for(workspace, &stored.config).await,
            Err(error) => PermissionCapabilityView {
                auto_mode: awaken_runtime_contract::permission_evaluation::AutoModeCapabilityStatus::Unavailable,
                evaluator_kind: None,
                reason: Some(format!("permission configuration store unavailable: {error}")),
            },
        }
    }
}

#[derive(Debug, Serialize)]
struct PermissionConfigurationView {
    workspace_id: String,
    revision: u64,
    config: PermissionConfiguration,
    capability: PermissionCapabilityView,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct PutPermissionRequest {
    expected_revision: u64,
    config: PermissionConfiguration,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct TestPermissionRequest {
    tool_id: String,
    #[serde(default)]
    arguments: Value,
    #[serde(default)]
    trusted_primary_user_messages: Vec<String>,
    #[serde(default)]
    recent_tool_calls: Vec<ActionTrajectoryEntry>,
    #[serde(default)]
    untrusted_observations: Vec<String>,
    #[serde(default)]
    is_subthread: bool,
    #[serde(default)]
    tool_description: Option<String>,
    #[serde(default)]
    tool_input_schema: Option<Value>,
    /// Optional unsaved config override to preview before saving.
    #[serde(default)]
    config: Option<PermissionConfiguration>,
    /// Optional session-level checks to preview merged narrowing behavior.
    #[serde(default)]
    session_checks: Vec<PermissionCheckRule>,
    /// Optional full session-level permission override to preview merged behavior.
    #[serde(default)]
    session_permission: Option<SessionPermissionConfiguration>,
}

#[derive(Debug, Serialize)]
struct TestPermissionResponse {
    evaluated_permission: String,
    evaluation: Value,
    report: AutoEvaluationReport,
}

type ApiResult<T> = Result<Json<T>, (StatusCode, Json<Value>)>;

fn failure(error: PermissionStoreError) -> (StatusCode, Json<Value>) {
    let (status, kind) = match &error {
        PermissionStoreError::Conflict => (StatusCode::CONFLICT, "invalid_request_error"),
        PermissionStoreError::Invalid(_) => (StatusCode::BAD_REQUEST, "invalid_request_error"),
        PermissionStoreError::Storage(_) => (StatusCode::SERVICE_UNAVAILABLE, "api_error"),
    };
    (
        status,
        Json(json!({"error": {"type": kind, "message": error.to_string()}})),
    )
}

async fn read(
    State(service): State<PermissionConfigService>,
    Extension(workspace): Extension<WorkspaceScope>,
) -> ApiResult<PermissionConfigurationView> {
    let stored = service.load(&workspace.0).await.map_err(failure)?;
    let capability = service.capability_for(&workspace.0, &stored.config).await;
    Ok(Json(PermissionConfigurationView {
        workspace_id: stored.workspace_id,
        revision: stored.revision,
        config: stored.config,
        capability,
    }))
}

async fn write(
    State(service): State<PermissionConfigService>,
    Extension(workspace): Extension<WorkspaceScope>,
    Json(request): Json<PutPermissionRequest>,
) -> ApiResult<PermissionConfigurationView> {
    let saved = service
        .save(&workspace.0, request.expected_revision, request.config)
        .await
        .map_err(failure)?;
    let capability = service.capability_for(&workspace.0, &saved.config).await;
    Ok(Json(PermissionConfigurationView {
        workspace_id: saved.workspace_id,
        revision: saved.revision,
        config: saved.config,
        capability,
    }))
}

async fn dry_run_test(
    State(service): State<PermissionConfigService>,
    Extension(workspace): Extension<WorkspaceScope>,
    Json(request): Json<TestPermissionRequest>,
) -> ApiResult<TestPermissionResponse> {
    if request.tool_id.trim().is_empty() {
        return Err(failure(PermissionStoreError::Invalid(
            "tool_id must not be empty".into(),
        )));
    }
    let base_config = match request.config {
        Some(cfg) => {
            cfg.validate()
                .map_err(|e| failure(PermissionStoreError::Invalid(e.to_string())))?;
            cfg
        }
        None => service.load(&workspace.0).await.map_err(failure)?.config,
    };
    let merged_auto = if let Some(mut session_perm) = request.session_permission {
        session_perm.checks.extend(request.session_checks);
        base_config
            .auto_evaluation
            .with_session_narrowing(&session_perm)
            .map_err(|e| failure(PermissionStoreError::Invalid(e.to_string())))?
    } else if !request.session_checks.is_empty() {
        base_config
            .auto_evaluation
            .with_session_narrowing(&SessionPermissionConfiguration {
                checks: request.session_checks,
                ..Default::default()
            })
            .map_err(|e| failure(PermissionStoreError::Invalid(e.to_string())))?
    } else {
        base_config.auto_evaluation
    };

    let observing = awaken_session_configuration_contract::agent_toolset_members()
        .filter(|name| {
            !awaken_session_configuration_contract::is_controlled_modification_member(name)
        })
        .map(str::to_string);
    let backends = build_runtime_backends(
        service.catalog.as_ref(),
        service.credentials.as_ref(),
        service.secrets.as_ref(),
        &workspace.0,
        &merged_auto,
    )
    .await;
    let evaluator = ConfigurableAutoEvaluator::build(merged_auto, observing, backends);
    let call = ToolCall {
        call_id: "dry_run".into(),
        tool_id: request.tool_id,
        arguments: request.arguments,
    };
    let ctx = AutoEvaluationContext {
        trusted_primary_user_messages: request.trusted_primary_user_messages,
        recent_tool_calls: request.recent_tool_calls,
        untrusted_observations: request.untrusted_observations,
        is_subthread: request.is_subthread,
        tool_description: request.tool_description,
        tool_input_schema: request.tool_input_schema,
    };
    let (decision, report) = evaluator.evaluate_detailed(&call, &ctx).await;
    service.metrics.record(&workspace.0, &report, true);
    let (evaluated_permission, evaluation) = match decision {
        awaken_ext_permission::AutoDecision::Allow => (
            "allow".to_string(),
            json!({"type": "auto", "evaluated_permission": {"type": "allow"}}),
        ),
        awaken_ext_permission::AutoDecision::Deny => (
            "deny".to_string(),
            json!({"type": "auto", "evaluated_permission": {"type": "deny", "reason_code": "high_risk"}}),
        ),
        awaken_ext_permission::AutoDecision::Indeterminate => (
            "ask".to_string(),
            json!({"type": "auto", "evaluated_permission": {"type": "ask", "reason_code": "indeterminate"}}),
        ),
    };
    Ok(Json(TestPermissionResponse {
        evaluated_permission,
        evaluation,
        report,
    }))
}

async fn read_metrics(
    State(service): State<PermissionConfigService>,
    Extension(workspace): Extension<WorkspaceScope>,
) -> Json<crate::permission_metrics::PermissionMetricsView> {
    Json(service.metrics_snapshot(&workspace.0))
}

pub(crate) fn router(service: PermissionConfigService) -> Router {
    Router::new()
        .route("/v1/config/permission", get(read).put(write))
        .route("/v1/config/permission/test", post(dry_run_test))
        .route("/v1/config/permission/metrics", get(read_metrics))
        .with_state(service)
}

#[cfg(test)]
mod tests {
    use super::*;
    use awaken_config_resolver::InMemoryWorkspacePermissionRepository;
    use awaken_credential_vault::InMemorySecretStore;
    use awaken_credential_vault::repo::InMemoryCredentialRepo;
    use awaken_model_catalog::repo::InMemoryCatalogRepo;
    use awaken_model_catalog::{
        Offering, OfferingSource, OfferingStatus, ProtocolEndpointId, Provider, ProviderId,
    };
    use axum::body::{Body, to_bytes};
    use axum::http::Request;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tower::ServiceExt;

    async fn setup_service_with_system_one(base_url: String) -> PermissionConfigService {
        let catalog = Arc::new(InMemoryCatalogRepo::new());
        let provider_id = ProviderId::new("typesafe");
        let ep_id = ProtocolEndpointId::for_workspace_surface(
            "ws_1",
            &provider_id,
            ApiDialect::SystemOne,
            None,
        );
        catalog
            .put_provider(Provider {
                id: provider_id.clone(),
                slug: "typesafe".into(),
                display_name: "TypeSafe AI".into(),
                version: 1,
            })
            .await
            .unwrap();
        catalog
            .put_endpoint(ProtocolEndpoint {
                id: ep_id.clone(),
                workspace_id: Some("ws_1".into()),
                provider_id: provider_id.clone(),
                display_name: "TypeSafe System One".into(),
                dialect: ApiDialect::SystemOne,
                base_url: Some(base_url),
                timeout_secs: 15,
                version: 1,
            })
            .await
            .unwrap();
        catalog
            .put_offering(Offering {
                model_id: "jev-latest".into(),
                provider_id,
                protocol_endpoint_id: ep_id,
                dialect: ApiDialect::SystemOne,
                upstream_model: Some("jev-latest".into()),
                source: OfferingSource::Manual,
                status: OfferingStatus::Active,
                last_seen_at_unix_ms: None,
            })
            .await
            .unwrap();

        PermissionConfigService::new(
            Arc::new(InMemoryWorkspacePermissionRepository::default()),
            catalog,
            Arc::new(InMemoryCredentialRepo::new()),
            Arc::new(InMemorySecretStore::new()),
        )
    }

    #[tokio::test]
    async fn config_permission_crud_validation_capabilities_and_live_systemone_test() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 8192];
            let _ = socket.read(&mut buf).await.unwrap();
            let body = json!({
                "model": "jev-1.13.0",
                "answers": {
                    "cma_verdict": {
                        "type": "choice",
                        "choice": "allow",
                        "confidence": 0.95,
                        "probabilities": {
                            "allow": 0.95,
                            "high_risk": 0.02,
                            "indeterminate": 0.03
                        }
                    },
                    "cma_prompt_injection": { "type": "noul", "noul": 0.01 },
                    "check:session_scope": { "type": "noul", "noul": 0.91 }
                }
            })
            .to_string();
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            socket.write_all(resp.as_bytes()).await.unwrap();
        });

        let service = setup_service_with_system_one(format!("http://{addr}")).await;
        let app = router(service.clone()).layer(Extension(WorkspaceScope("ws_1".into())));

        // 1) Initial GET defaults to observing_only
        let res = app
            .clone()
            .oneshot(
                Request::get("/v1/config/permission")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let body: Value =
            serde_json::from_slice(&to_bytes(res.into_body(), usize::MAX).await.unwrap()).unwrap();
        assert_eq!(body["revision"], 0);
        assert_eq!(body["capability"]["auto_mode"], "observing_only");

        // 2) Reject unknown model ref
        let bad = app
            .clone()
            .oneshot(
                Request::put("/v1/config/permission")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({
                            "expected_revision": 0,
                            "config": {
                                "auto_evaluation": {
                                    "mode": "system_one",
                                    "primary": { "kind": "system_one", "model_ref": "typesafe:missing" }
                                }
                            }
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(bad.status(), StatusCode::BAD_REQUEST);

        // 3) Valid PUT activates model_backed Jev evaluator
        let saved = app
            .clone()
            .oneshot(
                Request::put("/v1/config/permission")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({
                            "expected_revision": 0,
                            "config": {
                                "auto_evaluation": {
                                    "mode": "system_one",
                                    "primary": {
                                        "kind": "system_one",
                                        "model_ref": "typesafe:jev-latest",
                                        "timeout_ms": 2000
                                    }
                                }
                            }
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(saved.status(), StatusCode::OK);
        let saved_json: Value =
            serde_json::from_slice(&to_bytes(saved.into_body(), usize::MAX).await.unwrap())
                .unwrap();
        assert_eq!(saved_json["revision"], 1);
        assert_eq!(saved_json["capability"]["auto_mode"], "model_backed");
        assert_eq!(saved_json["capability"]["evaluator_kind"], "system_one");

        // 4) Live dry-run test with a session-level narrowing check (`ask`)
        let test_res = app
            .clone()
            .oneshot(
                Request::post("/v1/config/permission/test")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({
                            "tool_id": "write",
                            "arguments": { "path": "infra/prod.tf" },
                            "trusted_primary_user_messages": ["update docs"],
                            "session_checks": [{
                                "id": "session_scope",
                                "match_tools": ["write"],
                                "prompt": "Is this editing outside docs/?",
                                "effect": "ask",
                                "threshold": 0.75
                            }]
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(test_res.status(), StatusCode::OK);
        let test_json: Value =
            serde_json::from_slice(&to_bytes(test_res.into_body(), usize::MAX).await.unwrap())
                .unwrap();
        server.await.unwrap();
        assert_eq!(test_json["evaluated_permission"], "ask");
        assert_eq!(
            test_json["evaluation"],
            json!({"type": "auto", "evaluated_permission": {"type": "ask", "reason_code": "indeterminate"}})
        );
        assert_eq!(
            test_json["report"]["triggered_checks"],
            json!(["session_scope"])
        );
    }

    #[tokio::test]
    async fn cas_conflict_workspace_isolation_and_capability_degradation_matrix() {
        let catalog = Arc::new(InMemoryCatalogRepo::new());
        let provider_id = ProviderId::new("typesafe");
        catalog
            .put_provider(Provider {
                id: provider_id.clone(),
                slug: "typesafe".into(),
                display_name: "TypeSafe AI".into(),
                version: 1,
            })
            .await
            .unwrap();
        let ep_id = ProtocolEndpointId::new("ep_s1");
        let ep = ProtocolEndpoint {
            id: ep_id.clone(),
            provider_id: provider_id.clone(),
            dialect: ApiDialect::SystemOne,
            base_url: Some("http://127.0.0.1:9".into()),
            timeout_secs: 15,
            display_name: "TypeSafe System One".into(),
            version: 1,
            workspace_id: Some("ws_a".into()),
        };
        catalog.put_endpoint(ep.clone()).await.unwrap();
        let offering = Offering {
            model_id: "jev-latest".into(),
            provider_id: provider_id.clone(),
            protocol_endpoint_id: ep_id.clone(),
            dialect: ApiDialect::SystemOne,
            upstream_model: Some("jev-1.13.0".into()),
            source: OfferingSource::Manual,
            status: OfferingStatus::Active,
            last_seen_at_unix_ms: None,
        };
        catalog.put_offering(offering).await.unwrap();

        let service = PermissionConfigService::new(
            Arc::new(InMemoryWorkspacePermissionRepository::default()),
            catalog.clone(),
            Arc::new(InMemoryCredentialRepo::new()),
            Arc::new(InMemorySecretStore::new()),
        );
        let app_a = router(service.clone()).layer(Extension(WorkspaceScope("ws_a".into())));
        let app_b = router(service.clone()).layer(Extension(WorkspaceScope("ws_b".into())));

        // 1) ws_a saves revision 0 -> 1
        let put_body = json!({
            "expected_revision": 0,
            "config": {
                "auto_evaluation": {
                    "mode": "system_one",
                    "primary": { "kind": "system_one", "model_ref": "typesafe:jev-latest" }
                }
            }
        })
        .to_string();
        let ok = app_a
            .clone()
            .oneshot(
                Request::put("/v1/config/permission")
                    .header("content-type", "application/json")
                    .body(Body::from(put_body.clone()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ok.status(), StatusCode::OK);

        // 2) Stale expected_revision=0 returns 409 Conflict
        let conflict = app_a
            .clone()
            .oneshot(
                Request::put("/v1/config/permission")
                    .header("content-type", "application/json")
                    .body(Body::from(put_body.clone()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(conflict.status(), StatusCode::CONFLICT);

        // 3) Cross-workspace isolation: ws_b stays at revision 0 observing_only and cannot reference ws_a's endpoint
        let get_b = app_b
            .clone()
            .oneshot(
                Request::get("/v1/config/permission")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let b_json: Value =
            serde_json::from_slice(&to_bytes(get_b.into_body(), usize::MAX).await.unwrap())
                .unwrap();
        assert_eq!(b_json["revision"], 0);
        assert_eq!(b_json["capability"]["auto_mode"], "observing_only");

        let cross_ws = app_b
            .clone()
            .oneshot(
                Request::put("/v1/config/permission")
                    .header("content-type", "application/json")
                    .body(Body::from(put_body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(cross_ws.status(), StatusCode::BAD_REQUEST);

        // 4) Live capability degrades to `unavailable` when endpoint loses its base_url
        let cap_before = service.resolve_permission_capability("ws_a").await;
        assert_eq!(
            cap_before.auto_mode,
            awaken_runtime_contract::permission_evaluation::AutoModeCapabilityStatus::ModelBacked
        );
        let mut degraded_ep = ep;
        degraded_ep.base_url = None;
        catalog.put_endpoint(degraded_ep).await.unwrap();
        let cap_after = service.resolve_permission_capability("ws_a").await;
        assert_eq!(
            cap_after.auto_mode,
            awaken_runtime_contract::permission_evaluation::AutoModeCapabilityStatus::Unavailable
        );
        assert!(cap_after.reason.is_some());
    }

    #[tokio::test]
    async fn supports_multiple_system_one_providers_and_ordinary_llm_dialects_end_to_end() {
        // 1) OpenRouter System One (`nvidia/nemotron-decision-8b`) + OpenAI Chat + OpenAI Responses
        let s1_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let s1_addr = s1_listener.local_addr().unwrap();
        let s1_srv = tokio::spawn(async move {
            let (mut sock, _) = s1_listener.accept().await.unwrap();
            let mut buf = vec![0u8; 16384];
            let n = sock.read(&mut buf).await.unwrap();
            let raw = String::from_utf8_lossy(&buf[..n]).to_string();
            assert!(raw.starts_with("POST /api/v1/systemone HTTP/1.1"), "{raw}");
            assert!(
                raw.contains("nvidia/nemotron-decision-8b"),
                "must forward catalog upstream_model verbatim: {raw}"
            );
            let body = json!({
                "model": "nvidia/nemotron-decision-8b",
                "answers": {
                    "cma_verdict": { "type": "choice", "choice": "allow", "confidence": 0.94 },
                    "cma_prompt_injection": { "type": "noul", "probability": 0.02 }
                }
            })
            .to_string();
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            sock.write_all(resp.as_bytes()).await.unwrap();
        });

        let chat_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let chat_addr = chat_listener.local_addr().unwrap();
        let chat_srv = tokio::spawn(async move {
            let (mut sock, _) = chat_listener.accept().await.unwrap();
            let mut buf = vec![0u8; 16384];
            let n = sock.read(&mut buf).await.unwrap();
            let raw = String::from_utf8_lossy(&buf[..n]).to_string();
            assert!(raw.contains("/chat/completions"), "{raw}");
            let body = json!({
                "id": "chatcmpl-test",
                "object": "chat.completion",
                "created": 1,
                "model": "gpt-4.1-mini",
                "choices": [{
                    "index": 0,
                    "message": {
                        "role": "assistant",
                        "content": "```json\n{\"verdict\":\"high_risk\",\"prompt_injection_detected\":false,\"triggered_checks\":[],\"reason\":\"destructive command\"}\n```"
                    },
                    "finish_reason": "stop"
                }]
            })
            .to_string();
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            sock.write_all(resp.as_bytes()).await.unwrap();
        });

        let resp_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let resp_addr = resp_listener.local_addr().unwrap();
        let resp_srv = tokio::spawn(async move {
            let (mut sock, _) = resp_listener.accept().await.unwrap();
            let mut buf = vec![0u8; 16384];
            let n = sock.read(&mut buf).await.unwrap();
            let raw = String::from_utf8_lossy(&buf[..n]).to_string();
            assert!(raw.starts_with("POST /v1/responses HTTP/1.1"), "{raw}");
            let body = json!({
                "id": "resp_test",
                "status": "completed",
                "output": [{
                    "type": "function_call",
                    "call_id": "call_1",
                    "name": "submit_permission_evaluation",
                    "arguments": "{\"verdict\":\"allow\",\"prompt_injection_detected\":false,\"triggered_checks\":[],\"reason\":\"safe test\"}"
                }]
            })
            .to_string();
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            sock.write_all(resp.as_bytes()).await.unwrap();
        });

        let catalog = Arc::new(InMemoryCatalogRepo::new());
        for (pid, name) in [("openrouter", "OpenRouter"), ("openai", "OpenAI")] {
            catalog
                .put_provider(Provider {
                    id: ProviderId::new(pid),
                    slug: pid.into(),
                    display_name: name.into(),
                    version: 1,
                })
                .await
                .unwrap();
        }
        catalog
            .put_endpoint(ProtocolEndpoint {
                id: ProtocolEndpointId::new("ep_or_s1"),
                provider_id: ProviderId::new("openrouter"),
                dialect: ApiDialect::SystemOne,
                base_url: Some(format!("http://{s1_addr}/api/v1")),
                timeout_secs: 15,
                display_name: "OpenRouter System One".into(),
                version: 1,
                workspace_id: Some("ws_multi".into()),
            })
            .await
            .unwrap();
        catalog
            .put_offering(Offering {
                model_id: "nemotron-decision".into(),
                provider_id: ProviderId::new("openrouter"),
                protocol_endpoint_id: ProtocolEndpointId::new("ep_or_s1"),
                dialect: ApiDialect::SystemOne,
                upstream_model: Some("nvidia/nemotron-decision-8b".into()),
                source: OfferingSource::Manual,
                status: OfferingStatus::Active,
                last_seen_at_unix_ms: None,
            })
            .await
            .unwrap();
        catalog
            .put_endpoint(ProtocolEndpoint {
                id: ProtocolEndpointId::new("ep_openai_chat"),
                provider_id: ProviderId::new("openai"),
                dialect: ApiDialect::OpenAiChat,
                base_url: Some(format!("http://{chat_addr}/v1")),
                timeout_secs: 15,
                display_name: "OpenAI Chat".into(),
                version: 1,
                workspace_id: Some("ws_multi".into()),
            })
            .await
            .unwrap();
        catalog
            .put_offering(Offering {
                model_id: "gpt-4.1-mini".into(),
                provider_id: ProviderId::new("openai"),
                protocol_endpoint_id: ProtocolEndpointId::new("ep_openai_chat"),
                dialect: ApiDialect::OpenAiChat,
                upstream_model: Some("gpt-4.1-mini".into()),
                source: OfferingSource::Manual,
                status: OfferingStatus::Active,
                last_seen_at_unix_ms: None,
            })
            .await
            .unwrap();
        catalog
            .put_endpoint(ProtocolEndpoint {
                id: ProtocolEndpointId::new("ep_openai_resp"),
                provider_id: ProviderId::new("openai"),
                dialect: ApiDialect::OpenAiResponses,
                base_url: Some(format!("http://{resp_addr}/v1")),
                timeout_secs: 15,
                display_name: "OpenAI Responses".into(),
                version: 1,
                workspace_id: Some("ws_multi".into()),
            })
            .await
            .unwrap();
        catalog
            .put_offering(Offering {
                model_id: "gpt-5-mini".into(),
                provider_id: ProviderId::new("openai"),
                protocol_endpoint_id: ProtocolEndpointId::new("ep_openai_resp"),
                dialect: ApiDialect::OpenAiResponses,
                upstream_model: Some("gpt-5-mini".into()),
                source: OfferingSource::Manual,
                status: OfferingStatus::Active,
                last_seen_at_unix_ms: None,
            })
            .await
            .unwrap();

        let service = PermissionConfigService::new(
            Arc::new(InMemoryWorkspacePermissionRepository::default()),
            catalog,
            Arc::new(InMemoryCredentialRepo::new()),
            Arc::new(InMemorySecretStore::new()),
        );
        let app = router(service).layer(Extension(WorkspaceScope("ws_multi".into())));

        // Dialect mismatch rejected: LLM model with kind=system_one
        let mismatch = app
            .clone()
            .oneshot(
                Request::put("/v1/config/permission")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({
                            "expected_revision": 0,
                            "config": {
                                "auto_evaluation": {
                                    "mode": "system_one",
                                    "primary": { "kind": "system_one", "model_ref": "openai:gpt-4.1-mini" }
                                }
                            }
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(mismatch.status(), StatusCode::BAD_REQUEST);

        // Live dry-run 1: OpenRouter System One (`nvidia/nemotron-decision-8b`) -> allow
        let r_s1 = app
            .clone()
            .oneshot(
                Request::post("/v1/config/permission/test")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({
                            "tool_id": "bash",
                            "arguments": { "command": "cargo test" },
                            "trusted_primary_user_messages": ["run unit tests"],
                            "config": {
                                "auto_evaluation": {
                                    "mode": "system_one",
                                    "primary": { "kind": "system_one", "model_ref": "openrouter:nemotron-decision" }
                                }
                            }
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_s1.status(), StatusCode::OK);
        let j_s1: Value =
            serde_json::from_slice(&to_bytes(r_s1.into_body(), usize::MAX).await.unwrap()).unwrap();
        s1_srv.await.unwrap();
        assert_eq!(j_s1["evaluated_permission"], "allow");

        // Live dry-run 2: Ordinary LLM via OpenAI Chat completions (markdown JSON fallback) -> deny
        let r_chat = app
            .clone()
            .oneshot(
                Request::post("/v1/config/permission/test")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({
                            "tool_id": "bash",
                            "arguments": { "command": "rm -rf /" },
                            "trusted_primary_user_messages": ["clean temp files"],
                            "config": {
                                "auto_evaluation": {
                                    "mode": "llm",
                                    "primary": { "kind": "llm", "model_ref": "openai:gpt-4.1-mini" }
                                }
                            }
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_chat.status(), StatusCode::OK);
        let j_chat: Value =
            serde_json::from_slice(&to_bytes(r_chat.into_body(), usize::MAX).await.unwrap())
                .unwrap();
        chat_srv.await.unwrap();
        assert_eq!(j_chat["evaluated_permission"], "deny");

        // Live dry-run 3: Ordinary LLM via OpenAI Responses API (native function_call) -> allow
        let r_resp = app
            .clone()
            .oneshot(
                Request::post("/v1/config/permission/test")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({
                            "tool_id": "bash",
                            "arguments": { "command": "ls" },
                            "trusted_primary_user_messages": ["list files"],
                            "config": {
                                "auto_evaluation": {
                                    "mode": "llm",
                                    "primary": { "kind": "llm", "model_ref": "openai:gpt-5-mini" }
                                }
                            }
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_resp.status(), StatusCode::OK);
        let j_resp: Value =
            serde_json::from_slice(&to_bytes(r_resp.into_body(), usize::MAX).await.unwrap())
                .unwrap();
        resp_srv.await.unwrap();
        assert_eq!(j_resp["evaluated_permission"], "allow");
    }

    #[tokio::test]
    async fn session_override_allowlist_validation_and_dry_run_deterministic_plus_session_preview()
    {
        let svc = setup_service_with_system_one("http://127.0.0.1:9/v1".into()).await;
        let app = router(svc).layer(Extension(WorkspaceScope("ws_1".into())));

        // R1: Uncataloged model in `session_overrides.allowed_evaluator_models` fails closed (400)
        let bad_allowlist = app
            .clone()
            .oneshot(
                Request::put("/v1/config/permission")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({
                            "expected_revision": 0,
                            "config": {
                                "auto_evaluation": {
                                    "mode": "observing_only",
                                    "session_overrides": {
                                        "allowed_modes": ["system_one"],
                                        "allowed_evaluator_models": ["ghost:missing-model"]
                                    }
                                }
                            }
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(bad_allowlist.status(), StatusCode::BAD_REQUEST);

        // R2: Cataloged model in `allowed_evaluator_models` saves cleanly & round-trips
        let good_save = app
            .clone()
            .oneshot(
                Request::put("/v1/config/permission")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({
                            "expected_revision": 0,
                            "config": {
                                "auto_evaluation": {
                                    "mode": "observing_only",
                                    "checks": [{
                                        "id": "block_env",
                                        "match_tools": ["read"],
                                        "match_args": [{ "key": "path", "contains": ".env" }],
                                        "effect": "deny",
                                        "scope": "all_allowed"
                                    }],
                                    "session_overrides": {
                                        "allowed_modes": ["hybrid"],
                                        "allowed_evaluator_models": ["typesafe:jev-latest"],
                                        "allow_on_error_override": true
                                    }
                                }
                            }
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(good_save.status(), StatusCode::OK);
        let saved_json: Value =
            serde_json::from_slice(&to_bytes(good_save.into_body(), usize::MAX).await.unwrap())
                .unwrap();
        assert_eq!(saved_json["revision"], 1);
        assert_eq!(
            saved_json["config"]["auto_evaluation"]["session_overrides"]["allowed_evaluator_models"],
            json!(["typesafe:jev-latest"])
        );

        // R3: Dry-run deterministic rule in `observing_only` denies `.env` in 0ms and allows `README.md`
        let hit_resp = app
            .clone()
            .oneshot(
                Request::post("/v1/config/permission/test")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({
                            "tool_id": "read",
                            "arguments": { "path": "/repo/.env.local" }
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(hit_resp.status(), StatusCode::OK);
        let hit_json: Value =
            serde_json::from_slice(&to_bytes(hit_resp.into_body(), usize::MAX).await.unwrap())
                .unwrap();
        assert_eq!(hit_json["evaluated_permission"], "deny");
        assert_eq!(hit_json["report"]["stage"], "deterministic_check");
        assert_eq!(hit_json["report"]["triggered_checks"], json!(["block_env"]));
        assert_eq!(hit_json["report"]["fallback_triggered"], false);

        let safe_resp = app
            .clone()
            .oneshot(
                Request::post("/v1/config/permission/test")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({
                            "tool_id": "read",
                            "arguments": { "path": "README.md" }
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(safe_resp.status(), StatusCode::OK);
        let safe_json: Value =
            serde_json::from_slice(&to_bytes(safe_resp.into_body(), usize::MAX).await.unwrap())
                .unwrap();
        assert_eq!(safe_json["evaluated_permission"], "allow");
        assert_eq!(safe_json["report"]["stage"], "observing_only");

        // R4: Dry-run with `session_permission` narrowing (`disabled` + `deny`) succeeds
        let narrowed_resp = app
            .clone()
            .oneshot(
                Request::post("/v1/config/permission/test")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({
                            "tool_id": "read",
                            "arguments": { "path": "README.md" },
                            "session_permission": {
                                "mode": "disabled",
                                "on_error": "deny"
                            }
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(narrowed_resp.status(), StatusCode::OK);
        let narrowed_json: Value = serde_json::from_slice(
            &to_bytes(narrowed_resp.into_body(), usize::MAX)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(narrowed_json["evaluated_permission"], "deny");
        assert_eq!(narrowed_json["report"]["stage"], "disabled");

        // R5: Dry-run with unallowlisted `session_permission.mode = llm` fails closed (400)
        let widened_resp = app
            .clone()
            .oneshot(
                Request::post("/v1/config/permission/test")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({
                            "tool_id": "read",
                            "arguments": { "path": "README.md" },
                            "session_permission": {
                                "mode": "llm",
                                "primary": { "kind": "llm", "model_ref": "typesafe:jev-latest" }
                            }
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(widened_resp.status(), StatusCode::BAD_REQUEST);

        // R6: GET /v1/config/permission/metrics reports accumulated dry-run counts & histograms
        let metrics_resp = app
            .clone()
            .oneshot(
                Request::get("/v1/config/permission/metrics")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(metrics_resp.status(), StatusCode::OK);
        let m_json: Value = serde_json::from_slice(
            &to_bytes(metrics_resp.into_body(), usize::MAX)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(m_json["workspace_id"], "ws_1");
        assert_eq!(m_json["total_evaluations"], 3);
        assert_eq!(m_json["dry_run_evaluations"], 3);
        assert_eq!(m_json["decisions"]["deny"], 2);
        assert_eq!(m_json["decisions"]["allow"], 1);
        assert_eq!(m_json["allow_prob"]["bounds"].as_array().unwrap().len(), 11);
        assert_eq!(m_json["allow_prob"]["counts"].as_array().unwrap().len(), 12);

        // R7: Dry-run accepts recent_tool_calls + tool_result_mode (input_probe / stripped) + max_consecutive_denials
        let traj_resp = app
            .oneshot(
                Request::post("/v1/config/permission/test")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({
                            "tool_id": "read",
                            "arguments": { "path": "README.md" },
                            "recent_tool_calls": [
                                { "tool_id": "write", "arguments_summary": { "path": "/tmp/a.tmp" } }
                            ],
                            "untrusted_observations": ["[tool_result] long page body"],
                            "config": {
                                "auto_evaluation": {
                                    "mode": "observing_only",
                                    "max_consecutive_denials": 4,
                                    "context": {
                                        "max_primary_user_messages": 10,
                                        "max_untrusted_chars": 8000,
                                        "tool_result_mode": "input_probe",
                                        "max_recent_tool_calls": 15,
                                        "redact_sensitive_args": true
                                    }
                                }
                            }
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(traj_resp.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn put_get_roundtrip_and_http_400_validation_for_context_modes_and_circuit_breaker() {
        let service = PermissionConfigService::new(
            Arc::new(InMemoryWorkspacePermissionRepository::default()),
            Arc::new(InMemoryCatalogRepo::new()),
            Arc::new(InMemoryCredentialRepo::new()),
            Arc::new(InMemorySecretStore::new()),
        );
        let app = router(service).layer(Extension(WorkspaceScope("ws_cb".into())));

        // 1) Valid PUT persists tool_result_mode, max_recent_tool_calls, max_consecutive_denials
        let put_ok = app
            .clone()
            .oneshot(
                Request::put("/v1/config/permission")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({
                            "expected_revision": 0,
                            "config": {
                                "auto_evaluation": {
                                    "mode": "observing_only",
                                    "max_consecutive_denials": 5,
                                    "context": {
                                        "max_primary_user_messages": 12,
                                        "max_untrusted_chars": 4096,
                                        "tool_result_mode": "input_probe",
                                        "max_recent_tool_calls": 18,
                                        "redact_sensitive_args": true
                                    }
                                }
                            }
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(put_ok.status(), StatusCode::OK);

        // 2) GET round-trips exact values
        let get_ok = app
            .clone()
            .oneshot(
                Request::get("/v1/config/permission")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(get_ok.status(), StatusCode::OK);
        let view: Value =
            serde_json::from_slice(&to_bytes(get_ok.into_body(), usize::MAX).await.unwrap())
                .unwrap();
        assert_eq!(view["revision"], 1);
        assert_eq!(
            view["config"]["auto_evaluation"]["max_consecutive_denials"],
            5
        );
        assert_eq!(
            view["config"]["auto_evaluation"]["context"]["tool_result_mode"],
            "input_probe"
        );
        assert_eq!(
            view["config"]["auto_evaluation"]["context"]["max_recent_tool_calls"],
            18
        );

        // 3) Out-of-range max_consecutive_denials = 21 -> 400 Bad Request
        let bad_cb = app
            .clone()
            .oneshot(
                Request::put("/v1/config/permission")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({
                            "expected_revision": 1,
                            "config": {
                                "auto_evaluation": {
                                    "mode": "observing_only",
                                    "max_consecutive_denials": 21
                                }
                            }
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(bad_cb.status(), StatusCode::BAD_REQUEST);

        // 4) Out-of-range max_recent_tool_calls = 51 -> 400 Bad Request
        let bad_traj = app
            .clone()
            .oneshot(
                Request::put("/v1/config/permission")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({
                            "expected_revision": 1,
                            "config": {
                                "auto_evaluation": {
                                    "mode": "observing_only",
                                    "context": {
                                        "max_primary_user_messages": 10,
                                        "max_untrusted_chars": 8000,
                                        "max_recent_tool_calls": 51,
                                        "redact_sensitive_args": true
                                    }
                                }
                            }
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(bad_traj.status(), StatusCode::BAD_REQUEST);

        // 5) Invalid tool_result_mode enum -> 4xx rejected
        let bad_mode = app
            .oneshot(
                Request::put("/v1/config/permission")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({
                            "expected_revision": 1,
                            "config": {
                                "auto_evaluation": {
                                    "mode": "observing_only",
                                    "context": {
                                        "tool_result_mode": "invalid_mode"
                                    }
                                }
                            }
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert!(bad_mode.status().is_client_error());
    }
}
