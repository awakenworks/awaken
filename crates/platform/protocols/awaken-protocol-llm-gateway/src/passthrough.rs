// @formal surface requirement=product.public_dto.anti_corruption
// @formal reason: Executes same-dialect passthrough requests with caller credential stripping,
// @formal reason: bounded non-streaming buffering, zero-buffer SSE streaming, and usage emission.
//! Shared same-dialect HTTP passthrough execution for Anthropic and OpenAI routes.

use std::sync::Arc;

use axum::body::Body;
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode};
use axum::response::Response;
use bytes::Bytes;
use futures::StreamExt as _;
use serde_json::Value;

use crate::GatewayState;
use crate::translate::{extract_usage_from_json, merge_sse_usage};
use crate::types::{
    GatewayUsageEvent, GatewayUsageTokens, InboundDialect, PassthroughEndpoint,
    ResolvedGatewayTarget, anthropic_error_response, openai_error_response,
};
use crate::upstream::{
    MAX_NON_STREAMING_RESPONSE_BYTES, UpstreamError, UpstreamRequest, build_upstream_headers,
    collect_bounded_body, is_sse_response, join_upstream_path,
};

pub(crate) struct PassthroughContext<'a> {
    pub(crate) request_id: &'a str,
    pub(crate) workspace_id: &'a str,
    pub(crate) delegated_token_id: Option<&'a str>,
    pub(crate) session_id: Option<&'a str>,
    pub(crate) run_id: Option<&'a str>,
    pub(crate) inbound_dialect: InboundDialect,
    pub(crate) canonical_v1_path: &'a str,
    pub(crate) requested_streaming: bool,
}

/// Forward a same-dialect JSON payload directly to the upstream provider.
pub(crate) async fn execute_passthrough(
    state: &GatewayState,
    ctx: PassthroughContext<'_>,
    inbound_headers: &HeaderMap,
    mut payload: Value,
    target: &ResolvedGatewayTarget,
    endpoint: &PassthroughEndpoint,
) -> Response {
    if let Some(obj) = payload.as_object_mut() {
        obj.insert(
            "model".to_string(),
            Value::String(target.upstream_model.clone()),
        );
    }
    let body = match serde_json::to_vec(&payload) {
        Ok(bytes) => bytes,
        Err(error) => {
            return gateway_error(
                ctx.inbound_dialect,
                StatusCode::BAD_REQUEST,
                "invalid_request_error",
                Some("invalid_request_body"),
                format!("failed to serialize request body: {error}"),
                ctx.request_id,
            );
        }
    };

    let url = join_upstream_path(&endpoint.base_url, ctx.canonical_v1_path);
    let headers = build_upstream_headers(
        inbound_headers,
        endpoint,
        ctx.inbound_dialect.is_anthropic(),
    );

    let upstream_response = match state
        .upstream
        .forward(UpstreamRequest {
            method: Method::POST,
            url,
            allow_loopback: endpoint.allow_loopback,
            allow_private_http: endpoint.allow_private_http,
            headers,
            body,
        })
        .await
    {
        Ok(response) => response,
        Err(error) => {
            let (status, error_code) = upstream_error_classification(&error);
            tracing::warn!(
                request_id = %ctx.request_id,
                workspace_id = %ctx.workspace_id,
                provider_id = %target.provider_id,
                public_model_id = %target.public_model_id,
                upstream_error_code = error_code,
                error = %error,
                "llm gateway passthrough upstream request failed"
            );
            return gateway_error(
                ctx.inbound_dialect,
                status,
                "api_error",
                Some(error_code),
                error.to_string(),
                ctx.request_id,
            );
        }
    };

    let status = upstream_response.status;
    let mut response_headers = upstream_response.headers;
    ensure_request_id_header(&mut response_headers, ctx.inbound_dialect, ctx.request_id);

    if is_sse_response(&response_headers) {
        let sink = Arc::clone(&state.usage_sink);
        let usage_template = GatewayUsageEvent {
            request_id: ctx.request_id.to_string(),
            workspace_id: ctx.workspace_id.to_string(),
            delegated_token_id: ctx.delegated_token_id.map(ToOwned::to_owned),
            session_id: ctx.session_id.map(ToOwned::to_owned),
            run_id: ctx.run_id.map(ToOwned::to_owned),
            inbound_dialect: ctx.inbound_dialect,
            upstream_dialect: target.upstream_dialect,
            provider_id: target.provider_id.clone(),
            public_model_id: target.public_model_id.clone(),
            upstream_model: target.upstream_model.clone(),
            passthrough: true,
            streaming: true,
            status_code: status.as_u16(),
            usage: None,
        };
        let mut upstream_stream = upstream_response.body;
        let body_stream = async_stream::stream! {
            let mut tracker = SseUsageTracker::new(ctx.inbound_dialect);
            while let Some(chunk) = upstream_stream.next().await {
                match chunk {
                    Ok(bytes) => {
                        tracker.push_chunk(&bytes);
                        yield Ok::<Bytes, std::io::Error>(bytes);
                    }
                    Err(error) => {
                        yield Err(std::io::Error::other(error.to_string()));
                        break;
                    }
                }
            }
            let mut event = usage_template;
            event.usage = tracker.finish();
            sink.record(event);
        };
        let mut response = Response::new(Body::from_stream(body_stream));
        *response.status_mut() = status;
        *response.headers_mut() = response_headers;
        return response;
    }

    let collected = match collect_bounded_body(
        upstream_response.body,
        MAX_NON_STREAMING_RESPONSE_BYTES,
    )
    .await
    {
        Ok(bytes) => bytes,
        Err(error) => {
            let (status, error_code) = upstream_error_classification(&error);
            tracing::warn!(
                request_id = %ctx.request_id,
                workspace_id = %ctx.workspace_id,
                provider_id = %target.provider_id,
                public_model_id = %target.public_model_id,
                upstream_error_code = error_code,
                error = %error,
                "llm gateway passthrough response collection failed"
            );
            return gateway_error(
                ctx.inbound_dialect,
                status,
                "api_error",
                Some(error_code),
                error.to_string(),
                ctx.request_id,
            );
        }
    };

    let usage = if status.is_success() {
        extract_usage_from_json(ctx.inbound_dialect, &collected)
    } else {
        None
    };
    state.usage_sink.record(GatewayUsageEvent {
        request_id: ctx.request_id.to_string(),
        workspace_id: ctx.workspace_id.to_string(),
        delegated_token_id: ctx.delegated_token_id.map(ToOwned::to_owned),
        session_id: ctx.session_id.map(ToOwned::to_owned),
        run_id: ctx.run_id.map(ToOwned::to_owned),
        inbound_dialect: ctx.inbound_dialect,
        upstream_dialect: target.upstream_dialect,
        provider_id: target.provider_id.clone(),
        public_model_id: target.public_model_id.clone(),
        upstream_model: target.upstream_model.clone(),
        passthrough: true,
        streaming: ctx.requested_streaming,
        status_code: status.as_u16(),
        usage,
    });

    let mut response = Response::new(Body::from(collected));
    *response.status_mut() = status;
    *response.headers_mut() = response_headers;
    response
}

