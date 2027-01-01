//! Comprehensive test suite for the stateless LLM Gateway (Anthropic + OpenAI).

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use async_trait::async_trait;
use awaken_agent_contract::RedactedString;
use awaken_agent_contract::agent::content::ContentBlock;
use awaken_runtime_contract::runs::scope::WorkspaceScope;
use awaken_sync::LeafLock;
use awaken_time::{UtcTime, WallClock};
use axum::Router;
use axum::body::Body;
use axum::http::{HeaderMap, HeaderValue, Method, Request, StatusCode};
use axum::routing::{get, post};
use bytes::Bytes;
use futures::stream;
use http_body_util::BodyExt as _;
use serde_json::{Value, json};
use tower::ServiceExt as _;

use crate::*;

pub(super) struct ManualClock(AtomicU64);

impl ManualClock {
    pub(super) fn new(now_ms: u64) -> Self {
        Self(AtomicU64::new(now_ms))
    }

    fn advance(&self, duration: std::time::Duration) {
        self.0
            .fetch_add(duration.as_millis() as u64, Ordering::SeqCst);
    }
}

impl WallClock for ManualClock {
    fn now(&self) -> UtcTime {
        UtcTime::from_epoch_ms(self.0.load(Ordering::SeqCst))
    }
}

// ── Test Doubles ──────────────────────────────────────────────────────────── //

#[derive(Debug, Clone)]
struct RecordedUpstreamCall {
    method: Method,
    url: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

type UpstreamResponder =
    Box<dyn Fn(&UpstreamRequest) -> Result<UpstreamResponse, UpstreamError> + Send + Sync>;
type TargetFactory = Box<dyn Fn() -> ResolvedGatewayTarget + Send + Sync>;

struct MockUpstream {
    calls: LeafLock<Vec<RecordedUpstreamCall>>,
    responder: UpstreamResponder,
}

impl MockUpstream {
    fn json_ok(body: Value) -> Arc<Self> {
        let bytes = serde_json::to_vec(&body).unwrap();
        Arc::new(Self {
            calls: LeafLock::new(Vec::new()),
            responder: Box::new(move |_| {
                let mut headers = HeaderMap::new();
                headers.insert("content-type", HeaderValue::from_static("application/json"));
                let chunk = Bytes::from(bytes.clone());
                Ok(UpstreamResponse {
                    status: StatusCode::OK,
                    headers,
                    body: Box::pin(stream::once(async move { Ok(chunk) })),
                })
            }),
        })
    }

    fn with_responder<F>(responder: F) -> Arc<Self>
    where
        F: Fn(&UpstreamRequest) -> Result<UpstreamResponse, UpstreamError> + Send + Sync + 'static,
    {
        Arc::new(Self {
            calls: LeafLock::new(Vec::new()),
            responder: Box::new(responder),
        })
    }

    fn calls(&self) -> Vec<RecordedUpstreamCall> {
        self.calls.lock().clone()
    }
}

#[async_trait]
impl GatewayUpstream for MockUpstream {
    async fn forward(&self, request: UpstreamRequest) -> Result<UpstreamResponse, UpstreamError> {
        self.calls.lock().push(RecordedUpstreamCall {
            method: request.method.clone(),
            url: request.url.clone(),
            headers: request.headers.clone(),
            body: request.body.clone(),
        });
        (self.responder)(&request)
    }
}

struct RecordingUsageSink {
    events: LeafLock<Vec<GatewayUsageEvent>>,
}

impl RecordingUsageSink {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            events: LeafLock::new(Vec::new()),
        })
    }

    fn events(&self) -> Vec<GatewayUsageEvent> {
        self.events.lock().clone()
    }
}

impl GatewayUsageSink for RecordingUsageSink {
    fn record(&self, event: GatewayUsageEvent) {
        self.events.lock().push(event);
    }
}

struct FakeExecutor {
    calls: AtomicUsize,
    response: GatewayChatResponse,
    stream_text_chunks: Vec<String>,
    stream_tool_calls: Vec<(String, String, String)>,
    fail_with: Option<GatewayExecutionError>,
}

impl FakeExecutor {
    fn text(text: &str) -> Arc<Self> {
        Arc::new(Self {
            calls: AtomicUsize::new(0),
            response: GatewayChatResponse {
                blocks: vec![ContentBlock::text(text)],
                usage: Some(GatewayUsageTokens {
                    input_tokens: 15,
                    output_tokens: 9,
                    cache_read_tokens: None,
                    cache_creation_tokens: None,
                }),
                stop_reason: Some(GatewayStopReason::NaturalEnd),
            },
            stream_text_chunks: vec!["Hel".into(), "lo".into()],
            stream_tool_calls: Vec::new(),
            fail_with: None,
        })
    }

    fn tool_call(call_id: &str, tool_id: &str, args: Value) -> Arc<Self> {
        let raw_args = serde_json::to_string(&args).unwrap();
        Arc::new(Self {
            calls: AtomicUsize::new(0),
            response: GatewayChatResponse {
                blocks: vec![ContentBlock::tool_use(call_id, tool_id, args)],
                usage: Some(GatewayUsageTokens {
                    input_tokens: 20,
                    output_tokens: 11,
                    cache_read_tokens: None,
                    cache_creation_tokens: None,
                }),
                stop_reason: Some(GatewayStopReason::ToolUse),
            },
            stream_text_chunks: Vec::new(),
            stream_tool_calls: vec![(call_id.into(), tool_id.into(), raw_args)],
            fail_with: None,
        })
    }

    fn call_count(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl GatewayCrossDialectExecutor for FakeExecutor {
    async fn infer(
        &self,
        _request: GatewayChatRequest,
    ) -> Result<GatewayChatResponse, GatewayExecutionError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if let Some(err) = &self.fail_with {
            return Err(err.clone());
        }
        Ok(self.response.clone())
    }

    async fn infer_streaming(
        &self,
        _request: GatewayChatRequest,
        sink: &dyn GatewayStreamSink,
    ) -> Result<GatewayChatResponse, GatewayExecutionError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        for chunk in &self.stream_text_chunks {
            sink.on_text(chunk).await;
        }
        for (call_id, tool_id, args) in &self.stream_tool_calls {
            sink.on_tool_call_delta(call_id, tool_id, args).await;
        }
        Ok(self.response.clone())
    }
}

struct TestResolver {
    targets: HashMap<String, TargetFactory>,
    models: Vec<GatewayModelEntry>,
    resolve_calls: AtomicUsize,
}

