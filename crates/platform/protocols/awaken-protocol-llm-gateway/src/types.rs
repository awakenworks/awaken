// @formal surface requirement=product.public_dto.anti_corruption
// @formal reason: Core wire vocabulary, port traits, workspace extractor, and error envelopes for
// @formal reason: the stateless LLM gateway; owns no persistence or credential authority.
//! Core types, ports, and wire error envelopes for the stateless LLM Gateway.

use std::sync::Arc;

use async_trait::async_trait;
use awaken_agent_contract::RedactedString;
use awaken_agent_contract::agent::content::ContentBlock;
use awaken_agent_contract::agent::message::Role;
use awaken_runtime_contract::runs::scope::WorkspaceScope;
use axum::Json;
use axum::extract::FromRequestParts;
use axum::http::request::Parts;
use axum::http::{HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Required Workspace extractor for stateless LLM Gateway handlers.
///
/// Fails closed with `401` when no non-empty [`WorkspaceScope`] was stamped by
/// the outer IAM / delegated-token / workspace-addressing layers.
pub struct RequiredGatewayWorkspace(pub String);

impl<S: Send + Sync> FromRequestParts<S> for RequiredGatewayWorkspace {
    type Rejection = Response;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Self::Rejection> {
        let Some(ws) = parts
            .extensions
            .get::<WorkspaceScope>()
            .and_then(WorkspaceScope::non_empty)
        else {
            let request_id = next_request_id();
            let path = parts.uri.path();
            let is_anthropic = path == "/v1/messages" || path == "/v1/messages/count_tokens";
            return Err(if is_anthropic {
                anthropic_error_response(
                    StatusCode::UNAUTHORIZED,
                    "authentication_error",
                    "missing workspace scope",
                    &request_id,
                )
            } else {
                openai_error_response(
                    StatusCode::UNAUTHORIZED,
                    "invalid_request_error",
                    Some("invalid_api_key"),
                    "missing workspace scope",
                    &request_id,
                )
            });
        };
        Ok(Self(ws.to_owned()))
    }
}

/// Inbound wire API dialect selected by the caller's HTTP route.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum InboundDialect {
    /// Claude Platform `POST /v1/messages`.
    AnthropicMessages,
    /// Claude Platform `POST /v1/messages/count_tokens`.
    AnthropicCountTokens,
    /// OpenAI Platform `POST /v1/openai/chat/completions` or `POST /v1/chat/completions`.
    OpenAiChat,
    /// OpenAI Platform `POST /v1/openai/responses` or `POST /v1/responses`.
    OpenAiResponses,
}

impl InboundDialect {
    /// Whether this inbound route speaks Anthropic error envelopes (`true`) or OpenAI ones (`false`).
    #[must_use]
    pub const fn is_anthropic(self) -> bool {
        matches!(self, Self::AnthropicMessages | Self::AnthropicCountTokens)
    }

    /// Stable wire identifier for logging and usage events.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::AnthropicMessages => "anthropic_messages",
            Self::AnthropicCountTokens => "anthropic_count_tokens",
            Self::OpenAiChat => "open_ai_chat",
            Self::OpenAiResponses => "open_ai_responses",
        }
    }
}

/// Concrete upstream provider API dialect for a resolved model offering.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UpstreamDialect {
    AnthropicMessages,
    OpenAiChat,
    OpenAiResponses,
    Gemini,
    VertexGemini,
}

impl UpstreamDialect {
    /// Parse a catalog `api_dialect` string into its typed dialect.
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "anthropic_messages" => Some(Self::AnthropicMessages),
            "open_ai_chat" => Some(Self::OpenAiChat),
            "open_ai_responses" => Some(Self::OpenAiResponses),
            "gemini" => Some(Self::Gemini),
            "vertex_gemini" => Some(Self::VertexGemini),
            _ => None,
        }
    }

    /// Whether an inbound request dialect matches this upstream dialect for zero-loss passthrough.
    #[must_use]
    pub const fn supports_passthrough(self, inbound: InboundDialect) -> bool {
        matches!(
            (inbound, self),
            (
                InboundDialect::AnthropicMessages | InboundDialect::AnthropicCountTokens,
                Self::AnthropicMessages
            ) | (InboundDialect::OpenAiChat, Self::OpenAiChat)
                | (InboundDialect::OpenAiResponses, Self::OpenAiResponses)
        )
    }

    /// Stable string label matching Awaken's catalog dialect vocabulary.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::AnthropicMessages => "anthropic_messages",
            Self::OpenAiChat => "open_ai_chat",
            Self::OpenAiResponses => "open_ai_responses",
            Self::Gemini => "gemini",
            Self::VertexGemini => "vertex_gemini",
        }
    }
}

