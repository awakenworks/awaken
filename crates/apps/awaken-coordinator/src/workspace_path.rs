//! Management-plane workspace path addressing (ADR-0048 D3 / ADR-0051).
//!
//! The management plane addresses a workspace-scoped resource by putting the
//! workspace in the path: `/v1/workspaces/{ws}/config/agents/{id}`. Rather than
//! duplicate every `/v1/config/*`, `/v1/agents/*`, `/v1/vaults/*` route under a
//! `/v1/workspaces/{ws}` prefix, a single catch-all route captures
//! `/v1/workspaces/{ws}/{*rest}`, rewrites the request to its flat `/v1/{rest}`
//! form, stamps the resolved `{ws}` as the edge scope ([`WorkspaceScope`] +
//! [`RequestTenancy`]) — exactly what a workspace API key would have resolved to —
//! and forwards it into the flat management router. The existing handlers then run
//! scoped and the per-resource ownership guards (ADR-0051) fence cross-tenant
//! access.
//!
//! This is a *route* (not a `Router::layer`) because an unmatched
//! `/v1/workspaces/{ws}/…` path must be re-routed after rewriting, which a layer —
//! running after route selection — cannot do. Flat requests fall through to the
//! same router unchanged (`fallback_service`), so this is purely additive; the
//! data plane (flat `/v1/sessions`, workspace-from-key) is never prefixed.

use awaken_authz_enforce::RequestTenancy;
use awaken_runtime_contract::runs::scope::WorkspaceScope;
use awaken_tenancy::ExecutionWorkspace;
use axum::Router;
use axum::extract::{Path, Request, State};
use axum::http::Uri;
use axum::response::Response;
use axum::routing::any;
use tower::ServiceExt;

/// Wrap a flat management `Router` with workspace path addressing: a
/// `/v1/workspaces/{ws}/{rest}` request is rewritten to `/v1/{rest}`, scoped to
/// `{ws}`, and forwarded into `flat`; every other path falls through to `flat`
/// unchanged.
pub fn with_workspace_path_addressing(flat: Router) -> Router {
    Router::new()
        .route("/v1/workspaces/{ws}/{*rest}", any(dispatch))
        .route("/openai/v1/{*rest}", any(dispatch_openai_prefix))
        .with_state(flat.clone())
        .fallback_service(flat)
}

/// Stamp the platform-provisioned local workspace on flat requests. Explicit
/// path/key tenancy wins; this middleware only fills a missing trusted scope.
/// The value is generated and persisted during process startup, never compiled.
pub fn with_platform_workspace(flat: Router, workspace: String) -> Router {
    flat.layer(axum::middleware::from_fn_with_state(
        workspace,
        stamp_platform_workspace,
    ))
}

async fn stamp_platform_workspace(
    State(workspace): State<String>,
    mut request: Request,
    next: axum::middleware::Next,
) -> Response {
    if request.extensions().get::<WorkspaceScope>().is_none() {
        request
            .extensions_mut()
            .insert(WorkspaceScope(workspace.clone()));
    }
    if request.extensions().get::<ExecutionWorkspace>().is_none() {
        request
            .extensions_mut()
            .insert(ExecutionWorkspace(workspace));
    }
    // `RequestTenancy` is an explicit selector (workspace path/API key). A flat
    // local workspace is ownership context, not caller-selected tenancy; authn
    // middleware may replace it with the credential's authoritative workspace.
    next.run(request).await
}

/// Rewrite `/v1/workspaces/{ws}/{rest}` → `/v1/{rest}`, stamp the scope, and
/// forward into the flat router.
async fn dispatch(
    State(flat): State<Router>,
    Path((ws, rest)): Path<(String, String)>,
    request: Request,
) -> Response {
    let query = request
        .uri()
        .query()
        .map(|q| format!("?{q}"))
        .unwrap_or_default();
    let (mut parts, body) = request.into_parts();
    // A rewritten path is always a valid relative URI; if it somehow is not, leave
    // the path as-is (the flat router will 404) rather than panic.
    if let Ok(uri) = format!("/v1/{rest}{query}").parse::<Uri>() {
        parts.uri = uri;
    }
    // Rebuild with FRESH extensions: the outer catch-all route stored its own
    // matched path params (`{ws}`/`{*rest}`) in the request, which would collide with
    // the flat router's `{id}` extraction and 500 it. Drop them; carry only the
    // resolved scope so the handlers + ownership guards see the tenancy.
    let execution_workspace = parts.extensions.get::<ExecutionWorkspace>().cloned();
    let mut extensions = axum::http::Extensions::new();
    extensions.insert(WorkspaceScope(ws.clone()));
    extensions.insert(RequestTenancy { workspace_id: ws });
    if let Some(execution_workspace) = execution_workspace {
        extensions.insert(execution_workspace);
    }
    parts.extensions = extensions;
    let request = Request::from_parts(parts, body);
    // `Router`'s service error is `Infallible`, so this never fails.
    flat.oneshot(request)
        .await
        .unwrap_or_else(|err| match err {})
}

