//! Raw Streamable-HTTP transport behavior for the MCP router (driven through axum
//! with tower, not the handshake client): malformed/non-JSON-RPC bodies, the
//! notification ack, the initialize session header, stale-session 404, and the
//! GET bearer guard.

use std::sync::Arc;

use async_trait::async_trait;
use awaken_protocol_mcp::{McpExportedTool, McpHttpConfig, McpToolService, StaticExports, router};
use awaken_runtime_contract::resolved::ToolDescriptor;
use awaken_tool_contract::tool::{RawTool, ToolCall, ToolError, ToolOutput};
use axum::body::Body;
use axum::http::{Request, StatusCode};
use serde_json::json;
use tower::ServiceExt;

struct EchoTool;

#[async_trait]
impl RawTool for EchoTool {
    fn id(&self) -> &str {
        "echo"
    }
    async fn invoke(&self, call: ToolCall) -> Result<ToolOutput, ToolError> {
        Ok(ToolOutput::ok(call.call_id, "ok"))
    }
}

fn app(bearer: Option<&str>) -> axum::Router {
    let source = StaticExports::new(vec![McpExportedTool::plain(
        ToolDescriptor::pinned("test", "echo", "echoes", json!({ "type": "object" })),
        Arc::new(EchoTool),
    )]);
    let service = Arc::new(McpToolService::new("raw-test", "0.0.0", Arc::new(source)));
    router(
        service,
        McpHttpConfig {
            path: "/mcp".to_string(),
            bearer_token: bearer.map(str::to_string),
        },
    )
}

fn post(body: &str) -> Request<Body> {
    Request::builder()
        .method("POST")
        .uri("/mcp")
        .header("content-type", "application/json")
        .header("accept", "application/json, text/event-stream")
        .body(Body::from(body.to_string()))
        .unwrap()
}

#[tokio::test]
async fn malformed_json_is_bad_request() {
    let resp = app(None).oneshot(post("{ not json")).await.unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn a_body_without_a_method_is_not_a_jsonrpc_message() {
    let resp = app(None)
        .oneshot(post(r#"{"jsonrpc":"2.0","foo":1}"#))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn missing_or_wrong_jsonrpc_version_is_bad_request() {
    for body in [
        r#"{"id":1,"method":"ping"}"#,
        r#"{"jsonrpc":"1.0","id":1,"method":"ping"}"#,
    ] {
        let response = app(None).oneshot(post(body)).await.unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "body={body}");
    }
}

#[tokio::test]
async fn unsupported_protocol_versions_are_transport_bad_requests() {
    let initialize = app(None)
        .oneshot(post(
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"1900-01-01"}}"#,
        ))
        .await
        .unwrap();
    assert_eq!(initialize.status(), StatusCode::BAD_REQUEST);

    let request = Request::builder()
        .method("POST")
        .uri("/mcp")
        .header("content-type", "application/json")
        .header("accept", "application/json, text/event-stream")
        .header("mcp-protocol-version", "1900-01-01")
        .body(Body::from(
            r#"{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}"#,
        ))
        .unwrap();
    let response = app(None).oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn post_requires_both_json_and_sse_accept_types() {
    for accept in ["application/json", "text/event-stream", "*/*"] {
        let request = Request::builder()
            .method("POST")
            .uri("/mcp")
            .header("content-type", "application/json")
            .header("accept", accept)
            .body(Body::from(
                r#"{"jsonrpc":"2.0","id":1,"method":"ping","params":{}}"#,
            ))
            .unwrap();
        let response = app(None).oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::NOT_ACCEPTABLE, "{accept}");
    }
}

#[tokio::test]
async fn a_notification_is_accepted_with_202() {
    // method, no id → a notification: acknowledged, no body.
    let resp = app(None)
        .oneshot(post(
            r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::ACCEPTED);
}

#[tokio::test]
async fn progress_post_uses_the_shared_accept_preflight() {
    let request = Request::builder()
        .method("POST")
        .uri("/mcp")
        .header("content-type", "application/json")
        .header("accept", "image/png")
        .body(Body::from(
            r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"echo","_meta":{"progressToken":"p"}}}"#,
        ))
        .unwrap();
    let response = app(None).oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::NOT_ACCEPTABLE);
}

#[tokio::test]
async fn get_requires_an_sse_accept_header() {
    let request = Request::builder()
        .method("GET")
        .uri("/mcp")
        .header("accept", "application/json")
        .body(Body::empty())
        .unwrap();
    let response = app(None).oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::NOT_ACCEPTABLE);
}

#[tokio::test]
async fn get_with_sse_accept_is_a_real_standing_stream() {
    let request = Request::builder()
        .method("GET")
        .uri("/mcp")
        .header("accept", "text/event-stream")
        .body(Body::empty())
        .unwrap();
    let response = app(None).oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert!(
        response
            .headers()
            .get("content-type")
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| value.starts_with("text/event-stream"))
    );
    // Do not collect the body: a correct standing stream remains open and is
    // independently proven to deliver list-changed in http_roundtrip.rs.
}

