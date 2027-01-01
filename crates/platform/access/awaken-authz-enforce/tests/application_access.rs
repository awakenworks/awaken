use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use awaken_authz_enforce::{
    ApplicationAccessAuthenticator, ApplicationAuthenticationError, ApplicationGrant,
    ApplicationIdentity, ApplicationThreadBinding, application_guard,
};
use awaken_tenancy::workspace_purpose::{OrdinaryWorkspaceAdmission, WorkspacePurposeUnavailable};
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::{Json, Path};
use axum::http::{Request, StatusCode};
use axum::routing::{delete, get, post};
use serde_json::{Value, json};
use tower::ServiceExt;

fn grant(protocols: &[&str], operations: &[&str]) -> ApplicationGrant {
    ApplicationGrant {
        protocols: protocols.iter().map(|value| (*value).to_string()).collect(),
        operations: operations
            .iter()
            .map(|value| (*value).to_string())
            .collect(),
        thread_bindings: HashMap::from([(
            "customer-thread".to_string(),
            ApplicationThreadBinding {
                managed_session_id: "sesn_existing".to_string(),
                agent_id: "support".to_string(),
            },
        )]),
        allowed_origin: None,
    }
}

struct TestAuthenticator {
    token: String,
    identity: ApplicationIdentity,
    failure: Option<ApplicationAuthenticationError>,
}

#[async_trait::async_trait]
impl ApplicationAccessAuthenticator for TestAuthenticator {
    async fn authenticate(
        &self,
        presented: &str,
    ) -> Result<ApplicationIdentity, ApplicationAuthenticationError> {
        if let Some(error) = self.failure {
            return Err(error);
        }
        if presented != self.token {
            return Err(ApplicationAuthenticationError::Invalid);
        }
        Ok(self.identity.clone())
    }
}

fn authenticator(token: &str, grant: ApplicationGrant) -> Arc<dyn ApplicationAccessAuthenticator> {
    Arc::new(TestAuthenticator {
        token: token.to_string(),
        identity: ApplicationIdentity {
            workspace_id: "ws-1".into(),
            grant,
        },
        failure: None,
    })
}

fn failing_authenticator(
    error: ApplicationAuthenticationError,
) -> Arc<dyn ApplicationAccessAuthenticator> {
    Arc::new(TestAuthenticator {
        token: String::new(),
        identity: ApplicationIdentity {
            workspace_id: "ws-1".into(),
            grant: grant(&["ai-sdk"], &["thread.run"]),
        },
        failure: Some(error),
    })
}

fn app(authenticator: Arc<dyn ApplicationAccessAuthenticator>) -> Router {
    async fn echo_run(
        Path(thread): Path<String>,
        resolved: Option<axum::Extension<awaken_runtime_contract::runs::scope::ResolvedResourceId>>,
        presented: Option<axum::Extension<awaken_runtime_contract::runs::scope::PresentedThreadId>>,
        agent: Option<axum::Extension<awaken_runtime_contract::runs::scope::ResolvedAgentId>>,
        workspace: Option<axum::Extension<awaken_runtime_contract::runs::scope::WorkspaceScope>>,
        Json(body): Json<Value>,
    ) -> Json<Value> {
        Json(json!({
            "thread": thread,
            "resolved": resolved.map(|axum::Extension(value)| value.0),
            "presented": presented.map(|axum::Extension(value)| value.0),
            "agent": agent.map(|axum::Extension(value)| value.0),
            "workspace": workspace.map(|axum::Extension(value)| value.0),
            "body": body,
        }))
    }
    async fn echo_history(
        Path(thread): Path<String>,
        resolved: Option<axum::Extension<awaken_runtime_contract::runs::scope::ResolvedResourceId>>,
        parent: Option<
            axum::Extension<awaken_runtime_contract::runs::scope::ResolvedParentSessionId>,
        >,
    ) -> Json<Value> {
        Json(json!({
            "thread": thread,
            "resolved": resolved.map(|axum::Extension(value)| value.0),
            "parent": parent.map(|axum::Extension(value)| value.0),
        }))
    }
    async fn echo_ag_ui(
        resolved: Option<axum::Extension<awaken_runtime_contract::runs::scope::ResolvedResourceId>>,
        presented: Option<axum::Extension<awaken_runtime_contract::runs::scope::PresentedThreadId>>,
        Json(body): Json<Value>,
    ) -> Json<Value> {
        Json(json!({
            "resolved": resolved.map(|axum::Extension(value)| value.0),
            "presented": presented.map(|axum::Extension(value)| value.0),
            "body": body,
        }))
    }

    Router::new()
        .route("/v1/ai-sdk/chat", post(echo_ag_ui))
        .route("/v1/ai-sdk/chat/{thread}/stream", get(echo_history))
        .route(
            "/v1/ai-sdk/threads/{thread}/runs",
            post(echo_run).delete(echo_history),
        )
        .route("/v1/ai-sdk/threads/{thread}/messages", get(echo_history))
        .route("/v1/ai-sdk/threads/{thread}/children", get(echo_history))
        .route("/v1/ai-sdk/threads/{thread}/stream", get(echo_history))
        .route("/v1/ag-ui", post(echo_ag_ui))
        .route("/v1/ag-ui/threads/{thread}/runs", delete(echo_history))
        .route("/v1/ag-ui/threads/{thread}/messages", get(echo_history))
        .route("/v1/ag-ui/threads/{thread}/children", get(echo_history))
        .layer(axum::middleware::from_fn_with_state(
            authenticator,
            application_guard,
        ))
}

