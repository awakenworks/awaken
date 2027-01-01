// @formal surface requirement=control.agent_profiles.immutable_profile
// @formal reason: Atomic declarative Core + Overlay push/read adapter over the sole ConfigPlane
// @formal reason: authoring authority. Validates strict Core/Overlay separation, enforces
// @formal reason: optimistic concurrency, idempotent no-op detection, stateless dry-run diff,
// @formal reason: and single-version atomic publication without storing or exposing credentials.
//! Atomic declarative Agent spec push & read (`GET` / `PUT /v1/awaken/agents/{id}/spec`).
//!
//! Designed for developer-owned CI/CD pipelines pushing version-controlled
//! `Core + Awaken Overlay` Agent definitions:
//! - Single atomic transaction & single immutable version bump (no double-bump
//!   between `/v1/agents/{id}` and `/v1/awaken/agents/{id}/extensions`).
//! - Idempotent no-op: pushing an identical spec returns the existing version
//!   with `changed: false` instead of creating noise versions.
//! - Stateless `dry_run: true`: validates against the execution workspace and
//!   returns `changed_fields` + `next_version` without mutating state.
//! - Enriched `409 Conflict` with `current_version`, `current_updated_at`, and
//!   `current_metadata` so developers can reconcile online Console edits.

use std::collections::HashSet;

use awaken_agent_config::{AgentConfig, AgentLifecycle, ConfigWrite};
use awaken_config_service::{ConfigPlane, RESERVED_ADMIN_SCOPE, render_managed_model_id};
use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use super::extensions::{
    ExtensionError, GetExtensionsQuery, diff_extension_fields, load_agent_revision,
    load_agent_revision_at, no_store, problem_response, reject_retired_permission_plugin,
    validate_canonical_key, version_conflict_response,
};
use super::{RequiredScope, publish_error_response, validation_issue};
use crate::managed_agent::{agent_config_from_managed, managed_from_agent_config};

const CORE_SPEC_KEYS: [&str; 10] = [
    "description",
    "inference",
    "mcp_servers",
    "metadata",
    "model",
    "multiagent",
    "name",
    "skills",
    "system",
    "tools",
];

const EXTENSION_SPEC_KEYS: [&str; 12] = [
    "compaction",
    "context_policy",
    "delegation_limits",
    "max_steps",
    "model_candidates",
    "plugin_config",
    "plugins",
    "recovery_policies",
    "tool_discovery",
    "tool_exposure",
    "tool_overrides",
    "tool_patterns",
];