impl TestResolver {
    fn new() -> Self {
        Self {
            targets: HashMap::new(),
            models: Vec::new(),
            resolve_calls: AtomicUsize::new(0),
        }
    }

    fn with_target<F>(mut self, public_id: &str, f: F) -> Self
    where
        F: Fn() -> ResolvedGatewayTarget + Send + Sync + 'static,
    {
        self.targets.insert(public_id.to_string(), Box::new(f));
        self
    }

    fn with_model_entry(mut self, entry: GatewayModelEntry) -> Self {
        self.models.push(entry);
        self
    }

    fn resolve_count(&self) -> usize {
        self.resolve_calls.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl LlmGatewayTargetResolver for TestResolver {
    async fn resolve_target(
        &self,
        _workspace_id: &str,
        requested_model: &str,
        _inbound_dialect: InboundDialect,
    ) -> Result<ResolvedGatewayTarget, GatewayResolveError> {
        self.resolve_calls.fetch_add(1, Ordering::SeqCst);
        self.targets
            .get(requested_model)
            .map(|build| build())
            .ok_or_else(|| GatewayResolveError::ModelNotFound(requested_model.to_string()))
    }

    async fn list_models(
        &self,
        _workspace_id: &str,
    ) -> Result<Vec<GatewayModelEntry>, GatewayResolveError> {
        Ok(self.models.clone())
    }
}

fn with_ws(app: Router, ws: &str) -> Router {
    let ws = ws.to_string();
    app.layer(axum::middleware::from_fn(
        move |mut req: Request<Body>, next: axum::middleware::Next| {
            let ws = ws.clone();
            async move {
                if req.extensions().get::<WorkspaceScope>().is_none() {
                    req.extensions_mut().insert(WorkspaceScope(ws));
                }
                next.run(req).await
            }
        },
    ))
}

async fn read_json(resp: axum::response::Response) -> (StatusCode, HeaderMap, Value) {
    let status = resp.status();
    let headers = resp.headers().clone();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    let json = serde_json::from_slice(&bytes)
        .unwrap_or_else(|_| json!({ "raw": String::from_utf8_lossy(&bytes) }));
    (status, headers, json)
}

async fn read_text(resp: axum::response::Response) -> (StatusCode, HeaderMap, String) {
    let status = resp.status();
    let headers = resp.headers().clone();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    (status, headers, String::from_utf8_lossy(&bytes).to_string())
}

// ── T1: Same-Dialect Passthrough ──────────────────────────────────────────── //

#[tokio::test]
async fn anthropic_messages_passthrough_strips_caller_auth_rewrites_model_and_records_usage() {
    let upstream = MockUpstream::json_ok(json!({
        "id": "msg_upstream_1",
        "type": "message",
        "role": "assistant",
        "model": "claude-sonnet-4-5-20250929",
        "content": [{ "type": "text", "text": "hello from claude" }],
        "stop_reason": "end_turn",
        "usage": {
            "input_tokens": 120,
            "output_tokens": 45,
            "cache_read_input_tokens": 30
        }
    }));
    let sink = RecordingUsageSink::new();
    let resolver =
        Arc::new(
            TestResolver::new().with_target("claude-sonnet-4-5", || ResolvedGatewayTarget {
                public_model_id: "claude-sonnet-4-5".into(),
                upstream_model: "claude-sonnet-4-5-20250929".into(),
                provider_id: "anthropic".into(),
                upstream_dialect: UpstreamDialect::AnthropicMessages,
                passthrough: Some(PassthroughEndpoint {
                    base_url: "https://api.anthropic.com".into(),
                    auth: UpstreamAuth::AnthropicApiKey(RedactedString::new(
                        "sk-ant-upstream-secret",
                    )),
                    extra_headers: Vec::new(),
                    allow_loopback: false,
                    allow_private_http: false,
                }),
                executor: None,
            }),
        );
    let state = GatewayState::new(resolver, Arc::new(ManualClock::new(1_700_000_000_000)))
        .with_upstream(upstream.clone())
        .with_usage_sink(sink.clone());
    let app = with_ws(router(state), "ws_alpha");

    let req = Request::builder()
        .method(Method::POST)
        .uri("/v1/messages")
        .header("content-type", "application/json")
        .header("x-api-key", "sk-awaken-caller-secret")
        .header("authorization", "Bearer sk-awaken-caller-bearer")
        .header("cookie", "session=secret-cookie")
        .header("anthropic-beta", "prompt-caching-2024-07-31")
        .body(Body::from(
            serde_json::to_vec(&json!({
                "model": "claude-sonnet-4-5",
                "max_tokens": 128,
                "messages": [{ "role": "user", "content": "hi" }]
            }))
            .unwrap(),
        ))
        .unwrap();

    let (status, headers, body) = read_json(app.oneshot(req).await.unwrap()).await;
    assert_eq!(status, StatusCode::OK);
    assert!(headers.contains_key("request-id"));
    assert_eq!(body["content"][0]["text"], "hello from claude");

    let calls = upstream.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].method, Method::POST);
    assert_eq!(calls[0].url, "https://api.anthropic.com/v1/messages");
    let forwarded_body: Value = serde_json::from_slice(&calls[0].body).unwrap();
    assert_eq!(forwarded_body["model"], "claude-sonnet-4-5-20250929");
    // Caller secrets must NEVER appear in upstream headers.
    for (k, v) in &calls[0].headers {
        assert!(
            !v.contains("sk-awaken-caller"),
            "caller secret leaked in header {k}"
        );
        assert_ne!(k, "cookie");
        assert_ne!(k, "authorization");
    }
    assert!(
        calls[0]
            .headers
            .iter()
            .any(|(k, v)| k == "x-api-key" && v == "sk-ant-upstream-secret")
    );
    assert!(
        calls[0]
            .headers
            .iter()
            .any(|(k, v)| k == "anthropic-version" && v == "2023-06-01")
    );
    assert!(
        calls[0]
            .headers
            .iter()
            .any(|(k, v)| k == "anthropic-beta" && v == "prompt-caching-2024-07-31")
    );

    let events = sink.events();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].workspace_id, "ws_alpha");
    assert!(events[0].passthrough);
    assert_eq!(
        events[0].usage,
        Some(GatewayUsageTokens {
            input_tokens: 120,
            output_tokens: 45,
            cache_read_tokens: Some(30),
            cache_creation_tokens: None,
        })
    );
}

