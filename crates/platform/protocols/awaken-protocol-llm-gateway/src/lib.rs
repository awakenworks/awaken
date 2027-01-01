// @formal surface requirement=product.public_dto.anti_corruption
// @formal reason: Public stateless LLM Gateway protocol crate exposing Claude Platform (/v1/messages)
// @formal reason: and OpenAI Platform (/v1/openai/*, /v1/chat/completions, /v1/responses) HTTP routers.
//! `awaken-protocol-llm-gateway` — unified stateless LLM Gateway exposing both
//! Claude Platform (Anthropic) and OpenAI Platform compatible HTTP endpoints.
//!
//! # Exposed routes
//! - **Anthropic (Claude Platform)**:
//!   - `POST /v1/messages` (non-streaming JSON & Anthropic SSE streaming)
//!   - `POST /v1/messages/count_tokens`
//!   - (`GET /v1/models` and `GET /v1/models/{*id}` remain owned by `awaken-protocol-managed`)
//! - **OpenAI Platform**:
//!   - `POST /v1/openai/chat/completions` & `POST /v1/chat/completions`
//!   - `POST /v1/openai/responses` & `POST /v1/responses`
//!   - `GET /v1/openai/models` & `GET /v1/openai/models/{*id}`
//!
//! # Execution paths
//! 1. **Same-dialect passthrough (fast path)**: strips caller credentials, injects
//!    materialized upstream provider credentials, enforces SSRF admission and a
//!    32 MiB non-streaming cap, streams SSE zero-buffer, and records token usage.
//! 2. **Cross-dialect translation**: translates standard core capabilities through
//!    Awaken's neutral [`LlmExecutor`](awaken_runtime_contract::llm::LlmExecutor)
//!    port and fails closed with `400` on unsupported dialect-specific features.
//! 3. **Non-LLM executor refusal**: `executor=acp:*` and `executor=a2a:*` are
//!    rejected with `400` before any upstream call.

use std::sync::Arc;

use async_trait::async_trait;
use awaken_time::WallClock;
use axum::Router;
use axum::routing::{get, post};

mod anthropic;
mod delegated_token;
mod openai;
mod passthrough;
mod translate;
mod types;
mod upstream;

#[cfg(test)]
mod tests;
#[cfg(test)]
mod tests_extended;

pub use delegated_token::{
    DELEGATED_INFERENCE_TOKEN_PREFIX, DelegatedInferenceTokenSpec, DelegatedInferenceTokenStore,
    DelegatedInferenceTokenVerifier, DelegatedTokenError, IssuedDelegatedInferenceToken,
    delegated_inference_guard, is_llm_gateway_route,
};
pub use types::{
    GatewayChatMessage, GatewayChatRequest, GatewayChatResponse, GatewayCrossDialectExecutor,
    GatewayExecutionError, GatewayExecutionErrorKind, GatewayModelEntry, GatewayResolveError,
    GatewayStopReason, GatewayStreamSink, GatewayToolDef, GatewayUsageEvent, GatewayUsageSink,
    GatewayUsageTokens, InboundDialect, LlmGatewayTargetResolver, NoopGatewayUsageSink,
    PassthroughEndpoint, RequiredGatewayWorkspace, ResolvedGatewayTarget, UpstreamAuth,
    UpstreamDialect, anthropic_error_response, next_request_id, openai_error_response,
    reject_non_llm_executor_selector,
};
pub use upstream::{
    GatewayUpstream, HttpGatewayUpstream, MAX_NON_STREAMING_RESPONSE_BYTES, UpstreamError,
    UpstreamRequest, UpstreamResponse, build_upstream_headers, join_upstream_path,
    validate_upstream_target,
};

/// Shared stateless router state for the LLM Gateway.
#[derive(Clone)]
pub struct GatewayState {
    pub(crate) resolver: Arc<dyn LlmGatewayTargetResolver>,
    pub(crate) upstream: Arc<dyn GatewayUpstream>,
    pub(crate) usage_sink: Arc<dyn GatewayUsageSink>,
    pub(crate) clock: Arc<dyn WallClock>,
}

impl GatewayState {
    /// Construct gateway state using the default SSRF-guarded HTTP upstream and no-op usage sink.
    #[must_use]
    pub fn new(resolver: Arc<dyn LlmGatewayTargetResolver>, clock: Arc<dyn WallClock>) -> Self {
        Self {
            resolver,
            upstream: Arc::new(HttpGatewayUpstream::default()),
            usage_sink: Arc::new(NoopGatewayUsageSink),
            clock,
        }
    }

    /// Replace the upstream HTTP transport (e.g. with a mock or custom-timeout transport).
    #[must_use]
    pub fn with_upstream(mut self, upstream: Arc<dyn GatewayUpstream>) -> Self {
        self.upstream = upstream;
        self
    }

    /// Attach a usage sink receiving one event per completed model request.
    #[must_use]
    pub fn with_usage_sink(mut self, usage_sink: Arc<dyn GatewayUsageSink>) -> Self {
        self.usage_sink = usage_sink;
        self
    }
}

/// Fail-closed placeholder resolver used when a split Coordinator process has not
/// configured a stateless LLM Gateway target resolver.
#[derive(Debug, Default)]
pub struct UnconfiguredLlmGatewayResolver;

#[async_trait]
impl LlmGatewayTargetResolver for UnconfiguredLlmGatewayResolver {
    async fn resolve_target(
        &self,
        _workspace_id: &str,
        requested_model: &str,
        _inbound_dialect: InboundDialect,
    ) -> Result<ResolvedGatewayTarget, GatewayResolveError> {
        reject_non_llm_executor_selector(requested_model)?;
        Err(GatewayResolveError::Unavailable(
            "stateless LLM gateway target resolver is not configured on this process".into(),
        ))
    }

    async fn list_models(
        &self,
        _workspace_id: &str,
    ) -> Result<Vec<GatewayModelEntry>, GatewayResolveError> {
        Ok(Vec::new())
    }
}

/// Build the canonical `/v1/*` LLM Gateway router exposing both Anthropic and OpenAI endpoints.
pub fn router(state: GatewayState) -> Router {
    Router::new()
        .route("/v1/messages", post(anthropic::post_messages))
        .route(
            "/v1/messages/count_tokens",
            post(anthropic::post_count_tokens),
        )
        .route(
            "/v1/openai/chat/completions",
            post(openai::post_chat_completions),
        )
        .route("/v1/openai/responses", post(openai::post_responses))
        .route("/v1/openai/models", get(openai::list_openai_models))
        .route("/v1/openai/models/{*id}", get(openai::get_openai_model))
        .route("/v1/chat/completions", post(openai::post_chat_completions))
        .route("/v1/responses", post(openai::post_responses))
        .with_state(state)
}