const fn default_publish() -> bool {
    true
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct PutAgentSpecRequest {
    pub core: Value,
    #[serde(default)]
    pub extensions: Option<Value>,
    #[serde(default)]
    pub expected_version: Option<u64>,
    #[serde(default = "default_publish")]
    pub publish: bool,
    #[serde(default)]
    pub dry_run: bool,
}

#[derive(Debug, Serialize, Deserialize)]
pub(super) struct AgentSpecView {
    pub agent_id: String,
    pub object: String,
    pub version: u64,
    pub published: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub publication_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fingerprint: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dry_run: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub valid: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub changed: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub changed_fields: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_version: Option<u64>,
    pub core: Map<String, Value>,
    pub extensions: Map<String, Value>,
}

fn validate_spec_agent_id(id: &str) -> Result<(), ExtensionError> {
    let valid_chars = !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'));
    let reserved = id == "new"
        || id.starts_with("__")
        || id.starts_with(awaken_executable_agent_contract::PREVIEW_AGENT_PREFIX)
        || id.starts_with('.');
    if !valid_chars || reserved {
        return Err(ExtensionError::new(
            StatusCode::BAD_REQUEST,
            "invalid_agent_spec",
            "Invalid Agent identifier",
            "agent id must be 1-128 ASCII letters, digits, `-`, `_`, or `.`, and must not use reserved prefixes (`new`, `__`, `preview-`, `.`)",
        ));
    }
    Ok(())
}

fn validate_object_keys(
    section: &str,
    object: &Map<String, Value>,
    allowed: &[&str],
) -> Result<(), ExtensionError> {
    let mut unknown: Vec<&str> = object
        .keys()
        .map(String::as_str)
        .filter(|key| !allowed.contains(key))
        .collect();
    if unknown.is_empty() {
        return Ok(());
    }
    unknown.sort_unstable();
    Err(ExtensionError::new(
        StatusCode::BAD_REQUEST,
        "invalid_agent_spec",
        format!("Unsupported field(s) in `{section}`"),
        format!(
            "`{section}` does not accept field(s): {}. Allowed fields: {}",
            unknown.join(", "),
            allowed.join(", ")
        ),
    ))
}

fn validate_extension_invariants(config: &AgentConfig) -> Result<(), ExtensionError> {
    let mut seen = HashSet::with_capacity(config.plugin_ids.len());
    for plugin_id in &config.plugin_ids {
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
    for key in config.plugin_config.keys() {
        reject_retired_permission_plugin(key, "plugin_config")?;
        validate_canonical_key(key, "plugin_config")?;
    }
    for tool_id in config.recovery_policies.keys() {
        validate_canonical_key(tool_id, "recovery_policies")?;
    }
    if config.max_steps == Some(0) {
        return Err(ExtensionError::new(
            StatusCode::BAD_REQUEST,
            "invalid_agent_extension",
            "Invalid max_steps",
            "max_steps must be greater than or equal to 1, or null to clear",
        ));
    }
    Ok(())
}

fn diff_core_fields(before: &AgentConfig, after: &AgentConfig) -> Vec<String> {
    let mut fields = Vec::new();
    if before.name != after.name {
        fields.push("core.name".into());
    }
    if before.description != after.description {
        fields.push("core.description".into());
    }
    if before.model_binding != after.model_binding {
        fields.push("core.model".into());
    }
    if before.inference != after.inference {
        fields.push("core.inference".into());
    }
    if before.instructions != after.instructions {
        fields.push("core.system".into());
    }
    if before.tool_ids != after.tool_ids
        || before.toolsets != after.toolsets
        || before.client_tools != after.client_tools
    {
        fields.push("core.tools".into());
    }
    if before.mcp_servers != after.mcp_servers {
        fields.push("core.mcp_servers".into());
    }
    if before.skills != after.skills {
        fields.push("core.skills".into());
    }
    if before.multiagent != after.multiagent {
        fields.push("core.multiagent".into());
    }
    if before.metadata != after.metadata {
        fields.push("core.metadata".into());
    }
    fields
}

fn diff_spec_fields(before: &AgentConfig, after: &AgentConfig) -> Vec<String> {
    let mut fields = diff_core_fields(before, after);
    for field in diff_extension_fields(before, after) {
        fields.push(format!("extensions.{field}"));
    }
    fields
}

struct ProjectedSpecSections {
    core: Map<String, Value>,
    extensions: Map<String, Value>,
}

fn project_spec_sections(
    config: &AgentConfig,
    published: bool,
) -> Result<ProjectedSpecSections, String> {
    let mut projected = managed_from_agent_config(config, published)?;
    if let Ok(selector) = render_managed_model_id(&config.model_binding) {
        projected["model"] = Value::String(selector);
    } else {
        projected["model"] =
            serde_json::to_value(&config.model_binding).map_err(|error| error.to_string())?;
    }

    let Some(object) = projected.as_object_mut() else {
        return Err("projected Agent spec is not a JSON object".into());
    };

    let mut core = Map::new();
    for key in CORE_SPEC_KEYS {
        if let Some(value) = object.remove(key) {
            core.insert(key.to_string(), value);
        }
    }

    let mut extensions = Map::new();
    for key in EXTENSION_SPEC_KEYS {
        if let Some(value) = object.remove(key) {
            extensions.insert(key.to_string(), value);
        }
    }

    Ok(ProjectedSpecSections { core, extensions })
}

fn build_spec_view(
    config: &AgentConfig,
    version: u64,
    published: bool,
    publication_id: Option<String>,
    fingerprint: Option<String>,
    updated_at_unix_ms: Option<u64>,
) -> Result<AgentSpecView, ExtensionError> {
    let sections = project_spec_sections(config, published).map_err(|error| {
        ExtensionError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "agent_spec_projection_failed",
            "Failed to project Agent spec",
            error,
        )
    })?;
    Ok(AgentSpecView {
        agent_id: config.id.clone(),
        object: "awaken.agent_spec".into(),
        version,
        published,
        publication_id,
        fingerprint,
        updated_at: updated_at_unix_ms.map(awaken_time::utc::epoch_millis_to_rfc3339),
        dry_run: None,
        valid: None,
        changed: None,
        changed_fields: None,
        next_version: None,
        core: sections.core,
        extensions: sections.extensions,
    })
}

pub(super) async fn get_agent_spec(
    State(plane): State<ConfigPlane>,
    RequiredScope(scope): RequiredScope,
    Path(id): Path<String>,
    Query(query): Query<GetExtensionsQuery>,
) -> Response {
    if query.version == Some(0) {
        return problem_response(
            StatusCode::BAD_REQUEST,
            "invalid_agent_spec",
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
                    "agent_spec_unavailable",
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
                    "agent_spec_unavailable",
                    "Agent publication storage is unavailable",
                    error,
                );
            }
        },
    };

    match build_spec_view(
        &versioned.config,
        versioned.revision,
        matching_pub.is_some(),
        matching_pub.as_ref().map(|p| p.publication_id.clone()),
        matching_pub.as_ref().map(|p| p.fingerprint.clone()),
        versioned.updated_at_unix_ms,
    ) {
        Ok(view) => no_store((StatusCode::OK, Json(view)).into_response()),
        Err(error) => error.into_response(),
    }
}