#[tokio::test]
async fn anthropic_count_tokens_passthrough_and_fail_closed_on_non_anthropic_upstream() {
    let upstream = MockUpstream::json_ok(json!({ "input_tokens": 42 }));
    let resolver = Arc::new(
        TestResolver::new()
            .with_target("claude-sonnet-4-5", || ResolvedGatewayTarget {
                public_model_id: "claude-sonnet-4-5".into(),
                upstream_model: "claude-sonnet-4-5".into(),
                provider_id: "anthropic".into(),
                upstream_dialect: UpstreamDialect::AnthropicMessages,
                passthrough: Some(PassthroughEndpoint {
                    base_url: "https://api.anthropic.com/v1".into(),
                    auth: UpstreamAuth::AnthropicApiKey(RedactedString::new("sk-ant-up")),
                    extra_headers: Vec::new(),
                    allow_loopback: false,
                    allow_private_http: false,
                }),
                executor: None,
            })
            .with_target("gpt-4.1", || ResolvedGatewayTarget {
                public_model_id: "gpt-4.1".into(),
                upstream_model: "gpt-4.1".into(),
                provider_id: "openai".into(),
                upstream_dialect: UpstreamDialect::OpenAiChat,
                passthrough: None,
                executor: Some(FakeExecutor::text("unused")),
            }),
    );
    let state = GatewayState::new(resolver, Arc::new(ManualClock::new(1_700_000_000_000)))
        .with_upstream(upstream.clone());
    let app = with_ws(router(state), "ws_alpha");

    // 1. Anthropic upstream succeeds.
    let ok_req = Request::builder()
        .method(Method::POST)
        .uri("/v1/messages/count_tokens")
        .body(Body::from(
            serde_json::to_vec(&json!({
                "model": "claude-sonnet-4-5",
                "messages": [{ "role": "user", "content": "count me" }]
            }))
            .unwrap(),
        ))
        .unwrap();
    let (status, _, body) = read_json(app.clone().oneshot(ok_req).await.unwrap()).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["input_tokens"], 42);
    assert_eq!(
        upstream.calls()[0].url,
        "https://api.anthropic.com/v1/messages/count_tokens"
    );

    // 2. Non-Anthropic upstream fails closed (400, no fabricated count, 0 extra upstream calls).
    let bad_req = Request::builder()
        .method(Method::POST)
        .uri("/v1/messages/count_tokens")
        .body(Body::from(
            serde_json::to_vec(&json!({
                "model": "gpt-4.1",
                "messages": [{ "role": "user", "content": "count me" }]
            }))
            .unwrap(),
        ))
        .unwrap();
    let (status, _, body) = read_json(app.oneshot(bad_req).await.unwrap()).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["type"], "error");
    assert_eq!(body["error"]["type"], "invalid_request_error");
    assert_eq!(upstream.calls().len(), 1);
}

#[tokio::test]
async fn openai_chat_and_responses_passthrough_streaming_and_upstream_error_preservation() {
    let upstream = MockUpstream::with_responder(|req| {
        if req.url.ends_with("/chat/completions") {
            let mut headers = HeaderMap::new();
            headers.insert(
                "content-type",
                HeaderValue::from_static("text/event-stream; charset=utf-8"),
            );
            let sse = concat!(
                "data: {\"id\":\"chatcmpl-1\",\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\n",
                "data: {\"id\":\"chatcmpl-1\",\"choices\":[],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":5}}\n\n",
                "data: [DONE]\n\n"
            );
            Ok(UpstreamResponse {
                status: StatusCode::OK,
                headers,
                body: Box::pin(stream::once(async move { Ok(Bytes::from(sse)) })),
            })
        } else {
            let mut headers = HeaderMap::new();
            headers.insert("content-type", HeaderValue::from_static("application/json"));
            headers.insert("retry-after", HeaderValue::from_static("12"));
            let body = serde_json::to_vec(&json!({
                "error": { "message": "rate limit reached", "type": "rate_limit_error" }
            }))
            .unwrap();
            Ok(UpstreamResponse {
                status: StatusCode::TOO_MANY_REQUESTS,
                headers,
                body: Box::pin(stream::once(async move { Ok(Bytes::from(body)) })),
            })
        }
    });
    let sink = RecordingUsageSink::new();
    let resolver = Arc::new(
        TestResolver::new()
            .with_target("gpt-4.1", || ResolvedGatewayTarget {
                public_model_id: "gpt-4.1".into(),
                upstream_model: "gpt-4.1".into(),
                provider_id: "openai".into(),
                upstream_dialect: UpstreamDialect::OpenAiChat,
                passthrough: Some(PassthroughEndpoint {
                    base_url: "https://api.openai.com/v1".into(),
                    auth: UpstreamAuth::Bearer(RedactedString::new("sk-openai-upstream")),
                    extra_headers: Vec::new(),
                    allow_loopback: false,
                    allow_private_http: false,
                }),
                executor: None,
            })
            .with_target("gpt-5", || ResolvedGatewayTarget {
                public_model_id: "gpt-5".into(),
                upstream_model: "gpt-5".into(),
                provider_id: "openai".into(),
                upstream_dialect: UpstreamDialect::OpenAiResponses,
                passthrough: Some(PassthroughEndpoint {
                    base_url: "https://api.openai.com/v1".into(),
                    auth: UpstreamAuth::Bearer(RedactedString::new("sk-openai-upstream")),
                    extra_headers: Vec::new(),
                    allow_loopback: false,
                    allow_private_http: false,
                }),
                executor: None,
            }),
    );
    let state = GatewayState::new(resolver, Arc::new(ManualClock::new(1_700_000_000_000)))
        .with_upstream(upstream.clone())
        .with_usage_sink(sink.clone());
    let app = with_ws(router(state), "ws_alpha");

    // Streaming chat completions passthrough
    let req = Request::builder()
        .method(Method::POST)
        .uri("/v1/openai/chat/completions")
        .header("authorization", "Bearer sk-awaken-caller")
        .body(Body::from(
            serde_json::to_vec(&json!({
                "model": "gpt-4.1",
                "stream": true,
                "messages": [{ "role": "user", "content": "hi" }]
            }))
            .unwrap(),
        ))
        .unwrap();
    let (status, headers, sse_text) = read_text(app.clone().oneshot(req).await.unwrap()).await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        headers
            .get("content-type")
            .unwrap()
            .to_str()
            .unwrap()
            .starts_with("text/event-stream")
    );
    assert!(sse_text.contains("data: [DONE]"));
    assert_eq!(sink.events().len(), 1);
    assert!(sink.events()[0].streaming);
    assert_eq!(
        sink.events()[0].usage,
        Some(GatewayUsageTokens {
            input_tokens: 10,
            output_tokens: 5,
            cache_read_tokens: None,
            cache_creation_tokens: None,
        })
    );

    // Upstream 429 on /v1/responses preserves status + retry-after without secret leak.
    let err_req = Request::builder()
        .method(Method::POST)
        .uri("/v1/responses")
        .body(Body::from(
            serde_json::to_vec(&json!({ "model": "gpt-5", "input": "hello" })).unwrap(),
        ))
        .unwrap();
    let (status, headers, body) = read_json(app.oneshot(err_req).await.unwrap()).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(headers.get("retry-after").unwrap(), "12");
    assert_eq!(body["error"]["type"], "rate_limit_error");
}