/// Upstream credential injection mode for direct HTTP passthrough.
#[derive(Debug, Clone)]
pub enum UpstreamAuth {
    /// No upstream auth header (for local unauthenticated runtimes like Ollama).
    None,
    /// `Authorization: Bearer <secret>`.
    Bearer(RedactedString),
    /// `x-api-key: <secret>`.
    AnthropicApiKey(RedactedString),
    /// Explicit header name and value.
    CustomHeader { name: String, value: RedactedString },
}

/// Concrete HTTP upstream target used by the same-dialect passthrough fast path.
#[derive(Debug, Clone)]
pub struct PassthroughEndpoint {
    /// Provider base URL (e.g. `https://api.anthropic.com` or `https://api.openai.com/v1`).
    pub base_url: String,
    /// Materialized upstream credential injected after stripping caller auth headers.
    pub auth: UpstreamAuth,
    /// Extra provider-required headers (for example `anthropic-version`).
    pub extra_headers: Vec<(String, String)>,
    /// Explicitly allow loopback/http URLs (for local model servers or local test fixtures).
    pub allow_loopback: bool,
    /// Explicitly allow admin-configured HTTP/private-LAN URLs in self-hosted/local deployments
    /// while still blocking cloud metadata, link-local, unspecified/multicast/broadcast IPs,
    /// embedded credentials, and non-HTTP(S) schemes.
    pub allow_private_http: bool,
}

/// Gateway-owned message for cross-dialect execution (decoupled from the Runtime engine SPI).
#[derive(Debug, Clone)]
pub struct GatewayChatMessage {
    pub role: Role,
    pub content: Vec<ContentBlock>,
}

/// Gateway-owned function tool definition for cross-dialect execution.
#[derive(Debug, Clone)]
pub struct GatewayToolDef {
    pub name: String,
    pub description: String,
    pub input_schema: Value,
}

/// Gateway-owned neutral request passed to [`GatewayCrossDialectExecutor`].
#[derive(Debug, Clone)]
pub struct GatewayChatRequest {
    pub provider_id: String,
    pub upstream_model: String,
    pub messages: Vec<GatewayChatMessage>,
    pub tools: Vec<GatewayToolDef>,
}

/// Gateway-owned stop reason for cross-dialect execution.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GatewayStopReason {
    NaturalEnd,
    MaxTokens,
    ToolUse,
    StopSequence,
    ContentFilter,
}

/// Gateway-owned neutral response returned by [`GatewayCrossDialectExecutor`].
#[derive(Debug, Clone)]
pub struct GatewayChatResponse {
    pub blocks: Vec<ContentBlock>,
    pub usage: Option<GatewayUsageTokens>,
    pub stop_reason: Option<GatewayStopReason>,
}

impl GatewayChatResponse {
    #[must_use]
    pub fn text_content(&self) -> String {
        awaken_agent_contract::agent::content::extract_text(&self.blocks)
    }

    #[must_use]
    pub fn tool_calls(&self) -> Vec<(&str, &str, &Value)> {
        self.blocks
            .iter()
            .filter_map(|block| match block {
                ContentBlock::ToolUse { id, name, input } => {
                    Some((id.as_str(), name.as_str(), input))
                }
                _ => None,
            })
            .collect()
    }
}

/// Classification of an error returned by [`GatewayCrossDialectExecutor`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GatewayExecutionErrorKind {
    InvalidRequest,
    ModelNotFound,
    RateLimited,
    Overloaded,
    Timeout,
    ContentFiltered,
    UpstreamError,
}

/// Error returned by [`GatewayCrossDialectExecutor`].
#[derive(Debug, Clone, thiserror::Error)]
#[error("upstream model execution failed ({code})")]
pub struct GatewayExecutionError {
    pub kind: GatewayExecutionErrorKind,
    pub code: String,
}

