// @formal surface requirement=product.public_dto.anti_corruption
// @formal reason: Claude Platform /v1/messages and /v1/messages/count_tokens HTTP handlers;
// @formal reason: enforces delegated model bounds, same-dialect passthrough, and fail-closed translation.
//! Claude Platform compatible handlers: `POST /v1/messages` and `POST /v1/messages/count_tokens`.

use std::sync::Arc;

use async_trait::async_trait;
use awaken_credential_contract::DelegatedInferenceAccess;
use axum::Json;
use axum::body::Body;
use axum::extract::{Extension, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use bytes::Bytes;
use serde_json::{Value, json};
use tokio::sync::mpsc;

use crate::GatewayState;
use crate::passthrough::{PassthroughContext, execute_passthrough};
use crate::translate::anthropic::{
    map_stop_reason_to_anthropic, request_to_neutral, response_from_neutral, sse_frame,
};
use crate::translate::{classify_execution_error, execution_error_response};
use crate::types::{
    GatewayChatRequest, GatewayCrossDialectExecutor, GatewayStreamSink, GatewayUsageEvent,
    InboundDialect, RequiredGatewayWorkspace, ResolvedGatewayTarget, anthropic_error_response,
    next_request_id, reject_non_llm_executor_selector, resolve_error_response,
};

/// `POST /v1/messages` — Create a Message (Anthropic Messages API).
pub(crate) async fn post_messages(
    State(state): State<GatewayState>,
    RequiredGatewayWorkspace(workspace_id): RequiredGatewayWorkspace,
    delegated: Option<Extension<DelegatedInferenceAccess>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    handle_anthropic_post(
        state,
        workspace_id,
        delegated.map(|Extension(a)| a),
        headers,
        body,
        InboundDialect::AnthropicMessages,
        "/v1/messages",
    )
    .await
}

/// `POST /v1/messages/count_tokens` — Count tokens for a Messages request.
pub(crate) async fn post_count_tokens(
    State(state): State<GatewayState>,
    RequiredGatewayWorkspace(workspace_id): RequiredGatewayWorkspace,
    delegated: Option<Extension<DelegatedInferenceAccess>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    handle_anthropic_post(
        state,
        workspace_id,
        delegated.map(|Extension(a)| a),
        headers,
        body,
        InboundDialect::AnthropicCountTokens,
        "/v1/messages/count_tokens",
    )
    .await
}

async fn handle_anthropic_post(
    state: GatewayState,
    workspace_id: String,
    delegated_access: Option<DelegatedInferenceAccess>,
    headers: HeaderMap,
    body: Bytes,
    dialect: InboundDialect,
    canonical_v1_path: &'static str,
) -> Response {
    let request_id = next_request_id();
    let payload: Value = match serde_json::from_slice(&body) {
        Ok(value) => value,
        Err(error) => {
            return anthropic_error_response(
                StatusCode::BAD_REQUEST,
                "invalid_request_error",
                format!("invalid JSON body: {error}"),
                &request_id,
            );
        }
    };
    let Some(requested_model) = payload.get("model").and_then(Value::as_str) else {
        return anthropic_error_response(
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            "missing required string field `model`",
            &request_id,
        );
    };
    if let Err(error) = reject_non_llm_executor_selector(requested_model) {
        return resolve_error_response(dialect, error, &request_id);
    }
    if let Some(access) = delegated_access.as_ref()
        && !access.permits_model(requested_model)
    {
        return anthropic_error_response(
            StatusCode::FORBIDDEN,
            "permission_error",
            format!("delegated inference token does not permit model `{requested_model}`"),
            &request_id,
        );
    }

    let target = match state
        .resolver
        .resolve_target(&workspace_id, requested_model, dialect)
        .await
    {
        Ok(target) => target,
        Err(error) => return resolve_error_response(dialect, error, &request_id),
    };
    if let Some(access) = delegated_access.as_ref()
        && !access.permits_model(&target.public_model_id)
        && !access.permits_model(requested_model)
    {
        return anthropic_error_response(
            StatusCode::FORBIDDEN,
            "permission_error",
            format!(
                "delegated inference token does not permit resolved model `{}`",
                target.public_model_id
            ),
            &request_id,
        );
    }

    let requested_streaming = payload
        .get("stream")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    if target.upstream_dialect.supports_passthrough(dialect)
        && let Some(endpoint) = target.passthrough.as_ref()
    {
        return execute_passthrough(
            &state,
            PassthroughContext {
                request_id: &request_id,
                workspace_id: &workspace_id,
                delegated_token_id: delegated_access.as_ref().map(|a| a.token_id.as_str()),
                session_id: delegated_access
                    .as_ref()
                    .and_then(|a| a.session_id.as_deref()),
                run_id: delegated_access.as_ref().and_then(|a| a.run_id.as_deref()),
                inbound_dialect: dialect,
                canonical_v1_path,
                requested_streaming,
            },
            &headers,
            payload,
            &target,
            endpoint,
        )
        .await;
    }

    if dialect == InboundDialect::AnthropicCountTokens {
        return anthropic_error_response(
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            format!(
                "POST /v1/messages/count_tokens requires an anthropic_messages upstream dialect (resolved `{}`)",
                target.upstream_dialect.as_str()
            ),
            &request_id,
        );
    }

    let Some(executor) = target.executor.clone() else {
        return anthropic_error_response(
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            format!(
                "cross-dialect translation from anthropic_messages to `{}` is not available for model `{}`",
                target.upstream_dialect.as_str(),
                target.public_model_id
            ),
            &request_id,
        );
    };

    let neutral_request =
        match request_to_neutral(&payload, &target.provider_id, &target.upstream_model) {
            Ok(req) => req,
            Err(error) => {
                return anthropic_error_response(
                    StatusCode::BAD_REQUEST,
                    "invalid_request_error",
                    error.to_string(),
                    &request_id,
                );
            }
        };

    if requested_streaming {
        execute_anthropic_streaming(
            state,
            executor,
            neutral_request,
            target,
            workspace_id,
            delegated_access,
            dialect,
            request_id,
        )
    } else {
        execute_anthropic_non_streaming(
            state,
            executor,
            neutral_request,
            target,
            workspace_id,
            delegated_access,
            dialect,
            request_id,
        )
        .await
    }
}

#[allow(clippy::too_many_arguments)]
async fn execute_anthropic_non_streaming(
    state: GatewayState,
    executor: Arc<dyn GatewayCrossDialectExecutor>,
    neutral_request: GatewayChatRequest,
    target: ResolvedGatewayTarget,
    workspace_id: String,
    delegated_access: Option<DelegatedInferenceAccess>,
    dialect: InboundDialect,
    request_id: String,
) -> Response {
    let response = match executor.infer(neutral_request).await {
        Ok(resp) => resp,
        Err(error) => return execution_error_response(dialect, &error, &request_id),
    };
    state.usage_sink.record(GatewayUsageEvent {
        request_id: request_id.clone(),
        workspace_id,
        delegated_token_id: delegated_access.as_ref().map(|a| a.token_id.clone()),
        session_id: delegated_access.as_ref().and_then(|a| a.session_id.clone()),
        run_id: delegated_access.as_ref().and_then(|a| a.run_id.clone()),
        inbound_dialect: dialect,
        upstream_dialect: target.upstream_dialect,
        provider_id: target.provider_id,
        public_model_id: target.public_model_id.clone(),
        upstream_model: target.upstream_model,
        passthrough: false,
        streaming: false,
        status_code: StatusCode::OK.as_u16(),
        usage: response.usage.clone(),
    });
    let message_id = format!("msg_{}", uuid::Uuid::now_v7().simple());
    let body = response_from_neutral(&message_id, &target.public_model_id, &response);
    let mut resp = (StatusCode::OK, Json(body)).into_response();
    if let Ok(val) = HeaderValue::from_str(&request_id) {
        resp.headers_mut().insert("request-id", val);
    }
    resp
}

#[allow(clippy::too_many_arguments)]
fn execute_anthropic_streaming(
    state: GatewayState,
    executor: Arc<dyn GatewayCrossDialectExecutor>,
    neutral_request: GatewayChatRequest,
    target: ResolvedGatewayTarget,
    workspace_id: String,
    delegated_access: Option<DelegatedInferenceAccess>,
    dialect: InboundDialect,
    request_id: String,
) -> Response {
    let (tx, mut rx) = mpsc::channel::<StreamDelta>(64);
    let sink = ChannelDeltaSink { tx };
    let executor_task =
        tokio::spawn(async move { executor.infer_streaming(neutral_request, &sink).await });

    let message_id = format!("msg_{}", uuid::Uuid::now_v7().simple());
    let public_model = target.public_model_id;
    let usage_sink = Arc::clone(&state.usage_sink);
    let request_id_clone = request_id.clone();
    let provider_id = target.provider_id;
    let upstream_model = target.upstream_model;
    let upstream_dialect = target.upstream_dialect;

    let sse_stream = async_stream::stream! {
        let start = json!({
            "type": "message_start",
            "message": {
                "id": message_id,
                "type": "message",
                "role": "assistant",
                "content": [],
                "model": public_model,
                "stop_reason": Value::Null,
                "stop_sequence": Value::Null,
                "usage": { "input_tokens": 0, "output_tokens": 0 },
            }
        });
        yield Ok::<Bytes, std::io::Error>(Bytes::from(sse_frame("message_start", &start)));

        let mut next_block_index: usize = 0;
        let mut open_text_index: Option<usize> = None;
        let mut streamed_any_text = false;
        let mut open_tool_blocks: std::collections::HashMap<String, usize> = std::collections::HashMap::new();

        while let Some(delta) = rx.recv().await {
            match delta {
                StreamDelta::Text(chunk) => {
                    if chunk.is_empty() {
                        continue;
                    }
                    streamed_any_text = true;
                    let idx = match open_text_index {
                        Some(i) => i,
                        None => {
                            let i = next_block_index;
                            next_block_index += 1;
                            open_text_index = Some(i);
                            yield Ok(Bytes::from(sse_frame(
                                "content_block_start",
                                &json!({
                                    "type": "content_block_start",
                                    "index": i,
                                    "content_block": { "type": "text", "text": "" }
                                }),
                            )));
                            i
                        }
                    };
                    yield Ok(Bytes::from(sse_frame(
                        "content_block_delta",
                        &json!({
                            "type": "content_block_delta",
                            "index": idx,
                            "delta": { "type": "text_delta", "text": chunk }
                        }),
                    )));
                }
                StreamDelta::ToolCall { call_id, tool_id, args_delta } => {
                    if let Some(i) = open_text_index.take() {
                        yield Ok(Bytes::from(sse_frame(
                            "content_block_stop",
                            &json!({ "type": "content_block_stop", "index": i }),
                        )));
                    }
                    let idx = if let Some(&existing) = open_tool_blocks.get(&call_id) {
                        existing
                    } else {
                        let i = next_block_index;
                        next_block_index += 1;
                        open_tool_blocks.insert(call_id.clone(), i);
                        yield Ok(Bytes::from(sse_frame(
                            "content_block_start",
                            &json!({
                                "type": "content_block_start",
                                "index": i,
                                "content_block": { "type": "tool_use", "id": call_id, "name": tool_id, "input": {} }
                            }),
                        )));
                        i
                    };
                    if !args_delta.is_empty() {
                        yield Ok(Bytes::from(sse_frame(
                            "content_block_delta",
                            &json!({
                                "type": "content_block_delta",
                                "index": idx,
                                "delta": { "type": "input_json_delta", "partial_json": args_delta }
                            }),
                        )));
                    }
                }
            }
        }

        if let Some(i) = open_text_index.take() {
            yield Ok(Bytes::from(sse_frame("content_block_stop", &json!({ "type": "content_block_stop", "index": i }))));
        }
        let emitted_tool_ids: std::collections::HashSet<String> =
            open_tool_blocks.keys().cloned().collect();
        let mut tool_indices: Vec<usize> = open_tool_blocks.into_values().collect();
        tool_indices.sort_unstable();
        for i in tool_indices {
            yield Ok(Bytes::from(sse_frame("content_block_stop", &json!({ "type": "content_block_stop", "index": i }))));
        }

        match executor_task.await {
            Ok(Ok(final_resp)) => {
                // Reconcile any committed blocks that were not emitted incrementally via sink
                // (for example empty-argument tool calls or providers delivering tool calls at End).
                if !streamed_any_text {
                    let fallback_text = final_resp.text_content();
                    if !fallback_text.is_empty() {
                        let i = next_block_index;
                        next_block_index += 1;
                        yield Ok(Bytes::from(sse_frame(
                            "content_block_start",
                            &json!({
                                "type": "content_block_start",
                                "index": i,
                                "content_block": { "type": "text", "text": "" }
                            }),
                        )));
                        yield Ok(Bytes::from(sse_frame(
                            "content_block_delta",
                            &json!({
                                "type": "content_block_delta",
                                "index": i,
                                "delta": { "type": "text_delta", "text": fallback_text }
                            }),
                        )));
                        yield Ok(Bytes::from(sse_frame(
                            "content_block_stop",
                            &json!({ "type": "content_block_stop", "index": i }),
                        )));
                    }
                }
                for (call_id, tool_name, input) in final_resp.tool_calls() {
                    if emitted_tool_ids.contains(call_id) {
                        continue;
                    }
                    let i = next_block_index;
                    next_block_index += 1;
                    yield Ok(Bytes::from(sse_frame(
                        "content_block_start",
                        &json!({
                            "type": "content_block_start",
                            "index": i,
                            "content_block": { "type": "tool_use", "id": call_id, "name": tool_name, "input": {} }
                        }),
                    )));
                    let serialized = serde_json::to_string(input).unwrap_or_else(|_| "{}".to_string());
                    if !serialized.is_empty() {
                        yield Ok(Bytes::from(sse_frame(
                            "content_block_delta",
                            &json!({
                                "type": "content_block_delta",
                                "index": i,
                                "delta": { "type": "input_json_delta", "partial_json": serialized }
                            }),
                        )));
                    }
                    yield Ok(Bytes::from(sse_frame(
                        "content_block_stop",
                        &json!({ "type": "content_block_stop", "index": i }),
                    )));
                }

                let stop_reason = map_stop_reason_to_anthropic(
                    final_resp.stop_reason,
                    !final_resp.tool_calls().is_empty(),
                );
                let input_tokens = final_resp.usage.as_ref().map_or(0, |u| u.input_tokens);
                let output_tokens = final_resp.usage.as_ref().map_or(0, |u| u.output_tokens);
                let mut delta_usage = json!({
                    "input_tokens": input_tokens,
                    "output_tokens": output_tokens,
                });
                if let Some(cache_read) = final_resp.usage.as_ref().and_then(|u| u.cache_read_tokens) {
                    delta_usage["cache_read_input_tokens"] = json!(cache_read);
                }
                if let Some(cache_creation) = final_resp.usage.as_ref().and_then(|u| u.cache_creation_tokens) {
                    delta_usage["cache_creation_input_tokens"] = json!(cache_creation);
                }
                yield Ok(Bytes::from(sse_frame(
                    "message_delta",
                    &json!({
                        "type": "message_delta",
                        "delta": { "stop_reason": stop_reason, "stop_sequence": Value::Null },
                        "usage": delta_usage,
                    }),
                )));
                yield Ok(Bytes::from(sse_frame("message_stop", &json!({ "type": "message_stop" }))));
                usage_sink.record(GatewayUsageEvent {
                    request_id: request_id_clone,
                    workspace_id,
                    delegated_token_id: delegated_access.as_ref().map(|a| a.token_id.clone()),
                    session_id: delegated_access.as_ref().and_then(|a| a.session_id.clone()),
                    run_id: delegated_access.as_ref().and_then(|a| a.run_id.clone()),
                    inbound_dialect: dialect,
                    upstream_dialect,
                    provider_id,
                    public_model_id: public_model,
                    upstream_model,
                    passthrough: false,
                    streaming: true,
                    status_code: StatusCode::OK.as_u16(),
                    usage: final_resp.usage,
                });
            }
            Ok(Err(error)) => {
                let (status, anthropic_type, _, _) = classify_execution_error(error.kind);
                yield Ok(Bytes::from(sse_frame(
                    "error",
                    &json!({ "type": "error", "error": { "type": anthropic_type, "message": error.to_string() } }),
                )));
                usage_sink.record(GatewayUsageEvent {
                    request_id: request_id_clone,
                    workspace_id,
                    delegated_token_id: delegated_access.as_ref().map(|a| a.token_id.clone()),
                    session_id: delegated_access.as_ref().and_then(|a| a.session_id.clone()),
                    run_id: delegated_access.as_ref().and_then(|a| a.run_id.clone()),
                    inbound_dialect: dialect,
                    upstream_dialect,
                    provider_id,
                    public_model_id: public_model,
                    upstream_model,
                    passthrough: false,
                    streaming: true,
                    status_code: status.as_u16(),
                    usage: None,
                });
            }
            Err(_) => {
                yield Ok(Bytes::from(sse_frame(
                    "error",
                    &json!({ "type": "error", "error": { "type": "api_error", "message": "upstream streaming task terminated" } }),
                )));
            }
        }
    };

    let mut resp = Response::new(Body::from_stream(sse_stream));
    *resp.status_mut() = StatusCode::OK;
    resp.headers_mut().insert(
        axum::http::header::CONTENT_TYPE,
        HeaderValue::from_static("text/event-stream; charset=utf-8"),
    );
    resp.headers_mut().insert(
        axum::http::header::CACHE_CONTROL,
        HeaderValue::from_static("no-cache"),
    );
    if let Ok(val) = HeaderValue::from_str(&request_id) {
        resp.headers_mut().insert("request-id", val);
    }
    resp
}

enum StreamDelta {
    Text(String),
    ToolCall {
        call_id: String,
        tool_id: String,
        args_delta: String,
    },
}

struct ChannelDeltaSink {
    tx: mpsc::Sender<StreamDelta>,
}

#[async_trait]
impl GatewayStreamSink for ChannelDeltaSink {
    async fn on_text(&self, chunk: &str) {
        let _ = self.tx.send(StreamDelta::Text(chunk.to_string())).await;
    }

    async fn on_tool_call_delta(&self, call_id: &str, tool_id: &str, args_delta: &str) {
        let _ = self
            .tx
            .send(StreamDelta::ToolCall {
                call_id: call_id.to_string(),
                tool_id: tool_id.to_string(),
                args_delta: args_delta.to_string(),
            })
            .await;
    }
}