// ── T2: Cross-Dialect Translation + Fail-Closed Matrix ───────────────────── //

#[tokio::test]
async fn cross_dialect_anthropic_to_openai_non_streaming_tool_use_and_streaming_sse() {
    let tool_exec = FakeExecutor::tool_call("call_1", "get_weather", json!({ "city": "Tokyo" }));
    let text_exec = FakeExecutor::text("Hello");
    let sink = RecordingUsageSink::new();
    let resolver = Arc::new(
        TestResolver::new()
            .with_target("gpt-tool", {
                let exec = tool_exec.clone();
                move || ResolvedGatewayTarget {
                    public_model_id: "gpt-tool".into(),
                    upstream_model: "gpt-4.1".into(),
                    provider_id: "openai".into(),
                    upstream_dialect: UpstreamDialect::OpenAiChat,
                    passthrough: None,
                    executor: Some(exec.clone()),
                }
            })
            .with_target("gpt-stream", {
                let exec = text_exec.clone();
                move || ResolvedGatewayTarget {
                    public_model_id: "gpt-stream".into(),
                    upstream_model: "gpt-4.1".into(),
                    provider_id: "openai".into(),
                    upstream_dialect: UpstreamDialect::OpenAiChat,
                    passthrough: None,
                    executor: Some(exec.clone()),
                }
            }),
    );
    let state = GatewayState::new(resolver, Arc::new(ManualClock::new(1_700_000_000_000)))
        .with_usage_sink(sink.clone());
    let app = with_ws(router(state), "ws_alpha");

    // Non-streaming tool call translation
    let req = Request::builder()
        .method(Method::POST)
        .uri("/v1/messages")
        .body(Body::from(
            serde_json::to_vec(&json!({
                "model": "gpt-tool",
                "max_tokens": 128,
                "system": "Be helpful",
                "tools": [{
                    "name": "get_weather",
                    "description": "Fetch weather",
                    "input_schema": { "type": "object", "properties": { "city": { "type": "string" } } }
                }],
                "messages": [{ "role": "user", "content": "Weather in Tokyo?" }]
            }))
            .unwrap(),
        ))
        .unwrap();
    let (status, _, body) = read_json(app.clone().oneshot(req).await.unwrap()).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["type"], "message");
    assert_eq!(body["stop_reason"], "tool_use");
    assert_eq!(body["content"][0]["type"], "tool_use");
    assert_eq!(body["content"][0]["name"], "get_weather");
    assert_eq!(body["content"][0]["input"]["city"], "Tokyo");
    assert_eq!(tool_exec.call_count(), 1);

    // Streaming SSE translation
    let stream_req = Request::builder()
        .method(Method::POST)
        .uri("/v1/messages")
        .body(Body::from(
            serde_json::to_vec(&json!({
                "model": "gpt-stream",
                "max_tokens": 128,
                "stream": true,
                "messages": [{ "role": "user", "content": "Say hello" }]
            }))
            .unwrap(),
        ))
        .unwrap();
    let (status, headers, sse) = read_text(app.oneshot(stream_req).await.unwrap()).await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        headers
            .get("content-type")
            .unwrap()
            .to_str()
            .unwrap()
            .contains("text/event-stream")
    );
    assert!(sse.contains("event: message_start"));
    assert!(sse.contains("event: content_block_start"));
    assert!(sse.contains("\"text_delta\""));
    assert!(sse.contains("event: content_block_stop"));
    assert!(sse.contains("event: message_delta"));
    assert!(sse.contains("event: message_stop"));
    assert_eq!(sink.events().len(), 2);
    assert!(!sink.events()[0].passthrough);
    assert!(!sink.events()[1].passthrough);
}

#[tokio::test]
async fn cross_dialect_openai_chat_and_responses_to_anthropic_streaming_and_non_streaming() {
    let exec = FakeExecutor::text("Hello");
    let resolver = Arc::new(TestResolver::new().with_target("claude-sonnet-4-5", {
        let exec = exec.clone();
        move || ResolvedGatewayTarget {
            public_model_id: "claude-sonnet-4-5".into(),
            upstream_model: "claude-sonnet-4-5".into(),
            provider_id: "anthropic".into(),
            upstream_dialect: UpstreamDialect::AnthropicMessages,
            passthrough: None,
            executor: Some(exec.clone()),
        }
    }));
    let state = GatewayState::new(resolver, Arc::new(ManualClock::new(1_700_000_000_000)));
    let app = with_ws(router(state), "ws_alpha");

    // 1. OpenAI Chat non-streaming -> Anthropic
    let chat_req = Request::builder()
        .method(Method::POST)
        .uri("/v1/openai/chat/completions")
        .body(Body::from(
            serde_json::to_vec(&json!({
                "model": "claude-sonnet-4-5",
                "messages": [{ "role": "user", "content": "hi" }]
            }))
            .unwrap(),
        ))
        .unwrap();
    let (status, _, body) = read_json(app.clone().oneshot(chat_req).await.unwrap()).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["object"], "chat.completion");
    assert_eq!(body["choices"][0]["message"]["content"], "Hello");
    assert_eq!(body["usage"]["total_tokens"], 24);

    // 2. OpenAI Chat streaming -> Anthropic
    let chat_stream = Request::builder()
        .method(Method::POST)
        .uri("/v1/chat/completions")
        .body(Body::from(
            serde_json::to_vec(&json!({
                "model": "claude-sonnet-4-5",
                "stream": true,
                "messages": [{ "role": "user", "content": "hi" }]
            }))
            .unwrap(),
        ))
        .unwrap();
    let (status, _, sse) = read_text(app.clone().oneshot(chat_stream).await.unwrap()).await;
    assert_eq!(status, StatusCode::OK);
    assert!(sse.contains("chat.completion.chunk"));
    assert!(sse.contains("data: [DONE]"));

    // 3. OpenAI Responses non-streaming -> Anthropic
    let resp_req = Request::builder()
        .method(Method::POST)
        .uri("/v1/openai/responses")
        .body(Body::from(
            serde_json::to_vec(&json!({
                "model": "claude-sonnet-4-5",
                "instructions": "Be brief",
                "input": "hi"
            }))
            .unwrap(),
        ))
        .unwrap();
    let (status, _, body) = read_json(app.clone().oneshot(resp_req).await.unwrap()).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["object"], "response");
    assert_eq!(body["output"][0]["content"][0]["text"], "Hello");

    // 4. OpenAI Responses streaming -> Anthropic
    let resp_stream = Request::builder()
        .method(Method::POST)
        .uri("/v1/openai/responses")
        .body(Body::from(
            serde_json::to_vec(&json!({
                "model": "claude-sonnet-4-5",
                "stream": true,
                "input": "hi"
            }))
            .unwrap(),
        ))
        .unwrap();
    let (status, _, sse) = read_text(app.oneshot(resp_stream).await.unwrap()).await;
    assert_eq!(status, StatusCode::OK);
    assert!(sse.contains("event: response.created"));
    assert!(sse.contains("event: response.output_text.delta"));
    assert!(sse.contains("event: response.completed"));
}