#[tokio::test]
async fn application_protocols_use_current_purpose_of_the_verified_grant_workspace() {
    struct Observations(AtomicUsize);

    #[async_trait::async_trait]
    impl OrdinaryWorkspaceAdmission for Observations {
        async fn is_ordinary_workspace(
            &self,
            workspace_id: &str,
        ) -> Result<bool, WorkspacePurposeUnavailable> {
            assert_eq!(workspace_id, "ws-1");
            match self.0.fetch_add(1, Ordering::SeqCst) {
                0 => Ok(true),
                1 => Ok(false),
                _ => Err(WorkspacePurposeUnavailable),
            }
        }
    }

    let token = "application-grant-fixture"; // awaken-allow(secret): -- inert fixture
    let observation = Arc::new(Observations(AtomicUsize::new(0)));
    let authority: Arc<dyn OrdinaryWorkspaceAdmission> = observation.clone();
    let app = app(authenticator(
        token,
        grant(&["ai-sdk", "ag-ui"], &["thread.messages.read"]),
    ))
    .layer(axum::Extension(authority));
    for (protocol, presented, expected) in [
        ("ai-sdk", "unverified", StatusCode::UNAUTHORIZED),
        ("ai-sdk", token, StatusCode::OK),
        ("ag-ui", token, StatusCode::FORBIDDEN),
        ("ai-sdk", token, StatusCode::SERVICE_UNAVAILABLE),
    ] {
        let response = app
            .clone()
            .oneshot(request(
                "GET",
                &format!("/v1/{protocol}/threads/customer-thread/messages"),
                Some(presented),
                Value::Null,
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), expected, "{protocol}");
        if expected == StatusCode::OK {
            assert_eq!(json_body(response).await["resolved"], "sesn_existing");
        }
    }
    assert_eq!(observation.0.load(Ordering::SeqCst), 3);
}

#[tokio::test]
async fn stream_reconnect_uses_the_run_grant_and_exact_thread_binding() {
    // Causes: C1 exact protocol+thread with thread.run; C2 foreign Thread;
    // C3 read-only grant; C4 wrong protocol path. Effects: E1 GET/HEAD resolve
    // the existing managed Session; E2-E4 reject before reaching the observer.
    // R1=C1->E1, R2=C2->E2, R3=C3->E3, R4=C4->E4.
    let token = "reconnect-application-token"; // awaken-allow(secret): -- inert fixture
    let router = app(authenticator(token, grant(&["ai-sdk"], &["thread.run"])));
    for method in ["GET", "HEAD"] {
        let exact = router
            .clone()
            .oneshot(request(
                method,
                "/v1/ai-sdk/threads/customer-thread/stream",
                Some(token),
                Value::Null,
            ))
            .await
            .unwrap();
        assert_eq!(exact.status(), StatusCode::OK, "R1 {method}");
        if method == "GET" {
            assert_eq!(json_body(exact).await["resolved"], "sesn_existing", "R1");
        }
    }
    let foreign = router
        .clone()
        .oneshot(request(
            "GET",
            "/v1/ai-sdk/threads/foreign-thread/stream",
            Some(token),
            Value::Null,
        ))
        .await
        .unwrap();
    assert_eq!(foreign.status(), StatusCode::FORBIDDEN, "R2");
    let read_only = "read-only-reconnect-token"; // awaken-allow(secret): -- inert fixture
    let denied = app(authenticator(
        read_only,
        grant(&["ai-sdk"], &["thread.messages.read"]),
    ))
    .oneshot(request(
        "GET",
        "/v1/ai-sdk/threads/customer-thread/stream",
        Some(read_only),
        Value::Null,
    ))
    .await
    .unwrap();
    assert_eq!(denied.status(), StatusCode::FORBIDDEN, "R3");
    let wrong_protocol = router
        .oneshot(request(
            "GET",
            "/v1/ag-ui/threads/customer-thread/stream",
            Some(token),
            Value::Null,
        ))
        .await
        .unwrap();
    assert_eq!(wrong_protocol.status(), StatusCode::FORBIDDEN, "R4");
}

