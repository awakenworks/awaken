// @formal surface requirement=product.public_dto.anti_corruption
// @formal reason: OpenAI Platform compatible Chat Completions, Responses, and Models handlers;
// @formal reason: enforces delegated model bounds, same-dialect passthrough, and fail-closed translation.
//! OpenAI Platform compatible handlers:
//! - `POST /v1/openai/chat/completions` & `POST /v1/chat/completions`
//! - `POST /v1/openai/responses` & `POST /v1/responses`
//! - `GET /v1/openai/models` & `GET /v1/openai/models/{*id}`

use std::sync::Arc;

use async_trait::async_trait;
use awaken_credential_contract::DelegatedInferenceAccess;
use awaken_time::WallClockExt as _;
use axum::Json;
use axum::body::Body;
use axum::extract::{Extension, Path, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use bytes::Bytes;
use serde_json::{Value, json};
use tokio::sync::mpsc;

use crate::GatewayState;
use crate::passthrough::{PassthroughContext, execute_passthrough};
use crate::translate::openai::{
    chat_request_to_neutral, chat_response_from_neutral, map_stop_reason_to_openai,
    responses_failed_skeleton, responses_in_progress_skeleton, responses_request_to_neutral,
    responses_response_from_neutral, responses_response_from_neutral_with_output,
};
use crate::translate::{classify_execution_error, execution_error_response};
use crate::types::{
    GatewayChatRequest, GatewayCrossDialectExecutor, GatewayModelEntry, GatewayStreamSink,
    GatewayUsageEvent, InboundDialect, RequiredGatewayWorkspace, ResolvedGatewayTarget,
    next_request_id, openai_error_response, reject_non_llm_executor_selector,
    resolve_error_response,
};

/// `POST /v1/openai/chat/completions` and `POST /v1/chat/completions`.
pub(crate) async fn post_chat_completions(
    State(state): State<GatewayState>,
    RequiredGatewayWorkspace(workspace_id): RequiredGatewayWorkspace,
    delegated: Option<Extension<DelegatedInferenceAccess>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    handle_openai_post(
        state,
        workspace_id,
        delegated.map(|Extension(a)| a),
        headers,
        body,
        InboundDialect::OpenAiChat,
        "/v1/chat/completions",
    )
    .await
}

/// `POST /v1/openai/responses` and `POST /v1/responses`.
pub(crate) async fn post_responses(
    State(state): State<GatewayState>,
    RequiredGatewayWorkspace(workspace_id): RequiredGatewayWorkspace,
    delegated: Option<Extension<DelegatedInferenceAccess>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    handle_openai_post(
        state,
        workspace_id,
        delegated.map(|Extension(a)| a),
        headers,
        body,
        InboundDialect::OpenAiResponses,
        "/v1/responses",
    )
    .await
}

/// `GET /v1/openai/models` — OpenAI list models response.
pub(crate) async fn list_openai_models(
    State(state): State<GatewayState>,
    RequiredGatewayWorkspace(workspace_id): RequiredGatewayWorkspace,
    delegated: Option<Extension<DelegatedInferenceAccess>>,
) -> Response {
    let request_id = next_request_id();
    let models = match state.resolver.list_models(&workspace_id).await {
        Ok(models) => models,
        Err(error) => {
            return resolve_error_response(InboundDialect::OpenAiChat, error, &request_id);
        }
    };
    let delegated_access = delegated.map(|Extension(access)| access);
    let data: Vec<Value> = models
        .into_iter()
        .filter(|entry| {
            delegated_access
                .as_ref()
                .is_none_or(|access| access.permits_model(&entry.id))
        })
        .map(project_openai_model)
        .collect();
    let mut resp = (
        StatusCode::OK,
        Json(json!({ "object": "list", "data": data })),
    )
        .into_response();
    if let Ok(val) = HeaderValue::from_str(&request_id) {
        resp.headers_mut().insert("x-request-id", val);
    }
    resp
}

/// `GET /v1/openai/models/{*id}` — Retrieve one OpenAI model entry.
pub(crate) async fn get_openai_model(
    State(state): State<GatewayState>,
    RequiredGatewayWorkspace(workspace_id): RequiredGatewayWorkspace,
    delegated: Option<Extension<DelegatedInferenceAccess>>,
    Path(id): Path<String>,
) -> Response {
    let request_id = next_request_id();
    let models = match state.resolver.list_models(&workspace_id).await {
        Ok(models) => models,
        Err(error) => {
            return resolve_error_response(InboundDialect::OpenAiChat, error, &request_id);
        }
    };
    let delegated_access = delegated.map(|Extension(access)| access);
    let Some(found) = models.into_iter().find(|entry| entry.id == id) else {
        return openai_error_response(
            StatusCode::NOT_FOUND,
            "invalid_request_error",
            Some("model_not_found"),
            format!("model `{id}` was not found in workspace"),
            &request_id,
        );
    };
    if let Some(access) = delegated_access.as_ref()
        && !access.permits_model(&found.id)
    {
        return openai_error_response(
            StatusCode::FORBIDDEN,
            "permission_error",
            Some("model_not_permitted"),
            format!("delegated inference token does not permit model `{id}`"),
            &request_id,
        );
    }
    let mut resp = (StatusCode::OK, Json(project_openai_model(found))).into_response();
    if let Ok(val) = HeaderValue::from_str(&request_id) {
        resp.headers_mut().insert("x-request-id", val);
    }
    resp
}

fn project_openai_model(entry: GatewayModelEntry) -> Value {
    json!({
        "id": entry.id,
        "object": "model",
        "created": entry.created_unix_secs,
        "owned_by": entry.owned_by,
    })
}

async fn handle_openai_post(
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
            return openai_error_response(
                StatusCode::BAD_REQUEST,
                "invalid_request_error",
                Some("invalid_json"),
                format!("invalid JSON body: {error}"),
                &request_id,
            );
        }
    };
    let Some(requested_model) = payload.get("model").and_then(Value::as_str) else {
        return openai_error_response(
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            Some("missing_required_parameter"),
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
        return openai_error_response(
            StatusCode::FORBIDDEN,
            "permission_error",
            Some("model_not_permitted"),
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
        return openai_error_response(
            StatusCode::FORBIDDEN,
            "permission_error",
            Some("model_not_permitted"),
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
    let include_usage = payload
        .get("stream_options")
        .and_then(|o| o.get("include_usage"))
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

    let Some(executor) = target.executor.clone() else {
        return openai_error_response(
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            Some("unsupported_dialect_translation"),
            format!(
                "cross-dialect translation from {} to `{}` is not available for model `{}`",
                dialect.as_str(),
                target.upstream_dialect.as_str(),
                target.public_model_id
            ),
            &request_id,
        );
    };

    let neutral_request = match dialect {
        InboundDialect::OpenAiChat => {
            chat_request_to_neutral(&payload, &target.provider_id, &target.upstream_model)
        }
        InboundDialect::OpenAiResponses => {
            responses_request_to_neutral(&payload, &target.provider_id, &target.upstream_model)
        }
        _ => unreachable!("OpenAI handler serves OpenAI dialects only"),
    };
    let neutral_request = match neutral_request {
        Ok(req) => req,
        Err(error) => {
            return openai_error_response(
                StatusCode::BAD_REQUEST,
                "invalid_request_error",
                Some("unsupported_feature"),
                error.to_string(),
                &request_id,
            );
        }
    };

    if requested_streaming {
        execute_openai_streaming(
            state,
            executor,
            neutral_request,
            target,
            workspace_id,
            delegated_access,
            dialect,
            include_usage,
            request_id,
        )
    } else {
        execute_openai_non_streaming(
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
async fn execute_openai_non_streaming(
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
    let created_unix_secs = (state.clock.now_ms() / 1_000) as i64;
    let object_id = match dialect {
        InboundDialect::OpenAiChat => format!("chatcmpl-{}", uuid::Uuid::now_v7().simple()),
        InboundDialect::OpenAiResponses => format!("resp_{}", uuid::Uuid::now_v7().simple()),
        _ => unreachable!(),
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
    let body = match dialect {
        InboundDialect::OpenAiChat => chat_response_from_neutral(
            &object_id,
            created_unix_secs,
            &target.public_model_id,
            &response,
        ),
        InboundDialect::OpenAiResponses => responses_response_from_neutral(
            &object_id,
            created_unix_secs,
            &target.public_model_id,
            &response,
        ),
        _ => unreachable!(),
    };
    let mut resp = (StatusCode::OK, Json(body)).into_response();
    if let Ok(val) = HeaderValue::from_str(&request_id) {
        resp.headers_mut().insert("x-request-id", val);
    }
    resp
}

#[allow(clippy::too_many_arguments)]
fn execute_openai_streaming(
    state: GatewayState,
    executor: Arc<dyn GatewayCrossDialectExecutor>,
    neutral_request: GatewayChatRequest,
    target: ResolvedGatewayTarget,
    workspace_id: String,
    delegated_access: Option<DelegatedInferenceAccess>,
    dialect: InboundDialect,
    include_usage: bool,
    request_id: String,
) -> Response {
    let (tx, rx) = mpsc::channel::<OpenAiStreamDelta>(64);
    let sink = OpenAiChannelDeltaSink { tx };
    let executor_task =
        tokio::spawn(async move { executor.infer_streaming(neutral_request, &sink).await });
    let created_unix_secs = (state.clock.now_ms() / 1_000) as i64;
    let body = if dialect == InboundDialect::OpenAiChat {
        stream_openai_chat(
            rx,
            executor_task,
            state.usage_sink,
            target,
            workspace_id,
            delegated_access,
            include_usage,
            request_id.clone(),
            created_unix_secs,
        )
    } else {
        stream_openai_responses(
            rx,
            executor_task,
            state.usage_sink,
            target,
            workspace_id,
            delegated_access,
            request_id.clone(),
            created_unix_secs,
        )
    };
    let mut resp = Response::new(body);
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
        resp.headers_mut().insert("x-request-id", val);
    }
    resp
}

#[allow(clippy::too_many_arguments)]
fn stream_openai_chat(
    mut rx: mpsc::Receiver<OpenAiStreamDelta>,
    executor_task: tokio::task::JoinHandle<
        Result<crate::types::GatewayChatResponse, crate::types::GatewayExecutionError>,
    >,
    usage_sink: Arc<dyn crate::types::GatewayUsageSink>,
    target: ResolvedGatewayTarget,
    workspace_id: String,
    delegated_access: Option<DelegatedInferenceAccess>,
    include_usage: bool,
    request_id: String,
    created_unix_secs: i64,
) -> Body {
    let object_id = format!("chatcmpl-{}", uuid::Uuid::now_v7().simple());
    let public_model = target.public_model_id;
    let provider_id = target.provider_id;
    let upstream_model = target.upstream_model;
    let upstream_dialect = target.upstream_dialect;
    let sse_stream = async_stream::stream! {
        let role_chunk = json!({
            "id": object_id,
            "object": "chat.completion.chunk",
            "created": created_unix_secs,
            "model": public_model,
            "choices": [{ "index": 0, "delta": { "role": "assistant" }, "logprobs": Value::Null, "finish_reason": Value::Null }]
        });
        yield Ok::<Bytes, std::io::Error>(Bytes::from(format!("data: {role_chunk}\n\n")));
        let mut streamed_any_text = false;
        let mut tool_indices: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
        let mut next_tool_idx = 0usize;
        while let Some(delta) = rx.recv().await {
            match delta {
                OpenAiStreamDelta::Text(text) => {
                    if text.is_empty() {
                        continue;
                    }
                    streamed_any_text = true;
                    let chunk = json!({
                        "id": object_id,
                        "object": "chat.completion.chunk",
                        "created": created_unix_secs,
                        "model": public_model,
                        "choices": [{ "index": 0, "delta": { "content": text }, "logprobs": Value::Null, "finish_reason": Value::Null }]
                    });
                    yield Ok(Bytes::from(format!("data: {chunk}\n\n")));
                }
                OpenAiStreamDelta::ToolCall { call_id, tool_id, args_delta } => {
                    let is_new = !tool_indices.contains_key(&call_id);
                    let idx = *tool_indices.entry(call_id.clone()).or_insert_with(|| {
                        let i = next_tool_idx;
                        next_tool_idx += 1;
                        i
                    });
                    let tool_delta = if is_new {
                        json!({ "index": idx, "id": call_id, "type": "function", "function": { "name": tool_id, "arguments": args_delta } })
                    } else {
                        json!({ "index": idx, "function": { "arguments": args_delta } })
                    };
                    let chunk = json!({
                        "id": object_id,
                        "object": "chat.completion.chunk",
                        "created": created_unix_secs,
                        "model": public_model,
                        "choices": [{ "index": 0, "delta": { "tool_calls": [tool_delta] }, "logprobs": Value::Null, "finish_reason": Value::Null }]
                    });
                    yield Ok(Bytes::from(format!("data: {chunk}\n\n")));
                }
            }
        }
        match executor_task.await {
            Ok(Ok(final_resp)) => {
                // Reconcile any committed text or tool calls not delivered incrementally via sink.
                if !streamed_any_text {
                    let fallback_text = final_resp.text_content();
                    if !fallback_text.is_empty() {
                        let chunk = json!({
                            "id": object_id,
                            "object": "chat.completion.chunk",
                            "created": created_unix_secs,
                            "model": public_model,
                            "choices": [{ "index": 0, "delta": { "content": fallback_text }, "logprobs": Value::Null, "finish_reason": Value::Null }]
                        });
                        yield Ok(Bytes::from(format!("data: {chunk}\n\n")));
                    }
                }
                for (call_id, tool_id, arguments) in final_resp.tool_calls() {
                    if tool_indices.contains_key(call_id) {
                        continue;
                    }
                    let idx = next_tool_idx;
                    next_tool_idx += 1;
                    tool_indices.insert(call_id.to_string(), idx);
                    let args = serde_json::to_string(arguments).unwrap_or_else(|_| "{}".to_string());
                    let chunk = json!({
                        "id": object_id,
                        "object": "chat.completion.chunk",
                        "created": created_unix_secs,
                        "model": public_model,
                        "choices": [{
                            "index": 0,
                            "delta": {
                                "tool_calls": [{
                                    "index": idx,
                                    "id": call_id,
                                    "type": "function",
                                    "function": { "name": tool_id, "arguments": args }
                                }]
                            },
                            "logprobs": Value::Null,
                            "finish_reason": Value::Null
                        }]
                    });
                    yield Ok(Bytes::from(format!("data: {chunk}\n\n")));
                }

                let finish_reason = map_stop_reason_to_openai(
                    final_resp.stop_reason,
                    !final_resp.tool_calls().is_empty(),
                );
                let done_chunk = json!({
                    "id": object_id,
                    "object": "chat.completion.chunk",
                    "created": created_unix_secs,
                    "model": public_model,
                    "choices": [{ "index": 0, "delta": {}, "logprobs": Value::Null, "finish_reason": finish_reason }],
                });
                yield Ok(Bytes::from(format!("data: {done_chunk}\n\n")));

                if include_usage {
                    let input_tokens = final_resp.usage.as_ref().map_or(0, |u| u.input_tokens);
                    let output_tokens = final_resp.usage.as_ref().map_or(0, |u| u.output_tokens);
                    let mut usage = json!({
                        "prompt_tokens": input_tokens,
                        "completion_tokens": output_tokens,
                        "total_tokens": input_tokens.saturating_add(output_tokens),
                    });
                    if let Some(cached) = final_resp.usage.as_ref().and_then(|u| u.cache_read_tokens) {
                        usage["prompt_tokens_details"] = json!({ "cached_tokens": cached });
                    }
                    let usage_chunk = json!({
                        "id": object_id,
                        "object": "chat.completion.chunk",
                        "created": created_unix_secs,
                        "model": public_model,
                        "choices": [],
                        "usage": usage,
                    });
                    yield Ok(Bytes::from(format!("data: {usage_chunk}\n\n")));
                }

                usage_sink.record(GatewayUsageEvent {
                    request_id,
                    workspace_id,
                    delegated_token_id: delegated_access.as_ref().map(|a| a.token_id.clone()),
                    session_id: delegated_access.as_ref().and_then(|a| a.session_id.clone()),
                    run_id: delegated_access.as_ref().and_then(|a| a.run_id.clone()),
                    inbound_dialect: InboundDialect::OpenAiChat,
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
                let (status, _, openai_type, openai_code) = classify_execution_error(error.kind);
                let err_chunk = json!({
                    "error": {
                        "message": error.to_string(),
                        "type": openai_type,
                        "param": Value::Null,
                        "code": openai_code,
                    }
                });
                yield Ok(Bytes::from(format!("data: {err_chunk}\n\n")));
                usage_sink.record(GatewayUsageEvent {
                    request_id,
                    workspace_id,
                    delegated_token_id: delegated_access.as_ref().map(|a| a.token_id.clone()),
                    session_id: delegated_access.as_ref().and_then(|a| a.session_id.clone()),
                    run_id: delegated_access.as_ref().and_then(|a| a.run_id.clone()),
                    inbound_dialect: InboundDialect::OpenAiChat,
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
                let err_chunk = json!({
                    "error": {
                        "message": "upstream streaming task terminated",
                        "type": "server_error",
                        "param": Value::Null,
                        "code": "upstream_error",
                    }
                });
                yield Ok(Bytes::from(format!("data: {err_chunk}\n\n")));
            }
        }
        yield Ok(Bytes::from("data: [DONE]\n\n"));
    };
    Body::from_stream(sse_stream)
}

#[allow(clippy::too_many_arguments)]
fn stream_openai_responses(
    mut rx: mpsc::Receiver<OpenAiStreamDelta>,
    executor_task: tokio::task::JoinHandle<
        Result<crate::types::GatewayChatResponse, crate::types::GatewayExecutionError>,
    >,
    usage_sink: Arc<dyn crate::types::GatewayUsageSink>,
    target: ResolvedGatewayTarget,
    workspace_id: String,
    delegated_access: Option<DelegatedInferenceAccess>,
    request_id: String,
    created_unix_secs: i64,
) -> Body {
    let object_id = format!("resp_{}", uuid::Uuid::now_v7().simple());
    let public_model = target.public_model_id;
    let provider_id = target.provider_id;
    let upstream_model = target.upstream_model;
    let upstream_dialect = target.upstream_dialect;
    let sse_stream = async_stream::stream! {
        let mut seq: u64 = 0;
        let skeleton = responses_in_progress_skeleton(&object_id, created_unix_secs, &public_model);

        let created_evt = json!({
            "type": "response.created",
            "response": skeleton,
            "sequence_number": seq,
        });
        seq += 1;
        yield Ok::<Bytes, std::io::Error>(Bytes::from(format!(
            "event: response.created\ndata: {created_evt}\n\n"
        )));

        let in_progress_evt = json!({
            "type": "response.in_progress",
            "response": responses_in_progress_skeleton(&object_id, created_unix_secs, &public_model),
            "sequence_number": seq,
        });
        seq += 1;
        yield Ok(Bytes::from(format!(
            "event: response.in_progress\ndata: {in_progress_evt}\n\n"
        )));

        let mut next_output_index: usize = 0;
        let mut open_message: Option<(usize, String, String)> = None;
        let mut open_tools: std::collections::HashMap<String, (usize, String, String, String)> =
            std::collections::HashMap::new();
        let mut completed_outputs: Vec<(usize, Value)> = Vec::new();
        let mut emitted_text_item = false;

        while let Some(delta) = rx.recv().await {
            match delta {
                OpenAiStreamDelta::Text(text) => {
                    if text.is_empty() {
                        continue;
                    }
                    if open_message.is_none() {
                        let out_idx = next_output_index;
                        next_output_index += 1;
                        let msg_id = format!("msg_{}", uuid::Uuid::now_v7().simple());
                        let added_evt = json!({
                            "type": "response.output_item.added",
                            "output_index": out_idx,
                            "item": {
                                "id": msg_id,
                                "type": "message",
                                "status": "in_progress",
                                "role": "assistant",
                                "content": [],
                            },
                            "sequence_number": seq,
                        });
                        seq += 1;
                        yield Ok(Bytes::from(format!(
                            "event: response.output_item.added\ndata: {added_evt}\n\n"
                        )));

                        let part_evt = json!({
                            "type": "response.content_part.added",
                            "item_id": msg_id,
                            "output_index": out_idx,
                            "content_index": 0,
                            "part": {
                                "type": "output_text",
                                "text": "",
                                "annotations": [],
                                "logprobs": [],
                            },
                            "sequence_number": seq,
                        });
                        seq += 1;
                        yield Ok(Bytes::from(format!(
                            "event: response.content_part.added\ndata: {part_evt}\n\n"
                        )));

                        open_message = Some((out_idx, msg_id, String::new()));
                        emitted_text_item = true;
                    }
                    let delta_frame = open_message.as_mut().map(|(out_idx, msg_id, acc)| {
                        acc.push_str(&text);
                        let evt = json!({
                            "type": "response.output_text.delta",
                            "item_id": msg_id,
                            "output_index": *out_idx,
                            "content_index": 0,
                            "delta": text,
                            "logprobs": [],
                            "sequence_number": seq,
                        });
                        seq += 1;
                        format!("event: response.output_text.delta\ndata: {evt}\n\n")
                    });
                    if let Some(frame) = delta_frame {
                        yield Ok(Bytes::from(frame));
                    }
                }
                OpenAiStreamDelta::ToolCall { call_id, tool_id, args_delta } => {
                    if let Some((out_idx, msg_id, full_text)) = open_message.take() {
                        let text_done = json!({
                            "type": "response.output_text.done",
                            "item_id": msg_id,
                            "output_index": out_idx,
                            "content_index": 0,
                            "text": full_text,
                            "logprobs": [],
                            "sequence_number": seq,
                        });
                        seq += 1;
                        yield Ok(Bytes::from(format!(
                            "event: response.output_text.done\ndata: {text_done}\n\n"
                        )));

                        let part_done = json!({
                            "type": "response.content_part.done",
                            "item_id": msg_id,
                            "output_index": out_idx,
                            "content_index": 0,
                            "part": {
                                "type": "output_text",
                                "text": full_text,
                                "annotations": [],
                                "logprobs": [],
                            },
                            "sequence_number": seq,
                        });
                        seq += 1;
                        yield Ok(Bytes::from(format!(
                            "event: response.content_part.done\ndata: {part_done}\n\n"
                        )));

                        let completed_msg = json!({
                            "id": msg_id,
                            "type": "message",
                            "status": "completed",
                            "role": "assistant",
                            "content": [{
                                "type": "output_text",
                                "text": full_text,
                                "annotations": [],
                                "logprobs": [],
                            }],
                        });
                        let item_done = json!({
                            "type": "response.output_item.done",
                            "output_index": out_idx,
                            "item": completed_msg,
                            "sequence_number": seq,
                        });
                        seq += 1;
                        yield Ok(Bytes::from(format!(
                            "event: response.output_item.done\ndata: {item_done}\n\n"
                        )));
                        completed_outputs.push((out_idx, completed_msg));
                    }

                    if !open_tools.contains_key(&call_id) {
                        let out_idx = next_output_index;
                        next_output_index += 1;
                        let fc_id = format!("fc_{}", uuid::Uuid::now_v7().simple());
                        let added_evt = json!({
                            "type": "response.output_item.added",
                            "output_index": out_idx,
                            "item": {
                                "id": fc_id,
                                "type": "function_call",
                                "status": "in_progress",
                                "call_id": call_id,
                                "name": tool_id,
                                "arguments": "",
                            },
                            "sequence_number": seq,
                        });
                        seq += 1;
                        yield Ok(Bytes::from(format!(
                            "event: response.output_item.added\ndata: {added_evt}\n\n"
                        )));
                        open_tools.insert(call_id.clone(), (out_idx, fc_id, tool_id.clone(), String::new()));
                    }
                    let tool_delta_frame = if !args_delta.is_empty() {
                        open_tools
                            .get_mut(&call_id)
                            .map(|(out_idx, fc_id, _, acc)| {
                                acc.push_str(&args_delta);
                                let evt = json!({
                                    "type": "response.function_call_arguments.delta",
                                    "item_id": fc_id,
                                    "output_index": *out_idx,
                                    "delta": args_delta,
                                    "sequence_number": seq,
                                });
                                seq += 1;
                                format!(
                                    "event: response.function_call_arguments.delta\ndata: {evt}\n\n"
                                )
                            })
                    } else {
                        None
                    };
                    if let Some(frame) = tool_delta_frame {
                        yield Ok(Bytes::from(frame));
                    }
                }
            }
        }

        if let Some((out_idx, msg_id, full_text)) = open_message.take() {
            let text_done = json!({
                "type": "response.output_text.done",
                "item_id": msg_id,
                "output_index": out_idx,
                "content_index": 0,
                "text": full_text,
                "logprobs": [],
                "sequence_number": seq,
            });
            seq += 1;
            yield Ok(Bytes::from(format!(
                "event: response.output_text.done\ndata: {text_done}\n\n"
            )));

            let part_done = json!({
                "type": "response.content_part.done",
                "item_id": msg_id,
                "output_index": out_idx,
                "content_index": 0,
                "part": {
                    "type": "output_text",
                    "text": full_text,
                    "annotations": [],
                    "logprobs": [],
                },
                "sequence_number": seq,
            });
            seq += 1;
            yield Ok(Bytes::from(format!(
                "event: response.content_part.done\ndata: {part_done}\n\n"
            )));

            let completed_msg = json!({
                "id": msg_id,
                "type": "message",
                "status": "completed",
                "role": "assistant",
                "content": [{
                    "type": "output_text",
                    "text": full_text,
                    "annotations": [],
                    "logprobs": [],
                }],
            });
            let item_done = json!({
                "type": "response.output_item.done",
                "output_index": out_idx,
                "item": completed_msg,
                "sequence_number": seq,
            });
            seq += 1;
            yield Ok(Bytes::from(format!(
                "event: response.output_item.done\ndata: {item_done}\n\n"
            )));
            completed_outputs.push((out_idx, completed_msg));
        }

        let mut emitted_tool_ids: std::collections::HashSet<String> =
            std::collections::HashSet::new();
        let mut sorted_tools: Vec<(usize, String, String, String, String)> = open_tools
            .into_iter()
            .map(|(call_id, (out_idx, fc_id, name, args))| (out_idx, call_id, fc_id, name, args))
            .collect();
        sorted_tools.sort_by_key(|(out_idx, ..)| *out_idx);
        for (out_idx, call_id, fc_id, name, full_args) in sorted_tools {
            emitted_tool_ids.insert(call_id.clone());
            let args_done = json!({
                "type": "response.function_call_arguments.done",
                "item_id": fc_id,
                "output_index": out_idx,
                "name": name,
                "arguments": full_args,
                "sequence_number": seq,
            });
            seq += 1;
            yield Ok(Bytes::from(format!(
                "event: response.function_call_arguments.done\ndata: {args_done}\n\n"
            )));
            let completed_fc = json!({
                "id": fc_id,
                "type": "function_call",
                "status": "completed",
                "call_id": call_id,
                "name": name,
                "arguments": full_args,
            });
            let item_done = json!({
                "type": "response.output_item.done",
                "output_index": out_idx,
                "item": completed_fc,
                "sequence_number": seq,
            });
            seq += 1;
            yield Ok(Bytes::from(format!(
                "event: response.output_item.done\ndata: {item_done}\n\n"
            )));
            completed_outputs.push((out_idx, completed_fc));
        }

        match executor_task.await {
            Ok(Ok(final_resp)) => {
                // Reconcile any committed text or tool calls not delivered incrementally via sink.
                if !emitted_text_item {
                    let fallback_text = final_resp.text_content();
                    if !fallback_text.is_empty() {
                        let out_idx = next_output_index;
                        next_output_index += 1;
                        let msg_id = format!("msg_{}", uuid::Uuid::now_v7().simple());
                        let added_evt = json!({
                            "type": "response.output_item.added",
                            "output_index": out_idx,
                            "item": {
                                "id": msg_id,
                                "type": "message",
                                "status": "in_progress",
                                "role": "assistant",
                                "content": [],
                            },
                            "sequence_number": seq,
                        });
                        seq += 1;
                        yield Ok(Bytes::from(format!(
                            "event: response.output_item.added\ndata: {added_evt}\n\n"
                        )));
                        let part_evt = json!({
                            "type": "response.content_part.added",
                            "item_id": msg_id,
                            "output_index": out_idx,
                            "content_index": 0,
                            "part": { "type": "output_text", "text": "", "annotations": [], "logprobs": [] },
                            "sequence_number": seq,
                        });
                        seq += 1;
                        yield Ok(Bytes::from(format!(
                            "event: response.content_part.added\ndata: {part_evt}\n\n"
                        )));
                        let delta_evt = json!({
                            "type": "response.output_text.delta",
                            "item_id": msg_id,
                            "output_index": out_idx,
                            "content_index": 0,
                            "delta": fallback_text,
                            "logprobs": [],
                            "sequence_number": seq,
                        });
                        seq += 1;
                        yield Ok(Bytes::from(format!(
                            "event: response.output_text.delta\ndata: {delta_evt}\n\n"
                        )));
                        let text_done = json!({
                            "type": "response.output_text.done",
                            "item_id": msg_id,
                            "output_index": out_idx,
                            "content_index": 0,
                            "text": fallback_text,
                            "logprobs": [],
                            "sequence_number": seq,
                        });
                        seq += 1;
                        yield Ok(Bytes::from(format!(
                            "event: response.output_text.done\ndata: {text_done}\n\n"
                        )));
                        let part_done = json!({
                            "type": "response.content_part.done",
                            "item_id": msg_id,
                            "output_index": out_idx,
                            "content_index": 0,
                            "part": { "type": "output_text", "text": fallback_text, "annotations": [], "logprobs": [] },
                            "sequence_number": seq,
                        });
                        seq += 1;
                        yield Ok(Bytes::from(format!(
                            "event: response.content_part.done\ndata: {part_done}\n\n"
                        )));
                        let completed_msg = json!({
                            "id": msg_id,
                            "type": "message",
                            "status": "completed",
                            "role": "assistant",
                            "content": [{ "type": "output_text", "text": fallback_text, "annotations": [], "logprobs": [] }],
                        });
                        let item_done = json!({
                            "type": "response.output_item.done",
                            "output_index": out_idx,
                            "item": completed_msg,
                            "sequence_number": seq,
                        });
                        seq += 1;
                        yield Ok(Bytes::from(format!(
                            "event: response.output_item.done\ndata: {item_done}\n\n"
                        )));
                        completed_outputs.push((out_idx, completed_msg));
                    }
                }
                for (call_id, name, arguments) in final_resp.tool_calls() {
                    if emitted_tool_ids.contains(call_id) {
                        continue;
                    }
                    let out_idx = next_output_index;
                    next_output_index += 1;
                    let fc_id = format!("fc_{}", uuid::Uuid::now_v7().simple());
                    let full_args = serde_json::to_string(arguments).unwrap_or_else(|_| "{}".to_string());
                    let added_evt = json!({
                        "type": "response.output_item.added",
                        "output_index": out_idx,
                        "item": {
                            "id": fc_id,
                            "type": "function_call",
                            "status": "in_progress",
                            "call_id": call_id,
                            "name": name,
                            "arguments": "",
                        },
                        "sequence_number": seq,
                    });
                    seq += 1;
                    yield Ok(Bytes::from(format!(
                        "event: response.output_item.added\ndata: {added_evt}\n\n"
                    )));
                    if !full_args.is_empty() {
                        let delta_evt = json!({
                            "type": "response.function_call_arguments.delta",
                            "item_id": fc_id,
                            "output_index": out_idx,
                            "delta": full_args,
                            "sequence_number": seq,
                        });
                        seq += 1;
                        yield Ok(Bytes::from(format!(
                            "event: response.function_call_arguments.delta\ndata: {delta_evt}\n\n"
                        )));
                    }
                    let args_done = json!({
                        "type": "response.function_call_arguments.done",
                        "item_id": fc_id,
                        "output_index": out_idx,
                        "name": name,
                        "arguments": full_args,
                        "sequence_number": seq,
                    });
                    seq += 1;
                    yield Ok(Bytes::from(format!(
                        "event: response.function_call_arguments.done\ndata: {args_done}\n\n"
                    )));
                    let completed_fc = json!({
                        "id": fc_id,
                        "type": "function_call",
                        "status": "completed",
                        "call_id": call_id,
                        "name": name,
                        "arguments": full_args,
                    });
                    let item_done = json!({
                        "type": "response.output_item.done",
                        "output_index": out_idx,
                        "item": completed_fc,
                        "sequence_number": seq,
                    });
                    seq += 1;
                    yield Ok(Bytes::from(format!(
                        "event: response.output_item.done\ndata: {item_done}\n\n"
                    )));
                    completed_outputs.push((out_idx, completed_fc));
                }

                completed_outputs.sort_by_key(|(out_idx, _)| *out_idx);
                let outputs: Vec<Value> = completed_outputs.into_iter().map(|(_, item)| item).collect();
                let completed_body = responses_response_from_neutral_with_output(
                    &object_id,
                    created_unix_secs,
                    &public_model,
                    &final_resp,
                    outputs,
                );
                let terminal_event = if completed_body["status"] == "incomplete" {
                    "response.incomplete"
                } else {
                    "response.completed"
                };
                let completed_evt = json!({
                    "type": terminal_event,
                    "response": completed_body,
                    "sequence_number": seq,
                });
                yield Ok(Bytes::from(format!(
                    "event: {terminal_event}\ndata: {completed_evt}\n\n"
                )));
                usage_sink.record(GatewayUsageEvent {
                    request_id,
                    workspace_id,
                    delegated_token_id: delegated_access.as_ref().map(|a| a.token_id.clone()),
                    session_id: delegated_access.as_ref().and_then(|a| a.session_id.clone()),
                    run_id: delegated_access.as_ref().and_then(|a| a.run_id.clone()),
                    inbound_dialect: InboundDialect::OpenAiResponses,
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
                let (status, _, _, openai_code) = classify_execution_error(error.kind);
                let msg = error.to_string();
                let err_evt = json!({
                    "type": "error",
                    "code": openai_code,
                    "message": msg,
                    "param": Value::Null,
                    "sequence_number": seq,
                });
                seq += 1;
                yield Ok(Bytes::from(format!("event: error\ndata: {err_evt}\n\n")));
                let failed_evt = json!({
                    "type": "response.failed",
                    "response": responses_failed_skeleton(&object_id, created_unix_secs, &public_model, openai_code, &msg),
                    "sequence_number": seq,
                });
                yield Ok(Bytes::from(format!(
                    "event: response.failed\ndata: {failed_evt}\n\n"
                )));
                usage_sink.record(GatewayUsageEvent {
                    request_id,
                    workspace_id,
                    delegated_token_id: delegated_access.as_ref().map(|a| a.token_id.clone()),
                    session_id: delegated_access.as_ref().and_then(|a| a.session_id.clone()),
                    run_id: delegated_access.as_ref().and_then(|a| a.run_id.clone()),
                    inbound_dialect: InboundDialect::OpenAiResponses,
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
                let msg = "upstream streaming task terminated";
                let err_evt = json!({
                    "type": "error",
                    "code": "upstream_error",
                    "message": msg,
                    "param": Value::Null,
                    "sequence_number": seq,
                });
                seq += 1;
                yield Ok(Bytes::from(format!("event: error\ndata: {err_evt}\n\n")));
                let failed_evt = json!({
                    "type": "response.failed",
                    "response": responses_failed_skeleton(&object_id, created_unix_secs, &public_model, "upstream_error", msg),
                    "sequence_number": seq,
                });
                yield Ok(Bytes::from(format!(
                    "event: response.failed\ndata: {failed_evt}\n\n"
                )));
            }
        }
    };
    Body::from_stream(sse_stream)
}

enum OpenAiStreamDelta {
    Text(String),
    ToolCall {
        call_id: String,
        tool_id: String,
        args_delta: String,
    },
}

struct OpenAiChannelDeltaSink {
    tx: mpsc::Sender<OpenAiStreamDelta>,
}

#[async_trait]
impl GatewayStreamSink for OpenAiChannelDeltaSink {
    async fn on_text(&self, chunk: &str) {
        let _ = self
            .tx
            .send(OpenAiStreamDelta::Text(chunk.to_string()))
            .await;
    }

    async fn on_tool_call_delta(&self, call_id: &str, tool_id: &str, args_delta: &str) {
        let _ = self
            .tx
            .send(OpenAiStreamDelta::ToolCall {
                call_id: call_id.to_string(),
                tool_id: tool_id.to_string(),
                args_delta: args_delta.to_string(),
            })
            .await;
    }
}