pub(super) async fn put_agent_spec(
    State(plane): State<ConfigPlane>,
    RequiredScope(scope): RequiredScope,
    Path(id): Path<String>,
    Json(request): Json<PutAgentSpecRequest>,
) -> Response {
    if scope.as_str() == RESERVED_ADMIN_SCOPE {
        return problem_response(
            StatusCode::NOT_FOUND,
            "agent_not_found",
            "Agent not found",
            "Agent not found",
        );
    }
    if let Err(error) = validate_spec_agent_id(&id) {
        return error.into_response();
    }

    let Some(core_obj) = request.core.as_object() else {
        return problem_response(
            StatusCode::BAD_REQUEST,
            "invalid_agent_spec",
            "Invalid `core` object",
            "`core` must be a JSON object",
        );
    };
    if let Err(error) = validate_object_keys("core", core_obj, &CORE_SPEC_KEYS) {
        return error.into_response();
    }

    let mut merged = core_obj.clone();
    if let Some(ext_val) = &request.extensions
        && !ext_val.is_null()
    {
        let Some(ext_obj) = ext_val.as_object() else {
            return problem_response(
                StatusCode::BAD_REQUEST,
                "invalid_agent_spec",
                "Invalid `extensions` object",
                "`extensions` must be a JSON object or null",
            );
        };
        if let Err(error) = validate_object_keys("extensions", ext_obj, &EXTENSION_SPEC_KEYS) {
            return error.into_response();
        }
        for (key, value) in ext_obj {
            merged.insert(key.clone(), value.clone());
        }
    }

    let candidate = match agent_config_from_managed(id.clone(), &Value::Object(merged)) {
        Ok(config) => config,
        Err(issue) => {
            return no_store(
                (
                    StatusCode::BAD_REQUEST,
                    Json(json!({
                        "type": "https://awaken.dev/problems/agent_spec_validation_failed",
                        "code": "agent_spec_validation_failed",
                        "title": "Agent spec is invalid",
                        "detail": issue.message,
                        "issues": [validation_issue(issue)],
                    })),
                )
                    .into_response(),
            );
        }
    };
    if let Err(error) = validate_extension_invariants(&candidate) {
        return error.into_response();
    }

    let current = match plane.get_versioned(&scope, &id).await {
        Ok(existing) => existing,
        Err(error) => {
            return problem_response(
                StatusCode::SERVICE_UNAVAILABLE,
                "agent_spec_unavailable",
                "Agent configuration storage is unavailable",
                error,
            );
        }
    };

    let (expected_rev, created, changed_fields, existing_pub) = match &current {
        None => {
            if let Some(expected) = request.expected_version
                && expected != 0
            {
                return version_conflict_response(
                    format!("expected version {expected}, but Agent `{id}` does not exist"),
                    None,
                    None,
                );
            }
            let initial_fields = diff_spec_fields(&AgentConfig::default(), &candidate);
            (0_u64, true, initial_fields, None)
        }
        Some(existing) => {
            if existing.config.lifecycle() != AgentLifecycle::Published {
                return problem_response(
                    StatusCode::CONFLICT,
                    "agent_not_mutable",
                    "Agent is disabled or archived",
                    "disabled or archived Agents cannot be modified via spec push",
                );
            }
            if let Some(expected) = request.expected_version
                && expected != existing.revision
            {
                return version_conflict_response(
                    format!(
                        "expected version {expected}, current version is {}",
                        existing.revision
                    ),
                    Some(existing.revision),
                    Some(existing),
                );
            }
            let pub_rec = match plane
                .publication_at_revision(&scope, &id, existing.revision)
                .await
            {
                Ok(publication) => publication,
                Err(error) => {
                    return problem_response(
                        StatusCode::SERVICE_UNAVAILABLE,
                        "agent_spec_unavailable",
                        "Agent publication storage is unavailable",
                        error,
                    );
                }
            };
            let diff = diff_spec_fields(&existing.config, &candidate);
            (existing.revision, false, diff, pub_rec)
        }
    };

    let config_changed = created || !changed_fields.is_empty();
    let needs_publish = request.publish && (config_changed || existing_pub.is_none());

    let workspace = scope.as_str();
    if (request.publish || request.dry_run)
        && let Err(issue) = plane
            .validate_for_execution_workspace(&scope, workspace, &candidate)
            .await
    {
        return no_store(
            (
                StatusCode::BAD_REQUEST,
                Json(json!({
                    "type": "https://awaken.dev/problems/agent_spec_validation_failed",
                    "code": "agent_spec_validation_failed",
                    "title": "Agent spec is invalid",
                    "detail": issue.message,
                    "issues": [validation_issue(issue)],
                })),
            )
                .into_response(),
        );
    }

    if request.dry_run {
        let base_version = current.as_ref().map_or(0, |row| row.revision);
        let next_version = if config_changed {
            base_version + 1
        } else {
            base_version
        };
        let mut view = match build_spec_view(
            &candidate,
            base_version,
            existing_pub.is_some() && !config_changed,
            existing_pub.as_ref().map(|p| p.publication_id.clone()),
            existing_pub.as_ref().map(|p| p.fingerprint.clone()),
            current.as_ref().and_then(|row| row.updated_at_unix_ms),
        ) {
            Ok(view) => view,
            Err(error) => return error.into_response(),
        };
        view.dry_run = Some(true);
        view.valid = Some(true);
        view.changed = Some(config_changed || needs_publish);
        view.changed_fields = Some(changed_fields);
        view.next_version = Some(next_version);
        return no_store((StatusCode::OK, Json(view)).into_response());
    }

    // Idempotent no-op: identical content and already in requested publish state -> do NOT bump version.
    if !config_changed && !needs_publish {
        let existing = current.as_ref().expect("unchanged implies existing");
        let mut view = match build_spec_view(
            &existing.config,
            existing.revision,
            existing_pub.is_some(),
            existing_pub.as_ref().map(|p| p.publication_id.clone()),
            existing_pub.as_ref().map(|p| p.fingerprint.clone()),
            existing.updated_at_unix_ms,
        ) {
            Ok(view) => view,
            Err(error) => return error.into_response(),
        };
        view.changed = Some(false);
        view.changed_fields = Some(Vec::new());
        return no_store((StatusCode::OK, Json(view)).into_response());
    }

    let revision = if config_changed {
        match plane
            .put_if_revision(&scope, &candidate, expected_rev)
            .await
        {
            Ok(ConfigWrite::Applied { revision }) => revision,
            Ok(ConfigWrite::Conflict { current_revision }) => {
                return version_conflict_response(
                    "concurrent modification detected while pushing Agent spec",
                    current_revision,
                    None,
                );
            }
            Err(error) => {
                return problem_response(
                    StatusCode::BAD_REQUEST,
                    "invalid_agent_spec",
                    "Agent spec update failed",
                    error,
                );
            }
        }
    } else {
        expected_rev
    };

    let (published, publication_id, fingerprint) = if request.publish {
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
            Ok(publication) => (
                true,
                Some(publication.publication_id),
                Some(publication.fingerprint),
            ),
            Err(error) => return no_store(publish_error_response(error).into_response()),
        }
    } else {
        (false, None, None)
    };

    let stored_updated_at = plane
        .get_versioned(&scope, &id)
        .await
        .ok()
        .flatten()
        .and_then(|row| row.updated_at_unix_ms);

    let mut view = match build_spec_view(
        &candidate,
        revision,
        published,
        publication_id,
        fingerprint,
        stored_updated_at,
    ) {
        Ok(view) => view,
        Err(error) => return error.into_response(),
    };
    view.changed = Some(true);
    view.changed_fields = Some(changed_fields);
    let status = if created {
        StatusCode::CREATED
    } else {
        StatusCode::OK
    };
    no_store((status, Json(view)).into_response())
}