#[tokio::test]
async fn explicit_stop_uses_the_existing_run_grant_and_exact_thread_binding() {
    // Causes: C1 exact protocol+thread with thread.run; C2 foreign Thread;
    // C3 read-only grant; C4 wrong protocol. Effects: E1 DELETE resolves the
    // existing managed Session; E2-E4 reject before reaching interrupt.
    // R1=C1->E1, R2=C2->E2, R3=C3->E3, R4=C4->E4. No second cancel grant.
    let token = "stop-application-token"; // awaken-allow(secret): -- inert fixture
    let router = app(authenticator(token, grant(&["ai-sdk"], &["thread.run"])));
    let exact = router
        .clone()
        .oneshot(request(
            "DELETE",
            "/v1/ai-sdk/threads/customer-thread/runs",
            Some(token),
            Value::Null,
        ))
        .await
        .unwrap();
    assert_eq!(exact.status(), StatusCode::OK, "R1");
    assert_eq!(json_body(exact).await["resolved"], "sesn_existing", "R1");
    let foreign = router
        .clone()
        .oneshot(request(
            "DELETE",
            "/v1/ai-sdk/threads/foreign-thread/runs",
            Some(token),
            Value::Null,
        ))
        .await
        .unwrap();
    assert_eq!(foreign.status(), StatusCode::FORBIDDEN, "R2");
    let wrong_protocol = router
        .oneshot(request(
            "DELETE",
            "/v1/ag-ui/threads/customer-thread/runs",
            Some(token),
            Value::Null,
        ))
        .await
        .unwrap();
    assert_eq!(wrong_protocol.status(), StatusCode::FORBIDDEN, "R4");
    let read_only = "read-only-application-token"; // awaken-allow(secret): -- inert fixture
    let denied = app(authenticator(
        read_only,
        grant(&["ai-sdk"], &["thread.messages.read"]),
    ))
    .oneshot(request(
        "DELETE",
        "/v1/ai-sdk/threads/customer-thread/runs",
        Some(read_only),
        Value::Null,
    ))
    .await
    .unwrap();
    assert_eq!(denied.status(), StatusCode::FORBIDDEN, "R3");
    let ag_ui = "ag-ui-stop-token"; // awaken-allow(secret): -- inert fixture
    let accepted = app(authenticator(ag_ui, grant(&["ag-ui"], &["thread.run"])))
        .oneshot(request(
            "DELETE",
            "/v1/ag-ui/threads/customer-thread/runs",
            Some(ag_ui),
            Value::Null,
        ))
        .await
        .unwrap();
    assert_eq!(accepted.status(), StatusCode::OK, "R1");
    assert_eq!(json_body(accepted).await["resolved"], "sesn_existing", "R1");
}

fn request(method: &str, path: &str, token: Option<&str>, body: Value) -> Request<Body> {
    let mut builder = Request::builder().method(method).uri(path);
    if method == "POST" {
        builder = builder.header("content-type", "application/json");
    }
    if let Some(token) = token {
        builder = builder.header("authorization", format!("Bearer {token}"));
    }
    let body = if method == "POST" {
        Body::from(body.to_string())
    } else {
        Body::empty()
    };
    builder.body(body).unwrap()
}