/// Rewrite `/openai/v1/{rest}` → `/v1/openai/{rest}` so OpenAI SDKs configured
/// with `baseURL = "<host>/openai/v1"` reach the canonical `/v1/openai/*` routes
/// through the exact same IAM, audit, and Workspace guards.
async fn dispatch_openai_prefix(
    State(flat): State<Router>,
    Path(rest): Path<String>,
    request: Request,
) -> Response {
    let query = request
        .uri()
        .query()
        .map(|q| format!("?{q}"))
        .unwrap_or_default();
    let (mut parts, body) = request.into_parts();
    let raw_rest = parts
        .uri
        .path()
        .strip_prefix("/openai/v1/")
        .unwrap_or(rest.as_str());
    if let Ok(uri) = format!("/v1/openai/{raw_rest}{query}").parse::<Uri>() {
        parts.uri = uri;
    }
    let workspace = parts.extensions.get::<WorkspaceScope>().cloned();
    let tenancy = parts.extensions.get::<RequestTenancy>().cloned();
    let execution_workspace = parts.extensions.get::<ExecutionWorkspace>().cloned();
    let mut extensions = axum::http::Extensions::new();
    if let Some(workspace) = workspace {
        extensions.insert(workspace);
    }
    if let Some(tenancy) = tenancy {
        extensions.insert(tenancy);
    }
    if let Some(execution_workspace) = execution_workspace {
        extensions.insert(execution_workspace);
    }
    parts.extensions = extensions;
    let request = Request::from_parts(parts, body);
    flat.oneshot(request)
        .await
        .unwrap_or_else(|err| match err {})
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::StatusCode;
    use axum::routing::get;
    use http_body_util::BodyExt;

    /// A flat router that echoes the matched path and the stamped scope, so a test
    /// can assert the rewrite target and the resolved workspace.
    fn echo_router() -> Router {
        async fn echo(
            uri: Uri,
            scope: Option<axum::Extension<WorkspaceScope>>,
            execution: Option<axum::Extension<ExecutionWorkspace>>,
        ) -> String {
            let ws = scope.map_or_else(|| "-".to_string(), |w| w.0.0.clone());
            let execution = execution.map_or_else(|| "-".to_string(), |w| w.0.0.clone());
            format!("{}|{ws}|{execution}", uri.path())
        }
        Router::new()
            .route("/v1/agents", get(echo))
            .route("/v1/config/agents/{id}", get(echo))
            .route("/v1/openai/chat/completions", get(echo))
            .route("/v1/openai/models", get(echo))
            .route("/v1/openai/models/{*id}", get(echo))
    }

    async fn get_path(app: &Router, uri: &str) -> (StatusCode, String) {
        let res = app
            .clone()
            .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
            .await
            .unwrap();
        let status = res.status();
        let bytes = res.into_body().collect().await.unwrap().to_bytes();
        (status, String::from_utf8(bytes.to_vec()).unwrap())
    }

    #[tokio::test]
    async fn rewrites_and_scopes_a_workspace_path() {
        let app = with_workspace_path_addressing(echo_router());
        // `/v1/workspaces/ws_a/agents` → `/v1/agents`, scope ws_a.
        let (status, body) = get_path(&app, "/v1/workspaces/ws_a/agents").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, "/v1/agents|ws_a|-");
        // A deeper resource rewrites its whole tail.
        let (status, body) = get_path(&app, "/v1/workspaces/acme/config/agents/x").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, "/v1/config/agents/x|acme|-");
    }

    #[tokio::test]
    async fn a_flat_path_falls_through_unchanged_and_unscoped() {
        let app = with_workspace_path_addressing(echo_router());
        let (status, body) = get_path(&app, "/v1/agents").await;
        assert_eq!(status, StatusCode::OK);
        // No workspace stamped for a flat request.
        assert_eq!(body, "/v1/agents|-|-");
    }

    #[tokio::test]
    async fn platform_workspace_scopes_flat_but_never_overrides_path_scope() {
        let flat = with_platform_workspace(echo_router(), "ws_local_generated".into());
        let app = with_workspace_path_addressing(flat);
        let (status, body) = get_path(&app, "/v1/agents").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, "/v1/agents|ws_local_generated|ws_local_generated");

        let (status, body) = get_path(&app, "/v1/workspaces/ws_cloud/agents").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, "/v1/agents|ws_cloud|ws_local_generated");
    }

    #[tokio::test]
    async fn platform_workspace_never_overrides_a_pep_execution_workspace() {
        let flat = with_platform_workspace(echo_router(), "ws_local_generated".into()).layer(
            axum::middleware::from_fn(
                |mut request: Request, next: axum::middleware::Next| async move {
                    request
                        .extensions_mut()
                        .insert(WorkspaceScope("ws_authorized".into()));
                    request
                        .extensions_mut()
                        .insert(ExecutionWorkspace("ws_authorized".into()));
                    next.run(request).await
                },
            ),
        );
        let (status, body) = get_path(&flat, "/v1/agents").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, "/v1/agents|ws_authorized|ws_authorized");
    }

    #[tokio::test]
    async fn profiled_session_run_uses_the_single_flat_and_workspace_route_owner() {
        // Addressing causes: C1 protocol registers only the flat profiled-Run
        // POST; C2 the generic wrapper sees a Workspace-prefixed spelling.
        // Effects: E1 C1 reaches that handler with the existing platform scope;
        // E2 C2 rewrites to the same handler and stamps the path Workspace.
        // Rules A1=C1=>E1 and A2=C1+C2=>E2. No prefixed route copy exists.
        async fn submit(
            Path(session_id): Path<String>,
            axum::Extension(scope): axum::Extension<WorkspaceScope>,
            axum::Json(body): axum::Json<
                awaken_protocol_managed::awaken_extensions::ProfiledSessionRunSubmit,
            >,
        ) -> String {
            format!("{session_id}|{}|{}", scope.0, body.run_id.0)
        }

        let flat = with_platform_workspace(
            awaken_protocol_managed::awaken_extensions::profiled_session_run_router(submit),
            "ws_local".into(),
        );
        let app = with_workspace_path_addressing(flat);
        let request_body = serde_json::to_vec(&serde_json::json!({
            "agent_id": "coding-agent",
            "operation_id": "issue-42:primary",
            "run_id": "flow-run-42-primary",
            "messages": [{
                "id": "flow-message-42",
                "role": "User",
                "content": [{"type": "text", "text": "Implement"}]
            }],
            "execution_requirements": {
                "tool_capability_narrowing": "configured",
                "required_worker_capabilities": ["awaken.flow.coding.v1"]
            }
        }))
        .unwrap();
        for (rule, uri, expected_scope) in [
            ("A1", "/v1/awaken/sessions/session-42/runs", "ws_local"),
            (
                "A2",
                "/v1/workspaces/ws_cloud/awaken/sessions/session-42/runs",
                "ws_cloud",
            ),
        ] {
            let response = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri(uri)
                        .header("content-type", "application/json")
                        .body(Body::from(request_body.clone()))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK, "{rule}");
            let body = response.into_body().collect().await.unwrap().to_bytes();
            assert_eq!(
                String::from_utf8(body.to_vec()).unwrap(),
                format!("session-42|{expected_scope}|flow-run-42-primary"),
                "{rule}"
            );
        }
    }

    #[tokio::test]
    async fn rewrites_openai_v1_prefix_to_canonical_v1_openai_routes() {
        let app = with_workspace_path_addressing(echo_router());
        let (status, body) = get_path(&app, "/openai/v1/chat/completions").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, "/v1/openai/chat/completions|-|-");

        let (status, body) = get_path(&app, "/openai/v1/models").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, "/v1/openai/models|-|-");

        let (status, body) = get_path(&app, "/openai/v1/models/qwen%2Fqwen3-235b").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, "/v1/openai/models/qwen%2Fqwen3-235b|-|-");
    }
}