/// Live streaming sink for cross-dialect execution.
#[async_trait]
pub trait GatewayStreamSink: Send + Sync {
    async fn on_text(&self, chunk: &str);
    async fn on_tool_call_delta(&self, call_id: &str, tool_id: &str, args_delta: &str);
}

/// Protocol-owned execution port for cross-dialect model calls.
///
/// Implemented by the composition root over Awaken's provider adapters so this
/// protocol crate never links the Runtime engine SPI directly.
#[async_trait]
pub trait GatewayCrossDialectExecutor: Send + Sync {
    async fn infer(
        &self,
        request: GatewayChatRequest,
    ) -> Result<GatewayChatResponse, GatewayExecutionError>;

    async fn infer_streaming(
        &self,
        request: GatewayChatRequest,
        sink: &dyn GatewayStreamSink,
    ) -> Result<GatewayChatResponse, GatewayExecutionError>;
}

/// One resolved stateless LLM target ready for passthrough or cross-dialect execution.
pub struct ResolvedGatewayTarget {
    /// Canonical model identifier echoed back to callers and usage sinks.
    pub public_model_id: String,
    /// Upstream wire model identifier sent to the provider.
    pub upstream_model: String,
    /// Provider identifier (e.g. `"anthropic"`, `"openai"`, `"deepseek"`, `"gemini"`).
    pub provider_id: String,
    /// Upstream provider wire dialect.
    pub upstream_dialect: UpstreamDialect,
    /// Optional direct HTTP passthrough target (used when `upstream_dialect` matches inbound).
    pub passthrough: Option<PassthroughEndpoint>,
    /// Optional cross-dialect executor used when inbound and upstream dialects differ.
    pub executor: Option<Arc<dyn GatewayCrossDialectExecutor>>,
}

/// Stateless LLM model entry exposed by `GET /v1/openai/models` (and discoverable via `/v1/models`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GatewayModelEntry {
    pub id: String,
    pub owned_by: String,
    pub created_unix_secs: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_dialect: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_output_tokens: Option<u32>,
}

/// Resolution failure from [`LlmGatewayTargetResolver`].
#[derive(Debug, Clone, thiserror::Error)]
pub enum GatewayResolveError {
    #[error("invalid model selector: {0}")]
    InvalidModel(String),
    #[error(
        "model `{model}` uses non-LLM executor `{executor}`; stateless LLM gateway supports provider LLM models only"
    )]
    UnsupportedExecutor { model: String, executor: String },
    #[error("model `{0}` was not found in workspace")]
    ModelNotFound(String),
    #[error("workspace is not authorized to access model `{0}`")]
    Forbidden(String),
    #[error("no active provider credential is available for model `{model}`: {reason}")]
    CredentialUnavailable { model: String, reason: String },
    #[error("model gateway resolution is unavailable: {0}")]
    Unavailable(String),
}

/// Port resolving a Workspace-scoped model identifier into a live stateless LLM target.
#[async_trait]
pub trait LlmGatewayTargetResolver: Send + Sync {
    async fn resolve_target(
        &self,
        workspace_id: &str,
        requested_model: &str,
        inbound_dialect: InboundDialect,
    ) -> Result<ResolvedGatewayTarget, GatewayResolveError>;

    async fn list_models(
        &self,
        workspace_id: &str,
    ) -> Result<Vec<GatewayModelEntry>, GatewayResolveError>;
}

/// Token usage summary extracted from a completed gateway call.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GatewayUsageTokens {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: Option<u64>,
    pub cache_creation_tokens: Option<u64>,
}

/// Usage observation emitted after a gateway request finishes.
#[derive(Debug, Clone)]
pub struct GatewayUsageEvent {
    pub request_id: String,
    pub workspace_id: String,
    pub delegated_token_id: Option<String>,
    pub session_id: Option<String>,
    pub run_id: Option<String>,
    pub inbound_dialect: InboundDialect,
    pub upstream_dialect: UpstreamDialect,
    pub provider_id: String,
    pub public_model_id: String,
    pub upstream_model: String,
    pub passthrough: bool,
    pub streaming: bool,
    pub status_code: u16,
    pub usage: Option<GatewayUsageTokens>,
}

/// Sink for gateway usage metering/observability.
pub trait GatewayUsageSink: Send + Sync {
    fn record(&self, event: GatewayUsageEvent);
}