#[tokio::test]
async fn cross_dialect_fails_closed_400_on_unsupported_dialect_specific_features() {
    let exec = FakeExecutor::text("must not run");
    let resolver = Arc::new(
        TestResolver::new()
            .with_target("gpt-4.1", {
                let exec = exec.clone();
                move || ResolvedGatewayTarget {
                    public_model_id: "gpt-4.1".into(),
                    upstream_model: "gpt-4.1".into(),
                    provider_id: "openai".into(),
                    upstream_dialect: UpstreamDialect::OpenAiChat,
                    passthrough: None,
                    executor: Some(exec.clone()),
                }
            })
            .with_target("claude-sonnet-4-5", {
                let exec = exec.clone();
                move || ResolvedGatewayTarget {
                    public_model_id: "claude-sonnet-4-5".into(),
                    upstream_model: "claude-sonnet-4-5".into(),
                    provider_id: "anthropic".into(),
                    upstream_dialect: UpstreamDialect::AnthropicMessages,
                    passthrough: None,
                    executor: Some(exec.clone()),
                }
            }),
    );
    let state = GatewayState::new(resolver, Arc::new(ManualClock::new(1_700_000_000_000)));
    let app = with_ws(router(state), "ws_alpha");

    let cases: &[(&str, Value)] = &[
        (
            "/v1/messages",
            json!({
                "model": "gpt-4.1",
                "max_tokens": 64,
                "mcp_servers": [{ "url": "https://mcp.example" }],
                "messages": [{ "role": "user", "content": "hi" }]
            }),
        ),
        (
            "/v1/messages",
            json!({
                "model": "gpt-4.1",
                "max_tokens": 64,
                "container": "cntr_1",
                "messages": [{ "role": "user", "content": "hi" }]
            }),
        ),
        (
            "/v1/messages",
            json!({
                "model": "gpt-4.1",
                "max_tokens": 64,
                "tools": [{ "type": "web_search_20250305", "name": "web_search" }],
                "messages": [{ "role": "user", "content": "hi" }]
            }),
        ),
        (
            "/v1/openai/chat/completions",
            json!({
                "model": "claude-sonnet-4-5",
                "n": 2,
                "messages": [{ "role": "user", "content": "hi" }]
            }),
        ),
        (
            "/v1/openai/chat/completions",
            json!({
                "model": "claude-sonnet-4-5",
                "audio": { "voice": "alloy", "format": "wav" },
                "messages": [{ "role": "user", "content": "hi" }]
            }),
        ),
        (
            "/v1/openai/responses",
            json!({
                "model": "claude-sonnet-4-5",
                "previous_response_id": "resp_prev",
                "input": "hi"
            }),
        ),
        (
            "/v1/openai/responses",
            json!({
                "model": "claude-sonnet-4-5",
                "tools": [{ "type": "web_search_preview" }],
                "input": "hi"
            }),
        ),
    ];

    for (path, payload) in cases {
        let req = Request::builder()
            .method(Method::POST)
            .uri(*path)
            .body(Body::from(serde_json::to_vec(payload).unwrap()))
            .unwrap();
        let (status, _, body) = read_json(app.clone().oneshot(req).await.unwrap()).await;
        assert_eq!(
            status,
            StatusCode::BAD_REQUEST,
            "path={path} payload={payload} body={body}"
        );
    }
    assert_eq!(
        exec.call_count(),
        0,
        "no unsupported request may reach executor"
    );
}

// ── T3: Security & Abuse Negative Controls ────────────────────────────────── //

#[tokio::test]
async fn non_llm_acp_and_a2a_selectors_rejected_400_with_zero_resolver_or_upstream_calls() {
    let resolver = Arc::new(TestResolver::new());
    let upstream = MockUpstream::json_ok(json!({}));
    let state = GatewayState::new(
        resolver.clone(),
        Arc::new(ManualClock::new(1_700_000_000_000)),
    )
    .with_upstream(upstream.clone());
    let app = with_ws(router(state), "ws_alpha");

    for selector in [
        "acp:agy",
        "acp:claude",
        "executor=acp:codex",
        "claude-sonnet;executor=acp:claude",
        "a2a:https://remote.example/agent",
        "executor=a2a:https://remote.example/agent",
    ] {
        for (path, payload) in [
            (
                "/v1/messages",
                json!({ "model": selector, "max_tokens": 64, "messages": [{ "role": "user", "content": "hi" }] }),
            ),
            (
                "/v1/openai/chat/completions",
                json!({ "model": selector, "messages": [{ "role": "user", "content": "hi" }] }),
            ),
            (
                "/v1/openai/responses",
                json!({ "model": selector, "input": "hi" }),
            ),
        ] {
            let req = Request::builder()
                .method(Method::POST)
                .uri(path)
                .body(Body::from(serde_json::to_vec(&payload).unwrap()))
                .unwrap();
            let (status, _, body) = read_json(app.clone().oneshot(req).await.unwrap()).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{path} {selector}: {body}");
        }
    }
    assert_eq!(resolver.resolve_count(), 0);
    assert!(upstream.calls().is_empty());
}

