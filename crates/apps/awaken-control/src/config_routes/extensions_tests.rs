// @formal surface exclude=test_only
// @formal owner crates/apps/awaken-control/src/config_routes/extensions.rs
// @formal reason: Decision-table HTTP, concurrency, failure-mode, and cross-protocol
// @formal reason: preservation tests for the `/v1/awaken/agents/{id}/extensions` overlay adapter.

use std::collections::BTreeMap;
use std::sync::Arc;

use awaken_agent_config::{
    AgentConfig, AgentConfigRevision, CompactionStrategy, ConfigStoreError, ConfigWrite,
    PublicationWrite, ScopedConfigRegistry, StoredPublication, ToolOverride,
};
use awaken_agent_contract::agent::delegation::DelegationLimits;
use awaken_agent_contract::{
    AgentSkillBinding, AgentSkillKind, ScopeId, ToolExecutionPolicy, ToolPermissionRequirement,
    ToolsetPolicy, ToolsetSource,
};
use awaken_config_service::{
    ConfigPlane, ConfigService, ModelPublicationResolver, RESERVED_ADMIN_SCOPE, StaticToolCatalog,
};
use awaken_config_store::SqliteConfigStore;
use awaken_executable_agent_contract::ExecutableAgentRegistrar;
use awaken_executable_agent_contract::capability::{PluginCapability, PluginConfigurationSource};
use awaken_runtime_contract::agent_bindings::{AgentMcpServerBinding, AgentMcpTransportBinding};
use awaken_runtime_contract::resolved::{
    ContextPolicy, ModelBinding, ToolDescriptor, ToolDiscoverySettings, ToolExposurePolicy,
};
use awaken_runtime_contract::runs::scope::WorkspaceScope;
use awaken_tool_contract::tool::{ToolRecoveryMode, ToolRecoveryPolicy};
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{HeaderValue, Request, StatusCode, header};
use axum::response::Response;
use serde_json::{Value, json};
use tower::ServiceExt as _;

use crate::config_routes::extensions::AgentExtensionsView;
use crate::config_routes::test_support::{
    ErrResolver, FakeResolver, UnavailableRegistrar, agent_config, failing_scoped_plane,
    test_registrar,
};
use crate::config_routes::{agent_registry_routers, config_router};
use crate::managed_agents::ConfigPlaneManagedAgentRepository;

fn stamped(router: Router, workspace: &str) -> Router {
    let workspace = workspace.to_owned();
    router.layer(axum::middleware::from_fn(
        move |mut request: axum::extract::Request, next: axum::middleware::Next| {
            let workspace = workspace.clone();
            async move {
                request
                    .extensions_mut()
                    .insert(WorkspaceScope(workspace.clone()));
                next.run(request).await
            }
        },
    ))
}

