// @formal surface requirement=control.agent_profiles.immutable_profile
// @formal reason: Incremental overlay HTTP adapter over the sole ConfigPlane authoring authority.
// @formal reason: Mutates only Awaken-native extension fields while preserving all Anthropic
// @formal reason: Managed Agent core fields, enforcing optimistic concurrency, lifecycle state,
// @formal reason: retired-permission refusal, and pre-write validation before publication.
//! Incremental Awaken-native Agent extensions overlay
//! (`GET` / `PATCH /v1/awaken/agents/{id}/extensions`).
//!
//! Enables applications to keep authoring standard Agent definitions through
//! the official Anthropic Managed Agents SDK (`POST /v1/agents`,
//! `POST /v1/agents/{id}`) and layer Awaken-native runtime capabilities
//! (`plugins`, `plugin_config`, `model_candidates`, `max_steps`,
//! `context_policy`, `delegation_limits`, `recovery_policies`, `compaction`,
//! `tool_exposure`, `tool_discovery`, `tool_patterns`, `tool_overrides`)
//! without duplicating or full-replacing core Managed Agent fields.

use std::collections::{BTreeMap, HashSet};

use awaken_agent_config::{
    AgentConfig, AgentConfigRevision, AgentLifecycle, CompactionStrategy, ConfigWrite, ToolOverride,
};
use awaken_agent_contract::ScopeId;
use awaken_agent_contract::agent::delegation::DelegationLimits;
use awaken_config_service::{ConfigPlane, RESERVED_ADMIN_SCOPE};
use awaken_runtime_contract::resolved::{
    ContextPolicy, ModelBinding, ToolDiscoverySettings, ToolExposurePolicy,
};
use awaken_tool_contract::tool::ToolRecoveryPolicy;
use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Value, json};

use super::{RequiredScope, problem_details, publish_error_response, validation_issue};

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct GetExtensionsQuery {
    #[serde(default)]
    pub version: Option<u64>,
}

const fn default_publish() -> bool {
    true
}

