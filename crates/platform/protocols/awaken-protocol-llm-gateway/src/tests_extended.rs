// @formal surface exclude=test_only
// @formal owner crates/platform/protocols/awaken-protocol-llm-gateway/src/lib.rs
// @formal reason: Extended black-box protocol tests covering multimodal/tool translation, fail-closed
// @formal reason: parameters, zero-buffer loopback SSE, error mapping, model retrieval, and malformed inputs.
//! Extended P1 protocol, streaming, translation, error-mapping, and security tests.

use std::sync::Arc;

use async_trait::async_trait;
use awaken_agent_contract::RedactedString;
use awaken_agent_contract::agent::content::{ContentBlock, ImageSource};
use awaken_agent_contract::agent::message::Role;
use awaken_runtime_contract::runs::scope::WorkspaceScope;
use awaken_sync::LeafLock;
use axum::Router;
use axum::body::Body;
use axum::http::{HeaderMap, HeaderValue, Method, Request, StatusCode};
use axum::routing::post;
use bytes::Bytes;
use http_body_util::BodyExt as _;
use serde_json::{Value, json};
use tower::ServiceExt as _;

use crate::tests::ManualClock as FixedClock;
use crate::*;

struct CapturingExecutor {
    captured: LeafLock<Vec<GatewayChatRequest>>,
    response: GatewayChatResponse,
    stream_events: Vec<StreamOp>,
    fail_with: Option<GatewayExecutionError>,
}

#[derive(Clone)]
enum StreamOp {
    Text(String),
    Tool {
        call_id: String,
        tool_id: String,
        args: String,
    },
}

impl CapturingExecutor {
    fn ok(text: &str) -> Arc<Self> {
        Arc::new(Self {
            captured: LeafLock::new(Vec::new()),
            response: GatewayChatResponse {
                blocks: vec![ContentBlock::text(text)],
                usage: Some(GatewayUsageTokens {
                    input_tokens: 10,
                    output_tokens: 4,
                    cache_read_tokens: None,
                    cache_creation_tokens: None,
                }),
                stop_reason: Some(GatewayStopReason::NaturalEnd),
            },
            stream_events: Vec::new(),
            fail_with: None,
        })
    }

    fn failing(kind: GatewayExecutionErrorKind, code: &str) -> Arc<Self> {
        Arc::new(Self {
            captured: LeafLock::new(Vec::new()),
            response: GatewayChatResponse {
                blocks: Vec::new(),
                usage: None,
                stop_reason: None,
            },
            stream_events: Vec::new(),
            fail_with: Some(GatewayExecutionError {
                kind,
                code: code.to_string(),
            }),
        })
    }

    fn mixed_stream() -> Arc<Self> {
        Arc::new(Self {
            captured: LeafLock::new(Vec::new()),
            response: GatewayChatResponse {
                blocks: vec![
                    ContentBlock::text("Let me check."),
                    ContentBlock::tool_use("call_a", "weather", json!({ "city": "Tokyo" })),
                    ContentBlock::tool_use("call_b", "time", json!({ "tz": "JST" })),
                ],
                usage: Some(GatewayUsageTokens {
                    input_tokens: 25,
                    output_tokens: 19,
                    cache_read_tokens: None,
                    cache_creation_tokens: None,
                }),
                stop_reason: Some(GatewayStopReason::ToolUse),
            },
            stream_events: vec![
                StreamOp::Text("Let me ".into()),
                StreamOp::Text("check.".into()),
                StreamOp::Tool {
                    call_id: "call_a".into(),
                    tool_id: "weather".into(),
                    args: "{\"city\":".into(),
                },
                StreamOp::Tool {
                    call_id: "call_a".into(),
                    tool_id: "weather".into(),
                    args: "\"Tokyo\"}".into(),
                },
                StreamOp::Tool {
                    call_id: "call_b".into(),
                    tool_id: "time".into(),
                    args: "{\"tz\":\"JST\"}".into(),
                },
            ],
            fail_with: None,
        })
    }

    fn requests(&self) -> Vec<GatewayChatRequest> {
        self.captured.lock().clone()
    }
}

#[async_trait]
impl GatewayCrossDialectExecutor for CapturingExecutor {
    async fn infer(
        &self,
        request: GatewayChatRequest,
    ) -> Result<GatewayChatResponse, GatewayExecutionError> {
        self.captured.lock().push(request);
        if let Some(err) = &self.fail_with {
            return Err(err.clone());
        }
        Ok(self.response.clone())
    }

    async fn infer_streaming(
        &self,
        request: GatewayChatRequest,
        sink: &dyn GatewayStreamSink,
    ) -> Result<GatewayChatResponse, GatewayExecutionError> {
        self.captured.lock().push(request);
        if let Some(err) = &self.fail_with {
            return Err(err.clone());
        }
        for op in &self.stream_events {
            match op {
                StreamOp::Text(t) => sink.on_text(t).await,
                StreamOp::Tool {
                    call_id,
                    tool_id,
                    args,
                } => sink.on_tool_call_delta(call_id, tool_id, args).await,
            }
        }
        Ok(self.response.clone())
    }
}

type TargetBuilder =
    Box<dyn Fn(&str) -> Result<ResolvedGatewayTarget, GatewayResolveError> + Send + Sync>;

struct StaticResolver {
    target_builder: TargetBuilder,
    models: Vec<GatewayModelEntry>,
}