/// Default no-op usage sink.
#[derive(Debug, Default)]
pub struct NoopGatewayUsageSink;

impl GatewayUsageSink for NoopGatewayUsageSink {
    fn record(&self, _event: GatewayUsageEvent) {}
}

/// Generate a unique request identifier prefixed like Anthropic (`req_...`).
#[must_use]
pub fn next_request_id() -> String {
    format!("req_{}", uuid::Uuid::now_v7().simple())
}

/// Build an Anthropic-compatible error response (`{ "type": "error", "error": { ... } }`)
/// with a `request-id` header.
pub fn anthropic_error_response(
    status: StatusCode,
    error_type: &'static str,
    message: impl Into<String>,
    request_id: &str,
) -> Response {
    let body = serde_json::json!({
        "type": "error",
        "error": {
            "type": error_type,
            "message": message.into(),
        }
    });
    let mut response = (status, Json(body)).into_response();
    if let Ok(value) = HeaderValue::from_str(request_id) {
        response.headers_mut().insert("request-id", value);
    }
    response
}

/// Build an OpenAI-compatible error response (`{ "error": { "message", "type", "param", "code" } }`)
/// with an `x-request-id` header.
pub fn openai_error_response(
    status: StatusCode,
    error_type: &'static str,
    code: Option<&'static str>,
    message: impl Into<String>,
    request_id: &str,
) -> Response {
    let body = serde_json::json!({
        "error": {
            "message": message.into(),
            "type": error_type,
            "param": serde_json::Value::Null,
            "code": code,
        }
    });
    let mut response = (status, Json(body)).into_response();
    if let Ok(value) = HeaderValue::from_str(request_id) {
        response.headers_mut().insert("x-request-id", value);
    }
    response
}

/// Map a [`GatewayResolveError`] into the appropriate Anthropic or OpenAI wire error response.
pub(crate) fn resolve_error_response(
    dialect: InboundDialect,
    error: GatewayResolveError,
    request_id: &str,
) -> Response {
    let (status, anthropic_type, openai_type, openai_code) = match &error {
        GatewayResolveError::InvalidModel(_) | GatewayResolveError::UnsupportedExecutor { .. } => (
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            "invalid_request_error",
            Some("invalid_model"),
        ),
        GatewayResolveError::ModelNotFound(_) => (
            StatusCode::NOT_FOUND,
            "not_found_error",
            "invalid_request_error",
            Some("model_not_found"),
        ),
        GatewayResolveError::Forbidden(_) => (
            StatusCode::FORBIDDEN,
            "permission_error",
            "permission_error",
            Some("model_not_permitted"),
        ),
        GatewayResolveError::CredentialUnavailable { .. } | GatewayResolveError::Unavailable(_) => {
            (
                StatusCode::SERVICE_UNAVAILABLE,
                "api_error",
                "server_error",
                Some("service_unavailable"),
            )
        }
    };
    if dialect.is_anthropic() {
        anthropic_error_response(status, anthropic_type, error.to_string(), request_id)
    } else {
        openai_error_response(
            status,
            openai_type,
            openai_code,
            error.to_string(),
            request_id,
        )
    }
}

/// Reject obvious non-LLM executor selectors early, before any catalog or upstream I/O.
pub fn reject_non_llm_executor_selector(requested_model: &str) -> Result<(), GatewayResolveError> {
    let trimmed = requested_model.trim();
    if trimmed.is_empty() {
        return Err(GatewayResolveError::InvalidModel(
            "model must not be empty".into(),
        ));
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("acp:") || lower.starts_with("a2a:") {
        return Err(GatewayResolveError::UnsupportedExecutor {
            model: trimmed.to_string(),
            executor: trimmed.to_string(),
        });
    }
    for segment in trimmed.split(';') {
        let segment = segment.trim();
        if let Some((key, value)) = segment.split_once('=')
            && key.trim().eq_ignore_ascii_case("executor")
        {
            let value = value.trim();
            let value_lower = value.to_ascii_lowercase();
            if value_lower.starts_with("acp:") || value_lower.starts_with("a2a:") {
                return Err(GatewayResolveError::UnsupportedExecutor {
                    model: trimmed.to_string(),
                    executor: value.to_string(),
                });
            }
        }
    }
    Ok(())
}
