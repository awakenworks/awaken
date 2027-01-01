// @formal surface requirement=product.public_dto.anti_corruption
// @formal reason: Cross-dialect wire translation between Anthropic Messages, OpenAI Chat/Responses,
// @formal reason: and gateway-owned neutral chat types; fails closed on unsupported features.
//! Fail-closed cross-dialect translation between Anthropic/OpenAI wire payloads
//! and gateway-owned [`GatewayChatRequest`](crate::types::GatewayChatRequest) types.

pub(crate) mod anthropic;
pub(crate) mod openai;

use axum::http::StatusCode;
use axum::response::Response;
use serde_json::Value;

use crate::types::{
    GatewayExecutionError, GatewayExecutionErrorKind, GatewayUsageTokens, InboundDialect,
    anthropic_error_response, openai_error_response,
};

/// Translation failure (always client-visible 400 invalid_request_error).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub(crate) struct TranslationError(pub(crate) String);

impl TranslationError {
    pub(crate) fn new(message: impl Into<String>) -> Self {
        Self(message.into())
    }
}

/// Extract token usage from a parsed JSON value in either Anthropic or OpenAI shape.
#[must_use]
pub(crate) fn extract_usage_from_value(
    dialect: InboundDialect,
    value: &Value,
) -> Option<GatewayUsageTokens> {
    match dialect {
        InboundDialect::AnthropicMessages | InboundDialect::AnthropicCountTokens => {
            let usage = value
                .get("usage")
                .or_else(|| value.get("message").and_then(|m| m.get("usage")))?;
            let input_tokens = usage.get("input_tokens").and_then(Value::as_u64)?;
            let output_tokens = usage
                .get("output_tokens")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            Some(GatewayUsageTokens {
                input_tokens,
                output_tokens,
                cache_read_tokens: usage.get("cache_read_input_tokens").and_then(Value::as_u64),
                cache_creation_tokens: usage
                    .get("cache_creation_input_tokens")
                    .and_then(Value::as_u64),
            })
        }
        InboundDialect::OpenAiChat => {
            let usage = value.get("usage")?;
            let input_tokens = usage.get("prompt_tokens").and_then(Value::as_u64)?;
            let output_tokens = usage
                .get("completion_tokens")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let cache_read_tokens = usage
                .get("prompt_tokens_details")
                .and_then(|d| d.get("cached_tokens"))
                .and_then(Value::as_u64);
            Some(GatewayUsageTokens {
                input_tokens,
                output_tokens,
                cache_read_tokens,
                cache_creation_tokens: None,
            })
        }
        InboundDialect::OpenAiResponses => {
            let usage = value
                .get("usage")
                .or_else(|| value.get("response").and_then(|r| r.get("usage")))?;
            let input_tokens = usage.get("input_tokens").and_then(Value::as_u64)?;
            let output_tokens = usage
                .get("output_tokens")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let cache_read_tokens = usage
                .get("input_tokens_details")
                .and_then(|d| d.get("cached_tokens"))
                .and_then(Value::as_u64);
            Some(GatewayUsageTokens {
                input_tokens,
                output_tokens,
                cache_read_tokens,
                cache_creation_tokens: None,
            })
        }
    }
}

/// Extract token usage from a non-streaming JSON body in either Anthropic or OpenAI shape.
#[must_use]
pub(crate) fn extract_usage_from_json(
    dialect: InboundDialect,
    body: &[u8],
) -> Option<GatewayUsageTokens> {
    let value: Value = serde_json::from_slice(body).ok()?;
    extract_usage_from_value(dialect, &value)
}