#[async_trait]
impl LlmGatewayTargetResolver for StaticResolver {
    async fn resolve_target(
        &self,
        _workspace_id: &str,
        requested_model: &str,
        _inbound_dialect: InboundDialect,
    ) -> Result<ResolvedGatewayTarget, GatewayResolveError> {
        (self.target_builder)(requested_model)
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

// ── P1.1: Multimodal, Multi-turn Tool Result, System Array & Developer Role ─ //

#[tokio::test]
async fn multimodal_tool_result_system_blocks_and_developer_role_translate_faithfully() {
    let exec = CapturingExecutor::ok("translated ok");
    let resolver = Arc::new(StaticResolver {
        target_builder: Box::new({
            let exec = exec.clone();
            move |model| {
                let upstream_dialect = if model == "gpt-4.1" {
                    UpstreamDialect::OpenAiChat
                } else {
                    UpstreamDialect::AnthropicMessages
                };
                Ok(ResolvedGatewayTarget {
                    public_model_id: model.to_string(),
                    upstream_model: model.to_string(),
                    provider_id: "provider".into(),
                    upstream_dialect,
                    passthrough: None,
                    executor: Some(exec.clone()),
                })
            }
        }),
        models: Vec::new(),
    });
    let app = with_ws(
        router(GatewayState::new(
            resolver,
            Arc::new(FixedClock::new(1_700_000_000_000)),
        )),
        "ws_1",
    );

    // 1. Anthropic system array + base64/url image + tool_use + tool_result(is_error=true) + thinking
    let ant_req = Request::builder()
        .method(Method::POST)
        .uri("/v1/messages")
        .body(Body::from(
            serde_json::to_vec(&json!({
                "model": "gpt-4.1",
                "max_tokens": 128,
                "system": [
                    { "type": "text", "text": "Rule 1" },
                    { "type": "text", "text": "Rule 2" }
                ],
                "messages": [
                    {
                        "role": "user",
                        "content": [
                            { "type": "text", "text": "Inspect" },
                            { "type": "image", "source": { "type": "base64", "media_type": "image/png", "data": "iVBORw0=" } },
                            { "type": "image", "source": { "type": "url", "url": "https://img.example/a.png" } }
                        ]
                    },
                    {
                        "role": "assistant",
                        "content": [
                            { "type": "thinking", "thinking": "pondering", "signature": "sig_1" },
                            { "type": "tool_use", "id": "tu_1", "name": "lookup", "input": { "k": "v" } }
                        ]
                    },
                    {
                        "role": "user",
                        "content": [
                            { "type": "tool_result", "tool_use_id": "tu_1", "is_error": true, "content": "boom" }
                        ]
                    }
                ]
            }))
            .unwrap(),
        ))
        .unwrap();
    let (status, _, _) = read_json(app.clone().oneshot(ant_req).await.unwrap()).await;
    assert_eq!(status, StatusCode::OK);

    // 2. OpenAI Chat developer role + data-URI image + assistant tool_calls + role=tool
    let oai_chat = Request::builder()
        .method(Method::POST)
        .uri("/v1/openai/chat/completions")
        .body(Body::from(
            serde_json::to_vec(&json!({
                "model": "claude-sonnet-4-5",
                "messages": [
                    { "role": "developer", "content": "Be strict" },
                    {
                        "role": "user",
                        "content": [
                            { "type": "text", "text": "See image" },
                            { "type": "image_url", "image_url": { "url": "data:image/jpeg;base64,/9j/4AAQ" } }
                        ]
                    },
                    {
                        "role": "assistant",
                        "content": null,
                        "tool_calls": [{
                            "id": "call_7",
                            "type": "function",
                            "function": { "name": "calc", "arguments": "{\"x\":2}" }
                        }]
                    },
                    { "role": "tool", "tool_call_id": "call_7", "content": "4" }
                ]
            }))
            .unwrap(),
        ))
        .unwrap();
    let (status, _, _) = read_json(app.clone().oneshot(oai_chat).await.unwrap()).await;
    assert_eq!(status, StatusCode::OK);

    // 3. OpenAI Responses array input with message + function_call_output + function tools
    let oai_resp = Request::builder()
        .method(Method::POST)
        .uri("/v1/openai/responses")
        .body(Body::from(
            serde_json::to_vec(&json!({
                "model": "claude-sonnet-4-5",
                "instructions": "Respond concisely",
                "tools": [{
                    "type": "function",
                    "name": "ping",
                    "description": "Ping host",
                    "parameters": { "type": "object", "properties": {} }
                }],
                "input": [
                    { "type": "message", "role": "user", "content": [{ "type": "input_text", "text": "go" }] },
                    { "type": "function_call_output", "call_id": "fc_9", "output": "pong" }
                ]
            }))
            .unwrap(),
        ))
        .unwrap();
    let (status, _, _) = read_json(app.oneshot(oai_resp).await.unwrap()).await;
    assert_eq!(status, StatusCode::OK);

    let captured = exec.requests();
    assert_eq!(captured.len(), 3);

    // Verify Anthropic translation
    assert_eq!(captured[0].messages[0].role, Role::System);
    assert_eq!(
        captured[0].messages[0].content,
        vec![ContentBlock::text("Rule 1\nRule 2")]
    );
    assert!(matches!(
        &captured[0].messages[1].content[1],
        ContentBlock::Image { source: ImageSource::Base64 { media_type, .. } } if media_type == "image/png"
    ));
    assert!(matches!(
        &captured[0].messages[1].content[2],
        ContentBlock::Image { source: ImageSource::Url { url } } if url == "https://img.example/a.png"
    ));
    assert!(matches!(
        &captured[0].messages[2].content[0],
        ContentBlock::Thinking { text, signature } if text == "pondering" && signature.as_deref() == Some("sig_1")
    ));
    assert!(matches!(
        &captured[0].messages[3].content[0],
        ContentBlock::ToolResult { tool_use_id, is_error: true, .. } if tool_use_id == "tu_1"
    ));

    // Verify OpenAI Chat translation
    assert_eq!(captured[1].messages[0].role, Role::System);
    assert!(matches!(
        &captured[1].messages[1].content[1],
        ContentBlock::Image { source: ImageSource::Base64 { media_type, data } }
            if media_type == "image/jpeg" && data == "/9j/4AAQ"
    ));
    assert!(matches!(
        &captured[1].messages[2].content[0],
        ContentBlock::ToolUse { id, name, .. } if id == "call_7" && name == "calc"
    ));
    assert!(matches!(
        &captured[1].messages[3].content[0],
        ContentBlock::ToolResult { tool_use_id, .. } if tool_use_id == "call_7"
    ));

    // Verify OpenAI Responses translation
    assert_eq!(captured[2].messages[0].role, Role::System);
    assert_eq!(captured[2].tools.len(), 1);
    assert_eq!(captured[2].tools[0].name, "ping");
    assert!(matches!(
        &captured[2].messages[2].content[0],
        ContentBlock::ToolResult { tool_use_id, .. } if tool_use_id == "fc_9"
    ));
}

// ── P1.2: Newly Added Fail-Closed Cross-Dialect Parameters (400) ─────────── //

#[tokio::test]
async fn cross_dialect_rejects_response_format_output_config_and_non_auto_tool_choice() {
    let exec = CapturingExecutor::ok("must not execute");
    let resolver = Arc::new(StaticResolver {
        target_builder: Box::new({
            let exec = exec.clone();
            move |model| {
                let upstream_dialect = if model == "gpt-4.1" {
                    UpstreamDialect::OpenAiChat
                } else {
                    UpstreamDialect::AnthropicMessages
                };
                Ok(ResolvedGatewayTarget {
                    public_model_id: model.to_string(),
                    upstream_model: model.to_string(),
                    provider_id: "provider".into(),
                    upstream_dialect,
                    passthrough: None,
                    executor: Some(exec.clone()),
                })
            }
        }),
        models: Vec::new(),
    });
    let app = with_ws(
        router(GatewayState::new(
            resolver,
            Arc::new(FixedClock::new(1_700_000_000_000)),
        )),
        "ws_1",
    );

    let cases: &[(&str, Value)] = &[
        (
            "/v1/messages",
            json!({
                "model": "gpt-4.1",
                "max_tokens": 64,
                "output_config": { "format": { "type": "json_schema" } },
                "messages": [{ "role": "user", "content": "hi" }]
            }),
        ),
        (
            "/v1/messages",
            json!({
                "model": "gpt-4.1",
                "max_tokens": 64,
                "tool_choice": { "type": "tool", "name": "get_weather" },
                "messages": [{ "role": "user", "content": "hi" }]
            }),
        ),
        (
            "/v1/openai/chat/completions",
            json!({
                "model": "claude-sonnet-4-5",
                "response_format": { "type": "json_object" },
                "messages": [{ "role": "user", "content": "hi" }]
            }),
        ),
        (
            "/v1/openai/chat/completions",
            json!({
                "model": "claude-sonnet-4-5",
                "tool_choice": "required",
                "messages": [{ "role": "user", "content": "hi" }]
            }),
        ),
        (
            "/v1/openai/responses",
            json!({
                "model": "claude-sonnet-4-5",
                "text": { "format": { "type": "json_schema", "name": "s" } },
                "input": "hi"
            }),
        ),
        (
            "/v1/openai/responses",
            json!({
                "model": "claude-sonnet-4-5",
                "tool_choice": "none",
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
        assert_eq!(status, StatusCode::BAD_REQUEST, "{path} {payload}: {body}");
    }
    assert!(exec.requests().is_empty());
}

// ── P1.3: Real TCP Incremental Zero-Buffer SSE + Anti-Secret-Leak ────────── //

#[tokio::test]
async fn real_tcp_loopback_sse_streams_incrementally_before_upstream_completes() {
    let (tx, rx) = tokio::sync::mpsc::channel::<Result<Bytes, std::io::Error>>(4);
    let rx = Arc::new(tokio::sync::Mutex::new(Some(rx)));
    let provider = Router::new().route(
        "/v1/messages",
        post({
            let rx = rx.clone();
            move || async move {
                let mut rx = rx.lock().await.take().expect("one SSE stream");
                let stream = async_stream::stream! {
                    while let Some(item) = rx.recv().await {
                        yield item;
                    }
                };
                let mut resp = axum::response::Response::new(Body::from_stream(stream));
                resp.headers_mut().insert(
                    axum::http::header::CONTENT_TYPE,
                    HeaderValue::from_static("text/event-stream; charset=utf-8"),
                );
                resp
            }
        }),
    );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, provider).await;
    });

    let base_url = format!("http://{addr}");
    let resolver = Arc::new(StaticResolver {
        target_builder: Box::new(move |_| {
            Ok(ResolvedGatewayTarget {
                public_model_id: "claude-sonnet".into(),
                upstream_model: "claude-sonnet".into(),
                provider_id: "anthropic".into(),
                upstream_dialect: UpstreamDialect::AnthropicMessages,
                passthrough: Some(PassthroughEndpoint {
                    base_url: base_url.clone(),
                    auth: UpstreamAuth::AnthropicApiKey(RedactedString::new(
                        "sk-ant-super-secret-do-not-leak",
                    )),
                    extra_headers: Vec::new(),
                    allow_loopback: true,
                    allow_private_http: false,
                }),
                executor: None,
            })
        }),
        models: Vec::new(),
    });
    let app = with_ws(
        router(GatewayState::new(
            resolver,
            Arc::new(FixedClock::new(1_700_000_000_000)),
        )),
        "ws_1",
    );

    // Send first chunk BEFORE closing the channel — response headers + first frame must arrive immediately!
    tx.send(Ok(Bytes::from(
        "event: content_block_delta\ndata: {\"delta\":{\"text\":\"first-chunk\"}}\n\n",
    )))
    .await
    .unwrap();

    let req = Request::builder()
        .method(Method::POST)
        .uri("/v1/messages")
        .body(Body::from(
            serde_json::to_vec(&json!({
                "model": "claude-sonnet",
                "max_tokens": 64,
                "stream": true,
                "messages": [{ "role": "user", "content": "hi" }]
            }))
            .unwrap(),
        ))
        .unwrap();
    let resp = app.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let mut body = resp.into_body();
    let first_frame = tokio::time::timeout(std::time::Duration::from_secs(5), body.frame())
        .await
        .expect("first SSE chunk must arrive before upstream finishes (zero-buffer streaming)")
        .unwrap()
        .unwrap()
        .into_data()
        .unwrap();
    assert!(
        std::str::from_utf8(&first_frame)
            .unwrap()
            .contains("first-chunk")
    );

    // Now push second chunk and close stream
    tx.send(Ok(Bytes::from(
        "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
    )))
    .await
    .unwrap();
    drop(tx);
    let rest = body.collect().await.unwrap().to_bytes();
    assert!(std::str::from_utf8(&rest).unwrap().contains("message_stop"));

    server.abort();
}

// ── P1.4: Mixed Text + Multi-Tool Cross-Dialect Streaming & All 7 Errors ─── //

#[tokio::test]
async fn cross_dialect_mixed_text_and_parallel_tool_streaming_and_all_7_error_mappings() {
    let mixed = CapturingExecutor::mixed_stream();
    let resolver = Arc::new(StaticResolver {
        target_builder: Box::new({
            let mixed = mixed.clone();
            move |model| {
                let upstream_dialect = if model == "gpt-mixed" {
                    UpstreamDialect::OpenAiChat
                } else {
                    UpstreamDialect::AnthropicMessages
                };
                Ok(ResolvedGatewayTarget {
                    public_model_id: model.to_string(),
                    upstream_model: model.to_string(),
                    provider_id: "provider".into(),
                    upstream_dialect,
                    passthrough: None,
                    executor: Some(mixed.clone()),
                })
            }
        }),
        models: Vec::new(),
    });
    let app = with_ws(
        router(GatewayState::new(
            resolver,
            Arc::new(FixedClock::new(1_700_000_000_000)),
        )),
        "ws_1",
    );

    // Anthropic mixed text -> tool_use stream closes text block 0 before opening tool block 1 and 2
    let ant_stream = Request::builder()
        .method(Method::POST)
        .uri("/v1/messages")
        .body(Body::from(
            serde_json::to_vec(&json!({
                "model": "gpt-mixed",
                "max_tokens": 128,
                "stream": true,
                "messages": [{ "role": "user", "content": "hi" }]
            }))
            .unwrap(),
        ))
        .unwrap();
    let (status, _, sse) = read_text(app.clone().oneshot(ant_stream).await.unwrap()).await;
    assert_eq!(status, StatusCode::OK);
    let frames: Vec<Value> = sse
        .lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .filter_map(|data| serde_json::from_str::<Value>(data).ok())
        .collect();
    let stop_0 = frames
        .iter()
        .position(|v| v["type"] == "content_block_stop" && v["index"] == 0)
        .expect("content_block_stop for index 0");
    let start_1 = frames
        .iter()
        .position(|v| v["type"] == "content_block_start" && v["index"] == 1)
        .expect("content_block_start for index 1");
    assert!(
        stop_0 < start_1,
        "text block 0 must close before tool block 1 opens (stop_0={stop_0}, start_1={start_1})"
    );
    assert!(
        frames
            .iter()
            .any(|v| v["delta"]["type"] == "input_json_delta"),
        "tool call emits input_json_delta"
    );
    assert!(
        frames
            .iter()
            .any(|v| v["delta"]["stop_reason"] == "tool_use"),
        "final message_delta has stop_reason tool_use"
    );

    // OpenAI Chat parallel tool_calls delta stream
    let oai_stream = Request::builder()
        .method(Method::POST)
        .uri("/v1/openai/chat/completions")
        .body(Body::from(
            serde_json::to_vec(&json!({
                "model": "claude-mixed",
                "stream": true,
                "messages": [{ "role": "user", "content": "hi" }]
            }))
            .unwrap(),
        ))
        .unwrap();
    let (status, _, sse) = read_text(app.oneshot(oai_stream).await.unwrap()).await;
    assert_eq!(status, StatusCode::OK);
    assert!(sse.contains("\"call_a\""));
    assert!(sse.contains("\"call_b\""));
    assert!(sse.contains("\"finish_reason\":\"tool_calls\""));

    // All 7 GatewayExecutionErrorKind mappings on both Anthropic and OpenAI error envelopes
    let matrix = [
        (
            GatewayExecutionErrorKind::InvalidRequest,
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            "invalid_request",
        ),
        (
            GatewayExecutionErrorKind::ModelNotFound,
            StatusCode::NOT_FOUND,
            "not_found_error",
            "model_not_found",
        ),
        (
            GatewayExecutionErrorKind::RateLimited,
            StatusCode::TOO_MANY_REQUESTS,
            "rate_limit_error",
            "rate_limit_exceeded",
        ),
        (
            GatewayExecutionErrorKind::Overloaded,
            StatusCode::SERVICE_UNAVAILABLE,
            "overloaded_error",
            "overloaded",
        ),
        (
            GatewayExecutionErrorKind::Timeout,
            StatusCode::GATEWAY_TIMEOUT,
            "api_error",
            "upstream_timeout",
        ),
        (
            GatewayExecutionErrorKind::ContentFiltered,
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            "content_filter",
        ),
        (
            GatewayExecutionErrorKind::UpstreamError,
            StatusCode::BAD_GATEWAY,
            "api_error",
            "upstream_error",
        ),
    ];
    for (kind, expected_status, ant_type, oai_code) in matrix {
        let failing = CapturingExecutor::failing(kind, "provider_code");
        let resolver = Arc::new(StaticResolver {
            target_builder: Box::new({
                let failing = failing.clone();
                move |model| {
                    Ok(ResolvedGatewayTarget {
                        public_model_id: model.to_string(),
                        upstream_model: model.to_string(),
                        provider_id: "provider".into(),
                        upstream_dialect: UpstreamDialect::Gemini,
                        passthrough: None,
                        executor: Some(failing.clone()),
                    })
                }
            }),
            models: Vec::new(),
        });
        let err_app = with_ws(
            router(GatewayState::new(
                resolver,
                Arc::new(FixedClock::new(1_700_000_000_000)),
            )),
            "ws_1",
        );

        let ant_req = Request::builder()
            .method(Method::POST)
            .uri("/v1/messages")
            .body(Body::from(r#"{"model":"gemini-2.5","max_tokens":8,"messages":[{"role":"user","content":"hi"}]}"#))
            .unwrap();
        let (status, _, body) = read_json(err_app.clone().oneshot(ant_req).await.unwrap()).await;
        assert_eq!(status, expected_status, "Anthropic {kind:?}");
        assert_eq!(body["type"], "error");
        assert_eq!(body["error"]["type"], ant_type);

        let oai_req = Request::builder()
            .method(Method::POST)
            .uri("/v1/openai/chat/completions")
            .body(Body::from(
                r#"{"model":"gemini-2.5","messages":[{"role":"user","content":"hi"}]}"#,
            ))
            .unwrap();
        let (status, _, body) = read_json(err_app.oneshot(oai_req).await.unwrap()).await;
        assert_eq!(status, expected_status, "OpenAI {kind:?}");
        assert_eq!(body["error"]["code"], oai_code);
    }
}

// ── P1.5 + P1.6: GET /v1/openai/models/{*id}, Malformed Payloads & Auth Guard ─ //

#[tokio::test]
async fn openai_get_model_slash_ids_404_403_malformed_payloads_and_delegated_malformed_auth() {
    let clock = Arc::new(FixedClock::new(1_700_000_000_000));
    let store = Arc::new(DelegatedInferenceTokenStore::new(clock.clone()));
    let issued = store
        .mint(DelegatedInferenceTokenSpec {
            workspace_id: "ws_1".into(),
            session_id: None,
            run_id: None,
            allowed_models: Some(vec!["qwen/qwen3-235b".into()]),
            ttl_ms: 60_000,
        })
        .unwrap();

    let resolver = Arc::new(StaticResolver {
        target_builder: Box::new(|model| {
            Err(GatewayResolveError::ModelNotFound(model.to_string()))
        }),
        models: vec![
            GatewayModelEntry {
                id: "qwen/qwen3-235b".into(),
                owned_by: "anyrouter".into(),
                created_unix_secs: 1_700_000_000,
                display_name: None,
                api_dialect: Some("open_ai_chat".into()),
                context_window: Some(131_072),
                max_output_tokens: Some(8_192),
            },
            GatewayModelEntry {
                id: "gpt-4.1".into(),
                owned_by: "openai".into(),
                created_unix_secs: 1_700_000_000,
                display_name: None,
                api_dialect: Some("open_ai_chat".into()),
                context_window: None,
                max_output_tokens: None,
            },
        ],
    });
    let app =
        router(GatewayState::new(resolver, clock)).layer(axum::middleware::from_fn_with_state(
            store as Arc<dyn DelegatedInferenceTokenVerifier>,
            delegated_inference_guard,
        ));

    // Slash-containing model ID succeeds for permitted model
    let req = Request::builder()
        .method(Method::GET)
        .uri("/v1/openai/models/qwen/qwen3-235b")
        .header("authorization", format!("Bearer {}", issued.cleartext))
        .body(Body::empty())
        .unwrap();
    let (status, _, body) = read_json(app.clone().oneshot(req).await.unwrap()).await;
    assert_eq!(status, StatusCode::OK, "slash model id: {body}");
    assert_eq!(body["id"], "qwen/qwen3-235b");
    assert_eq!(body["object"], "model");
    assert_eq!(body["owned_by"], "anyrouter");

    // Non-permitted existing model -> 403
    let req = Request::builder()
        .method(Method::GET)
        .uri("/v1/openai/models/gpt-4.1")
        .header("authorization", format!("Bearer {}", issued.cleartext))
        .body(Body::empty())
        .unwrap();
    let (status, _, body) = read_json(app.clone().oneshot(req).await.unwrap()).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body["error"]["code"], "model_not_permitted");

    // Non-existent model -> 404
    let req = Request::builder()
        .method(Method::GET)
        .uri("/v1/openai/models/does-not-exist")
        .header("authorization", format!("Bearer {}", issued.cleartext))
        .body(Body::empty())
        .unwrap();
    let (status, _, body) = read_json(app.clone().oneshot(req).await.unwrap()).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body["error"]["code"], "model_not_found");

    // Malformed Authorization header with valid x-api-key aw_inf_ does NOT authenticate -> 401
    let req = Request::builder()
        .method(Method::GET)
        .uri("/v1/openai/models")
        .header("authorization", "Basic malformed")
        .header("x-api-key", &issued.cleartext)
        .body(Body::empty())
        .unwrap();
    let (status, _, _) = read_json(app.clone().oneshot(req).await.unwrap()).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    // Malformed JSON & missing model return proper Anthropic vs OpenAI error envelopes
    let bad_ant = Request::builder()
        .method(Method::POST)
        .uri("/v1/messages")
        .header("x-api-key", &issued.cleartext)
        .body(Body::from("{not-json"))
        .unwrap();
    let (status, headers, body) = read_json(app.clone().oneshot(bad_ant).await.unwrap()).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(headers.contains_key("request-id"));
    assert_eq!(body["type"], "error");
    assert_eq!(body["error"]["type"], "invalid_request_error");

    let missing_model_oai = Request::builder()
        .method(Method::POST)
        .uri("/v1/openai/chat/completions")
        .header("authorization", format!("Bearer {}", issued.cleartext))
        .body(Body::from(
            r#"{"messages":[{"role":"user","content":"hi"}]}"#,
        ))
        .unwrap();
    let (status, headers, body) = read_json(app.oneshot(missing_model_oai).await.unwrap()).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(headers.contains_key("x-request-id"));
    assert_eq!(body["error"]["code"], "missing_required_parameter");
}

// ── P2: SDK Wire-Contract Conformance & Streaming Edge Cases ─────────────── //

struct RecordingSink {
    events: LeafLock<Vec<GatewayUsageEvent>>,
}

impl RecordingSink {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            events: LeafLock::new(Vec::new()),
        })
    }

    fn events(&self) -> Vec<GatewayUsageEvent> {
        self.events.lock().clone()
    }
}