#[test]
fn ssrf_validation_and_upstream_path_joining_boundaries() {
    // SSRF negative controls with allow_private_http=false (strict HTTPS + global-IP-only)
    assert!(
        validate_upstream_target("http://169.254.169.254/latest/meta-data", false, false).is_err()
    );
    assert!(
        validate_upstream_target("http://169.254.169.254/latest/meta-data", true, false).is_err()
    );
    assert!(validate_upstream_target("https://10.0.0.1/v1/messages", false, false).is_err());
    assert!(validate_upstream_target("https://10.0.0.1/v1/messages", true, false).is_err());
    assert!(
        validate_upstream_target("http://10.0.10.16:18080/v1/chat/completions", false, false)
            .is_err()
    );
    assert!(
        validate_upstream_target("http://172.30.0.1:18080/v1/chat/completions", false, false)
            .is_err()
    );
    assert!(
        validate_upstream_target("http://1.1.1.16:18080/v1/chat/completions", false, false)
            .is_err()
    );
    assert!(validate_upstream_target("http://127.0.0.1:8080/v1/messages", false, false).is_err());
    assert!(validate_upstream_target("https://localhost/v1/messages", false, false).is_err());
    // Explicit loopback allowed only when allow_loopback=true
    assert!(
        validate_upstream_target("http://127.0.0.1:11434/v1/chat/completions", true, false).is_ok()
    );
    assert!(
        validate_upstream_target(
            "http://user:pass@127.0.0.1:11434/v1/chat/completions",
            true,
            false
        )
        .is_err()
    );
    assert!(
        validate_upstream_target("https://api.anthropic.com/v1/messages", false, false).is_ok()
    );

    // Self-hosted/local opt-in: allow_private_http=true permits private/LAN HTTP & HTTPS
    for allowed in [
        "http://10.0.10.16:18080/v1/chat/completions",
        "http://172.30.0.1:18080/v1/chat/completions",
        "http://192.168.1.50:8000/v1/chat/completions",
        "http://1.1.1.16:18080/v1/chat/completions",
        "http://host.docker.internal:18080/v1/chat/completions",
        "https://10.0.10.16:8443/v1/chat/completions",
        "http://127.0.0.1:11434/v1/chat/completions",
        "http://[::1]:11434/v1/chat/completions",
        "http://[fd00::1]:8000/v1/chat/completions",
        "https://api.openai.com/v1/chat/completions",
    ] {
        assert!(
            validate_upstream_target(allowed, false, true).is_ok(),
            "expected allow_private_http=true to permit {allowed}"
        );
    }

    // Even with allow_private_http=true, metadata, link-local, zero-network, multicast,
    // broadcast, embedded userinfo, and non-HTTP(S) schemes MUST remain strictly blocked.
    for blocked in [
        "http://169.254.169.254/latest/meta-data",
        "http://169.254.0.1:8080/v1/chat/completions",
        "http://[fe80::1]:8080/v1/chat/completions",
        "http://[::ffff:169.254.169.254]/latest/meta-data",
        "http://metadata.google.internal/computeMetadata/v1",
        "http://100.100.100.200/latest/meta-data",
        "http://[fd00:ec2::254]/latest/meta-data",
        "http://0.0.0.0:18080/v1",
        "http://0.1.2.3:18080/v1",
        "http://[::]:18080/v1",
        "http://[::ffff:0.0.0.0]:18080/v1",
        "http://224.0.0.1:18080/v1",
        "http://[ff02::1]:18080/v1",
        "http://255.255.255.255:18080/v1",
        "file:///etc/passwd",
        "ftp://10.0.10.16:18080/v1",
        "gopher://10.0.10.16:18080/v1",
        "http://user:pass@10.0.10.16:18080/v1",
        "http://user@10.0.10.16:18080/v1",
    ] {
        assert!(
            validate_upstream_target(blocked, true, true).is_err(),
            "expected allow_private_http=true to block {blocked}"
        );
    }

    // Path joining without duplicate /v1
    assert_eq!(
        join_upstream_path("https://api.anthropic.com", "/v1/messages"),
        "https://api.anthropic.com/v1/messages"
    );
    assert_eq!(
        join_upstream_path("https://api.anthropic.com/", "/v1/messages"),
        "https://api.anthropic.com/v1/messages"
    );
    assert_eq!(
        join_upstream_path("https://api.anthropic.com/v1", "/v1/messages"),
        "https://api.anthropic.com/v1/messages"
    );
    assert_eq!(
        join_upstream_path("https://proxy.example/custom/v1/", "/v1/chat/completions"),
        "https://proxy.example/custom/v1/chat/completions"
    );
}

#[tokio::test]
async fn passthrough_policy_denied_returns_actionable_502_without_leaking_secret() {
    let resolver =
        Arc::new(
            TestResolver::new().with_target("qwen-vllm", || ResolvedGatewayTarget {
                public_model_id: "qwen-vllm".into(),
                upstream_model: "qwen-vllm".into(),
                provider_id: "vllm".into(),
                upstream_dialect: UpstreamDialect::OpenAiChat,
                passthrough: Some(PassthroughEndpoint {
                    base_url: "http://10.0.10.16:18080/v1".into(),
                    auth: UpstreamAuth::Bearer(RedactedString::new("sk-vllm-super-secret-token")),
                    extra_headers: Vec::new(),
                    allow_loopback: false,
                    allow_private_http: false,
                }),
                executor: None,
            }),
        );
    let state = GatewayState::new(resolver, Arc::new(ManualClock::new(1_700_000_000_000)));
    let app = with_ws(router(state), "ws_alpha");

    let req = Request::builder()
        .method(Method::POST)
        .uri("/v1/openai/chat/completions")
        .body(Body::from(
            serde_json::to_vec(&json!({
                "model": "qwen-vllm",
                "messages": [{ "role": "user", "content": "ping" }]
            }))
            .unwrap(),
        ))
        .unwrap();
    let (status, _, body) = read_json(app.oneshot(req).await.unwrap()).await;
    assert_eq!(status, StatusCode::BAD_GATEWAY);
    assert_eq!(body["error"]["type"], "api_error");
    assert_eq!(body["error"]["code"], "upstream_policy_denied");
    let message = body["error"]["message"].as_str().unwrap_or("");
    assert!(
        message.contains("egress policy"),
        "expected actionable egress policy diagnostic, got: {message}"
    );
    assert!(
        !body.to_string().contains("sk-vllm-super-secret-token"),
        "502 error response must never leak upstream credentials"
    );
}