#[tokio::test]
async fn initialize_issues_a_session_header() {
    let resp = app(None)
        .oneshot(post(
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18"}}"#,
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert!(
        resp.headers().contains_key("Mcp-Session-Id"),
        "initialize must issue a session id header"
    );
}

#[tokio::test]
async fn requests_and_notifications_on_an_unknown_session_are_not_found() {
    // H1 request / H2 cancellation notification + unknown connection identity
    // -> 404 before dispatch. A notification cannot bypass session resolution
    // and reach another connection's active request with the same id.
    for body in [
        r#"{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}"#,
        r#"{"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":2}}"#,
    ] {
        let req = Request::builder()
            .method("POST")
            .uri("/mcp")
            .header("content-type", "application/json")
            .header("accept", "application/json, text/event-stream")
            .header("Mcp-Session-Id", "never-opened")
            .body(Body::from(body))
            .unwrap();
        let resp = app(None).oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }
}

#[tokio::test]
async fn delete_tears_down_the_session() {
    let app = app(None);
    // Open a session.
    let init = app
        .clone()
        .oneshot(post(
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18"}}"#,
        ))
        .await
        .unwrap();
    let session = init
        .headers()
        .get("Mcp-Session-Id")
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();

    // Delete it → 204.
    let del = app
        .clone()
        .oneshot(
            Request::builder()
                .method("DELETE")
                .uri("/mcp")
                .header("Mcp-Session-Id", &session)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(del.status(), StatusCode::NO_CONTENT);

    // A call on the torn-down session is now a stale-session 404.
    let call = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/mcp")
                .header("content-type", "application/json")
                .header("accept", "application/json, text/event-stream")
                .header("Mcp-Session-Id", &session)
                .body(Body::from(
                    r#"{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}"#.to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(call.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn the_get_stream_enforces_the_bearer() {
    let req = Request::builder()
        .method("GET")
        .uri("/mcp")
        .body(Body::empty())
        .unwrap();
    let resp = app(Some("secret")).oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn a_post_without_the_bearer_is_unauthorized() {
    // The bearer guard runs before dispatch: an unauthenticated `tools/list`
    // POST is refused (401 + challenge), never executed.
    let resp = app(Some("secret"))
        .oneshot(post(
            r#"{"jsonrpc":"2.0","id":1,"method":"tools/list","params":{}}"#,
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    assert!(
        resp.headers().contains_key("www-authenticate"),
        "a 401 carries the bearer challenge the client's refresh path consumes"
    );
}

#[tokio::test]
async fn a_delete_without_the_bearer_is_unauthorized() {
    // DELETE (session teardown) is guarded too — a caller cannot end a session
    // without presenting the bearer.
    let req = Request::builder()
        .method("DELETE")
        .uri("/mcp")
        .header("Mcp-Session-Id", "whatever")
        .body(Body::empty())
        .unwrap();
    let resp = app(Some("secret")).oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn an_oversized_body_is_rejected() {
    // A POST body beyond axum's default request-body limit (2 MiB) is refused by
    // the extractor before dispatch, bounding memory per request.
    let big = "x".repeat(3 * 1024 * 1024);
    let resp = app(None).oneshot(post(&big)).await.unwrap();
    assert_eq!(resp.status(), StatusCode::PAYLOAD_TOO_LARGE);
}

#[tokio::test]
async fn dropping_sse_post_response_cancels_in_flight_tool() {
    use tokio::sync::Notify;

    struct BlockingTool {
        started: Arc<Notify>,
        cancelled: Arc<Notify>,
    }

    struct CancelSignal(Arc<Notify>);
    impl Drop for CancelSignal {
        fn drop(&mut self) {
            self.0.notify_one();
        }
    }

    #[async_trait]
    impl RawTool for BlockingTool {
        fn id(&self) -> &str {
            "blocking"
        }
        async fn invoke(&self, _call: ToolCall) -> Result<ToolOutput, ToolError> {
            let _guard = CancelSignal(Arc::clone(&self.cancelled));
            self.started.notify_one();
            std::future::pending::<Result<ToolOutput, ToolError>>().await
        }
    }

    let started = Arc::new(Notify::new());
    let cancelled = Arc::new(Notify::new());
    let source = StaticExports::new(vec![McpExportedTool::plain(
        ToolDescriptor::pinned("test", "blocking", "blocks", json!({ "type": "object" })),
        Arc::new(BlockingTool {
            started: Arc::clone(&started),
            cancelled: Arc::clone(&cancelled),
        }),
    )]);
    let service = Arc::new(McpToolService::new(
        "cancel-test",
        "0.0.0",
        Arc::new(source),
    ));
    let app = router(
        service,
        McpHttpConfig {
            path: "/mcp".to_string(),
            bearer_token: None,
        },
    );

    let resp = app
        .oneshot(post(
            r#"{"jsonrpc":"2.0","id":9,"method":"tools/call","params":{"name":"blocking","arguments":{},"_meta":{"progressToken":"p1"}}}"#,
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    tokio::time::timeout(std::time::Duration::from_secs(5), started.notified())
        .await
        .expect("blocking tool started");
    drop(resp);
    tokio::time::timeout(std::time::Duration::from_secs(5), cancelled.notified())
        .await
        .expect("dropping SSE POST response must cancel the in-flight tool task");
}