impl GatewayUsageSink for RecordingSink {
    fn record(&self, event: GatewayUsageEvent) {
        self.events.lock().push(event);
    }
}

struct ChunkedUpstream {
    chunks: Vec<Bytes>,
    extra_headers: Vec<(&'static str, &'static str)>,
}

#[async_trait]
impl GatewayUpstream for ChunkedUpstream {
    async fn forward(&self, _request: UpstreamRequest) -> Result<UpstreamResponse, UpstreamError> {
        let mut headers = HeaderMap::new();
        headers.insert(
            "content-type",
            HeaderValue::from_static("text/event-stream; charset=utf-8"),
        );
        for (k, v) in &self.extra_headers {
            headers.insert(*k, HeaderValue::from_static(v));
        }
        let items: Vec<Result<Bytes, UpstreamError>> =
            self.chunks.iter().cloned().map(Ok).collect();
        Ok(UpstreamResponse {
            status: StatusCode::OK,
            headers,
            body: Box::pin(futures::stream::iter(items)),
        })
    }
}

#[tokio::test]
async fn passthrough_sse_usage_merges_anthropic_deltas_chunk_splits_and_openai_responses_completed()
{
    // 1. Anthropic SSE with message_start + split-across-chunk message_delta + retry headers
    let ant_upstream = Arc::new(ChunkedUpstream {
        chunks: vec![
            Bytes::from(
                "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\",\"usage\":{\"input_tokens\":120,\"output_tokens\":0,\"cache_read_input_tokens\":15}}}\n\n",
            ),
            Bytes::from("event: message_delta\ndata: {\"type\":\"message_delta\","),
            Bytes::from(
                "\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":45}}\n\n",
            ),
            Bytes::from("event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n"),
        ],
        extra_headers: vec![("retry-after-ms", "250"), ("x-should-retry", "false")],
    });
    let sink = RecordingSink::new();
    let resolver = Arc::new(StaticResolver {
        target_builder: Box::new(|model| {
            Ok(ResolvedGatewayTarget {
                public_model_id: model.to_string(),
                upstream_model: model.to_string(),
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
        }),
        models: Vec::new(),
    });
    let app = with_ws(
        router(
            GatewayState::new(resolver, Arc::new(FixedClock::new(1_700_000_000_000)))
                .with_upstream(ant_upstream)
                .with_usage_sink(sink.clone()),
        ),
        "ws_1",
    );
    let req = Request::builder()
        .method(Method::POST)
        .uri("/v1/messages")
        .body(Body::from(
            r#"{"model":"claude-sonnet-4-5","max_tokens":64,"stream":true,"messages":[{"role":"user","content":"hi"}]}"#,
        ))
        .unwrap();
    let (status, headers, _) = read_text(app.oneshot(req).await.unwrap()).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers.get("retry-after-ms").unwrap(), "250");
    assert_eq!(headers.get("x-should-retry").unwrap(), "false");
    let events = sink.events();
    assert_eq!(events.len(), 1);
    assert_eq!(
        events[0].usage,
        Some(GatewayUsageTokens {
            input_tokens: 120,
            output_tokens: 45,
            cache_read_tokens: Some(15),
            cache_creation_tokens: None,
        })
    );

    // 2. OpenAI Responses SSE with response.completed nested response.usage
    let resp_upstream = Arc::new(ChunkedUpstream {
        chunks: vec![Bytes::from(
            "event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_1\",\"status\":\"completed\",\"usage\":{\"input_tokens\":33,\"output_tokens\":12,\"input_tokens_details\":{\"cached_tokens\":4}}}}\n\n",
        )],
        extra_headers: Vec::new(),
    });
    let resp_sink = RecordingSink::new();
    let resp_resolver = Arc::new(StaticResolver {
        target_builder: Box::new(|model| {
            Ok(ResolvedGatewayTarget {
                public_model_id: model.to_string(),
                upstream_model: model.to_string(),
                provider_id: "openai".into(),
                upstream_dialect: UpstreamDialect::OpenAiResponses,
                passthrough: Some(PassthroughEndpoint {
                    base_url: "https://api.openai.com/v1".into(),
                    auth: UpstreamAuth::Bearer(RedactedString::new("sk-oai-up")),
                    extra_headers: Vec::new(),
                    allow_loopback: false,
                    allow_private_http: false,
                }),
                executor: None,
            })
        }),
        models: Vec::new(),
    });
    let resp_app = with_ws(
        router(
            GatewayState::new(resp_resolver, Arc::new(FixedClock::new(1_700_000_000_000)))
                .with_upstream(resp_upstream)
                .with_usage_sink(resp_sink.clone()),
        ),
        "ws_1",
    );
    let req = Request::builder()
        .method(Method::POST)
        .uri("/v1/openai/responses")
        .body(Body::from(
            r#"{"model":"gpt-5","stream":true,"input":"hi"}"#,
        ))
        .unwrap();
    let (status, _, _) = read_text(resp_app.oneshot(req).await.unwrap()).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        resp_sink.events()[0].usage,
        Some(GatewayUsageTokens {
            input_tokens: 33,
            output_tokens: 12,
            cache_read_tokens: Some(4),
            cache_creation_tokens: None,
        })
    );
}