/// Distinguishes an absent JSON field (`None`) from an explicit `null` (`Some(None)`)
/// and a present value (`Some(Some(T))`).
fn deserialize_nullable<'de, T, D>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    T: Deserialize<'de>,
    D: Deserializer<'de>,
{
    Option::<T>::deserialize(deserializer).map(Some)
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct PatchAgentExtensionsRequest {
    #[serde(default)]
    pub version: Option<u64>,
    #[serde(default = "default_publish")]
    pub publish: bool,
    #[serde(default)]
    pub dry_run: bool,
    #[serde(default)]
    pub plugins: Option<Vec<String>>,
    #[serde(default)]
    pub plugin_config: Option<BTreeMap<String, Option<Value>>>,
    #[serde(default)]
    pub model_candidates: Option<Vec<ModelBinding>>,
    #[serde(default, deserialize_with = "deserialize_nullable")]
    pub max_steps: Option<Option<usize>>,
    #[serde(default)]
    pub context_policy: Option<ContextPolicy>,
    #[serde(default)]
    pub delegation_limits: Option<DelegationLimits>,
    #[serde(default)]
    pub recovery_policies: Option<BTreeMap<String, Option<ToolRecoveryPolicy>>>,
    #[serde(default, deserialize_with = "deserialize_nullable")]
    pub compaction: Option<Option<CompactionStrategy>>,
    #[serde(default)]
    pub tool_exposure: Option<ToolExposurePolicy>,
    #[serde(default)]
    pub tool_discovery: Option<ToolDiscoverySettings>,
    #[serde(default)]
    pub tool_patterns: Option<Vec<String>>,
    #[serde(default)]
    pub tool_overrides: Option<Vec<ToolOverride>>,
}

#[derive(Debug, Serialize, Deserialize)]
pub(super) struct AgentExtensionsView {
    pub agent_id: String,
    pub object: String,
    pub version: u64,
    pub published: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub publication_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fingerprint: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dry_run: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub changed: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub changed_fields: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_version: Option<u64>,
    pub plugins: Vec<String>,
    pub plugin_config: BTreeMap<String, Value>,
    pub model_candidates: Vec<ModelBinding>,
    pub max_steps: Option<usize>,
    pub context_policy: ContextPolicy,
    pub delegation_limits: DelegationLimits,
    pub recovery_policies: BTreeMap<String, ToolRecoveryPolicy>,
    pub compaction: Option<CompactionStrategy>,
    pub tool_exposure: ToolExposurePolicy,
    pub tool_discovery: ToolDiscoverySettings,
    pub tool_patterns: Vec<String>,
    pub tool_overrides: Vec<ToolOverride>,
}

impl AgentExtensionsView {
    fn from_config(
        config: &AgentConfig,
        version: u64,
        published: bool,
        publication_id: Option<String>,
        fingerprint: Option<String>,
    ) -> Self {
        Self {
            agent_id: config.id.clone(),
            object: "awaken.agent_extensions".into(),
            version,
            published,
            publication_id,
            fingerprint,
            dry_run: None,
            changed: None,
            changed_fields: None,
            next_version: None,
            plugins: config.plugin_ids.clone(),
            plugin_config: config.plugin_config.clone(),
            model_candidates: config.model_fallbacks.clone(),
            max_steps: config.max_steps,
            context_policy: config.context_policy.clone(),
            delegation_limits: config.delegation_limits,
            recovery_policies: config.recovery_policies.clone(),
            compaction: config.compaction.clone(),
            tool_exposure: config.tool_exposure.clone(),
            tool_discovery: config.tool_discovery.clone(),
            tool_patterns: config.tool_patterns.clone(),
            tool_overrides: config.tool_overrides.clone(),
        }
    }
}

pub(super) fn no_store(mut response: Response) -> Response {
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

pub(super) fn problem_response(
    status: StatusCode,
    code: &str,
    title: &str,
    detail: impl Into<String>,
) -> Response {
    no_store((status, problem_details(code, title, detail)).into_response())
}

pub(super) fn version_conflict_response(
    detail: impl Into<String>,
    current_version: Option<u64>,
    current: Option<&AgentConfigRevision>,
) -> Response {
    let mut body = json!({
        "type": "https://awaken.dev/problems/agent_version_conflict",
        "code": "agent_version_conflict",
        "title": "Agent version changed",
        "detail": detail.into(),
        "current_version": current_version,
    });
    if let Some(revision) = current {
        if let Some(updated_at_ms) = revision.updated_at_unix_ms {
            body["current_updated_at"] =
                Value::String(awaken_time::utc::epoch_millis_to_rfc3339(updated_at_ms));
        }
        if !revision.config.metadata.is_empty() {
            body["current_metadata"] = json!(revision.config.metadata);
        }
    }
    no_store((StatusCode::CONFLICT, Json(body)).into_response())
}

pub(super) async fn load_agent_revision(
    plane: &ConfigPlane,
    scope: &ScopeId,
    id: &str,
) -> Result<AgentConfigRevision, Response> {
    if scope.as_str() == RESERVED_ADMIN_SCOPE {
        return Err(problem_response(
            StatusCode::NOT_FOUND,
            "agent_not_found",
            "Agent not found",
            "Agent not found",
        ));
    }
    match plane.get_versioned(scope, id).await {
        Ok(Some(revision)) => Ok(revision),
        Ok(None) => Err(problem_response(
            StatusCode::NOT_FOUND,
            "agent_not_found",
            "Agent not found",
            format!("no Agent stored for `{id}`"),
        )),
        Err(error) => Err(problem_response(
            StatusCode::SERVICE_UNAVAILABLE,
            "agent_extensions_unavailable",
            "Agent configuration storage is unavailable",
            error,
        )),
    }
}

pub(super) async fn load_agent_revision_at(
    plane: &ConfigPlane,
    scope: &ScopeId,
    id: &str,
    version: u64,
) -> Result<AgentConfigRevision, Response> {
    if scope.as_str() == RESERVED_ADMIN_SCOPE {
        return Err(problem_response(
            StatusCode::NOT_FOUND,
            "agent_not_found",
            "Agent not found",
            "Agent not found",
        ));
    }
    match plane.list_revisions(scope, id).await {
        Ok(revisions) if revisions.is_empty() => Err(problem_response(
            StatusCode::NOT_FOUND,
            "agent_not_found",
            "Agent not found",
            format!("no Agent stored for `{id}`"),
        )),
        Ok(revisions) => revisions
            .into_iter()
            .find(|row| row.revision == version)
            .ok_or_else(|| {
                problem_response(
                    StatusCode::NOT_FOUND,
                    "agent_version_not_found",
                    "Agent version not found",
                    format!("Agent `{id}` has no version `{version}`"),
                )
            }),
        Err(error) => Err(problem_response(
            StatusCode::SERVICE_UNAVAILABLE,
            "agent_extensions_unavailable",
            "Agent configuration storage is unavailable",
            error,
        )),
    }
}

pub(super) fn diff_extension_fields(before: &AgentConfig, after: &AgentConfig) -> Vec<String> {
    let mut fields = Vec::new();
    if before.plugin_ids != after.plugin_ids {
        fields.push("plugins".into());
    }
    if before.plugin_config != after.plugin_config {
        fields.push("plugin_config".into());
    }
    if before.model_fallbacks != after.model_fallbacks {
        fields.push("model_candidates".into());
    }
    if before.max_steps != after.max_steps {
        fields.push("max_steps".into());
    }
    if before.context_policy != after.context_policy {
        fields.push("context_policy".into());
    }
    if before.delegation_limits != after.delegation_limits {
        fields.push("delegation_limits".into());
    }
    if before.recovery_policies != after.recovery_policies {
        fields.push("recovery_policies".into());
    }
    if before.compaction != after.compaction {
        fields.push("compaction".into());
    }
    if before.tool_exposure != after.tool_exposure {
        fields.push("tool_exposure".into());
    }
    if before.tool_discovery != after.tool_discovery {
        fields.push("tool_discovery".into());
    }
    if before.tool_patterns != after.tool_patterns {
        fields.push("tool_patterns".into());
    }
    if before.tool_overrides != after.tool_overrides {
        fields.push("tool_overrides".into());
    }
    fields
}

pub(super) struct ExtensionError {
    status: StatusCode,
    code: &'static str,
    title: String,
    detail: String,
}

impl ExtensionError {
    pub(super) fn new(
        status: StatusCode,
        code: &'static str,
        title: impl Into<String>,
        detail: impl Into<String>,
    ) -> Self {
        Self {
            status,
            code,
            title: title.into(),
            detail: detail.into(),
        }
    }

    pub(super) fn into_response(self) -> Response {
        problem_response(self.status, self.code, &self.title, self.detail)
    }
}

pub(super) fn validate_canonical_key(key: &str, field: &str) -> Result<(), ExtensionError> {
    if key.is_empty() || key != key.trim() {
        return Err(ExtensionError::new(
            StatusCode::BAD_REQUEST,
            "invalid_agent_extension",
            format!("Invalid {field} identifier"),
            format!("{field} entries must be non-empty without leading or trailing whitespace"),
        ));
    }
    Ok(())
}

pub(super) fn reject_retired_permission_plugin(
    id: &str,
    field: &str,
) -> Result<(), ExtensionError> {
    if id.trim() == "permission" {
        return Err(ExtensionError::new(
            StatusCode::BAD_REQUEST,
            "permission_plugin_retired",
            format!("Retired {field} permission plugin is not accepted"),
            "permission migration_required: configure tool permissions via typed Managed Agent toolsets instead of plugins/plugin_config.permission",
        ));
    }
    Ok(())
}

fn apply_extension_patch(
    config: &mut AgentConfig,
    patch: PatchAgentExtensionsRequest,
) -> Result<(), ExtensionError> {
    if let Some(plugins) = patch.plugins {
        let mut seen = HashSet::with_capacity(plugins.len());
        for plugin_id in &plugins {
            reject_retired_permission_plugin(plugin_id, "plugins")?;
            validate_canonical_key(plugin_id, "plugins")?;
            if !seen.insert(plugin_id.as_str()) {
                return Err(ExtensionError::new(
                    StatusCode::BAD_REQUEST,
                    "invalid_agent_extension",
                    "Duplicate plugin identifier",
                    format!("plugins contains duplicate entry `{plugin_id}`"),
                ));
            }
        }
        config.plugin_ids = plugins;
    }

    if let Some(sections) = patch.plugin_config {
        for (key, value) in sections {
            reject_retired_permission_plugin(&key, "plugin_config")?;
            validate_canonical_key(&key, "plugin_config")?;
            match value {
                Some(section) => {
                    config.plugin_config.insert(key, section);
                }
                None => {
                    config.plugin_config.remove(&key);
                }
            }
        }
    }

    if let Some(candidates) = patch.model_candidates {
        config.model_fallbacks = candidates;
    }

    if let Some(max_steps) = patch.max_steps {
        if max_steps == Some(0) {
            return Err(ExtensionError::new(
                StatusCode::BAD_REQUEST,
                "invalid_agent_extension",
                "Invalid max_steps",
                "max_steps must be greater than or equal to 1, or null to clear",
            ));
        }
        config.max_steps = max_steps;
    }

    if let Some(context_policy) = patch.context_policy {
        config.context_policy = context_policy;
    }

    if let Some(delegation_limits) = patch.delegation_limits {
        config.delegation_limits = delegation_limits;
    }

    if let Some(policies) = patch.recovery_policies {
        for (tool_id, policy) in policies {
            validate_canonical_key(&tool_id, "recovery_policies")?;
            match policy {
                Some(entry) => {
                    config.recovery_policies.insert(tool_id, entry);
                }
                None => {
                    config.recovery_policies.remove(&tool_id);
                }
            }
        }
    }

    if let Some(compaction) = patch.compaction {
        config.compaction = compaction;
    }

    if let Some(tool_exposure) = patch.tool_exposure {
        config.tool_exposure = tool_exposure;
    }

    if let Some(tool_discovery) = patch.tool_discovery {
        config.tool_discovery = tool_discovery;
    }

    if let Some(tool_patterns) = patch.tool_patterns {
        config.tool_patterns = tool_patterns;
    }

    if let Some(tool_overrides) = patch.tool_overrides {
        config.tool_overrides = tool_overrides;
    }

    Ok(())
}

pub(super) async fn get_extensions(
    State(plane): State<ConfigPlane>,
    RequiredScope(scope): RequiredScope,
    Path(id): Path<String>,
    Query(query): Query<GetExtensionsQuery>,
) -> Response {
    if query.version == Some(0) {
        return problem_response(
            StatusCode::BAD_REQUEST,
            "invalid_agent_extension",
            "Invalid version query",
            "version must be greater than or equal to 1",
        );
    }

    let versioned = match query.version {
        Some(requested) => match load_agent_revision_at(&plane, &scope, &id, requested).await {
            Ok(versioned) => versioned,
            Err(response) => return response,
        },
        None => match load_agent_revision(&plane, &scope, &id).await {
            Ok(versioned) => versioned,
            Err(response) => return response,
        },
    };
    let matching_pub = match query.version {
        Some(requested) => match plane.publication_at_revision(&scope, &id, requested).await {
            Ok(publication) => publication,
            Err(error) => {
                return problem_response(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "agent_extensions_unavailable",
                    "Agent publication storage is unavailable",
                    error,
                );
            }
        },
        None => match plane.latest_publication(&scope, &id).await {
            Ok(publication) => {
                publication.filter(|pub_rec| pub_rec.source_revision == versioned.revision)
            }
            Err(error) => {
                return problem_response(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "agent_extensions_unavailable",
                    "Agent publication storage is unavailable",
                    error,
                );
            }
        },
    };
    let view = AgentExtensionsView::from_config(
        &versioned.config,
        versioned.revision,
        matching_pub.is_some(),
        matching_pub.as_ref().map(|p| p.publication_id.clone()),
        matching_pub.as_ref().map(|p| p.fingerprint.clone()),
    );
    no_store((StatusCode::OK, Json(view)).into_response())
}

pub(super) async fn patch_extensions(
    State(plane): State<ConfigPlane>,
    RequiredScope(scope): RequiredScope,
    Path(id): Path<String>,
    Json(request): Json<PatchAgentExtensionsRequest>,
) -> Response {
    if request.version == Some(0) {
        return problem_response(
            StatusCode::BAD_REQUEST,
            "invalid_agent_extension",
            "Invalid version fence",
            "version must be greater than or equal to 1",
        );
    }

    let current = match load_agent_revision(&plane, &scope, &id).await {
        Ok(current) => current,
        Err(response) => return response,
    };

    if current.config.lifecycle() != AgentLifecycle::Published {
        return problem_response(
            StatusCode::CONFLICT,
            "agent_not_mutable",
            "Agent is disabled or archived",
            "disabled or archived Agent extensions cannot be modified",
        );
    }

    if let Some(expected) = request.version
        && expected != current.revision
    {
        return version_conflict_response(
            format!(
                "expected version {expected}, current version is {}",
                current.revision
            ),
            Some(current.revision),
            Some(&current),
        );
    }

    let should_publish = request.publish;
    let dry_run = request.dry_run;
    let mut candidate = current.config.clone();
    if let Err(error) = apply_extension_patch(&mut candidate, request) {
        return error.into_response();
    }

    let changed_fields = diff_extension_fields(&current.config, &candidate);
    let changed = !changed_fields.is_empty();

    let workspace = scope.as_str();
    if (should_publish || dry_run)
        && let Err(issue) = plane
            .validate_for_execution_workspace(&scope, workspace, &candidate)
            .await
    {
        return no_store(
            (
                StatusCode::BAD_REQUEST,
                Json(json!({
                    "type": "https://awaken.dev/problems/agent_extension_validation_failed",
                    "code": "agent_extension_validation_failed",
                    "title": "Agent extension configuration is invalid",
                    "detail": issue.message,
                    "issues": [validation_issue(issue)],
                })),
            )
                .into_response(),
        );
    }

    if dry_run {
        let mut view =
            AgentExtensionsView::from_config(&candidate, current.revision, false, None, None);
        view.dry_run = Some(true);
        view.changed = Some(changed);
        view.changed_fields = Some(changed_fields);
        view.next_version = Some(if changed {
            current.revision + 1
        } else {
            current.revision
        });
        return no_store((StatusCode::OK, Json(view)).into_response());
    }

    let revision = match plane
        .put_if_revision(&scope, &candidate, current.revision)
        .await
    {
        Ok(ConfigWrite::Applied { revision }) => revision,
        Ok(ConfigWrite::Conflict { current_revision }) => {
            return version_conflict_response(
                "concurrent modification detected while patching Agent extensions",
                current_revision,
                None,
            );
        }
        Err(error) => {
            return problem_response(
                StatusCode::BAD_REQUEST,
                "invalid_agent_extension",
                "Agent extension update failed",
                error,
            );
        }
    };

    if should_publish {
        match plane
            .publish_for_execution_workspace_at_revisions(
                &scope,
                workspace,
                &id,
                Some(revision),
                None,
            )
            .await
        {
            Ok(publication) => {
                let view = AgentExtensionsView::from_config(
                    &candidate,
                    revision,
                    true,
                    Some(publication.publication_id),
                    Some(publication.fingerprint),
                );
                no_store((StatusCode::OK, Json(view)).into_response())
            }
            Err(error) => no_store(publish_error_response(error).into_response()),
        }
    } else {
        let view = AgentExtensionsView::from_config(&candidate, revision, false, None, None);
        no_store((StatusCode::OK, Json(view)).into_response())
    }
}