#[tokio::test]
async fn non_streaming_response_exceeding_32_mib_cap_is_rejected_with_502() {
    let oversized = vec![b'a'; MAX_NON_STREAMING_RESPONSE_BYTES + 1];
    let upstream = MockUpstream::with_responder(move |_| {
        let mut headers = HeaderMap::new();
        headers.insert("content-type", HeaderValue::from_static("application/json"));
        let bytes = Bytes::from(oversized.clone());
        Ok(UpstreamResponse {
            status: StatusCode::OK,
            headers,
            body: Box::pin(stream::once(async move { Ok(bytes) })),
        })
    });
    let resolver =
        Arc::new(
            TestResolver::new().with_target("claude-sonnet-4-5", || ResolvedGatewayTarget {
                public_model_id: "claude-sonnet-4-5".into(),
                upstream_model: "claude-sonnet-4-5".into(),
                provider_id: "anthropic".into(),
                upstream_dialect: UpstreamDialect::AnthropicMessages,
                passthrough: Some(PassthroughEndpoint {
                    base_url: "https://api.anthropic.com".into(),
                    auth: UpstreamAuth::AnthropicApiKey(RedactedString::new("sk-ant-up")),
                    extra_headers: Vec::new(),
                    allow_loopback: false,
                    allow_private_http: false,
                }),
                executor: None,
            }),
        );
    let state = GatewayState::new(resolver, Arc::new(ManualClock::new(1_700_000_000_000)))
        .with_upstream(upstream);
    let app = with_ws(router(state), "ws_alpha");

    let req = Request::builder()
        .method(Method::POST)
        .uri("/v1/messages")
        .body(Body::from(
            serde_json::to_vec(&json!({
                "model": "claude-sonnet-4-5",
                "max_tokens": 64,
                "messages": [{ "role": "user", "content": "hi" }]
            }))
            .unwrap(),
        ))
        .unwrap();
    let (status, _, body) = read_json(app.oneshot(req).await.unwrap()).await;
    assert_eq!(status, StatusCode::BAD_GATEWAY);
    assert_eq!(body["error"]["type"], "api_error");
}

// ── T4: Scoped Ephemeral Delegated Inference Tokens (`aw_inf_`) ───────────── //

#[tokio::test]
async fn delegated_inference_token_enforces_allowed_models_expiry_revocation_and_route_scope() {
    let clock = Arc::new(ManualClock::new(1_000_000));
    let store = Arc::new(DelegatedInferenceTokenStore::new(clock.clone()));
    let issued = store
        .mint(DelegatedInferenceTokenSpec {
            workspace_id: "ws_delegated".into(),
            session_id: Some("sesn_42".into()),
            run_id: Some("run_9".into()),
            allowed_models: Some(vec!["claude-sonnet-4-5".into()]),
            ttl_ms: 60_000,
        })
        .expect("mint token");
    assert!(
        issued
            .cleartext
            .starts_with(DELEGATED_INFERENCE_TOKEN_PREFIX)
    );

    let upstream = MockUpstream::json_ok(json!({
        "id": "msg_1",
        "type": "message",
        "role": "assistant",
        "model": "claude-sonnet-4-5",
        "content": [{ "type": "text", "text": "ok" }],
        "stop_reason": "end_turn",
        "usage": { "input_tokens": 5, "output_tokens": 3 }
    }));
    let sink = RecordingUsageSink::new();
    let resolver = Arc::new(
        TestResolver::new()
            .with_target("claude-sonnet-4-5", || ResolvedGatewayTarget {
                public_model_id: "claude-sonnet-4-5".into(),
                upstream_model: "claude-sonnet-4-5".into(),
                provider_id: "anthropic".into(),
                upstream_dialect: UpstreamDialect::AnthropicMessages,
                passthrough: Some(PassthroughEndpoint {
                    base_url: "https://api.anthropic.com".into(),
                    auth: UpstreamAuth::AnthropicApiKey(RedactedString::new("sk-ant-up")),
                    extra_headers: Vec::new(),
                    allow_loopback: false,
                    allow_private_http: false,
                }),
                executor: None,
            })
            .with_model_entry(GatewayModelEntry {
                id: "claude-sonnet-4-5".into(),
                owned_by: "anthropic".into(),
                created_unix_secs: 1_700_000_000,
                display_name: None,
                api_dialect: Some("anthropic_messages".into()),
                context_window: Some(200_000),
                max_output_tokens: Some(64_000),
            })
            .with_model_entry(GatewayModelEntry {
                id: "gpt-4.1".into(),
                owned_by: "openai".into(),
                created_unix_secs: 1_700_000_000,
                display_name: None,
                api_dialect: Some("open_ai_chat".into()),
                context_window: None,
                max_output_tokens: None,
            }),
    );

    let state = GatewayState::new(resolver, clock.clone())
        .with_upstream(upstream.clone())
        .with_usage_sink(sink.clone());
    let app = router(state)
        .route("/v1/agents", get(|| async { StatusCode::OK }))
        .layer(axum::middleware::from_fn_with_state(
            store.clone() as Arc<dyn DelegatedInferenceTokenVerifier>,
            delegated_inference_guard,
        ));

    // 1. Permitted model via x-api-key succeeds and attributes usage to delegated token + session.
    let ok_req = Request::builder()
        .method(Method::POST)
        .uri("/v1/messages")
        .header("x-api-key", &issued.cleartext)
        .body(Body::from(
            serde_json::to_vec(&json!({
                "model": "claude-sonnet-4-5",
                "max_tokens": 64,
                "messages": [{ "role": "user", "content": "hi" }]
            }))
            .unwrap(),
        ))
        .unwrap();
    let (status, _, _) = read_json(app.clone().oneshot(ok_req).await.unwrap()).await;
    assert_eq!(status, StatusCode::OK);
    let ev = &sink.events()[0];
    assert_eq!(ev.workspace_id, "ws_delegated");
    assert_eq!(
        ev.delegated_token_id.as_deref(),
        Some(issued.token_id.as_str())
    );
    assert_eq!(ev.session_id.as_deref(), Some("sesn_42"));

    // 2. Unlisted model denied with 403 and 0 extra upstream calls.
    let denied_model = Request::builder()
        .method(Method::POST)
        .uri("/v1/messages")
        .header("authorization", format!("Bearer {}", issued.cleartext))
        .body(Body::from(
            serde_json::to_vec(&json!({
                "model": "gpt-4.1",
                "max_tokens": 64,
                "messages": [{ "role": "user", "content": "hi" }]
            }))
            .unwrap(),
        ))
        .unwrap();
    let (status, _, body) = read_json(app.clone().oneshot(denied_model).await.unwrap()).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body["error"]["type"], "permission_error");
    assert_eq!(upstream.calls().len(), 1);

    // 3. GET /v1/openai/models filters strictly to allowed_models.
    let list_req = Request::builder()
        .method(Method::GET)
        .uri("/v1/openai/models")
        .header("authorization", format!("Bearer {}", issued.cleartext))
        .body(Body::empty())
        .unwrap();
    let (status, _, body) = read_json(app.clone().oneshot(list_req).await.unwrap()).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["object"], "list");
    assert_eq!(body["data"].as_array().unwrap().len(), 1);
    assert_eq!(body["data"][0]["id"], "claude-sonnet-4-5");

    // 4. Non-gateway route (/v1/agents) is strictly forbidden for delegated tokens.
    let non_gw = Request::builder()
        .method(Method::GET)
        .uri("/v1/agents")
        .header("authorization", format!("Bearer {}", issued.cleartext))
        .body(Body::empty())
        .unwrap();
    let (status, _, _) = read_json(app.clone().oneshot(non_gw).await.unwrap()).await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // 5. Expiry rejects immediately with 401.
    clock.advance(std::time::Duration::from_millis(60_000));
    let expired_req = Request::builder()
        .method(Method::POST)
        .uri("/v1/messages")
        .header("x-api-key", &issued.cleartext)
        .body(Body::from(
            serde_json::to_vec(&json!({
                "model": "claude-sonnet-4-5",
                "max_tokens": 64,
                "messages": [{ "role": "user", "content": "hi" }]
            }))
            .unwrap(),
        ))
        .unwrap();
    let (status, _, _) = read_json(app.clone().oneshot(expired_req).await.unwrap()).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    // 6. Session revocation revokes fresh tokens bound to that session.
    let second = store
        .mint(DelegatedInferenceTokenSpec {
            workspace_id: "ws_delegated".into(),
            session_id: Some("sesn_99".into()),
            run_id: None,
            allowed_models: None,
            ttl_ms: 60_000,
        })
        .unwrap();
    assert_eq!(store.revoke_for_session("sesn_99"), 1);
    assert_eq!(
        store.verify(&second.cleartext),
        Err(DelegatedTokenError::Revoked)
    );
}