fn ensure_request_id_header(headers: &mut HeaderMap, dialect: InboundDialect, request_id: &str) {
    let header_name = if dialect.is_anthropic() {
        "request-id"
    } else {
        "x-request-id"
    };
    if !headers.contains_key(header_name)
        && let Ok(val) = HeaderValue::from_str(request_id)
    {
        headers.insert(header_name, val);
    }
}

fn upstream_error_classification(error: &UpstreamError) -> (StatusCode, &'static str) {
    match error {
        UpstreamError::PolicyDenied(_) => (StatusCode::BAD_GATEWAY, "upstream_policy_denied"),
        UpstreamError::ResponseTooLarge { .. } => {
            (StatusCode::BAD_GATEWAY, "upstream_response_too_large")
        }
        UpstreamError::Transport(_) => (StatusCode::BAD_GATEWAY, "upstream_transport_error"),
    }
}

fn gateway_error(
    dialect: InboundDialect,
    status: StatusCode,
    error_type: &'static str,
    code: Option<&'static str>,
    message: String,
    request_id: &str,
) -> Response {
    if dialect.is_anthropic() {
        anthropic_error_response(status, error_type, message, request_id)
    } else {
        openai_error_response(status, error_type, code, message, request_id)
    }
}

/// Hard per-line cap for SSE usage sniffing so arbitrarily long lines never buffer unboundedly.
const MAX_SSE_LINE_BUFFER_BYTES: usize = 64 * 1024;

/// Bounded, chunk-boundary-safe SSE usage accumulator supporting Anthropic
/// (`message_start` + `message_delta`), OpenAI Chat (`stream_options.include_usage`),
/// and OpenAI Responses (`response.completed` / `response.incomplete`).
struct SseUsageTracker {
    dialect: InboundDialect,
    line_buf: Vec<u8>,
    overflowed_line: bool,
    observed: Option<GatewayUsageTokens>,
}

impl SseUsageTracker {
    fn new(dialect: InboundDialect) -> Self {
        Self {
            dialect,
            line_buf: Vec::new(),
            overflowed_line: false,
            observed: None,
        }
    }

    fn push_chunk(&mut self, chunk: &[u8]) {
        for &byte in chunk {
            if byte == b'\n' {
                if !self.overflowed_line {
                    self.process_line();
                }
                self.line_buf.clear();
                self.overflowed_line = false;
            } else if !self.overflowed_line {
                if self.line_buf.len() < MAX_SSE_LINE_BUFFER_BYTES {
                    self.line_buf.push(byte);
                } else {
                    self.line_buf.clear();
                    self.overflowed_line = true;
                }
            }
        }
    }

    fn finish(mut self) -> Option<GatewayUsageTokens> {
        if !self.overflowed_line && !self.line_buf.is_empty() {
            self.process_line();
        }
        self.observed
    }

    fn process_line(&mut self) {
        let Ok(line) = std::str::from_utf8(&self.line_buf) else {
            return;
        };
        let line = line.trim_end_matches('\r');
        let Some(data) = line.strip_prefix("data:").map(str::trim) else {
            return;
        };
        if data.is_empty() || data == "[DONE]" {
            return;
        }
        merge_sse_usage(self.dialect, &mut self.observed, data.as_bytes());
    }
}