/// Merge incremental usage fields observed on an SSE `data:` JSON frame.
///
/// Handles Anthropic's split usage across `message_start` (`message.usage.input_tokens`)
/// and `message_delta` (`usage.output_tokens`), OpenAI Chat's `stream_options.include_usage`
/// chunk, and OpenAI Responses' `response.completed` / `response.incomplete` payload.
pub(crate) fn merge_sse_usage(
    dialect: InboundDialect,
    current: &mut Option<GatewayUsageTokens>,
    data: &[u8],
) {
    let Ok(value) = serde_json::from_slice::<Value>(data) else {
        return;
    };
    match dialect {
        InboundDialect::AnthropicMessages | InboundDialect::AnthropicCountTokens => {
            let usage = value
                .get("message")
                .and_then(|m| m.get("usage"))
                .or_else(|| value.get("usage"));
            let Some(usage) = usage.filter(|v| v.is_object()) else {
                return;
            };
            let input_tokens = usage.get("input_tokens").and_then(Value::as_u64);
            let output_tokens = usage.get("output_tokens").and_then(Value::as_u64);
            let cache_read = usage.get("cache_read_input_tokens").and_then(Value::as_u64);
            let cache_creation = usage
                .get("cache_creation_input_tokens")
                .and_then(Value::as_u64);
            if input_tokens.is_none()
                && output_tokens.is_none()
                && cache_read.is_none()
                && cache_creation.is_none()
            {
                return;
            }
            let entry = current.get_or_insert_with(GatewayUsageTokens::default);
            if let Some(tokens) = input_tokens {
                entry.input_tokens = tokens;
            }
            if let Some(tokens) = output_tokens {
                entry.output_tokens = tokens;
            }
            if let Some(tokens) = cache_read {
                entry.cache_read_tokens = Some(tokens);
            }
            if let Some(tokens) = cache_creation {
                entry.cache_creation_tokens = Some(tokens);
            }
        }
        InboundDialect::OpenAiChat | InboundDialect::OpenAiResponses => {
            if let Some(tokens) = extract_usage_from_value(dialect, &value) {
                *current = Some(tokens);
            }
        }
    }
}

/// Classify a [`GatewayExecutionErrorKind`] into HTTP status and Anthropic/OpenAI error labels.
#[must_use]
pub(crate) const fn classify_execution_error(
    kind: GatewayExecutionErrorKind,
) -> (StatusCode, &'static str, &'static str, &'static str) {
    match kind {
        GatewayExecutionErrorKind::InvalidRequest => (
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            "invalid_request_error",
            "invalid_request",
        ),
        GatewayExecutionErrorKind::ModelNotFound => (
            StatusCode::NOT_FOUND,
            "not_found_error",
            "invalid_request_error",
            "model_not_found",
        ),
        GatewayExecutionErrorKind::RateLimited => (
            StatusCode::TOO_MANY_REQUESTS,
            "rate_limit_error",
            "rate_limit_error",
            "rate_limit_exceeded",
        ),
        GatewayExecutionErrorKind::Overloaded => (
            StatusCode::SERVICE_UNAVAILABLE,
            "overloaded_error",
            "server_error",
            "overloaded",
        ),
        GatewayExecutionErrorKind::Timeout => (
            StatusCode::GATEWAY_TIMEOUT,
            "api_error",
            "server_error",
            "upstream_timeout",
        ),
        GatewayExecutionErrorKind::ContentFiltered => (
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            "invalid_request_error",
            "content_filter",
        ),
        GatewayExecutionErrorKind::UpstreamError => (
            StatusCode::BAD_GATEWAY,
            "api_error",
            "server_error",
            "upstream_error",
        ),
    }
}

/// Map a [`GatewayExecutionError`] from cross-dialect execution to the caller's wire error envelope.
pub(crate) fn execution_error_response(
    dialect: InboundDialect,
    error: &GatewayExecutionError,
    request_id: &str,
) -> Response {
    let (status, anthropic_type, openai_type, openai_code) = classify_execution_error(error.kind);
    let sanitized = error.to_string();
    if dialect.is_anthropic() {
        anthropic_error_response(status, anthropic_type, sanitized, request_id)
    } else {
        openai_error_response(
            status,
            openai_type,
            Some(openai_code),
            sanitized,
            request_id,
        )
    }
}