#[tokio::test]
async fn cross_dialect_openai_responses_multiturn_function_call_and_parallel_tool_results_merge() {
    let exec = CapturingExecutor::ok("final answer");
    let resolver = Arc::new(StaticResolver {
        target_builder: Box::new({
            let exec = exec.clone();
            move |model| {
                Ok(ResolvedGatewayTarget {
                    public_model_id: model.to_string(),
                    upstream_model: model.to_string(),
                    provider_id: "anthropic".into(),
                    upstream_dialect: UpstreamDialect::AnthropicMessages,
                    passthrough: None,
                    executor: Some(exec.clone()),
                })
            }
        }),
        models: Vec::new(),
    });
    let app = with_ws(
        router(GatewayState::new(
            resolver,
            Arc::new(FixedClock::new(1_700_000_000_000)),
        )),
        "ws_1",
    );

    // 1. OpenAI Responses multi-turn with parallel function_call + parallel function_call_output
    let resp_req = Request::builder()
        .method(Method::POST)
        .uri("/v1/openai/responses")
        .body(Body::from(
            serde_json::to_vec(&json!({
                "model": "claude-sonnet-4-5",
                "instructions": "Be brief",
                "input": [
                    { "type": "message", "role": "user", "content": "check weather and time" },
                    { "type": "function_call", "call_id": "fc_1", "name": "weather", "arguments": "{\"city\":\"Tokyo\"}" },
                    { "type": "function_call", "call_id": "fc_2", "name": "time", "arguments": "{\"tz\":\"JST\"}" },
                    { "type": "function_call_output", "call_id": "fc_1", "output": "sunny" },
                    { "type": "function_call_output", "call_id": "fc_2", "output": [{ "type": "input_text", "text": "14:00" }] }
                ]
            }))
            .unwrap(),
        ))
        .unwrap();
    let (status, _, body) = read_json(app.clone().oneshot(resp_req).await.unwrap()).await;
    assert_eq!(status, StatusCode::OK, "Responses multi-turn: {body}");
    assert_eq!(body["status"], "completed");
    assert_eq!(body["error"], Value::Null);
    assert_eq!(body["incomplete_details"], Value::Null);
    assert_eq!(body["parallel_tool_calls"], true);
    assert_eq!(body["usage"]["input_tokens_details"]["cached_tokens"], 0);
    assert_eq!(
        body["usage"]["output_tokens_details"]["reasoning_tokens"],
        0
    );
    assert_eq!(body["output"][0]["content"][0]["annotations"], json!([]));
    assert_eq!(body["output"][0]["content"][0]["logprobs"], json!([]));

    // 2. OpenAI Chat consecutive role=tool messages merge into a single User message
    let chat_req = Request::builder()
        .method(Method::POST)
        .uri("/v1/openai/chat/completions")
        .body(Body::from(
            serde_json::to_vec(&json!({
                "model": "claude-sonnet-4-5",
                "messages": [
                    { "role": "user", "content": "run both" },
                    {
                        "role": "assistant",
                        "content": null,
                        "tool_calls": [
                            { "id": "c1", "type": "function", "function": { "name": "a", "arguments": "{}" } },
                            { "id": "c2", "type": "function", "function": { "name": "b", "arguments": "{}" } }
                        ]
                    },
                    { "role": "tool", "tool_call_id": "c1", "content": "r1" },
                    { "role": "tool", "tool_call_id": "c2", "content": "r2" }
                ]
            }))
            .unwrap(),
        ))
        .unwrap();
    let (status, _, chat_body) = read_json(app.oneshot(chat_req).await.unwrap()).await;
    assert_eq!(status, StatusCode::OK, "Chat parallel tools: {chat_body}");
    assert_eq!(chat_body["choices"][0]["message"]["refusal"], Value::Null);
    assert_eq!(chat_body["choices"][0]["logprobs"], Value::Null);

    let captured = exec.requests();
    assert_eq!(captured.len(), 2);
    // Responses: [System, User, Assistant(2 ToolUse), User(2 ToolResult)]
    assert_eq!(captured[0].messages.len(), 4);
    assert_eq!(captured[0].messages[2].role, Role::Assistant);
    assert_eq!(captured[0].messages[2].content.len(), 2);
    assert_eq!(captured[0].messages[3].role, Role::User);
    assert_eq!(captured[0].messages[3].content.len(), 2);
    // Chat: [User, Assistant(2 ToolUse), User(2 ToolResult)]
    assert_eq!(captured[1].messages.len(), 3);
    assert_eq!(captured[1].messages[2].role, Role::User);
    assert_eq!(captured[1].messages[2].content.len(), 2);
}