async fn json_body(response: axum::response::Response) -> Value {
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

/// Cause-effect graph: authenticated token (C1), protocol permission (C2),
/// operation permission (C3), exact external-thread binding (C4), matching
/// path/body thread (C5), and matching frozen Agent (C6) gate the sole effects:
/// dispatch to the bound Managed Session (E1) or fail before dispatch (E2).
/// Decision rules covered here: R1 all causes true -> E1 with exact rewrite and
/// a separate AG-UI presentation-only alias; R2 C1 false -> 401/E2. AI SDK
/// and history GET need only the resolved Session and do not receive an unused
/// alias. Later tests cover R3-R7 for each rejected cause.
#[tokio::test]
async fn exact_binding_rewrites_to_the_existing_managed_session() {
    let token = "valid-application-token"; // awaken-allow(secret): -- inert test fixture
    let authenticator = authenticator(
        token,
        grant(
            &["ai-sdk", "ag-ui"],
            &["thread.run", "thread.messages.read"],
        ),
    );
    let router = app(authenticator);

    let response = router
        .clone()
        .oneshot(request(
            "POST",
            "/v1/ai-sdk/threads/customer-thread/runs",
            Some(token),
            json!({ "threadId": "customer-thread", "messages": [] }),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = json_body(response).await;
    assert_eq!(body["thread"], "customer-thread");
    assert_eq!(body["resolved"], "sesn_existing");
    assert!(body["presented"].is_null());
    assert_eq!(body["body"]["threadId"], "sesn_existing");
    assert_eq!(body["body"]["agentId"], "support");
    assert_eq!(body["agent"], "support");
    assert_eq!(body["workspace"], "ws-1");
    assert!(!body["resolved"].as_str().unwrap().starts_with("app_"));

    let ag_ui = router
        .clone()
        .oneshot(request(
            "POST",
            "/v1/ag-ui",
            Some(token),
            json!({ "threadId": "customer-thread", "runId": "run-1", "messages": [] }),
        ))
        .await
        .unwrap();
    assert_eq!(ag_ui.status(), StatusCode::OK);
    let ag_ui = json_body(ag_ui).await;
    assert_eq!(ag_ui["resolved"], "sesn_existing");
    assert_eq!(ag_ui["presented"], "customer-thread");
    assert_eq!(ag_ui["body"]["threadId"], "sesn_existing");

    let history = router
        .clone()
        .oneshot(request(
            "GET",
            "/v1/ag-ui/threads/customer-thread/messages",
            Some(token),
            Value::Null,
        ))
        .await
        .unwrap();
    assert_eq!(history.status(), StatusCode::OK);
    let history = json_body(history).await;
    assert_eq!(history["resolved"], "sesn_existing");

    let missing = router
        .clone()
        .oneshot(request(
            "GET",
            "/v1/ai-sdk/threads/customer-thread/messages",
            None,
            Value::Null,
        ))
        .await
        .unwrap();
    assert_eq!(missing.status(), StatusCode::UNAUTHORIZED);
    let invalid = router
        .oneshot(request(
            "GET",
            "/v1/ai-sdk/threads/customer-thread/messages",
            Some("invalid-application-token"),
            Value::Null,
        ))
        .await
        .unwrap();
    assert_eq!(invalid.status(), StatusCode::UNAUTHORIZED);
}

/// Cause/effect graph extension: the authenticated application token's exact
/// Workspace (C7) and an optional path-selected Workspace (C8) must agree before
/// the bound Session reaches a protocol adapter. Decision rules: R8 no path
/// selection -> publish C7 downstream; R9 C8 == C7 -> publish the same scope;
/// R10 C8 != C7 -> 403 before adapter dispatch. This keeps tenancy in the
/// existing application credential instead of relying on a second outer PEP.
#[tokio::test]
async fn application_token_fences_and_projects_its_workspace() {
    async fn workspace(
        axum::Extension(scope): axum::Extension<
            awaken_runtime_contract::runs::scope::WorkspaceScope,
        >,
    ) -> String {
        scope.0
    }

    let token = "workspace-application-token"; // awaken-allow(secret): -- inert test fixture
    let authenticator = authenticator(token, grant(&["ai-sdk"], &["thread.run"]));
    let router = Router::new()
        .route("/v1/ai-sdk/chat", post(workspace))
        .layer(axum::middleware::from_fn_with_state(
            authenticator,
            application_guard,
        ));
    let scoped_request = |selected: Option<&str>| {
        let mut request = request(
            "POST",
            "/v1/ai-sdk/chat",
            Some(token),
            json!({"threadId": "customer-thread", "messages": []}),
        );
        if let Some(selected) = selected {
            request
                .extensions_mut()
                .insert(awaken_authz_enforce::RequestTenancy {
                    workspace_id: selected.to_owned(),
                });
        }
        request
    };

    let bare = router.clone().oneshot(scoped_request(None)).await.unwrap();
    assert_eq!(bare.status(), StatusCode::OK, "R8");
    assert_eq!(
        to_bytes(bare.into_body(), usize::MAX).await.unwrap(),
        "ws-1"
    );

    let exact = router
        .clone()
        .oneshot(scoped_request(Some("ws-1")))
        .await
        .unwrap();
    assert_eq!(exact.status(), StatusCode::OK, "R9");

    let foreign = router
        .oneshot(scoped_request(Some("ws-foreign")))
        .await
        .unwrap();
    assert_eq!(foreign.status(), StatusCode::FORBIDDEN, "R10");
}

/// Decision rules from the graph above: R3 protocol false, R4 operation false,
/// and R5 binding false each produce 403/E2. The protocol rule proves an AI SDK
/// credential cannot become an AG-UI credential even for the same Session.
#[tokio::test]
async fn protocol_operation_and_binding_permissions_fail_closed() {
    let run_only = "limited-application-token";
    let router = app(authenticator(run_only, grant(&["ai-sdk"], &["thread.run"])));

    let ag_ui = router
        .clone()
        .oneshot(request(
            "POST",
            "/v1/ag-ui",
            Some(run_only),
            json!({ "threadId": "customer-thread", "messages": [] }),
        ))
        .await
        .unwrap();
    assert_eq!(ag_ui.status(), StatusCode::FORBIDDEN);

    let history = router
        .clone()
        .oneshot(request(
            "GET",
            "/v1/ai-sdk/threads/customer-thread/messages",
            Some(run_only),
            Value::Null,
        ))
        .await
        .unwrap();
    assert_eq!(history.status(), StatusCode::FORBIDDEN);

    let unbound = router
        .oneshot(request(
            "POST",
            "/v1/ai-sdk/threads/another-thread/runs",
            Some(run_only),
            json!({ "messages": [] }),
        ))
        .await
        .unwrap();
    assert_eq!(unbound.status(), StatusCode::FORBIDDEN);
}

#[test]
fn application_grant_rejects_a_parallel_response_operation() {
    assert_eq!(
        grant(&["ai-sdk"], &["thread.messages.read", "thread.respond"]).validate(),
        Err(
            "operations may contain only thread.run, thread.messages.read, and thread.attachments.upload"
        ),
    );
    assert!(
        grant(
            &["ai-sdk"],
            &[
                "thread.run",
                "thread.messages.read",
                "thread.attachments.upload"
            ]
        )
        .validate()
        .is_ok()
    );
}

#[tokio::test]
async fn client_attachment_routes_require_opt_in_operation_and_exact_thread_binding() {
    async fn echo_attachment(
        Path(thread): Path<String>,
        resolved: Option<axum::Extension<awaken_runtime_contract::runs::scope::ResolvedResourceId>>,
        workspace: Option<axum::Extension<awaken_runtime_contract::runs::scope::WorkspaceScope>>,
        body: axum::body::Bytes,
    ) -> Json<Value> {
        Json(json!({
            "thread": thread,
            "resolved": resolved.map(|axum::Extension(value)| value.0),
            "workspace": workspace.map(|axum::Extension(value)| value.0),
            "body_len": body.len(),
        }))
    }
    async fn echo_delete(
        Path((thread, resource_id)): Path<(String, String)>,
        resolved: Option<axum::Extension<awaken_runtime_contract::runs::scope::ResolvedResourceId>>,
    ) -> Json<Value> {
        Json(json!({
            "thread": thread,
            "resource_id": resource_id,
            "resolved": resolved.map(|axum::Extension(value)| value.0),
        }))
    }

    let make_router = |token: &str, g: ApplicationGrant| {
        Router::new()
            .route(
                "/v1/client/threads/{thread}/attachments",
                post(echo_attachment),
            )
            .route(
                "/v1/client/threads/{thread}/attachments/{resource_id}",
                delete(echo_delete),
            )
            .layer(axum::middleware::from_fn_with_state(
                authenticator(token, g),
                application_guard,
            ))
    };

    // Token WITHOUT thread.attachments.upload -> 403 on both POST and DELETE.
    let no_upload = "no-upload-token"; // awaken-allow(secret): -- inert test fixture
    let router_no_upload = make_router(
        no_upload,
        grant(&["ai-sdk"], &["thread.run", "thread.messages.read"]),
    );
    let post_denied = router_no_upload
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/client/threads/customer-thread/attachments")
                .header("authorization", format!("Bearer {no_upload}"))
                .header("content-type", "multipart/form-data; boundary=x")
                .body(Body::from("raw-multipart-bytes"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(post_denied.status(), StatusCode::FORBIDDEN);
    let del_denied = router_no_upload
        .oneshot(
            Request::builder()
                .method("DELETE")
                .uri("/v1/client/threads/customer-thread/attachments/res_1")
                .header("authorization", format!("Bearer {no_upload}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(del_denied.status(), StatusCode::FORBIDDEN);

    // Token WITH thread.attachments.upload (even with only ag-ui protocol -> protocol-neutral!)
    let with_upload = "with-upload-token"; // awaken-allow(secret): -- inert test fixture
    let router_with_upload = make_router(
        with_upload,
        grant(&["ag-ui"], &["thread.attachments.upload"]),
    );
    let post_ok = router_with_upload
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/client/threads/customer-thread/attachments")
                .header("authorization", format!("Bearer {with_upload}"))
                .header("content-type", "multipart/form-data; boundary=x")
                .body(Body::from("raw-multipart-bytes"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(post_ok.status(), StatusCode::OK);
    let body = json_body(post_ok).await;
    assert_eq!(body["resolved"], "sesn_existing");
    assert_eq!(body["workspace"], "ws-1");
    assert_eq!(body["body_len"], 19);

    let del_ok = router_with_upload
        .clone()
        .oneshot(
            Request::builder()
                .method("DELETE")
                .uri("/v1/client/threads/customer-thread/attachments/res_1")
                .header("authorization", format!("Bearer {with_upload}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(del_ok.status(), StatusCode::OK);
    let del_body = json_body(del_ok).await;
    assert_eq!(del_body["resolved"], "sesn_existing");
    assert_eq!(del_body["resource_id"], "res_1");

    // Wrong thread_id -> 403!
    let wrong_thread = router_with_upload
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/client/threads/other-thread/attachments")
                .header("authorization", format!("Bearer {with_upload}"))
                .body(Body::from("raw-multipart-bytes"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(wrong_thread.status(), StatusCode::FORBIDDEN);
}

/// Decision rules from the graph above: R6 path/body mismatch -> 400/E2 and
/// R7 requested Agent differs from the bound Session baseline -> 403/E2.
#[tokio::test]
async fn conflicting_request_identity_cannot_override_the_binding() {
    let token = "identity-application-token"; // awaken-allow(secret): -- inert test fixture
    let router = app(authenticator(token, grant(&["ai-sdk"], &["thread.run"])));

    let thread_mismatch = router
        .clone()
        .oneshot(request(
            "POST",
            "/v1/ai-sdk/threads/customer-thread/runs",
            Some(token),
            json!({ "threadId": "another-thread", "messages": [] }),
        ))
        .await
        .unwrap();
    assert_eq!(thread_mismatch.status(), StatusCode::BAD_REQUEST);

    let agent_mismatch = router
        .oneshot(request(
            "POST",
            "/v1/ai-sdk/threads/customer-thread/runs",
            Some(token),
            json!({ "agentId": "billing", "messages": [] }),
        ))
        .await
        .unwrap();
    assert_eq!(agent_mismatch.status(), StatusCode::FORBIDDEN);
}

/// Route classification is an independent default-deny cause: no known exact
/// route means no operation exists to authorize, so the terminal effect is 403.
#[tokio::test]
async fn unknown_routes_are_not_inferred_from_the_http_method() {
    let token = "unknown-route-application-token"; // awaken-allow(secret): -- inert test fixture
    let response = app(authenticator(
        token,
        grant(&["ai-sdk"], &["thread.messages.read"]),
    ))
    .oneshot(request(
        "GET",
        "/v1/ai-sdk/threads/customer-thread/export",
        Some(token),
        Value::Null,
    ))
    .await
    .unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
}

/// Authority health is independent from credential validity. Cause/effect
/// rules: R11 repository unavailable and R12 durable row corrupt both produce
/// 503/E2; neither condition may be collapsed into 401 or invoke the adapter.
#[tokio::test]
async fn authority_failures_return_service_unavailable_before_dispatch() {
    async fn dispatched(axum::Extension(calls): axum::Extension<Arc<AtomicUsize>>) -> StatusCode {
        calls.fetch_add(1, Ordering::Relaxed);
        StatusCode::OK
    }

    let mut expected_body = None;
    for error in [
        ApplicationAuthenticationError::Unavailable,
        ApplicationAuthenticationError::Corrupt,
    ] {
        let calls = Arc::new(AtomicUsize::new(0));
        let router = Router::new()
            .route("/v1/ai-sdk/chat", post(dispatched))
            .layer(axum::Extension(calls.clone()))
            .layer(axum::middleware::from_fn_with_state(
                failing_authenticator(error),
                application_guard,
            ));
        let response = router
            .oneshot(request(
                "POST",
                "/v1/ai-sdk/chat",
                Some("opaque-application-token"),
                json!({"threadId": "customer-thread", "messages": []}),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        if let Some(expected) = &expected_body {
            assert_eq!(&body, expected, "R11/R12 expose one fixed response");
        } else {
            expected_body = Some(body);
        }
        assert_eq!(calls.load(Ordering::Relaxed), 0);
    }
}

/// Decision table DT-TOKEN-ORIGIN:
/// C1 grant carries `allowed_origin`, C2 request carries `Origin` header,
/// C3 presented `Origin` equals `allowed_origin` byte-for-byte.
/// Effects: E1 `!C1` permits requests with or without Origin (native apps / legacy);
/// E2 `C1 + C2 + C3` permits request; E3 `C1 + (!C2 || !C3)` fails closed with 403.
#[tokio::test]
async fn allowed_origin_pins_token_to_exact_browser_origin() {
    let token = "origin-pinned-application-token"; // awaken-allow(secret): -- inert test fixture
    let mut pinned_grant = grant(&["ai-sdk"], &["thread.messages.read"]);
    pinned_grant.allowed_origin = Some("https://app-a.example".to_owned());
    pinned_grant.validate().expect("canonical HTTPS origin");

    let router = app(authenticator(token, pinned_grant));

    // C1 + C2 + C3 => 200 OK
    let ok_req = Request::builder()
        .method("GET")
        .uri("/v1/ai-sdk/threads/customer-thread/messages")
        .header("authorization", format!("Bearer {token}"))
        .header("origin", "https://app-a.example")
        .body(Body::empty())
        .unwrap();
    let ok_res = router.clone().oneshot(ok_req).await.unwrap();
    assert_eq!(ok_res.status(), StatusCode::OK);

    // C1 + C2 + !C3 (foreign origin) => 403 Forbidden
    let foreign_req = Request::builder()
        .method("GET")
        .uri("/v1/ai-sdk/threads/customer-thread/messages")
        .header("authorization", format!("Bearer {token}"))
        .header("origin", "https://app-b.example")
        .body(Body::empty())
        .unwrap();
    let foreign_res = router.clone().oneshot(foreign_req).await.unwrap();
    assert_eq!(foreign_res.status(), StatusCode::FORBIDDEN);

    // C1 + !C2 (missing Origin, e.g. curl/script replay) => 403 Forbidden
    let missing_req = Request::builder()
        .method("GET")
        .uri("/v1/ai-sdk/threads/customer-thread/messages")
        .header("authorization", format!("Bearer {token}"))
        .body(Body::empty())
        .unwrap();
    let missing_res = router.clone().oneshot(missing_req).await.unwrap();
    assert_eq!(missing_res.status(), StatusCode::FORBIDDEN);

    // Trailing slash mismatch => 403 Forbidden
    let slash_req = Request::builder()
        .method("GET")
        .uri("/v1/ai-sdk/threads/customer-thread/messages")
        .header("authorization", format!("Bearer {token}"))
        .header("origin", "https://app-a.example/")
        .body(Body::empty())
        .unwrap();
    let slash_res = router.oneshot(slash_req).await.unwrap();
    assert_eq!(slash_res.status(), StatusCode::FORBIDDEN);
}

#[test]
fn canonical_browser_origin_validator_enforces_exact_safe_forms() {
    use awaken_authz_enforce::validate_canonical_browser_origin;

    for valid in [
        "https://app.example",
        "https://app.example:8443",
        "https://192.0.2.10",
        "https://[2001:db8::1]:8443",
        "http://localhost",
        "http://localhost:3000",
        "http://127.0.0.1:4173",
        "http://[::1]:5173",
    ] {
        assert!(
            validate_canonical_browser_origin(valid).is_ok(),
            "expected valid origin: {valid}"
        );
    }

    for invalid in [
        "",
        " ",
        "*",
        "https://*",
        "http://app.example",
        "http://192.0.2.10:8080",
        "http://[2001:db8::1]",
        "https://APP.example",
        "https://app.example/",
        "https://app.example/path",
        "https://app.example?q=1",
        "https://app.example#frag",
        "https://user:pass@app.example",
        "https://app.example:443",
        "http://localhost:80",
        "https://app.example:08443",
        "https://[0:0:0:0:0:0:0:1]:5173",
        "ftp://app.example",
    ] {
        assert!(
            validate_canonical_browser_origin(invalid).is_err(),
            "expected invalid origin: {invalid}"
        );
    }
}

/// Decision table DT-AI-SDK-NATIVE-CHAT:
/// C1 `POST /v1/ai-sdk/chat` carries native AI SDK `id` (bound vs foreign vs blank);
/// C2 `GET/HEAD /v1/ai-sdk/chat/{tid}/stream` with `thread.run` vs read-only vs foreign vs `allowed_origin`;
/// C3 AG-UI `POST /v1/ag-ui` sending `id` (not `threadId`) stays strictly rejected (400).
#[tokio::test]
async fn native_ai_sdk_chat_id_and_chat_stream_alias_enforce_binding_and_origin() {
    let token = "native-ai-sdk-chat-token"; // awaken-allow(secret): -- inert test fixture
    let mut g = grant(&["ai-sdk", "ag-ui"], &["thread.run"]);
    g.allowed_origin = Some("https://app.example".to_owned());
    let router = app(authenticator(token, g));

    // C1 bound `id` + matching Origin => 200, rewritten to `threadId: sesn_existing`, `id` removed
    let chat_ok = Request::builder()
        .method("POST")
        .uri("/v1/ai-sdk/chat")
        .header("authorization", format!("Bearer {token}"))
        .header("origin", "https://app.example")
        .header("content-type", "application/json")
        .body(Body::from(
            json!({"id": "customer-thread", "messages": []}).to_string(),
        ))
        .unwrap();
    let res = router.clone().oneshot(chat_ok).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let body = json_body(res).await;
    assert_eq!(body["resolved"], "sesn_existing");
    assert_eq!(body["body"]["threadId"], "sesn_existing");
    assert!(body["body"].get("id").is_none());

    // C1 foreign `id` => 403 Forbidden
    let chat_foreign = Request::builder()
        .method("POST")
        .uri("/v1/ai-sdk/chat")
        .header("authorization", format!("Bearer {token}"))
        .header("origin", "https://app.example")
        .header("content-type", "application/json")
        .body(Body::from(
            json!({"id": "foreign-thread", "messages": []}).to_string(),
        ))
        .unwrap();
    assert_eq!(
        router.clone().oneshot(chat_foreign).await.unwrap().status(),
        StatusCode::FORBIDDEN
    );

    // C3 AG-UI still requires `threadId` / `thread_id` (must not silently accept `id`)
    let ag_ui_id = Request::builder()
        .method("POST")
        .uri("/v1/ag-ui")
        .header("authorization", format!("Bearer {token}"))
        .header("origin", "https://app.example")
        .header("content-type", "application/json")
        .body(Body::from(
            json!({"id": "customer-thread", "messages": []}).to_string(),
        ))
        .unwrap();
    assert_eq!(
        router.clone().oneshot(ag_ui_id).await.unwrap().status(),
        StatusCode::BAD_REQUEST
    );

    // C2 GET & HEAD /v1/ai-sdk/chat/customer-thread/stream with matching Origin => 200 OK
    for method in ["GET", "HEAD"] {
        let req = Request::builder()
            .method(method)
            .uri("/v1/ai-sdk/chat/customer-thread/stream")
            .header("authorization", format!("Bearer {token}"))
            .header("origin", "https://app.example")
            .body(Body::empty())
            .unwrap();
        let res = router.clone().oneshot(req).await.unwrap();
        assert_eq!(res.status(), StatusCode::OK, "native stream {method}");
        if method == "GET" {
            assert_eq!(json_body(res).await["resolved"], "sesn_existing");
        }
    }

    // C2 foreign Origin on /v1/ai-sdk/chat/customer-thread/stream => 403
    let bad_origin = Request::builder()
        .method("GET")
        .uri("/v1/ai-sdk/chat/customer-thread/stream")
        .header("authorization", format!("Bearer {token}"))
        .header("origin", "https://evil.example")
        .body(Body::empty())
        .unwrap();
    assert_eq!(
        router.clone().oneshot(bad_origin).await.unwrap().status(),
        StatusCode::FORBIDDEN
    );

    // C2 read-only grant cannot attach to /v1/ai-sdk/chat/{tid}/stream => 403
    let ro_token = "ro-chat-stream-token"; // awaken-allow(secret): -- inert test fixture
    let ro_router = app(authenticator(
        ro_token,
        grant(&["ai-sdk"], &["thread.messages.read"]),
    ));
    let ro_res = ro_router
        .oneshot(request(
            "GET",
            "/v1/ai-sdk/chat/customer-thread/stream",
            Some(ro_token),
            Value::Null,
        ))
        .await
        .unwrap();
    assert_eq!(ro_res.status(), StatusCode::FORBIDDEN);
}

/// Decision table DT-SUBTHREAD-AUTHZ:
/// C1 flat child thread `sthr_child_1` belongs to the token's authorized `sesn_existing`
/// vs `sthr_other_session` belonging to another Session;
/// C2 operation (`GET /children`, `GET /messages`, `GET /stream`, `DELETE /runs`, `POST /runs|chat|ag-ui`);
/// C3 grant operations (`thread.messages.read` only vs `thread.run + thread.messages.read`);
/// C4 resolver healthy vs unavailable.
/// Effects: E1 owned child read/stream/stop resolve with `ResolvedResourceId=sthr_child_1` and
/// `ResolvedParentSessionId=sesn_existing`; E2 free-form `POST` to child fails closed (403);
/// E3 cross-session child fails closed (403); E4 read-only cannot stream/stop child (403);
/// E5 unavailable resolver returns 503.
#[tokio::test]
async fn flat_child_thread_access_is_fenced_to_bound_session_and_forbids_free_post() {
    use awaken_authz_enforce::SessionChildThreadResolver;

    struct FakeChildResolver {
        fail: bool,
    }
    #[async_trait::async_trait]
    impl SessionChildThreadResolver for FakeChildResolver {
        async fn owns_child_thread(
            &self,
            workspace_id: &str,
            managed_session_id: &str,
            child_thread_id: &str,
        ) -> Result<bool, ApplicationAuthenticationError> {
            if self.fail {
                return Err(ApplicationAuthenticationError::Unavailable);
            }
            Ok(workspace_id == "ws-1"
                && managed_session_id == "sesn_existing"
                && child_thread_id == "sthr_child_1")
        }
    }

    let token = "subthread-app-token"; // awaken-allow(secret): -- inert fixture
    let resolver: Arc<dyn SessionChildThreadResolver> = Arc::new(FakeChildResolver { fail: false });
    let router = app(authenticator(
        token,
        grant(
            &["ai-sdk", "ag-ui"],
            &["thread.run", "thread.messages.read"],
        ),
    ))
    .layer(axum::Extension(resolver.clone()));

    // GET .../children on primary thread succeeds
    for uri in [
        "/v1/ai-sdk/threads/customer-thread/children",
        "/v1/ag-ui/threads/customer-thread/children",
    ] {
        let res = router
            .clone()
            .oneshot(request("GET", uri, Some(token), Value::Null))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK, "children {uri}");
        let body = json_body(res).await;
        assert_eq!(body["resolved"], "sesn_existing");
        assert!(body["parent"].is_null());
    }

    // E1: owned child `sthr_child_1` read/stream/stop resolves child + parent session
    for (method, uri) in [
        ("GET", "/v1/ai-sdk/threads/sthr_child_1/messages"),
        ("GET", "/v1/ai-sdk/threads/sthr_child_1/stream"),
        ("GET", "/v1/ai-sdk/chat/sthr_child_1/stream"),
        ("DELETE", "/v1/ai-sdk/threads/sthr_child_1/runs"),
        ("GET", "/v1/ag-ui/threads/sthr_child_1/messages"),
        ("DELETE", "/v1/ag-ui/threads/sthr_child_1/runs"),
    ] {
        let res = router
            .clone()
            .oneshot(request(method, uri, Some(token), Value::Null))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK, "E1 {method} {uri}");
        let body = json_body(res).await;
        assert_eq!(body["resolved"], "sthr_child_1", "E1 {method} {uri}");
        assert_eq!(body["parent"], "sesn_existing", "E1 {method} {uri}");
    }

    // E2: free-form POST to child thread MUST fail closed with 403
    for (uri, body) in [
        (
            "/v1/ai-sdk/threads/sthr_child_1/runs",
            json!({"messages": []}),
        ),
        (
            "/v1/ai-sdk/chat",
            json!({"id": "sthr_child_1", "messages": []}),
        ),
        (
            "/v1/ag-ui",
            json!({"threadId": "sthr_child_1", "messages": []}),
        ),
    ] {
        let res = router
            .clone()
            .oneshot(request("POST", uri, Some(token), body))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::FORBIDDEN, "E2 POST {uri}");
    }

    // E3: cross-session child `sthr_other_session` rejected with 403 on EVERY verb
    for (method, uri) in [
        ("GET", "/v1/ai-sdk/threads/sthr_other_session/messages"),
        ("GET", "/v1/ai-sdk/threads/sthr_other_session/stream"),
        ("DELETE", "/v1/ai-sdk/threads/sthr_other_session/runs"),
        ("GET", "/v1/ag-ui/threads/sthr_other_session/messages"),
        ("DELETE", "/v1/ag-ui/threads/sthr_other_session/runs"),
    ] {
        let res = router
            .clone()
            .oneshot(request(method, uri, Some(token), Value::Null))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::FORBIDDEN, "E3 {method} {uri}");
    }

    // E4: read-only grant can read child messages/children, but cannot stream or stop child
    let ro_token = "subthread-ro-token"; // awaken-allow(secret): -- inert fixture
    let ro_router = app(authenticator(
        ro_token,
        grant(&["ai-sdk", "ag-ui"], &["thread.messages.read"]),
    ))
    .layer(axum::Extension(resolver));
    assert_eq!(
        ro_router
            .clone()
            .oneshot(request(
                "GET",
                "/v1/ai-sdk/threads/sthr_child_1/messages",
                Some(ro_token),
                Value::Null,
            ))
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
    for (method, uri) in [
        ("GET", "/v1/ai-sdk/threads/sthr_child_1/stream"),
        ("DELETE", "/v1/ai-sdk/threads/sthr_child_1/runs"),
        ("DELETE", "/v1/ag-ui/threads/sthr_child_1/runs"),
    ] {
        assert_eq!(
            ro_router
                .clone()
                .oneshot(request(method, uri, Some(ro_token), Value::Null))
                .await
                .unwrap()
                .status(),
            StatusCode::FORBIDDEN,
            "E4 {method} {uri}"
        );
    }

    // E5: unavailable resolver fails closed with 503 (never 401/200)
    let failing: Arc<dyn SessionChildThreadResolver> = Arc::new(FakeChildResolver { fail: true });
    let fail_router = app(authenticator(
        token,
        grant(&["ai-sdk"], &["thread.messages.read"]),
    ))
    .layer(axum::Extension(failing));
    assert_eq!(
        fail_router
            .oneshot(request(
                "GET",
                "/v1/ai-sdk/threads/sthr_child_1/messages",
                Some(token),
                Value::Null,
            ))
            .await
            .unwrap()
            .status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
}