async fn get_ext(app: &Router, id: &str) -> Response {
    app.clone()
        .oneshot(
            Request::get(format!("/v1/awaken/agents/{id}/extensions"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap()
}

async fn patch_ext(app: &Router, id: &str, payload: Value) -> Response {
    app.clone()
        .oneshot(
            Request::builder()
                .method("PATCH")
                .uri(format!("/v1/awaken/agents/{id}/extensions"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(payload.to_string()))
                .unwrap(),
        )
        .await
        .unwrap()
}

async fn body_json(response: Response) -> Value {
    let bytes = to_bytes(response.into_body(), 1024 * 1024)
        .await
        .expect("read body");
    serde_json::from_slice(&bytes).expect("json body")
}

fn assert_no_store(response: &Response) {
    assert_eq!(
        response.headers().get(header::CACHE_CONTROL),
        Some(&HeaderValue::from_static("no-store"))
    );
}

fn validate_state_machine_config(config: Option<&Value>) -> Result<(), String> {
    let Some(value) = config else {
        return Err("state_machine config is required".into());
    };
    let machines = value
        .get("machines")
        .and_then(Value::as_array)
        .ok_or_else(|| "state_machine.machines must be an array".to_string())?;
    if machines.is_empty() {
        return Err("state_machine.machines must not be empty".into());
    }
    Ok(())
}

fn validate_compact_config(_config: Option<&Value>) -> Result<(), String> {
    Ok(())
}

fn sample_plugins() -> Vec<PluginConfigurationSource> {
    vec![
        PluginConfigurationSource::Exact {
            capability: Box::new(PluginCapability {
                id: "state_machine".into(),
                schema_keys: vec!["machines".into()],
                config_schema: Some(json!({ "type": "object" })),
                bound: Default::default(),
            }),
            validate: Some(validate_state_machine_config),
        },
        PluginConfigurationSource::Exact {
            capability: Box::new(PluginCapability {
                id: "compact".into(),
                schema_keys: vec!["keep".into()],
                config_schema: Some(json!({ "type": "object" })),
                bound: Default::default(),
            }),
            validate: Some(validate_compact_config),
        },
    ]
}

fn sample_tools() -> Vec<ToolDescriptor> {
    let max_recovery = ToolRecoveryPolicy::try_new(ToolRecoveryMode::Idempotent, 5).unwrap();
    vec![
        ToolDescriptor::pinned("builtin", "read", "Read file", json!({ "type": "object" }))
            .with_recovery(max_recovery.clone()),
        ToolDescriptor::pinned(
            "builtin",
            "bash",
            "Run shell command",
            json!({ "type": "object" }),
        )
        .with_recovery(max_recovery),
    ]
}

async fn plane_with(
    resolver: Arc<dyn ModelPublicationResolver>,
    registrar: Arc<dyn ExecutableAgentRegistrar>,
) -> (ConfigPlane, Arc<SqliteConfigStore>) {
    let store = Arc::new(SqliteConfigStore::open_in_memory().await.unwrap());
    let service = ConfigService::new(
        resolver,
        registrar,
        Arc::new(awaken_ext_builtin_tools::WebToolConfigurationCompiler),
        sample_plugins(),
        |_| true,
    );
    (
        ConfigPlane::new(
            Arc::new(service),
            store.clone(),
            Arc::new(StaticToolCatalog(sample_tools())),
        ),
        store,
    )
}

async fn plane_with_plugins() -> (ConfigPlane, Arc<SqliteConfigStore>) {
    plane_with(Arc::new(FakeResolver), test_registrar()).await
}

/// Test double delegating reads to `SqliteConfigStore` while simulating a concurrent
/// writer winning the compare-and-set race inside `put_config_if_revision_scoped`.
struct ConcurrentConflictRegistry {
    inner: Arc<SqliteConfigStore>,
    conflict_revision: u64,
}

#[async_trait::async_trait]
impl ScopedConfigRegistry for ConcurrentConflictRegistry {
    async fn list_config_scopes(&self) -> Result<Vec<ScopeId>, ConfigStoreError> {
        self.inner.list_config_scopes().await
    }
    async fn put_config_scoped(
        &self,
        scope: &ScopeId,
        config: &AgentConfig,
    ) -> Result<(), ConfigStoreError> {
        self.inner.put_config_scoped(scope, config).await
    }
    async fn put_config_if_revision_scoped(
        &self,
        _scope: &ScopeId,
        _config: &AgentConfig,
        _expected_revision: u64,
    ) -> Result<ConfigWrite, ConfigStoreError> {
        Ok(ConfigWrite::Conflict {
            current_revision: Some(self.conflict_revision),
        })
    }
    async fn get_config_scoped(
        &self,
        scope: &ScopeId,
        id: &str,
    ) -> Result<Option<AgentConfig>, ConfigStoreError> {
        self.inner.get_config_scoped(scope, id).await
    }
    async fn get_config_revision_scoped(
        &self,
        scope: &ScopeId,
        id: &str,
    ) -> Result<Option<AgentConfigRevision>, ConfigStoreError> {
        self.inner.get_config_revision_scoped(scope, id).await
    }
    async fn list_configs_scoped(
        &self,
        scope: &ScopeId,
    ) -> Result<Vec<AgentConfig>, ConfigStoreError> {
        self.inner.list_configs_scoped(scope).await
    }
    async fn put_publication_if_source_current_scoped(
        &self,
        scope: &ScopeId,
        publication: &StoredPublication,
    ) -> Result<PublicationWrite, ConfigStoreError> {
        self.inner
            .put_publication_if_source_current_scoped(scope, publication)
            .await
    }
    async fn get_publication_scoped(
        &self,
        scope: &ScopeId,
        fp: &str,
    ) -> Result<Option<StoredPublication>, ConfigStoreError> {
        self.inner.get_publication_scoped(scope, fp).await
    }
    async fn list_published_scoped(
        &self,
        scope: &ScopeId,
    ) -> Result<Vec<StoredPublication>, ConfigStoreError> {
        self.inner.list_published_scoped(scope).await
    }
    async fn list_published_for_agent_scoped(
        &self,
        scope: &ScopeId,
        agent_id: &str,
    ) -> Result<Vec<StoredPublication>, ConfigStoreError> {
        self.inner
            .list_published_for_agent_scoped(scope, agent_id)
            .await
    }
}

/// R1–R3: GET & PATCH preserve all Anthropic core fields byte-identically, publish atomically,
/// merge `plugin_config` / `recovery_policies` by key, and clear nullable fields cleanly.
#[tokio::test]
async fn get_and_patch_extensions_preserve_core_fields_and_publish_atomically() {
    let (plane, _store) = plane_with_plugins().await;
    let scope = ScopeId::from("ws_ext");

    let mut base = agent_config("agent_ext_1");
    base.name = Some("Governed Analyst".into());
    base.description = Some("Strict read-only analyst".into());
    base.instructions = "Follow metric catalog strictly.".into();
    base.metadata = BTreeMap::from([("owner".into(), "data-team".into())]);
    base.skills = vec![AgentSkillBinding {
        kind: AgentSkillKind::Custom,
        skill_id: "skill_metrics".into(),
        version: "latest".into(),
    }];
    base.mcp_servers = vec![AgentMcpServerBinding {
        name: "bi-mcp".into(),
        transport: AgentMcpTransportBinding::http("https://bi.internal/mcp"),
        prompts_as_skills: false,
        credential: None,
    }];
    base.tool_ids = vec!["read".into(), "bash".into()];
    base.toolsets = vec![
        ToolsetPolicy {
            source: ToolsetSource::Agent,
            default: ToolExecutionPolicy {
                enabled: true,
                permission: ToolPermissionRequirement::AlwaysAsk,
            },
            overrides: Vec::new(),
        },
        ToolsetPolicy {
            source: ToolsetSource::Mcp {
                server_name: "bi-mcp".into(),
            },
            default: ToolExecutionPolicy {
                enabled: true,
                permission: ToolPermissionRequirement::AlwaysAsk,
            },
            overrides: Vec::new(),
        },
    ];
    base.plugin_ids = vec!["compact".into()];
    base.plugin_config = BTreeMap::from([("compact".into(), json!({ "keep": 12 }))]);

    let initial_core_snapshot = (
        base.name.clone(),
        base.description.clone(),
        base.instructions.clone(),
        base.model_binding.clone(),
        base.metadata.clone(),
        base.skills.clone(),
        base.mcp_servers.clone(),
        base.toolsets.clone(),
    );

    plane.put(&scope, &base).await.expect("seed agent");
    plane
        .publish(&scope, "agent_ext_1")
        .await
        .expect("publish v1");

    let app = stamped(config_router(plane.clone()), "ws_ext");

    // R1: GET initial extensions
    let get_res = get_ext(&app, "agent_ext_1").await;
    assert_eq!(get_res.status(), StatusCode::OK);
    assert_no_store(&get_res);
    let initial_view: AgentExtensionsView =
        serde_json::from_value(body_json(get_res).await).unwrap();
    assert_eq!(initial_view.agent_id, "agent_ext_1");
    assert_eq!(initial_view.object, "awaken.agent_extensions");
    assert_eq!(initial_view.version, 1);
    assert!(initial_view.published);
    assert!(initial_view.publication_id.is_some());
    assert!(initial_view.fingerprint.is_some());
    assert_eq!(initial_view.plugins, vec!["compact"]);
    assert_eq!(
        initial_view.plugin_config.get("compact"),
        Some(&json!({ "keep": 12 }))
    );

    // R2: PATCH extensions (attach state_machine + failover + max_steps + recovery + compaction + overrides)
    let fallback = ModelBinding::parse("openai", "gpt-4o-mini", "genai").unwrap();
    let retry_policy = ToolRecoveryPolicy::try_new(ToolRecoveryMode::Idempotent, 4).unwrap();
    let durable_policy = ToolRecoveryPolicy::durable_request();
    let compaction = CompactionStrategy {
        window: Some(80_000),
        keep_recent: Some(8),
    };
    let patch_res = patch_ext(
        &app,
        "agent_ext_1",
        json!({
            "version": 1,
            "plugins": ["compact", "state_machine"],
            "plugin_config": {
                "state_machine": {
                    "machines": [{
                        "name": "chatbi_governed_analyst",
                        "initial": "INIT",
                        "states": {
                            "INIT": {
                                "allowed_tools": ["lookup_metric_schema"],
                                "transitions": [{ "on_tool": "lookup_metric_schema", "to": "SCHEMA_VERIFIED" }]
                            },
                            "SCHEMA_VERIFIED": {
                                "allowed_tools": ["run_readonly_sql"],
                                "transitions": []
                            }
                        }
                    }]
                }
            },
            "model_candidates": [fallback],
            "max_steps": 24,
            "context_policy": ContextPolicy::KeepAll,
            "delegation_limits": DelegationLimits::default(),
            "recovery_policies": {
                "read": retry_policy,
                "bash": durable_policy
            },
            "compaction": compaction,
            "tool_exposure": ToolExposurePolicy::default(),
            "tool_discovery": ToolDiscoverySettings::default(),
            "tool_patterns": ["mcp:bi:*"],
            "tool_overrides": [ToolOverride {
                target: "read".into(),
                alias: Some("read_catalog".into()),
                description: None,
                exposure: None,
            }]
        }),
    )
    .await;
    assert_no_store(&patch_res);
    let patch_status = patch_res.status();
    let patch_body = body_json(patch_res).await;
    assert_eq!(patch_status, StatusCode::OK, "PATCH failed: {patch_body}");
    let patched: AgentExtensionsView = serde_json::from_value(patch_body).unwrap();
    assert_eq!(patched.version, 2);
    assert!(patched.published);
    assert!(patched.publication_id.is_some());
    assert!(patched.fingerprint.is_some());
    assert_eq!(patched.plugins, vec!["compact", "state_machine"]);
    assert_eq!(
        patched.plugin_config.get("compact"),
        Some(&json!({ "keep": 12 }))
    );
    assert!(patched.plugin_config.contains_key("state_machine"));
    assert_eq!(patched.max_steps, Some(24));
    assert_eq!(patched.model_candidates.len(), 1);
    assert_eq!(patched.recovery_policies.len(), 2);
    assert_eq!(patched.compaction, Some(compaction));
    assert_eq!(patched.tool_patterns, vec!["mcp:bi:*"]);
    assert_eq!(patched.tool_overrides.len(), 1);

    // Core Managed Agent fields MUST remain 100% untouched in ConfigPlane.
    let stored = plane
        .get_versioned(&scope, "agent_ext_1")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.revision, 2);
    assert_eq!(
        (
            stored.config.name,
            stored.config.description,
            stored.config.instructions,
            stored.config.model_binding,
            stored.config.metadata,
            stored.config.skills,
            stored.config.mcp_servers,
            stored.config.toolsets,
        ),
        initial_core_snapshot
    );

    // R3: Null-deletion on plugin_config, recovery_policies, max_steps, compaction;
    // omitted fields remain intact.
    let clear_res = patch_ext(
        &app,
        "agent_ext_1",
        json!({
            "version": 2,
            "plugin_config": { "compact": null },
            "recovery_policies": { "bash": null },
            "max_steps": null,
            "compaction": null
        }),
    )
    .await;
    assert_eq!(clear_res.status(), StatusCode::OK);
    let cleared: AgentExtensionsView = serde_json::from_value(body_json(clear_res).await).unwrap();
    assert_eq!(cleared.version, 3);
    assert!(cleared.published);
    assert!(!cleared.plugin_config.contains_key("compact"));
    assert!(cleared.plugin_config.contains_key("state_machine"));
    assert!(!cleared.recovery_policies.contains_key("bash"));
    assert!(cleared.recovery_policies.contains_key("read"));
    assert_eq!(cleared.max_steps, None);
    assert_eq!(cleared.compaction, None);
    assert_eq!(cleared.tool_patterns, vec!["mcp:bi:*"]);
    assert_eq!(cleared.model_candidates.len(), 1);
}

/// R4: Reject Anthropic core fields (422), retired permission plugin including padded variants,
/// non-canonical whitespace keys, duplicate plugin ids, max_steps=0, and version=0 — all with
/// zero revision mutation.
#[tokio::test]
async fn patch_extensions_rejects_core_fields_retired_permission_whitespace_and_duplicates() {
    let (plane, _store) = plane_with_plugins().await;
    let scope = ScopeId::from("ws_guard");
    plane
        .put(&scope, &agent_config("agent_guard"))
        .await
        .unwrap();
    plane.publish(&scope, "agent_guard").await.unwrap();
    let app = stamped(config_router(plane.clone()), "ws_guard");

    for forbidden in [
        json!({ "name": "hijacked" }),
        json!({ "system": "hijacked" }),
        json!({ "model": "gpt-4o" }),
        json!({ "tools": [] }),
        json!({ "skills": [] }),
        json!({ "mcp_servers": [] }),
        json!({ "metadata": { "k": "v" } }),
        json!({ "archived_at": "2026-01-01T00:00:00Z" }),
        json!({ "disabled_at": "2026-01-01T00:00:00Z" }),
    ] {
        let res = patch_ext(&app, "agent_guard", forbidden.clone()).await;
        assert_eq!(
            res.status(),
            StatusCode::UNPROCESSABLE_ENTITY,
            "core/lifecycle field payload must be refused: {forbidden}"
        );
    }

    for (invalid, expected_code) in [
        (
            json!({ "plugins": ["permission"] }),
            "permission_plugin_retired",
        ),
        (
            json!({ "plugins": [" permission "] }),
            "permission_plugin_retired",
        ),
        (
            json!({ "plugin_config": { "permission": { "mode": "allow" } } }),
            "permission_plugin_retired",
        ),
        (
            json!({ "plugin_config": { " permission ": { "mode": "allow" } } }),
            "permission_plugin_retired",
        ),
        (json!({ "plugins": ["  "] }), "invalid_agent_extension"),
        (
            json!({ "plugins": [" state_machine"] }),
            "invalid_agent_extension",
        ),
        (
            json!({ "plugins": ["state_machine", "state_machine"] }),
            "invalid_agent_extension",
        ),
        (
            json!({ "plugin_config": { "": {} } }),
            "invalid_agent_extension",
        ),
        (
            json!({ "plugin_config": { " compact ": {} } }),
            "invalid_agent_extension",
        ),
        (
            json!({ "recovery_policies": { "  ": { "mode": "idempotent", "max_attempts": 2 } } }),
            "invalid_agent_extension",
        ),
        (
            json!({ "recovery_policies": { "read ": { "mode": "idempotent", "max_attempts": 2 } } }),
            "invalid_agent_extension",
        ),
        (json!({ "max_steps": 0 }), "invalid_agent_extension"),
        (json!({ "version": 0 }), "invalid_agent_extension"),
    ] {
        let res = patch_ext(&app, "agent_guard", invalid.clone()).await;
        assert_no_store(&res);
        assert_eq!(
            res.status(),
            StatusCode::BAD_REQUEST,
            "invalid payload must fail with 400: {invalid}"
        );
        assert_eq!(
            body_json(res).await["code"],
            expected_code,
            "unexpected error code for {invalid}"
        );
    }

    let after = plane
        .get_versioned(&scope, "agent_guard")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(after.revision, 1);
}

/// R5: Pre-write validation prevents corrupt drafts when `publish: true` fails on plugin
/// schema validation or model resolution; publication registration failure maps to 503.
#[tokio::test]
async fn patch_extensions_pre_validates_before_write_and_surfaces_publish_failures() {
    // 5a: Invalid state_machine schema fails pre-validation with ZERO draft write.
    let (plane, _store) = plane_with_plugins().await;
    let scope = ScopeId::from("ws_preval");
    plane
        .put(&scope, &agent_config("agent_preval"))
        .await
        .unwrap();
    plane.publish(&scope, "agent_preval").await.unwrap();
    let app = stamped(config_router(plane.clone()), "ws_preval");

    let res = patch_ext(
        &app,
        "agent_preval",
        json!({
            "plugins": ["state_machine"],
            "plugin_config": { "state_machine": { "machines": [] } }
        }),
    )
    .await;
    assert_no_store(&res);
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);
    let body = body_json(res).await;
    assert_eq!(body["code"], "agent_extension_validation_failed");
    assert!(body["issues"].as_array().is_some_and(|arr| !arr.is_empty()));

    let current = plane
        .get_versioned(&scope, "agent_preval")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(current.revision, 1);
    assert!(current.config.plugin_ids.is_empty());

    // 5b: Unresolvable model fails pre-validation before write (revision stays 1).
    let (err_plane, _err_store) = plane_with(Arc::new(ErrResolver), test_registrar()).await;
    err_plane
        .put(&scope, &agent_config("agent_unres"))
        .await
        .unwrap();
    let err_app = stamped(config_router(err_plane.clone()), "ws_preval");
    let unres_res = patch_ext(&err_app, "agent_unres", json!({ "max_steps": 15 })).await;
    assert_no_store(&unres_res);
    assert_eq!(unres_res.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        body_json(unres_res).await["code"],
        "agent_extension_validation_failed"
    );
    assert_eq!(
        err_plane
            .get_versioned(&scope, "agent_unres")
            .await
            .unwrap()
            .unwrap()
            .revision,
        1
    );

    // 5c: Registrar outage during publish returns 503 agent_registration_unavailable + no-store.
    let (reg_plane, _reg_store) =
        plane_with(Arc::new(FakeResolver), Arc::new(UnavailableRegistrar)).await;
    reg_plane
        .put(&scope, &agent_config("agent_reg_down"))
        .await
        .unwrap();
    let reg_app = stamped(config_router(reg_plane), "ws_preval");
    let reg_res = patch_ext(&reg_app, "agent_reg_down", json!({ "max_steps": 16 })).await;
    assert_no_store(&reg_res);
    assert_eq!(reg_res.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        body_json(reg_res).await["code"],
        "agent_registration_unavailable"
    );
}

/// R6: Version conflict (both pre-check AND true CAS race), lifecycle guards, workspace/reserved
/// scope isolation, unpublished draft GET + empty PATCH `{}` promotion, draft mode, and 503 store.
#[tokio::test]
async fn patch_extensions_enforces_cas_lifecycle_scope_draft_promotion_and_store_errors() {
    let (plane, store) = plane_with_plugins().await;
    let scope_a = ScopeId::from("ws_a");

    plane
        .put(&scope_a, &agent_config("agent_live"))
        .await
        .unwrap();
    plane.publish(&scope_a, "agent_live").await.unwrap();

    // Unpublished draft-only Agent (never published yet).
    plane
        .put(&scope_a, &agent_config("agent_draft"))
        .await
        .unwrap();

    let mut archived = agent_config("agent_arch");
    archived.archived_at = Some("2026-01-01T00:00:00Z".into());
    store.put_config_scoped(&scope_a, &archived).await.unwrap();

    let mut disabled = agent_config("agent_dis");
    disabled.disabled_at = Some("2026-01-01T00:00:00Z".into());
    store.put_config_scoped(&scope_a, &disabled).await.unwrap();

    let base_router = config_router(plane.clone());
    let app_a = stamped(base_router.clone(), "ws_a");
    let app_b = stamped(base_router.clone(), "ws_b");
    let app_reserved = stamped(base_router, RESERVED_ADMIN_SCOPE);

    // Unpublished draft GET returns published=false, publication_id=None; empty PATCH `{}` promotes it.
    let draft_get = get_ext(&app_a, "agent_draft").await;
    assert_eq!(draft_get.status(), StatusCode::OK);
    let draft_initial: AgentExtensionsView =
        serde_json::from_value(body_json(draft_get).await).unwrap();
    assert_eq!(draft_initial.version, 1);
    assert!(!draft_initial.published);
    assert!(draft_initial.publication_id.is_none());

    let promoted_res = patch_ext(&app_a, "agent_draft", json!({})).await;
    assert_eq!(promoted_res.status(), StatusCode::OK);
    let promoted: AgentExtensionsView =
        serde_json::from_value(body_json(promoted_res).await).unwrap();
    assert_eq!(promoted.version, 2);
    assert!(promoted.published);
    assert!(promoted.publication_id.is_some());
    assert!(promoted.fingerprint.is_some());

    // Stale version pre-check -> 409 Conflict with current_version
    let stale = patch_ext(
        &app_a,
        "agent_live",
        json!({ "version": 99, "max_steps": 10 }),
    )
    .await;
    assert_no_store(&stale);
    assert_eq!(stale.status(), StatusCode::CONFLICT);
    let stale_body = body_json(stale).await;
    assert_eq!(stale_body["code"], "agent_version_conflict");
    assert_eq!(stale_body["current_version"], 1);

    // True concurrent CAS race inside put_if_revision -> 409 Conflict with winning revision
    let racing_service = ConfigService::new(
        Arc::new(FakeResolver),
        test_registrar(),
        Arc::new(awaken_ext_builtin_tools::WebToolConfigurationCompiler),
        sample_plugins(),
        |_| true,
    );
    let racing_plane = ConfigPlane::new(
        Arc::new(racing_service),
        Arc::new(ConcurrentConflictRegistry {
            inner: store,
            conflict_revision: 7,
        }),
        Arc::new(StaticToolCatalog(sample_tools())),
    );
    let racing_app = stamped(config_router(racing_plane), "ws_a");
    let race_res = patch_ext(
        &racing_app,
        "agent_live",
        json!({ "version": 1, "max_steps": 14 }),
    )
    .await;
    assert_no_store(&race_res);
    assert_eq!(race_res.status(), StatusCode::CONFLICT);
    let race_body = body_json(race_res).await;
    assert_eq!(race_body["code"], "agent_version_conflict");
    assert_eq!(race_body["current_version"], 7);

    // Archived & Disabled Agents -> 409 Conflict
    for blocked_id in ["agent_arch", "agent_dis"] {
        let res = patch_ext(&app_a, blocked_id, json!({ "max_steps": 12 })).await;
        assert_no_store(&res);
        assert_eq!(res.status(), StatusCode::CONFLICT, "{blocked_id}");
        assert_eq!(body_json(res).await["code"], "agent_not_mutable");
    }

    // Foreign workspace & RESERVED_ADMIN_SCOPE -> 404 on GET & PATCH
    for isolated in [&app_b, &app_reserved] {
        assert_eq!(
            get_ext(isolated, "agent_live").await.status(),
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            patch_ext(isolated, "agent_live", json!({ "max_steps": 12 }))
                .await
                .status(),
            StatusCode::NOT_FOUND
        );
    }

    // Draft-only mode (`publish: false`): writes revision 2 without advancing live publication (still v1)
    let draft_res = patch_ext(
        &app_a,
        "agent_live",
        json!({ "publish": false, "max_steps": 33 }),
    )
    .await;
    assert_eq!(draft_res.status(), StatusCode::OK);
    let draft_view: AgentExtensionsView =
        serde_json::from_value(body_json(draft_res).await).unwrap();
    assert_eq!(draft_view.version, 2);
    assert!(!draft_view.published);
    assert!(draft_view.publication_id.is_none());
    assert_eq!(draft_view.max_steps, Some(33));
    assert_eq!(
        plane
            .latest_publication(&scope_a, "agent_live")
            .await
            .unwrap()
            .unwrap()
            .source_revision,
        1
    );

    // Failing store -> 503 Service Unavailable on GET & PATCH
    let failing_app = stamped(config_router(failing_scoped_plane()), "ws_a");
    assert_eq!(
        get_ext(&failing_app, "agent_live").await.status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(
        patch_ext(&failing_app, "agent_live", json!({ "max_steps": 10 }))
            .await
            .status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
}

/// R7: Cross-protocol composition contract:
/// 1) Create Agent via official Anthropic wire `POST /v1/agents` -> v1
/// 2) Attach Awaken-native extensions via `PATCH /v1/awaken/agents/{id}/extensions` -> v2
/// 3) Update core fields via official Anthropic wire `POST /v1/agents/{id}` (version=2) -> v3
/// 4) Confirm BOTH Anthropic core updates landed AND every Awaken extension survived untouched!
#[tokio::test]
async fn managed_agent_sdk_updates_preserve_awaken_extensions_round_trip() {
    let (plane, _store) = plane_with_plugins().await;
    let repo = Arc::new(ConfigPlaneManagedAgentRepository::request_scoped(
        plane.clone(),
        awaken_time::system_clock(),
    ));
    let combined = config_router(plane.clone()).merge(agent_registry_routers(repo, None, None));
    let app = stamped(combined, "ws_compose");

    let created_res = app
        .clone()
        .oneshot(
            Request::post("/v1/agents")
                .header(header::CONTENT_TYPE, "application/json")
                .header("anthropic-beta", "managed-agents-2026-04-01")
                .body(Body::from(
                    json!({
                        "name": "ChatBI Analyst",
                        "model": "gpt-4o-mini",
                        "system": "Initial prompt v1",
                        "tools": [{
                            "type": "agent_toolset_20260401",
                            "default_config": { "enabled": true, "permission_policy": { "type": "always_allow" } }
                        }],
                        "metadata": { "tier": "prod" }
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    let created_status = created_res.status();
    let created = body_json(created_res).await;
    assert_eq!(
        created_status,
        StatusCode::OK,
        "POST /v1/agents failed: {created}"
    );
    let agent_id = created["id"].as_str().expect("agent id").to_owned();
    assert_eq!(created["version"], 1);

    let fallback = ModelBinding::parse("openai", "gpt-4o-mini", "genai").unwrap();
    let retry_policy = ToolRecoveryPolicy::try_new(ToolRecoveryMode::Idempotent, 4).unwrap();
    let ext_res = patch_ext(
        &app,
        &agent_id,
        json!({
            "version": 1,
            "plugins": ["state_machine"],
            "plugin_config": {
                "state_machine": {
                    "machines": [{ "name": "chatbi", "initial": "INIT", "states": {} }]
                }
            },
            "model_candidates": [fallback],
            "max_steps": 18,
            "recovery_policies": { "read": retry_policy }
        }),
    )
    .await;
    let ext_status = ext_res.status();
    let ext_body = body_json(ext_res).await;
    assert_eq!(ext_status, StatusCode::OK, "PATCH failed: {ext_body}");
    let ext_view: AgentExtensionsView = serde_json::from_value(ext_body).unwrap();
    assert_eq!(ext_view.version, 2);
    assert!(ext_view.published);

    let updated_res = app
        .clone()
        .oneshot(
            Request::post(format!("/v1/agents/{agent_id}"))
                .header(header::CONTENT_TYPE, "application/json")
                .header("anthropic-beta", "managed-agents-2026-04-01")
                .body(Body::from(
                    json!({
                        "version": 2,
                        "system": "Refined prompt v3",
                        "metadata": { "tier": "prod", "revised": "yes" }
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(updated_res.status(), StatusCode::OK);
    let updated = body_json(updated_res).await;
    assert_eq!(updated["version"], 3);
    assert_eq!(updated["system"], "Refined prompt v3");
    assert_eq!(updated["metadata"]["revised"], "yes");

    let verify_res = get_ext(&app, &agent_id).await;
    assert_eq!(verify_res.status(), StatusCode::OK);
    let after: AgentExtensionsView = serde_json::from_value(body_json(verify_res).await).unwrap();
    assert_eq!(after.version, 3);
    assert!(after.published);
    assert_eq!(after.plugins, vec!["state_machine"]);
    assert_eq!(
        after.plugin_config["state_machine"]["machines"][0]["name"],
        "chatbi"
    );
    assert_eq!(after.model_candidates.len(), 1);
    assert_eq!(after.max_steps, Some(18));
    assert_eq!(after.recovery_policies.len(), 1);
}

/// R8: Cross-restart SQLite durability — published Awaken extensions survive store reopen
/// and a brand-new `ConfigPlane` instance with exact version, publication_id, and payload.
#[tokio::test]
async fn published_extensions_survive_sqlite_restart() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db_path = dir.path().join("config-restart.sqlite");
    let db_str = db_path.to_str().expect("utf8 path");
    let scope = ScopeId::from("ws_restart");

    let expected_pub_id: String;
    let expected_fp: String;
    {
        let store = Arc::new(SqliteConfigStore::open(db_str).await.unwrap());
        let service = ConfigService::new(
            Arc::new(FakeResolver),
            test_registrar(),
            Arc::new(awaken_ext_builtin_tools::WebToolConfigurationCompiler),
            sample_plugins(),
            |_| true,
        );
        let plane = ConfigPlane::new(
            Arc::new(service),
            store,
            Arc::new(StaticToolCatalog(sample_tools())),
        );
        plane
            .put(&scope, &agent_config("agent_persist"))
            .await
            .unwrap();
        plane.publish(&scope, "agent_persist").await.unwrap();

        let app = stamped(config_router(plane), "ws_restart");
        let res = patch_ext(
            &app,
            "agent_persist",
            json!({
                "version": 1,
                "plugins": ["state_machine"],
                "plugin_config": {
                    "state_machine": { "machines": [{ "name": "durable_sm", "initial": "S0", "states": {} }] }
                },
                "max_steps": 42
            }),
        )
        .await;
        assert_eq!(res.status(), StatusCode::OK);
        let view: AgentExtensionsView = serde_json::from_value(body_json(res).await).unwrap();
        assert_eq!(view.version, 2);
        assert!(view.published);
        expected_pub_id = view.publication_id.expect("publication_id");
        expected_fp = view.fingerprint.expect("fingerprint");
    }

    // Reopen fresh SQLite connection and ConfigPlane instance.
    let reopened_store = Arc::new(SqliteConfigStore::open(db_str).await.unwrap());
    let reopened_service = ConfigService::new(
        Arc::new(FakeResolver),
        test_registrar(),
        Arc::new(awaken_ext_builtin_tools::WebToolConfigurationCompiler),
        sample_plugins(),
        |_| true,
    );
    let reopened_plane = ConfigPlane::new(
        Arc::new(reopened_service),
        reopened_store,
        Arc::new(StaticToolCatalog(sample_tools())),
    );
    let reopened_app = stamped(config_router(reopened_plane), "ws_restart");

    let get_res = get_ext(&reopened_app, "agent_persist").await;
    assert_eq!(get_res.status(), StatusCode::OK);
    let restored: AgentExtensionsView = serde_json::from_value(body_json(get_res).await).unwrap();
    assert_eq!(restored.version, 2);
    assert!(restored.published);
    assert_eq!(
        restored.publication_id.as_deref(),
        Some(expected_pub_id.as_str())
    );
    assert_eq!(restored.fingerprint.as_deref(), Some(expected_fp.as_str()));
    assert_eq!(restored.plugins, vec!["state_machine"]);
    assert_eq!(
        restored.plugin_config["state_machine"]["machines"][0]["name"],
        "durable_sm"
    );
    assert_eq!(restored.max_steps, Some(42));
}

async fn get_ext_at(app: &Router, id: &str, version: u64) -> Response {
    app.clone()
        .oneshot(
            Request::get(format!(
                "/v1/awaken/agents/{id}/extensions?version={version}"
            ))
            .body(Body::empty())
            .unwrap(),
        )
        .await
        .unwrap()
}

async fn get_spec(app: &Router, id: &str, version: Option<u64>) -> Response {
    let uri = match version {
        Some(v) => format!("/v1/awaken/agents/{id}/spec?version={v}"),
        None => format!("/v1/awaken/agents/{id}/spec"),
    };
    app.clone()
        .oneshot(Request::get(uri).body(Body::empty()).unwrap())
        .await
        .unwrap()
}

async fn put_spec(app: &Router, id: &str, payload: Value) -> Response {
    app.clone()
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri(format!("/v1/awaken/agents/{id}/spec"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(payload.to_string()))
                .unwrap(),
        )
        .await
        .unwrap()
}

/// R9: Historical `?version=N` read, stateless `dry_run: true`, and enriched `409` conflict
/// metadata on `/v1/awaken/agents/{id}/extensions`.
#[tokio::test]
async fn extensions_support_historical_version_dry_run_and_conflict_metadata() {
    let (plane, _store) = plane_with(Arc::new(FakeResolver), test_registrar()).await;
    let scope = ScopeId::from("ws_push_ext");
    let mut initial = agent_config("agent_hist");
    initial
        .metadata
        .insert("git.commit".into(), "aaa1111".into());
    plane.put(&scope, &initial).await.unwrap();
    plane.publish(&scope, "agent_hist").await.unwrap();

    let app = stamped(config_router(plane), "ws_push_ext");

    // Dry-run validates and reports changed_fields + next_version without mutating v1.
    let dry_res = patch_ext(
        &app,
        "agent_hist",
        json!({
            "version": 1,
            "dry_run": true,
            "max_steps": 15
        }),
    )
    .await;
    assert_eq!(dry_res.status(), StatusCode::OK);
    assert_no_store(&dry_res);
    let dry_body = body_json(dry_res).await;
    assert_eq!(dry_body["dry_run"], true);
    assert_eq!(dry_body["changed"], true);
    assert_eq!(dry_body["changed_fields"], json!(["max_steps"]));
    assert_eq!(dry_body["version"], 1);
    assert_eq!(dry_body["next_version"], 2);

    // Current stored state must still be v1 with default max_steps.
    let still_v1 = body_json(get_ext(&app, "agent_hist").await).await;
    assert_eq!(still_v1["version"], 1);
    assert_ne!(still_v1["max_steps"], 15);

    // Apply real patch -> v2.
    let patch_res = patch_ext(
        &app,
        "agent_hist",
        json!({
            "version": 1,
            "max_steps": 15
        }),
    )
    .await;
    assert_eq!(patch_res.status(), StatusCode::OK);
    assert_eq!(body_json(patch_res).await["version"], 2);

    // Historical read at ?version=1 returns original v1 snapshot; ?version=2 returns v2.
    let v1_res = get_ext_at(&app, "agent_hist", 1).await;
    assert_eq!(v1_res.status(), StatusCode::OK);
    let v1_body = body_json(v1_res).await;
    assert_eq!(v1_body["version"], 1);
    assert_eq!(v1_body["published"], true);
    assert_ne!(v1_body["max_steps"], 15);

    let v2_res = get_ext_at(&app, "agent_hist", 2).await;
    assert_eq!(v2_res.status(), StatusCode::OK);
    assert_eq!(body_json(v2_res).await["max_steps"], 15);

    // ?version=0 -> 400; unknown ?version=99 -> 404.
    assert_eq!(
        get_ext_at(&app, "agent_hist", 0).await.status(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        get_ext_at(&app, "agent_hist", 99).await.status(),
        StatusCode::NOT_FOUND
    );

    // Stale version fence -> 409 carrying current_version, current_updated_at, current_metadata.
    let conflict = patch_ext(&app, "agent_hist", json!({ "version": 1, "max_steps": 20 })).await;
    assert_eq!(conflict.status(), StatusCode::CONFLICT);
    let conflict_body = body_json(conflict).await;
    assert_eq!(conflict_body["code"], "agent_version_conflict");
    assert_eq!(conflict_body["current_version"], 2);
    assert!(conflict_body["current_updated_at"].is_string());
    assert_eq!(conflict_body["current_metadata"]["git.commit"], "aaa1111");
}

/// R10: Atomic declarative `GET` / `PUT /v1/awaken/agents/{id}/spec` push lifecycle:
/// deterministic slug creation -> idempotent no-op -> dry-run diff -> single-version Core+Overlay
/// update -> historical `?version=1` read -> strict section/ID/conflict rejection.
#[tokio::test]
async fn atomic_agent_spec_supports_upsert_noop_dry_run_single_version_and_history() {
    let (plane, _store) = plane_with(Arc::new(FakeResolver), test_registrar()).await;
    let app = stamped(config_router(plane), "ws_spec");

    // 1. Create new Agent by deterministic slug with Core + Overlay in ONE atomic version (v1).
    let initial_payload = json!({
        "core": {
            "name": "PR Reviewer",
            "description": "Reviews pull requests",
            "model": "gpt-4o",
            "system": "Review diffs carefully.",
            "metadata": { "git.commit": "111aaaa" }
        },
        "extensions": {
            "plugins": ["state_machine"],
            "plugin_config": {
                "state_machine": { "machines": [{ "name": "review", "initial": "S0", "states": {} }] }
            },
            "max_steps": 12
        }
    });
    let created = put_spec(&app, "pr-reviewer", initial_payload.clone()).await;
    assert_eq!(created.status(), StatusCode::CREATED);
    assert_no_store(&created);
    let created_body = body_json(created).await;
    assert_eq!(created_body["object"], "awaken.agent_spec");
    assert_eq!(created_body["agent_id"], "pr-reviewer");
    assert_eq!(created_body["version"], 1);
    assert_eq!(created_body["published"], true);
    assert_eq!(created_body["changed"], true);
    assert!(created_body["publication_id"].is_string());
    assert_eq!(created_body["core"]["name"], "PR Reviewer");
    assert_eq!(created_body["extensions"]["max_steps"], 12);

    // 2. Re-pushing identical spec is an idempotent no-op (version stays 1, changed: false).
    let noop = put_spec(&app, "pr-reviewer", initial_payload).await;
    assert_eq!(noop.status(), StatusCode::OK);
    let noop_body = body_json(noop).await;
    assert_eq!(noop_body["version"], 1);
    assert_eq!(noop_body["changed"], false);
    assert_eq!(noop_body["changed_fields"], json!([]));

    // 3. Dry-run Core + Overlay change validates and reports exact changed_fields without mutating.
    let updated_payload = json!({
        "expected_version": 1,
        "dry_run": true,
        "core": {
            "name": "PR Reviewer",
            "description": "Reviews pull requests",
            "model": "gpt-4o",
            "system": "Review diffs with strict security checks.",
            "metadata": { "git.commit": "222bbbb" }
        },
        "extensions": {
            "plugins": ["state_machine"],
            "plugin_config": {
                "state_machine": { "machines": [{ "name": "review", "initial": "S0", "states": {} }] }
            },
            "max_steps": 24
        }
    });
    let dry = put_spec(&app, "pr-reviewer", updated_payload).await;
    assert_eq!(dry.status(), StatusCode::OK);
    let dry_body = body_json(dry).await;
    assert_eq!(dry_body["dry_run"], true);
    assert_eq!(dry_body["valid"], true);
    assert_eq!(dry_body["changed"], true);
    assert_eq!(dry_body["version"], 1);
    assert_eq!(dry_body["next_version"], 2);
    let changed_fields = dry_body["changed_fields"].as_array().unwrap();
    assert!(changed_fields.contains(&json!("core.system")));
    assert!(changed_fields.contains(&json!("core.metadata")));
    assert!(changed_fields.contains(&json!("extensions.max_steps")));

    // 4. Real atomic update produces single immutable version v2 (NO double-bump!).
    let applied = put_spec(
        &app,
        "pr-reviewer",
        json!({
            "expected_version": 1,
            "core": {
                "name": "PR Reviewer",
                "description": "Reviews pull requests",
                "model": "gpt-4o",
                "system": "Review diffs with strict security checks.",
                "metadata": { "git.commit": "222bbbb" }
            },
            "extensions": {
                "plugins": ["state_machine"],
                "plugin_config": {
                    "state_machine": { "machines": [{ "name": "review", "initial": "S0", "states": {} }] }
                },
                "max_steps": 24
            }
        }),
    )
    .await;
    assert_eq!(applied.status(), StatusCode::OK);
    let applied_body = body_json(applied).await;
    assert_eq!(applied_body["version"], 2);
    assert_eq!(applied_body["published"], true);
    assert_eq!(applied_body["changed"], true);

    // 5. GET /spec?version=1 retrieves historical v1; GET /spec retrieves latest v2.
    let hist_v1 = body_json(get_spec(&app, "pr-reviewer", Some(1)).await).await;
    assert_eq!(hist_v1["version"], 1);
    assert_eq!(hist_v1["core"]["system"], "Review diffs carefully.");
    assert_eq!(hist_v1["extensions"]["max_steps"], 12);

    let latest_v2 = body_json(get_spec(&app, "pr-reviewer", None).await).await;
    assert_eq!(latest_v2["version"], 2);
    assert_eq!(
        latest_v2["core"]["system"],
        "Review diffs with strict security checks."
    );
    assert_eq!(latest_v2["extensions"]["max_steps"], 24);

    // 6. Stale expected_version returns enriched 409 conflict.
    let conflict = put_spec(
        &app,
        "pr-reviewer",
        json!({
            "expected_version": 1,
            "core": { "name": "PR Reviewer", "model": "gpt-4o", "system": "stale" }
        }),
    )
    .await;
    assert_eq!(conflict.status(), StatusCode::CONFLICT);
    let conflict_body = body_json(conflict).await;
    assert_eq!(conflict_body["current_version"], 2);
    assert_eq!(conflict_body["current_metadata"]["git.commit"], "222bbbb");

    // 7. Strict boundary validation rejects extension keys inside core, core keys inside extensions, and reserved IDs.
    let bad_core = put_spec(
        &app,
        "pr-reviewer",
        json!({ "core": { "name": "X", "model": "gpt-4o", "max_steps": 5 } }),
    )
    .await;
    assert_eq!(bad_core.status(), StatusCode::BAD_REQUEST);

    let bad_ext = put_spec(
        &app,
        "pr-reviewer",
        json!({ "core": { "name": "X", "model": "gpt-4o" }, "extensions": { "system": "nope" } }),
    )
    .await;
    assert_eq!(bad_ext.status(), StatusCode::BAD_REQUEST);

    let bad_id = put_spec(
        &app,
        "preview-illegal",
        json!({ "core": { "name": "X", "model": "gpt-4o" } }),
    )
    .await;
    assert_eq!(bad_id.status(), StatusCode::BAD_REQUEST);
}

/// R11: `GET /v1/config/agents/{id}` advertises `managed_wire_compatibility` pointing to
/// `/v1/awaken/agents/{id}/spec` when Console-only fields are present, and `PUT` round-trips it cleanly.
#[tokio::test]
async fn config_get_reports_managed_wire_compatibility_and_put_round_trips_it() {
    let (plane, _store) = plane_with(Arc::new(FakeResolver), test_registrar()).await;
    let scope = ScopeId::from("ws_compat");

    let mut cfg = agent_config("auto_stdio_agent");
    cfg.model_binding = awaken_agent_config::ModelSelection::Auto;
    cfg.mcp_servers.push(AgentMcpServerBinding {
        name: "local-tool".into(),
        transport: AgentMcpTransportBinding::SandboxStdio(
            awaken_runtime_contract::agent_bindings::AgentSandboxStdioMcpTransport {
                kind: awaken_runtime_contract::agent_bindings::AgentSandboxStdioMcpTransportKind::SandboxStdio,
                command: "npx".into(),
                args: vec!["server".into()],
                cached_tools: Vec::new(),
                share_tool_catalog: false,
            },
        ),
        prompts_as_skills: false,
        credential: None,
    });
    cfg.toolsets.push(ToolsetPolicy {
        source: ToolsetSource::Mcp {
            server_name: "local-tool".into(),
        },
        default: ToolExecutionPolicy {
            enabled: true,
            permission: ToolPermissionRequirement::AlwaysAsk,
        },
        overrides: Vec::new(),
    });
    plane.put(&scope, &cfg).await.unwrap();

    let app = stamped(config_router(plane), "ws_compat");
    let res = app
        .clone()
        .oneshot(
            Request::get("/v1/config/agents/auto_stdio_agent")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let mut body = body_json(res).await;
    assert_eq!(body["managed_wire_compatibility"]["compatible"], false);
    assert_eq!(
        body["managed_wire_compatibility"]["spec_endpoint"],
        "/v1/awaken/agents/auto_stdio_agent/spec"
    );
    let reasons = body["managed_wire_compatibility"]["reasons"]
        .as_array()
        .unwrap();
    assert!(reasons.contains(&json!("model_selection_requires_spec")));
    assert!(reasons.contains(&json!("sandbox_stdio_mcp_requires_spec")));

    // Round-trip PUT with managed_wire_compatibility still present must succeed (server-owned key).
    body["description"] = json!("Updated description");
    let put_res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri("/v1/config/agents/auto_stdio_agent")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let put_status = put_res.status();
    let put_body = body_json(put_res).await;
    assert_eq!(
        put_status,
        StatusCode::OK,
        "round-trip PUT failed: {put_body}"
    );
}

/// R12 (Gap B): Boundary values for Agent IDs (128 vs 129 chars, reserved prefixes),
/// `expected_version` boundaries (0 on existing, 1 on absent), `RESERVED_ADMIN_SCOPE` refusal,
/// and disabled/archived lifecycle immutability on `/v1/awaken/agents/{id}/spec`.
#[tokio::test]
async fn atomic_agent_spec_boundary_ids_expected_versions_lifecycle_and_scope() {
    let (plane, store) = plane_with(Arc::new(FakeResolver), test_registrar()).await;
    let scope = ScopeId::from("ws_bounds");
    let app = stamped(config_router(plane.clone()), "ws_bounds");

    // 1. Agent ID length boundaries: 128 valid (201), 129 rejected (400), reserved prefixes rejected.
    let id_128 = "a".repeat(128);
    let id_129 = "a".repeat(129);
    let ok_128 = put_spec(
        &app,
        &id_128,
        json!({ "core": { "name": "Max Len", "model": "gpt-4o" } }),
    )
    .await;
    assert_eq!(ok_128.status(), StatusCode::CREATED);

    for bad_id in [&id_129, "new", "__admin_assistant", ".hidden", "bad%20id"] {
        let res = put_spec(
            &app,
            bad_id,
            json!({ "core": { "name": "Bad", "model": "gpt-4o" } }),
        )
        .await;
        assert_eq!(
            res.status(),
            StatusCode::BAD_REQUEST,
            "id `{bad_id}` must be rejected"
        );
    }

    // 2. expected_version boundaries: 1 on absent -> 409 (current_version: null); 0 on existing -> 409 (current_version: 1).
    let absent_conflict = put_spec(
        &app,
        "does-not-exist",
        json!({
            "expected_version": 1,
            "core": { "name": "Ghost", "model": "gpt-4o" }
        }),
    )
    .await;
    assert_eq!(absent_conflict.status(), StatusCode::CONFLICT);
    let absent_body = body_json(absent_conflict).await;
    assert_eq!(absent_body["code"], "agent_version_conflict");
    assert!(absent_body["current_version"].is_null());

    let exists_conflict = put_spec(
        &app,
        &id_128,
        json!({
            "expected_version": 0,
            "core": { "name": "Overwrite", "model": "gpt-4o" }
        }),
    )
    .await;
    assert_eq!(exists_conflict.status(), StatusCode::CONFLICT);
    assert_eq!(body_json(exists_conflict).await["current_version"], 1);

    // 3. Disabled and archived Agents cannot be mutated via /spec (409 agent_not_mutable).
    for (agent_id, archived) in [("disabled-agt", false), ("archived-agt", true)] {
        let mut cfg = agent_config(agent_id);
        if archived {
            cfg.archived_at = Some("2026-01-01T00:00:00Z".into());
        } else {
            cfg.disabled_at = Some("2026-01-01T00:00:00Z".into());
        }
        store.put_config_scoped(&scope, &cfg).await.unwrap();
        let res = put_spec(
            &app,
            agent_id,
            json!({ "core": { "name": "Mutate", "model": "gpt-4o" } }),
        )
        .await;
        assert_eq!(res.status(), StatusCode::CONFLICT);
        assert_eq!(body_json(res).await["code"], "agent_not_mutable");
    }

    // 4. RESERVED_ADMIN_SCOPE fails closed with 404 on both GET and PUT /spec.
    let admin_app = stamped(config_router(plane), RESERVED_ADMIN_SCOPE);
    assert_eq!(
        get_spec(&admin_app, &id_128, None).await.status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        put_spec(
            &admin_app,
            "any-agent",
            json!({ "core": { "name": "X", "model": "gpt-4o" } })
        )
        .await
        .status(),
        StatusCode::NOT_FOUND
    );
}

/// R13 (Gap B): Draft push (`publish: false`) -> identical-content promotion to published without
/// version bump, pre-write validation rollback on invalid plugin/retired permission/duplicate/max_steps=0,
/// and 503 storage failure propagation on `/v1/awaken/agents/{id}/spec`.
#[tokio::test]
async fn atomic_agent_spec_draft_promotion_validation_rollback_and_extension_invariants() {
    let (plane, _store) = plane_with(Arc::new(FakeResolver), test_registrar()).await;
    let app = stamped(config_router(plane), "ws_draft_spec");

    let base_core = json!({
        "name": "Draft Bot",
        "model": "gpt-4o",
        "system": "Initial prompt."
    });

    // 1. Draft push (`publish: false`) creates v1 unpublished.
    let draft = put_spec(
        &app,
        "draft-bot",
        json!({ "publish": false, "core": base_core }),
    )
    .await;
    assert_eq!(draft.status(), StatusCode::CREATED);
    let draft_body = body_json(draft).await;
    assert_eq!(draft_body["version"], 1);
    assert_eq!(draft_body["published"], false);
    assert!(draft_body["publication_id"].is_null());

    // 2. Re-pushing identical spec with `publish: true` promotes v1 to published WITHOUT bumping version.
    let promoted = put_spec(
        &app,
        "draft-bot",
        json!({ "publish": true, "core": base_core }),
    )
    .await;
    assert_eq!(promoted.status(), StatusCode::OK);
    let promoted_body = body_json(promoted).await;
    assert_eq!(promoted_body["version"], 1);
    assert_eq!(promoted_body["published"], true);
    assert!(promoted_body["publication_id"].is_string());

    // 3. Invalid plugin config (both dry_run and real) + retired permission + duplicates + max_steps=0
    //    must all return 400 and leave published v1 untouched.
    for invalid_ext in [
        json!({
            "plugins": ["state_machine"],
            "plugin_config": { "state_machine": { "machines": [] } }
        }),
        json!({ "plugins": ["permission"] }),
        json!({ "plugin_config": { " permission ": { "mode": "allow" } } }),
        json!({ "plugins": ["compact", "compact"] }),
        json!({ "max_steps": 0 }),
    ] {
        for dry_run in [true, false] {
            let res = put_spec(
                &app,
                "draft-bot",
                json!({
                    "dry_run": dry_run,
                    "core": base_core,
                    "extensions": invalid_ext
                }),
            )
            .await;
            assert_eq!(
                res.status(),
                StatusCode::BAD_REQUEST,
                "invalid ext {invalid_ext} (dry_run={dry_run}) must fail pre-write validation"
            );
        }
    }

    // Stored state must still be clean published v1.
    let after = body_json(get_spec(&app, "draft-bot", None).await).await;
    assert_eq!(after["version"], 1);
    assert_eq!(after["published"], true);

    // 4. Storage failure surfaces as 503 without panicking.
    let failing_app = stamped(config_router(failing_scoped_plane()), "ws_fail");
    let err_res = put_spec(&failing_app, "draft-bot", json!({ "core": base_core })).await;
    assert_eq!(err_res.status(), StatusCode::SERVICE_UNAVAILABLE);
}

/// R14 (Gap D): Full decision table for `managed_wire_compatibility` on `GET /v1/config/agents/{id}`:
/// standard compatible Agent (`compatible: true, reasons: []`), server `tool_ids`, and endpoint-pinned Target.
#[tokio::test]
async fn config_get_managed_wire_compatibility_decision_table() {
    let (plane, _store) = plane_with(Arc::new(FakeResolver), test_registrar()).await;
    let scope = ScopeId::from("ws_compat_dt");

    // Case 1: Standard model + HTTP MCP -> compatible: true, reasons: [].
    let mut standard = agent_config("std_agent");
    standard.mcp_servers.push(AgentMcpServerBinding {
        name: "remote-mcp".into(),
        transport: AgentMcpTransportBinding::http("https://mcp.example.com"),
        prompts_as_skills: false,
        credential: None,
    });
    plane.put(&scope, &standard).await.unwrap();

    // Case 2: Server tool_ids only -> server_tool_ids_omitted_on_managed_wire.
    let mut with_server_tools = agent_config("server_tools_agent");
    with_server_tools.tool_ids.push("read".into());
    plane.put(&scope, &with_server_tools).await.unwrap();

    // Case 3: Endpoint-pinned ModelSelection::Target -> model_selection_requires_spec.
    let mut endpoint_target = agent_config("endpoint_agent");
    endpoint_target.model_binding = awaken_agent_config::ModelSelection::Target {
        target: awaken_agent_config::ModelTarget {
            model_id: "gpt-4o".into(),
            provider_id: Some("openai".into()),
            api_dialect: Some("open_ai_responses".into()),
            protocol_endpoint_id: Some("ep_eu_west".into()),
            endpoint_name: None,
        },
        backend_ref: "genai".into(),
        configuration: Default::default(),
    };
    plane.put(&scope, &endpoint_target).await.unwrap();

    let app = stamped(config_router(plane), "ws_compat_dt");

    let std_body = body_json(
        app.clone()
            .oneshot(
                Request::get("/v1/config/agents/std_agent")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(std_body["managed_wire_compatibility"]["compatible"], true);
    assert_eq!(std_body["managed_wire_compatibility"]["reasons"], json!([]));

    let tools_body = body_json(
        app.clone()
            .oneshot(
                Request::get("/v1/config/agents/server_tools_agent")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(
        tools_body["managed_wire_compatibility"]["compatible"],
        false
    );
    assert_eq!(
        tools_body["managed_wire_compatibility"]["reasons"],
        json!(["server_tool_ids_omitted_on_managed_wire"])
    );

    let ep_body = body_json(
        app.clone()
            .oneshot(
                Request::get("/v1/config/agents/endpoint_agent")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(ep_body["managed_wire_compatibility"]["compatible"], false);
    assert_eq!(
        ep_body["managed_wire_compatibility"]["reasons"],
        json!(["model_selection_requires_spec"])
    );
}