#[tokio::test]
async fn cross_dialect_streaming_usage_options_responses_lifecycle_and_end_only_tool_reconciliation()
 {
    let mixed = CapturingExecutor::mixed_stream();
    let end_only_tool = Arc::new(CapturingExecutor {
        captured: LeafLock::new(Vec::new()),
        response: GatewayChatResponse {
            blocks: vec![ContentBlock::tool_use("call_end", "ping", json!({}))],
            usage: Some(GatewayUsageTokens {
                input_tokens: 18,
                output_tokens: 7,
                cache_read_tokens: Some(3),
                cache_creation_tokens: None,
            }),
            stop_reason: Some(GatewayStopReason::ToolUse),
        },
        stream_events: Vec::new(),
        fail_with: None,
    });
    let resolver = Arc::new(StaticResolver {
        target_builder: Box::new({
            let mixed = mixed.clone();
            let end_only_tool = end_only_tool.clone();
            move |model| {
                let (upstream_dialect, exec) = if model == "end-only-tool" {
                    (UpstreamDialect::OpenAiChat, end_only_tool.clone())
                } else if model == "end-only-tool-ant" {
                    (UpstreamDialect::AnthropicMessages, end_only_tool.clone())
                } else if model == "gpt-mixed" {
                    (UpstreamDialect::OpenAiChat, mixed.clone())
                } else {
                    (UpstreamDialect::AnthropicMessages, mixed.clone())
                };
                Ok(ResolvedGatewayTarget {
                    public_model_id: model.to_string(),
                    upstream_model: model.to_string(),
                    provider_id: "provider".into(),
                    upstream_dialect,
                    passthrough: None,
                    executor: Some(exec),
                })
            }
        }),
        models: Vec::new(),
    });
    let app = with_ws(
        router(GatewayState::new(
            resolver,
            Arc::new(FixedClock::new(1_700_000_000_000)),
        )),
        "ws_1",
    );

    // 1. OpenAI Chat streaming WITH stream_options.include_usage=true emits dedicated usage chunk
    let chat_with_usage = Request::builder()
        .method(Method::POST)
        .uri("/v1/openai/chat/completions")
        .body(Body::from(
            serde_json::to_vec(&json!({
                "model": "claude-mixed",
                "stream": true,
                "stream_options": { "include_usage": true },
                "messages": [{ "role": "user", "content": "hi" }]
            }))
            .unwrap(),
        ))
        .unwrap();
    let (status, _, sse) = read_text(app.clone().oneshot(chat_with_usage).await.unwrap()).await;
    assert_eq!(status, StatusCode::OK);
    let chunks: Vec<Value> = sse
        .lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .filter(|d| *d != "[DONE]")
        .filter_map(|d| serde_json::from_str::<Value>(d).ok())
        .collect();
    let usage_chunk = chunks
        .iter()
        .find(|c| c["choices"].as_array().is_some_and(Vec::is_empty) && c.get("usage").is_some())
        .expect("stream_options.include_usage=true must emit dedicated choices:[] usage chunk");
    assert_eq!(usage_chunk["usage"]["prompt_tokens"], 25);
    assert_eq!(usage_chunk["usage"]["completion_tokens"], 19);
    assert_eq!(usage_chunk["usage"]["total_tokens"], 44);

    // 2. OpenAI Responses streaming emits full monotonic sequence_number lifecycle & matching item_ids
    let resp_stream = Request::builder()
        .method(Method::POST)
        .uri("/v1/openai/responses")
        .body(Body::from(
            serde_json::to_vec(&json!({
                "model": "claude-mixed",
                "stream": true,
                "input": "check weather and time"
            }))
            .unwrap(),
        ))
        .unwrap();
    let (status, _, sse) = read_text(app.clone().oneshot(resp_stream).await.unwrap()).await;
    assert_eq!(status, StatusCode::OK);
    let events: Vec<Value> = sse
        .lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .filter_map(|d| serde_json::from_str::<Value>(d).ok())
        .collect();
    for (expected_seq, evt) in events.iter().enumerate() {
        assert_eq!(
            evt["sequence_number"].as_u64(),
            Some(expected_seq as u64),
            "monotonic sequence_number at event {evt}"
        );
    }
    let event_types: Vec<&str> = events.iter().map(|e| e["type"].as_str().unwrap()).collect();
    assert_eq!(event_types[0], "response.created");
    assert_eq!(event_types[1], "response.in_progress");
    assert!(event_types.contains(&"response.output_item.added"));
    assert!(event_types.contains(&"response.content_part.added"));
    assert!(event_types.contains(&"response.output_text.delta"));
    assert!(event_types.contains(&"response.output_text.done"));
    assert!(event_types.contains(&"response.content_part.done"));
    assert!(event_types.contains(&"response.function_call_arguments.delta"));
    assert!(event_types.contains(&"response.function_call_arguments.done"));
    assert!(event_types.contains(&"response.output_item.done"));
    assert_eq!(*event_types.last().unwrap(), "response.completed");
    let completed = events.last().unwrap();
    assert_eq!(completed["response"]["output"].as_array().unwrap().len(), 3);

    // 3. Anthropic streaming emits input_tokens in message_delta AND reconciles End-only tool call
    let ant_end_only = Request::builder()
        .method(Method::POST)
        .uri("/v1/messages")
        .body(Body::from(
            serde_json::to_vec(&json!({
                "model": "end-only-tool",
                "max_tokens": 64,
                "stream": true,
                "messages": [{ "role": "user", "content": "ping" }]
            }))
            .unwrap(),
        ))
        .unwrap();
    let (status, _, sse) = read_text(app.clone().oneshot(ant_end_only).await.unwrap()).await;
    assert_eq!(status, StatusCode::OK);
    assert!(sse.contains("\"type\":\"tool_use\""));
    assert!(sse.contains("\"call_end\""));
    assert!(sse.contains("\"input_tokens\":18"));
    assert!(sse.contains("\"output_tokens\":7"));

    // 4. OpenAI Chat & Responses streaming also reconcile End-only tool call
    let chat_end_only = Request::builder()
        .method(Method::POST)
        .uri("/v1/openai/chat/completions")
        .body(Body::from(
            serde_json::to_vec(&json!({
                "model": "end-only-tool-ant",
                "stream": true,
                "messages": [{ "role": "user", "content": "ping" }]
            }))
            .unwrap(),
        ))
        .unwrap();
    let (status, _, sse) = read_text(app.clone().oneshot(chat_end_only).await.unwrap()).await;
    assert_eq!(status, StatusCode::OK);
    assert!(sse.contains("\"call_end\""));
    assert!(sse.contains("\"finish_reason\":\"tool_calls\""));

    let resp_end_only = Request::builder()
        .method(Method::POST)
        .uri("/v1/openai/responses")
        .body(Body::from(
            serde_json::to_vec(&json!({
                "model": "end-only-tool-ant",
                "stream": true,
                "input": "ping"
            }))
            .unwrap(),
        ))
        .unwrap();
    let (status, _, sse) = read_text(app.oneshot(resp_end_only).await.unwrap()).await;
    assert_eq!(status, StatusCode::OK);
    assert!(sse.contains("\"call_end\""));
    assert!(sse.contains("event: response.completed"));
}