// ── T6: Real Loopback HTTP End-to-End Test ────────────────────────────────── //

#[tokio::test]
async fn real_loopback_http_upstream_end_to_end_anthropic_and_openai_passthrough() {
    let provider_app = Router::new()
        .route(
            "/v1/messages",
            post(|headers: HeaderMap, body: Bytes| async move {
                assert_eq!(headers.get("x-api-key").unwrap(), "sk-ant-real-loopback");
                assert!(
                    headers.get("authorization").is_none(),
                    "caller bearer stripped"
                );
                let parsed: Value = serde_json::from_slice(&body).unwrap();
                assert_eq!(parsed["model"], "claude-sonnet-upstream");
                axum::Json(json!({
                    "id": "msg_loopback",
                    "type": "message",
                    "role": "assistant",
                    "model": "claude-sonnet-upstream",
                    "content": [{ "type": "text", "text": "loopback ok" }],
                    "stop_reason": "end_turn",
                    "usage": { "input_tokens": 7, "output_tokens": 2 }
                }))
            }),
        )
        .route(
            "/v1/chat/completions",
            post(|headers: HeaderMap, body: Bytes| async move {
                assert_eq!(
                    headers.get("authorization").unwrap(),
                    "Bearer sk-openai-real-loopback"
                );
                assert!(
                    headers.get("x-api-key").is_none(),
                    "caller x-api-key stripped"
                );
                let parsed: Value = serde_json::from_slice(&body).unwrap();
                assert_eq!(parsed["model"], "gpt-4.1-upstream");
                axum::Json(json!({
                    "id": "chatcmpl-loopback",
                    "object": "chat.completion",
                    "created": 1700000000,
                    "model": "gpt-4.1-upstream",
                    "choices": [{
                        "index": 0,
                        "message": { "role": "assistant", "content": "openai loopback ok" },
                        "finish_reason": "stop"
                    }],
                    "usage": { "prompt_tokens": 8, "completion_tokens": 3, "total_tokens": 11 }
                }))
            }),
        );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, provider_app).await;
    });

    let base_url = format!("http://{addr}");
    let resolver = Arc::new(
        TestResolver::new()
            .with_target("claude-sonnet", {
                let base_url = base_url.clone();
                move || ResolvedGatewayTarget {
                    public_model_id: "claude-sonnet".into(),
                    upstream_model: "claude-sonnet-upstream".into(),
                    provider_id: "anthropic".into(),
                    upstream_dialect: UpstreamDialect::AnthropicMessages,
                    passthrough: Some(PassthroughEndpoint {
                        base_url: base_url.clone(),
                        auth: UpstreamAuth::AnthropicApiKey(RedactedString::new(
                            "sk-ant-real-loopback",
                        )),
                        extra_headers: Vec::new(),
                        allow_loopback: true,
                        allow_private_http: false,
                    }),
                    executor: None,
                }
            })
            .with_target("gpt-4.1", {
                let base_url = base_url.clone();
                move || ResolvedGatewayTarget {
                    public_model_id: "gpt-4.1".into(),
                    upstream_model: "gpt-4.1-upstream".into(),
                    provider_id: "openai".into(),
                    upstream_dialect: UpstreamDialect::OpenAiChat,
                    passthrough: Some(PassthroughEndpoint {
                        base_url: base_url.clone(),
                        auth: UpstreamAuth::Bearer(RedactedString::new("sk-openai-real-loopback")),
                        extra_headers: Vec::new(),
                        allow_loopback: true,
                        allow_private_http: false,
                    }),
                    executor: None,
                }
            }),
    );

    let state = GatewayState::new(resolver, Arc::new(ManualClock::new(1_700_000_000_000)));
    let app = with_ws(router(state), "ws_loopback");

    let ant_req = Request::builder()
        .method(Method::POST)
        .uri("/v1/messages")
        .header("authorization", "Bearer sk-awaken-caller-token")
        .body(Body::from(
            serde_json::to_vec(&json!({
                "model": "claude-sonnet",
                "max_tokens": 64,
                "messages": [{ "role": "user", "content": "ping" }]
            }))
            .unwrap(),
        ))
        .unwrap();
    let (status, _, body) = read_json(app.clone().oneshot(ant_req).await.unwrap()).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["content"][0]["text"], "loopback ok");

    let oai_req = Request::builder()
        .method(Method::POST)
        .uri("/v1/openai/chat/completions")
        .header("x-api-key", "sk-awaken-caller-key")
        .body(Body::from(
            serde_json::to_vec(&json!({
                "model": "gpt-4.1",
                "messages": [{ "role": "user", "content": "ping" }]
            }))
            .unwrap(),
        ))
        .unwrap();
    let (status, _, body) = read_json(app.oneshot(oai_req).await.unwrap()).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body["choices"][0]["message"]["content"],
        "openai loopback ok"
    );

    server.abort();
}