#[tokio::test]
async fn cross_dialect_streaming_errors_emit_protocol_error_frames() {
    let failing = CapturingExecutor::failing(GatewayExecutionErrorKind::RateLimited, "429_rate");
    let sink = RecordingSink::new();
    let resolver = Arc::new(StaticResolver {
        target_builder: Box::new({
            let failing = failing.clone();
            move |model| {
                Ok(ResolvedGatewayTarget {
                    public_model_id: model.to_string(),
                    upstream_model: model.to_string(),
                    provider_id: "provider".into(),
                    upstream_dialect: UpstreamDialect::Gemini,
                    passthrough: None,
                    executor: Some(failing.clone()),
                })
            }
        }),
        models: Vec::new(),
    });
    let app = with_ws(
        router(
            GatewayState::new(resolver, Arc::new(FixedClock::new(1_700_000_000_000)))
                .with_usage_sink(sink.clone()),
        ),
        "ws_1",
    );

    // Anthropic SSE error uses mapped rate_limit_error
    let ant_req = Request::builder()
        .method(Method::POST)
        .uri("/v1/messages")
        .body(Body::from(
            r#"{"model":"gemini-2.5","max_tokens":16,"stream":true,"messages":[{"role":"user","content":"hi"}]}"#,
        ))
        .unwrap();
    let (status, _, sse) = read_text(app.clone().oneshot(ant_req).await.unwrap()).await;
    assert_eq!(status, StatusCode::OK);
    assert!(sse.contains("event: error"));
    assert!(sse.contains("\"rate_limit_error\""));

    // OpenAI Chat SSE emits structured error object before [DONE]
    let chat_req = Request::builder()
        .method(Method::POST)
        .uri("/v1/openai/chat/completions")
        .body(Body::from(
            r#"{"model":"gemini-2.5","stream":true,"messages":[{"role":"user","content":"hi"}]}"#,
        ))
        .unwrap();
    let (status, _, sse) = read_text(app.clone().oneshot(chat_req).await.unwrap()).await;
    assert_eq!(status, StatusCode::OK);
    assert!(sse.contains("\"rate_limit_exceeded\""));
    assert!(sse.contains("data: [DONE]"));

    // OpenAI Responses SSE emits event: error and event: response.failed
    let resp_req = Request::builder()
        .method(Method::POST)
        .uri("/v1/openai/responses")
        .body(Body::from(
            r#"{"model":"gemini-2.5","stream":true,"input":"hi"}"#,
        ))
        .unwrap();
    let (status, _, sse) = read_text(app.oneshot(resp_req).await.unwrap()).await;
    assert_eq!(status, StatusCode::OK);
    assert!(sse.contains("event: error"));
    assert!(sse.contains("event: response.failed"));
    assert!(sse.contains("\"rate_limit_exceeded\""));

    assert_eq!(sink.events().len(), 3);
    assert!(sink.events().iter().all(|e| e.status_code == 429));
}

#[tokio::test]
async fn real_tcp_streaming_fault_matrix_handles_rst_partial_chunks_and_client_cancel() {
    use futures::StreamExt as _;
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    // S1: Pre-header abrupt TCP drop returns UpstreamError::Transport (never a fake 200).
    let s1_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let s1_addr = s1_listener.local_addr().unwrap();
    let s1_server = tokio::spawn(async move {
        if let Ok((mut socket, _)) = s1_listener.accept().await {
            let mut buf = vec![0_u8; 4096];
            let _ = socket.read(&mut buf).await;
            drop(socket);
        }
    });
    let upstream = crate::upstream::HttpGatewayUpstream::new(std::time::Duration::from_secs(5));
    let s1_err = upstream
        .forward(crate::upstream::UpstreamRequest {
            method: Method::POST,
            url: format!("http://{s1_addr}/v1/messages"),
            allow_loopback: true,
            allow_private_http: false,
            headers: Vec::new(),
            body: b"{}".to_vec(),
        })
        .await;
    assert!(
        matches!(s1_err, Err(crate::upstream::UpstreamError::Transport(_))),
        "S1 pre-header TCP drop must surface UpstreamError::Transport"
    );
    s1_server.abort();

    // S2 & S3: Chunked SSE stream delivers partial text_delta / partial tool_use JSON
    // and then abruptly drops TCP without sending the terminal 0-length chunk ->
    // stream MUST yield Err(UpstreamError::Transport) and NEVER claim clean end_turn.
    for (label, partial_sse) in [
        (
            "S2 partial text_delta",
            "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"delta\":{\"type\":\"text_delta\",\"text\":\"hel\"}}\n\n",
        ),
        (
            "S3 partial tool_use JSON",
            "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"cmd\\\":\\\"ls\"}}\n\n",
        ),
    ] {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let partial = partial_sse.to_owned();
        let server = tokio::spawn(async move {
            if let Ok((mut socket, _)) = listener.accept().await {
                let mut buf = vec![0_u8; 4096];
                let _ = socket.read(&mut buf).await;
                let chunk_hdr = format!("{:x}\r\n", partial.len());
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n{chunk_hdr}{partial}\r\n"
                );
                let _ = socket.write_all(head.as_bytes()).await;
                let _ = socket.flush().await;
                // Deliberately omit terminating `0\r\n\r\n` and drop TCP socket.
                drop(socket);
            }
        });
        let mut resp = upstream
            .forward(crate::upstream::UpstreamRequest {
                method: Method::POST,
                url: format!("http://{addr}/v1/messages"),
                allow_loopback: true,
                allow_private_http: false,
                headers: Vec::new(),
                body: b"{}".to_vec(),
            })
            .await
            .unwrap();
        let mut observed_data = String::new();
        let mut saw_transport_err = false;
        while let Some(item) = resp.body.next().await {
            match item {
                Ok(bytes) => observed_data.push_str(&String::from_utf8_lossy(&bytes)),
                Err(crate::upstream::UpstreamError::Transport(_)) => {
                    saw_transport_err = true;
                    break;
                }
                Err(other) => panic!("{label}: unexpected error {other:?}"),
            }
        }
        assert!(
            !observed_data.contains("end_turn"),
            "{label}: truncated stream must never synthesize end_turn"
        );
        assert!(
            saw_transport_err,
            "{label}: mid-stream TCP drop without chunk terminator must surface Transport error"
        );
        server.abort();
    }

    // S4: Downstream client drops the response body stream mid-flight ->
    // upstream server observes socket closure promptly (no leaked upstream task).
    let (closed_tx, closed_rx) = tokio::sync::oneshot::channel::<()>();
    let s4_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let s4_addr = s4_listener.local_addr().unwrap();
    let s4_server = tokio::spawn(async move {
        if let Ok((mut socket, _)) = s4_listener.accept().await {
            let mut buf = vec![0_u8; 4096];
            let _ = socket.read(&mut buf).await;
            let first = "event: ping\ndata: {}\n\n";
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n{first}\r\n",
                first.len()
            );
            let _ = socket.write_all(head.as_bytes()).await;
            let _ = socket.flush().await;
            // Wait until the downstream drop closes the peer TCP socket.
            let mut drain = [0_u8; 16];
            let _ = socket.read(&mut drain).await;
            let _ = closed_tx.send(());
        }
    });
    let mut s4_resp = upstream
        .forward(crate::upstream::UpstreamRequest {
            method: Method::POST,
            url: format!("http://{s4_addr}/v1/messages"),
            allow_loopback: true,
            allow_private_http: false,
            headers: Vec::new(),
            body: b"{}".to_vec(),
        })
        .await
        .unwrap();
    let first_chunk = tokio::time::timeout(std::time::Duration::from_secs(2), s4_resp.body.next())
        .await
        .expect("S4 first chunk")
        .unwrap()
        .unwrap();
    assert!(String::from_utf8_lossy(&first_chunk).contains("ping"));
    // Drop the downstream stream handle without consuming the rest.
    drop(s4_resp);
    tokio::time::timeout(std::time::Duration::from_secs(2), closed_rx)
        .await
        .expect("S4 dropping downstream response must promptly close upstream socket")
        .unwrap();
    s4_server.abort();
}
