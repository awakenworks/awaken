// @formal entrypoint credential_probe.tri_state_is_total_and_fail_safe
// @formal entrypoint protocol_adapter.genai_signed_reasoning_transcript_projection_is_dialect_exact_nonduplicating_and_transport_independent
// @formal evidence llm.inference_budget_requires_positive_response_before_actual_watchdog
//! `genai`-backed implementation of the runtime's `LlmExecutor` port.
//!
//! This adapter is the only crate allowed to name the model SDK. It maps the
//! neutral `ChatRequest`/`ChatResponse` onto `genai` types and routes on the
//! selected `ModelBinding.model_ref` — it never picks a different model (G22).

use std::time::Duration;

use async_trait::async_trait;
use awaken_agent_contract::agent::content::{ContentBlock, DocumentSource, ImageSource};
use awaken_agent_contract::agent::message::Role;
use awaken_agent_contract::audit::model_request::TokenUsage;
use awaken_runtime_contract::llm::{
    AssistantOutput, ChatRequest, ChatResponse, Error, LlmExecutor, Result, StopReason,
};
use awaken_runtime_contract::model_operation::{
    ModelExecutionEvidence, NoDispatchProof, ResponseEnvelope, TerminalReceipt,
};
#[cfg(test)]
use awaken_tool_contract::tool::ToolCall;
use genai::Client;
use genai::chat::{
    Binary, CacheControl, ChatMessage, ChatRequest as GenaiChatRequest, ContentPart,
    MessageContent, Tool as GenaiTool, ToolCall as GenaiToolCall, ToolName, ToolResponse, Usage,
};

/// Wire dialect spoken by a materialized provider endpoint.
///
/// Owned by this adapter so upgrading or replacing the underlying HTTP/SDK
/// dependency never leaks third-party types into the SDK public API.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum AdapterKind {
    OpenAI,
    Anthropic,
    Gemini,
    Vertex,
}

impl AdapterKind {
    pub(crate) fn to_genai(self) -> genai::adapter::AdapterKind {
        match self {
            Self::OpenAI => genai::adapter::AdapterKind::OpenAI,
            Self::Anthropic => genai::adapter::AdapterKind::Anthropic,
            Self::Gemini => genai::adapter::AdapterKind::Gemini,
            Self::Vertex => genai::adapter::AdapterKind::Vertex,
        }
    }
}

mod anthropic_content;
mod effect_scope;
mod error_classification;
mod inference_budget;
mod inference_options;
pub use effect_scope::provider_model_effect_scope;
mod model_discovery;
pub use error_classification::classify_error;
use error_classification::classify_genai_error;
pub use model_discovery::{ModelDiscoveryError, discover_model_ids};
mod openai_responses;
pub use openai_responses::OpenAiResponsesExecutor;
mod stop_reason;
pub(crate) use stop_reason::map_stop_reason;
mod tool_images;
pub use tool_images::{
    MAX_TOOL_IMAGE_BYTES_PER_REQUEST, MAX_TOOL_IMAGES_PER_REQUEST, MAX_TOOL_IMAGES_PER_STEP,
    shape_tool_result_images,
};
#[cfg(test)]
mod mapping_tests;
mod transcript_projection;

use transcript_projection::{
    NeutralPartKind, ProviderPartKind, ReasoningFoldAction, ReplayRowState, ResponseTransport,
    ThinkingProjection, TranscriptDialect, decide_reasoning_fold, project_part_kind,
    project_thinking,
};

mod live_delta;
use live_delta::{BufferedLiveDelta, LiveDelta};

fn normalize_provider_base_url(adapter: AdapterKind, base_url: String) -> String {
    match adapter {
        AdapterKind::Anthropic => {
            // genai concatenates `messages` for this adapter instead of URL-joining
            // it, so a custom path prefix must retain its trailing separator.
            format!("{}/", base_url.trim_end_matches('/'))
        }
        AdapterKind::OpenAI => {
            // Preserve root-only URLs (e.g. `https://api.deepseek.com`), while
            // ensuring OpenAI-compatible gateways with a non-root path prefix
            // (e.g. `https://dashscope.aliyuncs.com/compatible-mode/v1`) retain
            // a trailing slash so relative endpoint joins (`chat/completions`)
            // never drop the final path segment.
            if let Ok(parsed) = reqwest::Url::parse(&base_url)
                && parsed.path() != "/"
                && !parsed.path().ends_with('/')
                && parsed.query().is_none()
                && parsed.fragment().is_none()
            {
                format!("{base_url}/")
            } else {
                base_url
            }
        }
        _ => base_url,
    }
}

/// A `genai::Client` behind the neutral `LlmExecutor` port.
pub struct GenaiExecutor {
    client: Client,
    adapter: Option<AdapterKind>,
    provider_kind: Option<String>,
    unspecified_reasoning: awaken_runtime_contract::UnspecifiedReasoning,
    default_prompt_cache: Option<awaken_runtime_contract::agent_bindings::PromptCacheControl>,
}

impl GenaiExecutor {
    /// Construct from a custom client while retaining the provider dialect
    /// needed to replay provider-specific assistant continuation blocks.
    ///
    /// Product composition uses [`Self::from_materialized_endpoint`]. There is
    /// intentionally no `Default`/`new` path, because the SDK's
    /// `genai::Client::default()` reads ambient provider env; naming a
    /// `genai::Client` at all requires a direct `genai` dependency, which
    /// `deny.toml` admits only for this adapter and the devtools example.
    fn with_client_for_adapter(client: Client, adapter: AdapterKind) -> Self {
        Self {
            client,
            adapter: Some(adapter),
            provider_kind: None,
            unspecified_reasoning: Default::default(),
            default_prompt_cache: None,
        }
    }

    /// Set a default prompt-caching policy for calls made through this executor
    /// when the scoped request controls do not explicitly specify one.
    #[must_use]
    pub fn with_default_prompt_cache(
        mut self,
        policy: awaken_runtime_contract::agent_bindings::PromptCacheControl,
    ) -> Self {
        self.default_prompt_cache = Some(policy);
        self
    }

    /// The single materialized transport path: inject the caller-supplied
    /// authentication value, force the declared `adapter` (keeping the request's
    /// model name, G22), and use the exact endpoint already selected by the
    /// publication/materialization boundary.
    ///
    /// Every provider served by `genai` routes through this function. API key,
    /// OAuth, broker, project, region, and default-endpoint decisions are already
    /// reflected in the two opaque materialized strings; this adapter does not
    /// receive or reconstruct those control-plane facts.
    pub fn from_materialized_endpoint(
        adapter: AdapterKind,
        base_url: impl Into<String>,
        authentication: impl Into<String>,
    ) -> Result<Self> {
        Self::from_materialized_endpoint_with_reasoning(
            adapter,
            base_url,
            authentication,
            awaken_runtime_contract::UnspecifiedReasoning::ProviderDefault,
        )
    }

    /// Construct an executor bound to both an exact provider and wire dialect.
    /// Provider-server tools require this identity; compatible endpoints using
    /// the same dialect cannot inherit another provider's hosted capabilities.
    pub fn from_materialized_provider_endpoint(
        provider_kind: impl Into<String>,
        adapter: AdapterKind,
        base_url: impl Into<String>,
        authentication: impl Into<String>,
        unspecified_reasoning: awaken_runtime_contract::UnspecifiedReasoning,
    ) -> Result<Self> {
        let mut executor = Self::from_materialized_endpoint_with_reasoning(
            adapter,
            base_url,
            authentication,
            unspecified_reasoning,
        )?;
        executor.provider_kind = Some(provider_kind.into());
        Ok(executor)
    }

    fn from_materialized_endpoint_with_reasoning(
        adapter: AdapterKind,
        base_url: impl Into<String>,
        authentication: impl Into<String>,
        unspecified_reasoning: awaken_runtime_contract::UnspecifiedReasoning,
    ) -> Result<Self> {
        use genai::resolver::{AuthData, Endpoint, ServiceTargetResolver};
        use genai::{ModelIden, ServiceTarget};

        let authentication = authentication.into();
        let base_url = normalize_provider_base_url(adapter, base_url.into());
        let genai_adapter = adapter.to_genai();
        let resolver = ServiceTargetResolver::from_resolver_fn(
            move |mut target: ServiceTarget| -> std::result::Result<ServiceTarget, genai::resolver::Error> {
                target.auth = AuthData::from_single(authentication.clone());
                target.model = ModelIden::new(genai_adapter, target.model.model_name.clone());
                target.endpoint = Endpoint::from_owned(base_url.clone());
                Ok(target)
            },
        );
        let client = Client::builder()
            .with_reqwest(model_http_client()?)
            .with_service_target_resolver(resolver)
            .build()
            .map_err(|error| {
                Error::Binding(format!("provider client could not be constructed: {error}"))
            })?;
        let mut executor = Self::with_client_for_adapter(client, adapter);
        executor.unspecified_reasoning = unspecified_reasoning;
        Ok(executor)
    }
}

#[async_trait]
impl LlmExecutor for GenaiExecutor {
    fn effect_scope(
        &self,
        request: &ChatRequest,
    ) -> awaken_runtime_contract::model_operation::ModelEffectScope {
        provider_model_effect_scope(
            self.provider_kind.as_deref().unwrap_or(""),
            "open_ai_chat",
            if self.adapter == Some(AdapterKind::OpenAI) {
                "openai"
            } else {
                ""
            },
            request,
        )
    }

    async fn infer(&self, request: ChatRequest) -> Result<ChatResponse> {
        self.infer_non_streaming(request, None).await
    }

    async fn infer_streaming(
        &self,
        request: ChatRequest,
        sink: &dyn awaken_runtime_contract::llm::DeltaSink,
    ) -> Result<ChatResponse> {
        use futures::StreamExt;
        use genai::chat::ChatStreamEvent;

        // The caller's budget owns both bounds: the complete-response
        // deadline and the useful-progress silence window (validated positive
        // and no longer than the response window where it was declared).
        let timing = crate::inference_budget::current_attempt_timing()?;
        let deadline = timing.response_deadline().instant();
        let idle = timing.idle();
        let model = request.model_binding.identity().1.to_owned();
        let controls = inference_options::effective_call_controls(self.default_prompt_cache);
        let genai_request = to_genai_request_with_controls(
            &request,
            self.adapter,
            self.provider_kind.as_deref(),
            &controls,
        )
        .map_err(|error| {
            error.with_execution_evidence(ModelExecutionEvidence::NotDispatched(
                NoDispatchProof::request_projection(),
            ))
        })?;

        // Have genai assemble the committed response for us. It concatenates the text
        // chunks and parses the accumulated tool-argument fragments into a JSON
        // object, exactly as the non-streaming path returns them — Anthropic
        // streams tool arguments as `input_json_delta` text that is only valid
        // JSON once the block ends. Without `capture_*` the `End` event carries
        // no content and we'd be stuck with the raw, string-encoded deltas.
        let options = self
            .chat_options_with_controls(&request, true, &controls)
            .map_err(|error| {
                error.with_execution_evidence(ModelExecutionEvidence::NotDispatched(
                    NoDispatchProof::request_projection(),
                ))
            })?
            .with_capture_content(true)
            .with_capture_tool_calls(true)
            .with_capture_usage(true)
            // Capture the model's reasoning so a thinking-capable provider's
            // extended-thinking folds into a `Thinking` block (→ `agent.thinking`).
            .with_capture_reasoning_content(true);

        let started = awaken_time::mono::now();
        let stream_response = tokio::time::timeout_at(
            deadline,
            self.client
                .exec_chat_stream(model, genai_request, Some(&options)),
        )
        .await
        .map_err(|_| Error::Timeout("model stream timed out".to_string()))?
        .map_err(classify_genai_error)?;

        let mut stream = stream_response.stream;
        // The SDK capture is the sole response accumulator. This adapter keeps
        // only per-call emission offsets, never duplicate text/reasoning/tools.
        // Per-call bytes already emitted: genai hands CUMULATIVE argument snapshots,
        // so this adapter is the single owner that de-accumulates them into suffix
        // deltas (`ToolCallDelta`); no downstream ever diffs again.
        let mut tool_sent: std::collections::HashMap<String, usize> =
            std::collections::HashMap::new();
        let mut progress_deadline = started + idle;
        let mut live = BufferedLiveDelta::default();

        let end: Result<_> = loop {
            // Two independent bounds share the one configured call timeout.
            // The fixed deadline caps the complete reasoning response; the
            // progress deadline ignores transport/no-op activity and requires
            // actual text, reasoning, tool progress, or a terminal event. This
            // prevents provider heartbeats and empty choices from occupying the
            // full reasoning budget while retaining one stream parser/authority.
            let observed_at = awaken_time::mono::now();
            let remaining = deadline.saturating_duration_since(observed_at);
            if remaining.is_zero() {
                break Err(Error::Timeout(
                    "model stream exceeded total timeout".to_string(),
                ));
            }
            let progress_remaining = progress_deadline.saturating_duration_since(observed_at);
            if progress_remaining.is_zero() {
                break Err(Error::Timeout(format!(
                    "model stream stalled: no useful event within {:?}",
                    idle
                )));
            }
            if live
                .remaining(observed_at)
                .is_some_and(|remaining| remaining.is_zero())
            {
                live.flush(sink).await;
                continue;
            }
            let wait = live
                .remaining(observed_at)
                .map_or(progress_remaining.min(remaining), |live_remaining| {
                    progress_remaining.min(remaining).min(live_remaining)
                });
            let event = match tokio::time::timeout(wait, stream.next()).await {
                Ok(Some(Ok(event))) => event,
                Ok(Some(Err(error))) => break Err(classify_genai_error(error)),
                Ok(None) => {
                    break Err(Error::Provider(
                        "model stream ended before protocol completion".to_string(),
                    ));
                }
                Err(_) => {
                    let after_wait = awaken_time::mono::now();
                    if after_wait >= deadline {
                        break Err(Error::Timeout(
                            "model stream exceeded total timeout".to_string(),
                        ));
                    }
                    if after_wait >= progress_deadline {
                        break Err(Error::Timeout(format!(
                            "model stream stalled: no useful event within {:?}",
                            idle
                        )));
                    }
                    live.flush(sink).await;
                    continue;
                }
            };
            let event_at = awaken_time::mono::now();
            let mut made_progress = false;
            match event {
                // Live text: forward each chunk as it arrives (valid UTF-8 by type).
                ChatStreamEvent::Chunk(chunk) if !chunk.content.is_empty() => {
                    live.push(LiveDelta::Text(chunk.content), sink, event_at)
                        .await;
                    made_progress = true;
                }
                // Live tool-call progress: genai hands incremental, string-encoded
                // arguments here. Best-effort only; the committed response is the End
                // event, where genai has parsed the arguments into an object.
                ChatStreamEvent::ToolCallChunk(tool) => {
                    let call = &tool.tool_call;
                    let is_new_call = !tool_sent.contains_key(&call.call_id);
                    let sent = tool_sent.entry(call.call_id.clone()).or_insert(0);
                    // genai's `arguments` is the cumulative JSON string so far; emit
                    // only the newly-appended suffix. A non-string or non-continuation
                    // snapshot is skipped (best-effort — the End event carries the
                    // authoritative parsed input).
                    // Incremental transport is raw text, even when this snapshot
                    // happens to complete an object. Final argument normalization
                    // must not remove that snapshot's unsent suffix.
                    if let Some(cum) = tool.tool_call.fn_arguments.as_str()
                        && cum.len() > *sent
                        && cum.is_char_boundary(*sent)
                    {
                        live.push(
                            LiveDelta::Tool {
                                call_id: call.call_id.clone(),
                                name: call.fn_name.clone(),
                                args: cum[*sent..].to_string(),
                            },
                            sink,
                            event_at,
                        )
                        .await;
                        *sent = cum.len();
                        made_progress = true;
                    }
                    made_progress |= is_new_call;
                }
                // Live reasoning: announce progress on the distinct reasoning
                // channel; Managed exposes only a start marker and never the text.
                // The completed form still becomes the committed `Thinking` block.
                ChatStreamEvent::ReasoningChunk(chunk) => {
                    if !chunk.content.is_empty() {
                        live.push(LiveDelta::Reasoning(chunk.content), sink, event_at)
                            .await;
                        made_progress = true;
                    }
                }
                // Committed response: genai's parsed, ordered content and usage.
                ChatStreamEvent::End(end) => {
                    // `End` is the model protocol's authoritative turn boundary.
                    // OpenAI-compatible gateways may keep the HTTP connection
                    // alive after `[DONE]`; waiting for transport EOF in that
                    // case leaves an otherwise complete run stuck until the
                    // idle timeout. Do not let connection reuse redefine model
                    // completion.
                    break Ok(end);
                }
                _ => {}
            }
            if made_progress {
                progress_deadline = event_at + idle;
            }
        };
        // A provider failure still exposes the exact partial prefix to the
        // continuation sink; terminal truth remains the captured SDK response.
        live.flush(sink).await;
        let end = end?;

        // The loop above breaks ONLY on `ChatStreamEvent::End`, the streaming
        // protocol's own end-of-response frame. A socket EOF before that frame,
        // the idle-progress deadline and the total deadline all return earlier
        // with no evidence, so this receipt rests on the frame and never on a
        // local observation that the stream stopped producing bytes.
        let receipt = TerminalReceipt::from_response_envelope(ResponseEnvelope::StreamEndFrame);
        let stop_reason = end
            .captured_stop_reason
            .as_ref()
            .map(map_stop_reason)
            .transpose()
            .map_err(|error| {
                error.with_execution_evidence(ModelExecutionEvidence::Terminated(receipt))
            })?;
        let usage = end.captured_usage.as_ref().map(map_usage);
        let output = end
            .captured_content
            .as_ref()
            .map(map_assistant_output)
            .unwrap_or_else(|| AssistantOutput::from_blocks(Vec::new()));
        // Fold the response's reasoning through the same canonical response mapper
        // used by non-streaming inference so both paths commit an identical Step response.
        let output = with_reasoning(
            output,
            end.captured_reasoning_content.as_deref(),
            ResponseTransport::Streaming,
        );
        require_usable_response(ChatResponse {
            output,
            usage,
            stop_reason,
        })
        .map_err(|error| error.with_execution_evidence(ModelExecutionEvidence::Terminated(receipt)))
    }
}

impl GenaiExecutor {
    async fn infer_non_streaming(
        &self,
        request: ChatRequest,
        max_tokens_override: Option<u32>,
    ) -> Result<ChatResponse> {
        let deadline = crate::inference_budget::current_attempt_timing()?
            .response_deadline()
            .instant();
        let model = request.model_binding.identity().1.to_owned();
        let controls = inference_options::effective_call_controls(self.default_prompt_cache);
        let genai_request = to_genai_request_with_controls(
            &request,
            self.adapter,
            self.provider_kind.as_deref(),
            &controls,
        )
        .map_err(|error| {
            error.with_execution_evidence(ModelExecutionEvidence::NotDispatched(
                NoDispatchProof::request_projection(),
            ))
        })?;
        let mut options = self
            .chat_options_with_controls(&request, false, &controls)
            .map_err(|error| {
                error.with_execution_evidence(ModelExecutionEvidence::NotDispatched(
                    NoDispatchProof::request_projection(),
                ))
            })?;
        if let Some(max_tokens) = max_tokens_override {
            options = options.with_max_tokens(max_tokens);
        }

        let response = tokio::time::timeout_at(
            deadline,
            self.client.exec_chat(model, genai_request, Some(&options)),
        )
        .await
        // A local timeout cannot prove that the remote operation stopped.
        .map_err(|_| Error::Timeout("model call timed out".to_string()))?
        .map_err(classify_genai_error)?;

        // `exec_chat` resolves only once the provider's complete response body
        // was received and decoded; the local timeout above and any transport
        // failure return earlier with no evidence. The receipt therefore rests
        // on that decoded body, not on this future having finished.
        let receipt = TerminalReceipt::from_response_envelope(ResponseEnvelope::CompleteBody);
        from_genai_response(response)
            .and_then(require_usable_response)
            .map_err(|error| {
                error.with_execution_evidence(ModelExecutionEvidence::Terminated(receipt))
            })
    }

    #[cfg(test)]
    pub(crate) fn chat_options(
        &self,
        request: &ChatRequest,
        streaming: bool,
    ) -> Result<genai::chat::ChatOptions> {
        let controls = inference_options::effective_call_controls(self.default_prompt_cache);
        self.chat_options_with_controls(request, streaming, &controls)
    }

    fn chat_options_with_controls(
        &self,
        request: &ChatRequest,
        streaming: bool,
        controls: &awaken_runtime_contract::llm::InferenceCallControls,
    ) -> Result<genai::chat::ChatOptions> {
        inference_options::materialize_with_controls(
            request,
            streaming,
            self.unspecified_reasoning,
            self.adapter,
            self.provider_kind.as_deref(),
            controls,
        )
    }
}

/// One transport policy for both native model dialects. Runtime owns retries;
/// redirects and HTTP-client retries must not hide another initiating request.
///
/// The client is cached once per process so repeated Run materializations reuse
/// the compiled TLS root certificate store and hyper keep-alive connection pool
/// instead of re-parsing the OS PEM bundle on every Run.
fn model_http_client() -> Result<reqwest::Client> {
    static SHARED_CLIENT: std::sync::OnceLock<std::result::Result<reqwest::Client, String>> =
        std::sync::OnceLock::new();
    let cached = SHARED_CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            // Establishing a connection shows no response progress, so it gets
            // the same silence window as a stalled stream. The client outlives any
            // one request, so the default budget declares it; each request's own
            // response deadline still bounds the whole exchange.
            .connect_timeout(
                awaken_runtime_contract::llm::ModelInferenceBudget::DEFAULT.connect_timeout(),
            )
            // Share the compiled TLS root certificate store across Runs without
            // parking idle sockets past upstream keep-alive timeouts (which
            // would fail closed without retry under `retry::never()`).
            .pool_max_idle_per_host(0)
            .retry(reqwest::retry::never())
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|error| format!("model transport could not be constructed: {error}"))
    });
    cached.clone().map_err(Error::Binding)
}

/// The outcome of a live credential probe (ADR-0043 `CredentialValidation`),
/// aligned with the Managed wire's `valid`/`invalid`/`unknown` statuses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CredentialProbe {
    /// The credential authenticated and the model answered.
    Valid,
    /// The provider rejected the credential (auth/permission failure).
    Invalid,
    /// Inconclusive — a transient/network failure or a non-auth error, so the
    /// credential is neither confirmed nor refuted (never a false `Valid`).
    Unknown,
}

/// Total tri-state reduction after the transport adapter has classified whether
/// a failed request is an authentication rejection. Success always wins; every
/// non-authentication failure remains inconclusive rather than retiring a key.
#[must_use]
pub const fn credential_probe_outcome(
    succeeded: bool,
    authentication_rejected: bool,
) -> CredentialProbe {
    if succeeded {
        CredentialProbe::Valid
    } else if authentication_rejected {
        CredentialProbe::Invalid
    } else {
        CredentialProbe::Unknown
    }
}

/// Live-probe an Anthropic-compatible LLM credential by making a minimal, one-token
/// request against `base_url` with `api_key` for `model`. A success is `Valid`; a
/// clear authentication/permission rejection is `Invalid`; anything else (rate
/// limit, 5xx, network, bad-model) is `Unknown` — fail-safe, so a flaky endpoint
/// never marks a good key invalid. The secret is used only for this call and never
/// returned.
pub async fn probe_credential(
    base_url: impl Into<String>,
    api_key: impl Into<String>,
    model: &str,
) -> CredentialProbe {
    use awaken_runtime_contract::resolved::ModelBinding;

    let Ok(executor) =
        GenaiExecutor::from_materialized_endpoint(AdapterKind::Anthropic, base_url, api_key)
    else {
        return CredentialProbe::Unknown;
    };
    // The probe declares its own budget: one attempt, thirty seconds for the
    // whole exchange. A direct call has no Runtime watchdog, so the return
    // allowance only has to be positive.
    const PROBE_WINDOW: Duration = Duration::from_secs(30);
    let Ok(timing) = awaken_runtime_contract::llm::ModelInferenceBudget::new(
        PROBE_WINDOW,
        PROBE_WINDOW,
        PROBE_WINDOW,
        Duration::from_secs(1),
    )
    .and_then(|budget| {
        awaken_runtime_contract::llm::ModelAttemptTiming::standalone(
            awaken_time::mono::now(),
            budget,
        )
    }) else {
        return CredentialProbe::Unknown;
    };
    // A model reference the wire would refuse (blank or padded) is a bad-model
    // input, which this probe already classifies as `Unknown`, never `Invalid`.
    let Ok(model_binding) = ModelBinding::parse("probe", model, "genai") else {
        return CredentialProbe::Unknown;
    };
    let request = ChatRequest {
        model_binding,
        inference: Default::default(),
        messages: vec![awaken_runtime_contract::llm::ChatMessage {
            role: Role::User,
            content: vec![ContentBlock::text("ping")],
        }],
        tools: Vec::new(),
    };
    let outcome = awaken_runtime_contract::model_operation::with_model_invocation_context(
        None,
        timing,
        executor.infer_non_streaming(request, Some(1)),
    )
    .await;
    match outcome {
        Ok(_) => credential_probe_outcome(true, false),
        // The one wire classifier already decided the status (401/403, or an
        // expired grant); re-matching the message text would read "401" out
        // of a 5xx body and retire a good key during an outage.
        Err(error) => credential_probe_outcome(
            false,
            matches!(
                error.classification(),
                Error::Unauthorized(_) | Error::LoginRequired(_)
            ),
        ),
    }
}

/// Map the neutral request onto a `genai::ChatRequest`.
#[cfg(test)]
pub(crate) fn to_genai_request(request: &ChatRequest) -> Result<GenaiChatRequest> {
    to_genai_request_with_adapter(request, None, None)
}

/// Map the neutral request using an explicit provider wire dialect.
#[cfg(test)]
pub(crate) fn to_genai_request_for_adapter(
    request: &ChatRequest,
    adapter: AdapterKind,
) -> Result<GenaiChatRequest> {
    to_genai_request_with_adapter(request, Some(adapter), None)
}

/// Map using an exact provider and dialect, enabling only that provider's
/// explicitly selected hosted-tool projections.
#[cfg(test)]
pub(crate) fn to_genai_request_for_provider(
    request: &ChatRequest,
    provider_kind: &str,
    adapter: AdapterKind,
) -> Result<GenaiChatRequest> {
    to_genai_request_with_adapter(request, Some(adapter), Some(provider_kind))
}

#[cfg(test)]
fn to_genai_request_with_adapter(
    request: &ChatRequest,
    adapter: Option<AdapterKind>,
    provider_kind: Option<&str>,
) -> Result<GenaiChatRequest> {
    to_genai_request_with_controls(
        request,
        adapter,
        provider_kind,
        &awaken_runtime_contract::llm::current_inference_call_controls(),
    )
}

fn to_genai_request_with_controls(
    request: &ChatRequest,
    adapter: Option<AdapterKind>,
    provider_kind: Option<&str>,
    controls: &awaken_runtime_contract::llm::InferenceCallControls,
) -> Result<GenaiChatRequest> {
    let mut messages: Vec<ChatMessage> = Vec::with_capacity(request.messages.len());
    let dialect = transcript_dialect(adapter);
    // Parts of the request-only user message that follows a run of tool messages,
    // on a wire whose tool role is text-only. It exists nowhere but this request.
    let mut pending_tool_attachments = PendingToolAttachments::default();
    for message in &request.messages {
        let row_state = message
            .content
            .iter()
            .fold(ReplayRowState::Empty, |state, block| {
                state.absorb(project_part_kind(dialect, neutral_part_kind(block)))
            });
        if !row_state.should_replay() {
            continue;
        }
        if message.role != Role::Tool {
            flush_tool_attachments(&mut messages, &mut pending_tool_attachments);
        }
        if dialect != TranscriptDialect::Anthropic {
            collect_tool_attachments(&message.content, &mut pending_tool_attachments)?;
        }
        let mut parts: Vec<ContentPart> = message
            .content
            .iter()
            .map(|block| to_genai_part(block, dialect))
            .collect::<Result<Vec<Vec<_>>>>()?
            .into_iter()
            .flatten()
            .collect();
        // DeepSeek's tool protocol distinguishes an absent reasoning field from
        // an empty one, including on text-only assistant history. This is wire
        // metadata only: preserve every recorded reasoning part unchanged and
        // never mutate the transcript or infer provider identity from a URL/model.
        if provider_kind == Some("deepseek")
            && adapter == Some(AdapterKind::OpenAI)
            && !request.tools.is_empty()
            && message.role == Role::Assistant
            && !parts
                .iter()
                .any(|part| matches!(part, ContentPart::ReasoningContent(_)))
        {
            parts.insert(0, ContentPart::ReasoningContent(String::new()));
        }
        // A standalone reasoning-only history row is not a complete assistant
        // message and some provider protocols reject it. Reasoning that accompanies
        // text or a tool call remains attached and is replayed by adapters that
        // require it (notably DeepSeek's OpenAI-compatible tool loop).
        // The neutral transcript commits one Tool message per completed call.
        // Anthropic Messages instead requires every result for one assistant
        // tool-use message to appear together in the immediately following user
        // message. `genai` maps one Tool message to one Anthropic user message,
        // so coalesce adjacent Tool messages here. OpenAI/Responses still emit
        // one wire result per part from the combined message.
        if message.role == Role::Tool
            && let Some(previous) = messages.last_mut()
            && previous.role == genai::chat::ChatRole::Tool
        {
            previous.content.extend(parts);
            continue;
        }
        let genai_message = match message.role {
            Role::System => ChatMessage::system(parts),
            Role::Assistant => ChatMessage::assistant(parts),
            Role::User => ChatMessage::user(parts),
            // A tool result must be a tool-role message correlated by tool-call id,
            // or a strict provider rejects the message ("tool_call_ids did not have
            // response messages").
            Role::Tool => ChatMessage::tool(parts),
        };
        messages.push(genai_message);
    }
    flush_tool_attachments(&mut messages, &mut pending_tool_attachments);

    let mut tools: Vec<GenaiTool> = request
        .tools
        .iter()
        .map(|tool| {
            if let Some(projection) = &tool.provider_server_tool {
                let provider_kind = provider_kind.ok_or_else(|| {
                    Error::Binding(format!(
                        "provider-server tool `{}` requires an exact provider binding",
                        tool.id
                    ))
                })?;
                if projection.provider_kind() != provider_kind {
                    return Err(Error::Binding(format!(
                        "tool `{}` requires provider `{}` but exact route uses `{provider_kind}`",
                        tool.id,
                        projection.provider_kind()
                    )));
                }
                let supported = matches!(
                    (projection, adapter),
                    (
                        awaken_runtime_contract::resolved::ProviderServerTool::AnthropicWebSearch,
                        Some(AdapterKind::Anthropic)
                    ) | (
                        awaken_runtime_contract::resolved::ProviderServerTool::DeepSeekAnthropicWebSearch,
                        Some(AdapterKind::Anthropic)
                    ) | (
                        awaken_runtime_contract::resolved::ProviderServerTool::GeminiWebSearch,
                        Some(AdapterKind::Gemini)
                    ) | (
                        awaken_runtime_contract::resolved::ProviderServerTool::VertexWebSearch,
                        Some(AdapterKind::Vertex)
                    )
                );
                if !supported {
                    return Err(Error::Binding(format!(
                        "tool `{}` is not supported by the selected provider dialect",
                        tool.id
                    )));
                }
                return Ok(GenaiTool::new(ToolName::WebSearch));
            }
            Ok(GenaiTool::new(tool.id.clone())
                .with_description(tool.description.clone())
                .with_schema(tool.model_parameters()))
        })
        .collect::<Result<Vec<_>>>()?;

    let resolved_cache_control = match controls.prompt_cache {
        Some(policy) => inference_options::to_genai_cache_control(policy),
        None if adapter == Some(AdapterKind::Anthropic) => Some(CacheControl::Ephemeral),
        None => None,
    };
    if let Some(cache_control) = resolved_cache_control {
        apply_prompt_cache_breakpoints(&mut messages, &mut tools, cache_control);
    }

    let mut genai_request = GenaiChatRequest::new(messages);
    if !tools.is_empty() {
        genai_request = genai_request.with_tools(tools);
    }
    Ok(genai_request)
}

/// Place up to 3 deterministic prompt-cache breakpoints on stable prefixes:
/// 1. Last contiguous leading `System` message with non-empty text (static
///    instructions, discovery guidance, and untrusted-data rules, keeping
///    trailing final-step system messages outside the cached prefix);
/// 2. Stable `Tool` prefix (`tool_search` when deferred discovery is active so
///    newly revealed tools appended afterward never bust the base tool prefix,
///    otherwise the last tool);
/// 3. Last non-system history message preceding the latest turn (frozen
///    Micro-Compact / compacted conversation prefix).
///
/// Stays strictly within Anthropic's 4-breakpoint ceiling while avoiding cache
/// churn on the newest message and leaving empty probes untouched.
fn apply_prompt_cache_breakpoints(
    messages: &mut [ChatMessage],
    tools: &mut [GenaiTool],
    cache_control: genai::chat::CacheControl,
) {
    let leading_system_index = messages
        .iter()
        .take_while(|message| message.role == genai::chat::ChatRole::System)
        .enumerate()
        .filter(|(_, message)| {
            message
                .content
                .joined_texts()
                .is_some_and(|text| !text.trim().is_empty())
        })
        .map(|(index, _)| index)
        .last();
    if let Some(idx) = leading_system_index {
        messages[idx].options = Some(cache_control.clone().into());
    }

    if !tools.is_empty() {
        let stable_tool_index = tools
            .iter()
            .position(|tool| {
                matches!(
                    &tool.name,
                    ToolName::Custom(name) if name == awaken_runtime_contract::resolved::TOOL_SEARCH_ID
                )
            })
            .unwrap_or(tools.len() - 1);
        tools[stable_tool_index] = tools[stable_tool_index]
            .clone()
            .with_cache_control(cache_control.clone());
    }

    let non_system_indices: Vec<usize> = messages
        .iter()
        .enumerate()
        .filter(|(_, m)| m.role != genai::chat::ChatRole::System)
        .map(|(i, _)| i)
        .collect();
    if non_system_indices.len() >= 2 {
        let stable_idx = non_system_indices[non_system_indices.len() - 2];
        messages[stable_idx].options = Some(cache_control.into());
    }
}

#[derive(Default)]
struct PendingToolAttachments {
    parts: Vec<ContentPart>,
    has_document: bool,
}

fn to_genai_document_part(source: &DocumentSource, title: Option<&str>) -> Result<ContentPart> {
    match source {
        DocumentSource::Base64 { media_type, data } => {
            Ok(ContentPart::Binary(Binary::from_base64(
                media_type.clone(),
                data.clone(),
                title.map(ToOwned::to_owned),
            )))
        }
        DocumentSource::Text { data, .. } => Ok(ContentPart::Text(data.clone())),
        DocumentSource::Url { url } => Ok(ContentPart::Binary(Binary::from_url(
            "application/octet-stream",
            url.clone(),
            title.map(ToOwned::to_owned),
        ))),
        DocumentSource::File { file_id } => Err(Error::InvalidRequest(format!(
            "File {file_id} was not materialized before provider dispatch"
        ))),
    }
}

fn collect_tool_attachments(
    blocks: &[ContentBlock],
    pending: &mut PendingToolAttachments,
) -> Result<()> {
    for block in blocks {
        let ContentBlock::ToolResult {
            tool_use_id,
            content,
            ..
        } = block
        else {
            continue;
        };
        for nested in content {
            match nested {
                ContentBlock::Image { source } => {
                    pending.parts.push(ContentPart::Text(format!(
                        "Image from tool call {tool_use_id}:"
                    )));
                    pending
                        .parts
                        .push(ContentPart::Binary(to_genai_binary(source)?));
                }
                ContentBlock::Document { source, title, .. } => {
                    pending.has_document = true;
                    let label = match title.as_deref() {
                        Some(name) if !name.is_empty() => {
                            format!("Document `{name}` from tool call {tool_use_id}:")
                        }
                        _ => format!("Document from tool call {tool_use_id}:"),
                    };
                    pending.parts.push(ContentPart::Text(label));
                    pending
                        .parts
                        .push(to_genai_document_part(source, title.as_deref())?);
                }
                _ => {}
            }
        }
    }
    Ok(())
}

/// Emit the collected tool attachments (images and/or documents) as one user
/// message after all tool messages of a turn, so every `tool_call_id` is
/// answered before any other role appears.
fn flush_tool_attachments(messages: &mut Vec<ChatMessage>, pending: &mut PendingToolAttachments) {
    if pending.parts.is_empty() {
        return;
    }
    let label = if pending.has_document {
        transcript_projection::TOOL_ATTACHMENT_MESSAGE_LABEL
    } else {
        transcript_projection::TOOL_IMAGE_MESSAGE_LABEL
    };
    let mut parts = vec![ContentPart::Text(label.to_owned())];
    parts.append(&mut pending.parts);
    pending.has_document = false;
    messages.push(ChatMessage::user(parts));
}

/// Map one neutral content block onto zero or more `genai` content parts. The
/// official SDK represents signed thinking as an adjacent signature/reasoning
/// pair, while every other neutral block projects to at most one part.
fn to_genai_part(block: &ContentBlock, dialect: TranscriptDialect) -> Result<Vec<ContentPart>> {
    match (project_part_kind(dialect, neutral_part_kind(block)), block) {
        (ProviderPartKind::Text, ContentBlock::Text { text }) => {
            Ok(vec![ContentPart::Text(text.clone())])
        }
        (
            ProviderPartKind::Text,
            ContentBlock::SearchResult {
                source,
                title,
                content,
                ..
            },
        ) => Ok(vec![ContentPart::Text(format!(
            "{title}\nSource: {source}\n{}",
            content
                .iter()
                .map(|part| part.text.as_str())
                .collect::<Vec<_>>()
                .join("\n")
        ))]),
        (ProviderPartKind::Text, ContentBlock::ToolReference { tool_name }) => {
            Ok(vec![ContentPart::Text(
                transcript_projection::tool_reference_text(tool_name),
            )])
        }
        (ProviderPartKind::Binary, ContentBlock::Image { source }) => {
            Ok(vec![ContentPart::Binary(to_genai_binary(source)?)])
        }
        (
            ProviderPartKind::Binary,
            ContentBlock::Document {
                source,
                title,
                context,
            },
        ) if dialect == TranscriptDialect::Anthropic => Ok(vec![ContentPart::from_custom(
            anthropic_content::document(source, title.as_deref(), context.as_deref())?,
            None,
        )]),
        (ProviderPartKind::Binary, ContentBlock::Document { source, title, .. }) => {
            Ok(vec![to_genai_document_part(source, title.as_deref())?])
        }
        (ProviderPartKind::ToolCall, ContentBlock::ToolUse { id, name, input }) => {
            Ok(vec![ContentPart::ToolCall(GenaiToolCall {
                call_id: id.clone(),
                fn_name: name.clone(),
                fn_arguments: input.clone(),
                thought_signatures: None,
            })])
        }
        (
            ProviderPartKind::ToolResponse,
            ContentBlock::ToolResult {
                tool_use_id,
                content,
                is_error,
            },
        ) if dialect == TranscriptDialect::Anthropic => Ok(vec![ContentPart::from_custom(
            serde_json::json!({
                "type": "tool_result",
                "tool_use_id": tool_use_id,
                "content": content
                    .iter()
                    .map(anthropic_content::tool_result_content)
                    .collect::<Result<Vec<_>>>()?,
                "is_error": is_error,
            }),
            None,
        )]),
        (
            ProviderPartKind::ToolResponse,
            ContentBlock::ToolResult {
                tool_use_id,
                content,
                ..
            },
        ) => Ok(vec![ContentPart::ToolResponse(ToolResponse::new(
            tool_use_id.clone(),
            transcript_projection::tool_response_text(content),
        ))]),
        (
            ProviderPartKind::Reasoning | ProviderPartKind::SignedThinking,
            ContentBlock::Thinking { text, signature },
        ) => Ok(
            match project_thinking(dialect, text.clone(), signature.clone()) {
                ThinkingProjection::Signed {
                    thinking,
                    signature: Some(signature),
                } => vec![
                    ContentPart::ThoughtSignature(signature),
                    ContentPart::ReasoningContent(thinking),
                ],
                // A signature is required to replay Anthropic thinking. Dropping
                // one unsigned block here preserves any other valid pairs instead
                // of making the SDK reject the whole unequal-length set.
                ThinkingProjection::Signed {
                    signature: None, ..
                } => Vec::new(),
                ThinkingProjection::Reasoning(reasoning) => {
                    vec![ContentPart::ReasoningContent(reasoning)]
                }
            },
        ),
        (ProviderPartKind::Omitted, ContentBlock::Redacted) => Ok(Vec::new()),
        _ => unreachable!("closed transcript projection returned a mismatched part kind"),
    }
}

fn transcript_dialect(adapter: Option<AdapterKind>) -> TranscriptDialect {
    if adapter == Some(AdapterKind::Anthropic) {
        TranscriptDialect::Anthropic
    } else {
        TranscriptDialect::Other
    }
}

const fn neutral_part_kind(block: &ContentBlock) -> NeutralPartKind {
    match block {
        ContentBlock::Text { .. } => NeutralPartKind::Text,
        ContentBlock::Image { .. } => NeutralPartKind::Image,
        ContentBlock::Document { .. } => NeutralPartKind::Document,
        ContentBlock::SearchResult { .. } => NeutralPartKind::SearchResult,
        ContentBlock::ToolReference { .. } => NeutralPartKind::ToolReference,
        ContentBlock::Redacted => NeutralPartKind::Redacted,
        ContentBlock::ToolUse { .. } => NeutralPartKind::ToolUse,
        ContentBlock::ToolResult { .. } => NeutralPartKind::ToolResult,
        ContentBlock::Thinking { .. } => NeutralPartKind::Thinking,
    }
}

fn to_genai_binary(source: &ImageSource) -> Result<Binary> {
    Ok(match source {
        ImageSource::Base64 { media_type, data } => {
            Binary::from_base64(media_type.clone(), data.clone(), None)
        }
        ImageSource::Url { url } => Binary::from_url(content_type_for_url(url), url.clone(), None),
        ImageSource::File { file_id } => {
            return Err(Error::InvalidRequest(format!(
                "File {file_id} was not materialized before provider dispatch"
            )));
        }
    })
}

/// A neutral image URL carries no media type; infer one from the extension so
/// the provider gets a concrete MIME type, defaulting to a generic image type.
fn content_type_for_url(url: &str) -> String {
    let lower = url.to_ascii_lowercase();
    if lower.ends_with(".png") {
        "image/png"
    } else if lower.ends_with(".jpg") || lower.ends_with(".jpeg") {
        "image/jpeg"
    } else if lower.ends_with(".gif") {
        "image/gif"
    } else if lower.ends_with(".webp") {
        "image/webp"
    } else {
        "image/*"
    }
    .to_string()
}

/// Map a `genai::ToolCall` back into the neutral `ToolCall`.
#[cfg(test)]
pub(crate) fn from_genai_tool_call(call: &GenaiToolCall) -> ToolCall {
    ToolCall {
        call_id: call.call_id.clone(),
        tool_id: call.fn_name.clone(),
        arguments: normalize_genai_tool_arguments(&call.fn_arguments),
    }
}

/// The SDK-to-neutral owner of one extra JSON encoding layer. Only object
/// roots qualify; invalid/non-object values remain for ordinary tool validation.
fn normalize_genai_tool_arguments(arguments: &serde_json::Value) -> serde_json::Value {
    if let serde_json::Value::String(encoded) = arguments
        && let Ok(decoded) = serde_json::from_str::<serde_json::Value>(encoded)
        && decoded.is_object()
    {
        return decoded;
    }
    arguments.clone()
}

/// Map a `genai::ChatResponse` onto the neutral `ChatResponse`.
pub(crate) fn from_genai_response(response: genai::chat::ChatResponse) -> Result<ChatResponse> {
    let output = with_reasoning(
        map_assistant_output(&response.content),
        response.reasoning_content.as_deref(),
        ResponseTransport::NonStreaming,
    );
    let stop_reason = response
        .stop_reason
        .as_ref()
        .map(map_stop_reason)
        .transpose()?;
    Ok(ChatResponse {
        output,
        usage: Some(map_usage(&response.usage)),
        stop_reason,
    })
}

fn require_usable_response(response: ChatResponse) -> Result<ChatResponse> {
    let text = response.output.text_content();
    if text.trim().is_empty() && response.output.tool_calls().is_empty() {
        // A reasoning model can spend its entire output allowance before a
        // public token or typed tool call fits. Preserve only the explicitly
        // truncated form so Runtime's one bounded MaxTokens continuation owner
        // can ask for smaller pieces. A NaturalEnd reasoning-only response is
        // still unusable and follows the retry/failure path below.
        if response.stop_reason == Some(StopReason::MaxTokens) && response.output.has_reasoning() {
            return Ok(response);
        }
        return Err(Error::InvalidResponse(
            "model returned no visible assistant content or tool call".into(),
        ));
    }
    // Some OpenAI-compatible reasoning providers occasionally serialize their
    // private tool-call wire language as assistant text (e.g. DeepSeek V3.2
    // single full-width bar `<｜DSML｜...>` or DeepSeek V4 double full-width bar
    // `<｜｜DSML｜｜...>`, see deepseek-ai/DeepSeek-V3#1807). Committing that
    // text as a successful response silently drops the requested side effect.
    // Do not parse or execute it here: only the SDK's typed ToolCall is trusted.
    // A retryable provider error lets the canonical run retry policy obtain a
    // structured response without creating a second provider-specific tool parser.
    // A leaked suffix or truncated invocation can omit the tool_calls opening
    // tag entirely. All reserved full-width frame delimiters identify the same fault.
    const DSML_FRAME_DELIMITERS: &[&str] =
        &["<｜｜DSML｜｜", "</｜｜DSML｜｜", "<｜DSML｜", "</｜DSML｜"];
    if response.output.tool_calls().is_empty()
        && DSML_FRAME_DELIMITERS
            .iter()
            .any(|delimiter| text.contains(delimiter))
    {
        return Err(Error::InvalidResponse(
            "model serialized a tool call as assistant text instead of structured tool data".into(),
        ));
    }
    Ok(response)
}

#[cfg(test)]
mod visible_response_tests {
    use super::*;

    #[test]
    fn reasoning_only_response_distinguishes_truncation_from_empty_success() {
        // Test design — Causes: C1 a provider returns private reasoning and
        // usage but no public text or typed tool call; C2 stop reason is absent,
        // NaturalEnd, or MaxTokens; C3 reasoning is useful, absent, or blank.
        // Effects: E1 every non-truncation and empty/blank response is retryable;
        // E2 only useful reasoning+MaxTokens reaches Runtime's bounded
        // continuation owner. Constraints/invariants: reasoning never becomes
        // answer text or ordinary success. Rules V1=C1+useful+NaturalEnd=>E1;
        // V2=C1+useful+MaxTokens=>E2; V3=C1+(absent|blank)+any stop=>E1.
        let response = |reasoning: Option<&str>, stop_reason| ChatResponse {
            output: AssistantOutput::from_blocks(
                reasoning.map(ContentBlock::thinking).into_iter().collect(),
            ),
            usage: Some(TokenUsage {
                completion_tokens: 7,
                ..TokenUsage::default()
            }),
            stop_reason,
        };

        let error =
            require_usable_response(response(Some("reasoning"), Some(StopReason::NaturalEnd)))
                .unwrap_err();
        assert!(matches!(error, Error::InvalidResponse(_)));
        assert!(error.is_retryable());
        let truncated =
            require_usable_response(response(Some("reasoning"), Some(StopReason::MaxTokens)))
                .expect("V2/E2");
        assert!(truncated.output.has_reasoning(), "V2/E2");
        assert_eq!(truncated.stop_reason, Some(StopReason::MaxTokens), "V2/E2");
        for reasoning in [None, Some(""), Some("   ")] {
            for stop_reason in [
                None,
                Some(StopReason::NaturalEnd),
                Some(StopReason::MaxTokens),
            ] {
                let error = require_usable_response(response(reasoning, stop_reason))
                    .expect_err("V3/E1 blank private output is never usable");
                assert!(matches!(error, Error::InvalidResponse(_)), "V3/E1");
                assert!(error.is_retryable(), "V3/E1");
            }
        }
    }

    /// Textual-tool-call cause/effect graph, decision table, and FMECA. Causes:
    /// C1 typed tool calls exist; C2 assistant text contains reserved DSML
    /// opening or closing framing, including a partial frame or a suffix after
    /// otherwise ordinary JSON. Effects: E1 accept typed or ordinary text; E2 reject
    /// serialized tool syntax as a retryable provider fault without executing
    /// it. Rules T1=C1=>E1, T2=!C1&C2=>E2, and T3=!C1&!C2=>E1. FMECA: committing
    /// serialized tool syntax is critical because an expected external effect
    /// never occurs while the Session looks successful; this sole provider seam
    /// detects it even when capability narrowing legitimately removes tools, and
    /// deliberately avoids a second, injection-prone tool parser.
    /// Constraints/invariants: only structured provider tool data is executable;
    /// sentinel text is detected but never parsed as a second tool authority.
    #[test]
    fn textual_dsml_tool_calls_always_fail_closed() {
        // T2 rows distinguish all frame positions. The first suffix reproduces
        // the real Flow review failure: valid-looking JSON followed only by
        // closing protocol tags. Do not strip the suffix or accept a JSON prefix;
        // that would also silently accept its conflicting duplicate member.
        for text in [
            concat!(
                r#"{"review_result":"failed","code_findings":"first","code_findings":"second"}"#,
                "</｜｜DSML｜｜parameter>\n</｜｜DSML｜｜invoke>\n</｜｜DSML｜｜tool_calls>"
            ),
            "<｜｜DSML｜｜tool_calls> <｜｜DSML｜｜invoke name=\"publish\">",
            "<｜｜DSML｜｜invoke name=\"publish\">",
            "<｜｜DSML｜｜parameter name=\"path\">/workspace/material",
            "</｜｜DSML｜｜tool_calls>",
            "</｜｜DSML｜｜invoke>",
            "</｜｜DSML｜｜parameter>",
            "<｜｜DSML｜｜",
            "</｜｜DSML｜｜",
            "<｜DSML｜function_calls><｜DSML｜invoke name=\"publish\">",
            "<｜DSML｜invoke name=\"read\">",
            "<｜DSML｜parameter name=\"file_path\">deployment.yaml</｜DSML｜parameter>",
            "</｜DSML｜function_calls>",
            "<｜DSML｜",
            "</｜DSML｜",
        ] {
            let response = ChatResponse {
                output: AssistantOutput::text(text),
                usage: None,
                stop_reason: Some(StopReason::NaturalEnd),
            };
            let error = require_usable_response(response).expect_err("T2/E2");
            assert!(matches!(error, Error::InvalidResponse(_)), "T2/E2");
            assert!(error.is_retryable(), "T2/E2");

            // T1: the typed SDK call remains authoritative for every text row;
            // this guard never parses text into a competing executable call.
            let typed = ChatResponse {
                output: AssistantOutput::from_blocks(vec![
                    ContentBlock::text(text),
                    ContentBlock::tool_use("call-1", "publish", serde_json::json!({})),
                ]),
                usage: None,
                stop_reason: Some(StopReason::ToolUse),
            };
            assert!(require_usable_response(typed).is_ok(), "T1/E1");
        }

        // T3: ordinary JSON and mentions without reserved protocol framing are
        // not provider faults. ASCII lookalikes are not the DSML delimiter.
        for text in [
            "ordinary final answer",
            r#"{"review_result":"passed"}"#,
            "DSML tool_calls are provider-private",
            "<|DSML|tool_calls> is an ASCII lookalike",
        ] {
            let ordinary = ChatResponse {
                output: AssistantOutput::text(text),
                usage: None,
                stop_reason: Some(StopReason::NaturalEnd),
            };
            assert!(require_usable_response(ordinary).is_ok(), "T3/E1");
        }
    }
}

/// Map a provider response onto neutral content blocks, preserving the order of text
/// and tool requests so an interleaved response (text + tool call + text) survives.
pub(crate) fn map_assistant_output(content: &MessageContent) -> AssistantOutput {
    let mut blocks = Vec::new();
    let mut parts = content.iter().peekable();
    while let Some(part) = parts.next() {
        match part {
            ContentPart::Text(text) => blocks.push(ContentBlock::text(text.clone())),
            ContentPart::ToolCall(call) => blocks.push(ContentBlock::tool_use(
                call.call_id.clone(),
                call.fn_name.clone(),
                normalize_genai_tool_arguments(&call.fn_arguments),
            )),
            ContentPart::ThoughtSignature(signature) => {
                if let Some(ContentPart::ReasoningContent(reasoning)) = parts.peek() {
                    blocks.push(ContentBlock::signed_thinking(
                        (*reasoning).clone(),
                        Some(signature.clone()),
                    ));
                    parts.next();
                }
            }
            ContentPart::ReasoningContent(reasoning) => {
                blocks.push(ContentBlock::thinking(reasoning.clone()));
            }
            _ => {}
        }
    }
    AssistantOutput::from_blocks(blocks)
}

/// Add provider-normalized scalar reasoning only when ordered content did not
/// already carry a Thinking block. Ordered blocks are the replay authority;
/// the scalar is a compatibility projection and must never duplicate them.
fn with_reasoning(
    mut output: AssistantOutput,
    reasoning: Option<&str>,
    transport: ResponseTransport,
) -> AssistantOutput {
    let reasoning = reasoning.filter(|reasoning| !reasoning.trim().is_empty());
    let has_ordered_thinking = output
        .blocks
        .iter()
        .any(|block| matches!(block, ContentBlock::Thinking { .. }));
    if matches!(
        decide_reasoning_fold(transport, reasoning.is_some(), has_ordered_thinking),
        ReasoningFoldAction::Prepend
    ) {
        output.blocks.insert(
            0,
            ContentBlock::thinking(reasoning.expect("prepend requires non-blank reasoning")),
        );
    }
    output
}

#[cfg(test)]
mod reasoning_projection_tests {
    use super::*;

    fn public_response() -> AssistantOutput {
        AssistantOutput::from_blocks(vec![
            ContentBlock::tool_use("call-1", "read_fixture", serde_json::json!({"id": 1})),
            ContentBlock::text("public answer"),
        ])
    }

    #[test]
    fn streaming_and_non_streaming_commit_the_same_reasoning_shape() {
        // Test design — Causes: identical public output and private reasoning
        // arrive through streaming and non-streaming transports. Effects: both
        // commit the same ordered Thinking/ToolUse/Text blocks. Constraints/
        // invariants: transport cannot alter committed transcript semantics.
        // Decision rule R1: equal inputs across both modes=>identical block vector.
        let streaming = with_reasoning(
            public_response(),
            Some("private reasoning"),
            ResponseTransport::Streaming,
        );
        let non_streaming = with_reasoning(
            public_response(),
            Some("private reasoning"),
            ResponseTransport::NonStreaming,
        );

        assert_eq!(streaming.blocks, non_streaming.blocks);
        assert!(matches!(
            streaming.blocks.first(),
            Some(ContentBlock::Thinking { text, .. }) if text == "private reasoning"
        ));
        assert_eq!(streaming.tool_calls().len(), 1);
        assert_eq!(streaming.text_content(), "public answer");
    }

    #[test]
    fn exact_embedded_reasoning_is_not_duplicated_or_reordered() {
        let output = AssistantOutput::from_blocks(vec![
            ContentBlock::thinking("private reasoning"),
            ContentBlock::tool_use("call-1", "read_fixture", serde_json::json!({"id": 1})),
        ]);
        let folded = with_reasoning(
            output,
            Some("private reasoning"),
            ResponseTransport::NonStreaming,
        );

        assert_eq!(
            folded
                .blocks
                .iter()
                .filter(|block| matches!(block, ContentBlock::Thinking { .. }))
                .count(),
            1
        );
        assert!(matches!(
            folded.blocks.first(),
            Some(ContentBlock::Thinking { text, .. }) if text == "private reasoning"
        ));
        assert_eq!(folded.tool_calls().len(), 1);
    }

    #[test]
    fn ordered_signed_thinking_blocks_a_different_scalar_without_losing_order() {
        // Test design — Causes: C1 output already contains two ordered signed
        // Thinking blocks interleaved with public text/tool use; C2 a different
        // aggregate reasoning scalar arrives from streaming transport. Effect:
        // C1 remains byte/order exact and C2 is ignored rather than duplicated.
        // Constraints/invariants: signed structured blocks are authoritative;
        // the lossy scalar may fill only an output with no Thinking block.
        // Decision rule R1=C1+C2=>preserve all blocks/signatures exactly.
        let output = AssistantOutput::from_blocks(vec![
            ContentBlock::signed_thinking("first", Some("opaque-signature-1".into())),
            ContentBlock::text("public"),
            ContentBlock::signed_thinking("second", Some("opaque-signature-2".into())),
            ContentBlock::tool_use("call-1", "read_fixture", serde_json::json!({"id": 1})),
        ]);
        let expected = output.blocks.clone();

        let folded = with_reasoning(
            output,
            Some("different aggregate scalar"),
            ResponseTransport::Streaming,
        );

        assert_eq!(folded.blocks, expected);
        assert!(matches!(
            &folded.blocks[0],
            ContentBlock::Thinking { text, signature }
                if text == "first" && signature.as_deref() == Some("opaque-signature-1")
        ));
        assert!(matches!(
            &folded.blocks[2],
            ContentBlock::Thinking { text, signature }
                if text == "second" && signature.as_deref() == Some("opaque-signature-2")
        ));
    }
}

pub(crate) fn map_usage(usage: &Usage) -> TokenUsage {
    // The prompt-cache breakdown (Anthropic cache_read/cache_creation), when the
    // provider reports it; absent for providers/responses without prompt caching.
    let (cache_read_tokens, cache_creation_tokens) = usage
        .prompt_tokens_details
        .as_ref()
        .map(|d| {
            (
                d.cached_tokens.unwrap_or(0).max(0) as u64,
                d.cache_creation_tokens.unwrap_or(0).max(0) as u64,
            )
        })
        .unwrap_or((0, 0));
    TokenUsage {
        prompt_tokens: usage.prompt_tokens.unwrap_or(0).max(0) as u64,
        completion_tokens: usage.completion_tokens.unwrap_or(0).max(0) as u64,
        cache_read_tokens,
        cache_creation_tokens,
    }
}

#[cfg(test)]
mod exhaustive {
    use super::*;

    /// @exhaustive bool(2) x bool(2) = 4
    /// @obligation credential_probe.tri_state_is_total_and_fail_safe
    #[test]
    fn credential_probe_tri_state_is_total_and_fail_safe() {
        for succeeded in [false, true] {
            for authentication_rejected in [false, true] {
                let outcome = credential_probe_outcome(succeeded, authentication_rejected);
                if succeeded {
                    assert_eq!(outcome, CredentialProbe::Valid);
                } else if authentication_rejected {
                    assert_eq!(outcome, CredentialProbe::Invalid);
                } else {
                    assert_eq!(outcome, CredentialProbe::Unknown);
                }
            }
        }
    }
}

#[cfg(test)]
mod hermetic_tests {
    //! Network-free coverage for the paths that previously only had `#[ignore]`
    //! live tests: streaming tool-argument de-accumulation, the Vertex base-URL
    //! shape, and the credential probe's auth vs. inconclusive classification.
    //! Each test either uses a localhost TCP server emitting Anthropic-shaped SSE
    //! (the same idiom as `tests/stall.rs`) or asserts pure strings — no live
    //! provider, so all of these run by default.

    use std::sync::Mutex;
    use std::time::Duration;

    use awaken_agent_contract::agent::content::ContentBlock;
    use awaken_agent_contract::agent::message::Role;
    use awaken_runtime_contract::llm::{
        ChatMessage, ChatRequest, DeltaSink, LlmExecutor, StopReason,
    };
    use awaken_runtime_contract::resolved::{ModelBinding, ProviderServerTool, ToolDescriptor};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    use super::{
        AdapterKind, CredentialProbe, GenaiExecutor, ToolName, discover_model_ids,
        normalize_provider_base_url, probe_credential, to_genai_request,
        to_genai_request_for_provider,
    };

    #[test]
    fn anthropic_gateway_base_preserves_its_path_separator() {
        // Causes: exact endpoint uses Anthropic concatenation or another adapter's
        // ordinary URL handling. Effects: Anthropic receives one trailing slash;
        // other adapters receive the exact materialized URL. Rules N1/N2 cover
        // both adapter partitions without selecting a provider default.
        assert_eq!(
            normalize_provider_base_url(
                AdapterKind::Anthropic,
                "https://api.deepseek.com/anthropic".into(),
            ),
            "https://api.deepseek.com/anthropic/"
        );
        assert_eq!(
            normalize_provider_base_url(AdapterKind::OpenAI, "https://api.deepseek.com".into()),
            "https://api.deepseek.com"
        );
        // OpenAI-compatible gateways with a non-root path prefix get a trailing
        // slash so joining `chat/completions` preserves the prefix (e.g. `/v1/`).
        assert_eq!(
            normalize_provider_base_url(
                AdapterKind::OpenAI,
                "https://dashscope.aliyuncs.com/compatible-mode/v1".into(),
            ),
            "https://dashscope.aliyuncs.com/compatible-mode/v1/"
        );
        assert_eq!(
            normalize_provider_base_url(
                AdapterKind::OpenAI,
                "https://dashscope.aliyuncs.com/compatible-mode/v1/".into(),
            ),
            "https://dashscope.aliyuncs.com/compatible-mode/v1/"
        );
        assert_eq!(
            normalize_provider_base_url(AdapterKind::OpenAI, "http://127.0.0.1:8000/v1".into()),
            "http://127.0.0.1:8000/v1/"
        );
        assert_eq!(
            normalize_provider_base_url(
                AdapterKind::OpenAI,
                "https://gateway.example.com/v1?api-version=2025-01".into(),
            ),
            "https://gateway.example.com/v1?api-version=2025-01"
        );
        // Additional decision-table partitions: root with slash, fragment,
        // malformed URL, and non-OpenAI/non-Anthropic adapters stay exact.
        assert_eq!(
            normalize_provider_base_url(AdapterKind::OpenAI, "https://api.deepseek.com/".into()),
            "https://api.deepseek.com/"
        );
        assert_eq!(
            normalize_provider_base_url(AdapterKind::OpenAI, "https://host.test/v1#frag".into()),
            "https://host.test/v1#frag"
        );
        assert_eq!(
            normalize_provider_base_url(AdapterKind::OpenAI, "not a url".into()),
            "not a url"
        );
        assert_eq!(
            normalize_provider_base_url(
                AdapterKind::Gemini,
                "https://generativelanguage.googleapis.com/v1beta".into(),
            ),
            "https://generativelanguage.googleapis.com/v1beta"
        );
    }

    /// One SSE frame: `event:`/`data:` lines terminated by a blank line. The
    /// `data` value is serialized compactly (single line) so it is a valid SSE
    /// payload — the same framing `tests/stall.rs` writes by hand.
    fn frame(event: &str, data: serde_json::Value) -> String {
        format!("event: {event}\ndata: {data}\n\n")
    }

    /// An Anthropic-shaped SSE stream that requests a single `get_weather` tool
    /// call, delivering the tool arguments as **incremental** `input_json_delta`
    /// fragments. genai accumulates these into cumulative snapshots; the adapter
    /// under test must de-accumulate them back into suffix deltas.
    ///
    /// The value spans multi-byte UTF-8 (`São Paulo 😀`) and the fragment splits
    /// fall exactly on code-point boundaries, exercising the `is_char_boundary`
    /// guard and the `cum[*sent..]` byte-offset slicing with non-ASCII content.
    fn tool_stream_body() -> String {
        use serde_json::json;
        // Concatenate to: {"city":"São Paulo 😀"}
        let fragments = ["{\"city\":\"S", "ão Pa", "ulo ", "😀\"}"];
        let mut body = String::new();
        body.push_str(&frame(
            "message_start",
            json!({
                "type": "message_start",
                "message": {
                    "id": "msg_1", "type": "message", "role": "assistant",
                    "content": [], "model": "m",
                    "stop_reason": null, "stop_sequence": null,
                    "usage": {"input_tokens": 7, "output_tokens": 1}
                }
            }),
        ));
        body.push_str(&frame(
            "content_block_start",
            json!({
                "type": "content_block_start", "index": 0,
                "content_block": {"type": "tool_use", "id": "toolu_1", "name": "get_weather", "input": {}}
            }),
        ));
        for fragment in fragments {
            body.push_str(&frame(
                "content_block_delta",
                json!({
                    "type": "content_block_delta", "index": 0,
                    "delta": {"type": "input_json_delta", "partial_json": fragment}
                }),
            ));
        }
        body.push_str(&frame(
            "content_block_stop",
            json!({"type": "content_block_stop", "index": 0}),
        ));
        body.push_str(&frame(
            "message_delta",
            json!({
                "type": "message_delta",
                "delta": {"stop_reason": "tool_use", "stop_sequence": null},
                "usage": {"output_tokens": 15}
            }),
        ));
        body.push_str(&frame("message_stop", json!({"type": "message_stop"})));
        body
    }

    /// Spawn a localhost server that replies to the first request with `body` as
    /// an event-stream, then holds the connection open (the stream self-terminates
    /// on `message_stop`, so no close is needed — mirrors `tests/stall.rs`).
    async fn spawn_sse_server(body: String) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("binds");
        let addr = listener.local_addr().expect("addr");
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let body = body.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 8192];
                    let _ = socket.read(&mut buf).await;
                    let head = "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\n\r\n";
                    let _ = socket.write_all(head.as_bytes()).await;
                    let _ = socket.write_all(body.as_bytes()).await;
                    let _ = socket.flush().await;
                    // Keep the connection open; `message_stop` already ended the response.
                    std::future::pending::<()>().await;
                });
            }
        });
        format!("http://{addr}/")
    }

    /// Spawn a localhost server that replies to every request with a fixed HTTP
    /// status + JSON body, used to drive the credential probe's classification.
    async fn spawn_status_server(status_line: &'static str, body: &'static str) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("binds");
        let addr = listener.local_addr().expect("addr");
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = [0u8; 8192];
                    let _ = socket.read(&mut buf).await;
                    let response = format!(
                        "{status_line}\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = socket.write_all(response.as_bytes()).await;
                    let _ = socket.flush().await;
                });
            }
        });
        format!("http://{addr}/")
    }

    /// Return one fixed JSON response and retain the exact HTTP request. The
    /// credential-probe contract test uses this instead of a mock at the neutral
    /// port so the final provider wire, including `max_tokens`, is exercised.
    async fn spawn_capturing_status_server(
        status_line: &'static str,
        body: &'static str,
    ) -> (String, std::sync::Arc<Mutex<Vec<String>>>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("binds");
        let addr = listener.local_addr().expect("addr");
        let requests = std::sync::Arc::new(Mutex::new(Vec::new()));
        let seen = requests.clone();
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.expect("accepts probe request");
            let mut request = Vec::new();
            let mut chunk = [0u8; 4096];
            loop {
                let read = socket.read(&mut chunk).await.expect("reads probe request");
                assert!(read > 0, "request closed before its declared body arrived");
                request.extend_from_slice(&chunk[..read]);
                let Some(header_end) = request.windows(4).position(|bytes| bytes == b"\r\n\r\n")
                else {
                    continue;
                };
                let header_end = header_end + 4;
                let headers = String::from_utf8_lossy(&request[..header_end]);
                let content_length = headers
                    .lines()
                    .find_map(|line| {
                        let (name, value) = line.split_once(':')?;
                        name.eq_ignore_ascii_case("content-length")
                            .then(|| value.trim().parse::<usize>().ok())
                            .flatten()
                    })
                    .unwrap_or(0);
                if request.len() >= header_end + content_length {
                    request.truncate(header_end + content_length);
                    break;
                }
            }
            seen.lock()
                .unwrap()
                .push(String::from_utf8_lossy(&request).into_owned());
            let response = format!(
                "{status_line}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            socket
                .write_all(response.as_bytes())
                .await
                .expect("writes probe response");
        });
        (format!("http://{addr}/"), requests)
    }

    async fn spawn_json_pages(
        pages: Vec<&'static str>,
    ) -> (String, std::sync::Arc<Mutex<Vec<String>>>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("binds");
        let addr = listener.local_addr().expect("addr");
        let requests = std::sync::Arc::new(Mutex::new(Vec::new()));
        let seen = requests.clone();
        tokio::spawn(async move {
            for body in pages {
                let (mut socket, _) = listener.accept().await.expect("accepts page request");
                let mut buf = [0u8; 8192];
                let read = socket.read(&mut buf).await.expect("reads request");
                seen.lock()
                    .unwrap()
                    .push(String::from_utf8_lossy(&buf[..read]).into_owned());
                let response = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                socket
                    .write_all(response.as_bytes())
                    .await
                    .expect("writes page");
            }
        });
        (format!("http://{addr}/v1"), requests)
    }

    fn request_has_header(request: &str, expected_name: &str, expected_value: &str) -> bool {
        request.lines().skip(1).any(|line| {
            line.split_once(':').is_some_and(|(name, value)| {
                name.eq_ignore_ascii_case(expected_name) && value.trim() == expected_value
            })
        })
    }

    #[tokio::test]
    async fn anthropic_model_discovery_reads_every_page_and_never_returns_a_partial_list() {
        let (base, requests) = spawn_json_pages(vec![
            r#"{"data":[{"id":"model-b"}],"has_more":true,"last_id":"model-b"}"#,
            r#"{"data":[{"id":"model-a"}],"has_more":false,"last_id":"model-a"}"#,
        ])
        .await;
        let models = discover_model_ids(AdapterKind::Anthropic, &base, "private-key")
            .await
            .unwrap();
        assert_eq!(models, vec!["model-a", "model-b"]);
        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        assert!(requests[0].starts_with("GET /v1/models?limit=1000 "));
        assert!(request_has_header(&requests[0], "x-api-key", "private-key"));
        assert!(requests[1].contains("after_id=model-b"));
    }

    #[tokio::test]
    async fn gemini_model_discovery_normalizes_names_and_carries_page_tokens() {
        let (base, requests) = spawn_json_pages(vec![
            r#"{"models":[{"name":"models/gemini-b"}],"nextPageToken":"next"}"#,
            r#"{"models":[{"name":"models/gemini-a"}]}"#,
        ])
        .await;
        let models = discover_model_ids(AdapterKind::Gemini, &base, "private-key")
            .await
            .unwrap();
        assert_eq!(models, vec!["gemini-a", "gemini-b"]);
        let requests = requests.lock().unwrap();
        assert!(requests[0].contains("key=private-key"));
        assert!(requests[1].contains("pageToken=next"));
    }

    #[tokio::test]
    async fn model_discovery_rejects_an_incomplete_pagination_contract() {
        let (base, _) =
            spawn_json_pages(vec![r#"{"data":[{"id":"partial"}],"has_more":true}"#]).await;
        let error = discover_model_ids(AdapterKind::Anthropic, &base, "private-key")
            .await
            .unwrap_err();
        assert!(error.to_string().contains("no last_id"));
    }

    #[derive(Default)]
    struct Recorder {
        text: Mutex<Vec<String>>,
        /// (call_id, tool_id, args_delta) — each delta is a de-accumulated suffix.
        tool_deltas: Mutex<Vec<(String, String, String)>>,
    }

    #[async_trait::async_trait]
    impl DeltaSink for Recorder {
        async fn on_text(&self, chunk: &str) {
            self.text.lock().unwrap().push(chunk.to_string());
        }
        async fn on_tool_call_delta(&self, call_id: &str, tool_id: &str, args_delta: &str) {
            self.tool_deltas.lock().unwrap().push((
                call_id.to_string(),
                tool_id.to_string(),
                args_delta.to_string(),
            ));
        }
    }

    fn weather_tool() -> ToolDescriptor {
        ToolDescriptor::pinned(
            "test",
            "get_weather",
            "Get the current weather for a city.",
            serde_json::json!({
                "type": "object",
                "properties": {"city": {"type": "string"}},
                "required": ["city"]
            }),
        )
    }

    #[test]
    fn compatible_chat_adapter_rejects_provider_server_tools() {
        // Decision rule: provider-server projection + generic compatible Chat
        // adapter -> fail before dispatch; only its exact native adapter may
        // lower this descriptor instead of silently turning it into a function.
        let request = ChatRequest {
            model_binding: ModelBinding::new("route", "model", "native"),
            inference: Default::default(),
            messages: Vec::new(),
            tools: vec![weather_tool().with_provider_server_tool(
                awaken_runtime_contract::resolved::ProviderServerTool::openrouter_tool_search(None),
            )],
        };
        assert!(
            to_genai_request(&request)
                .unwrap_err()
                .to_string()
                .contains("requires an exact provider binding")
        );
    }

    #[test]
    fn normalized_provider_web_search_is_exact_and_dialect_bound() {
        // Positive rows prove the normalized rust-genai WebSearch lowering.
        // Negative rows prove that protocol compatibility cannot transfer a
        // hosted capability to Kimi, another provider, or OpenAI Chat.
        for (provider, adapter, projection) in [
            (
                "anthropic",
                AdapterKind::Anthropic,
                ProviderServerTool::AnthropicWebSearch,
            ),
            (
                "deepseek",
                AdapterKind::Anthropic,
                ProviderServerTool::DeepSeekAnthropicWebSearch,
            ),
            (
                "gemini",
                AdapterKind::Gemini,
                ProviderServerTool::GeminiWebSearch,
            ),
            (
                "vertex",
                AdapterKind::Vertex,
                ProviderServerTool::VertexWebSearch,
            ),
        ] {
            let request = ChatRequest {
                model_binding: ModelBinding::new("route", "model", "native"),
                inference: Default::default(),
                messages: Vec::new(),
                tools: vec![weather_tool().with_provider_server_tool(projection.clone())],
            };
            let mapped = to_genai_request_for_provider(&request, provider, adapter)
                .expect("exact provider/dialect route");
            let tools = mapped.tools.expect("native WebSearch is exposed once");
            assert_eq!(tools.len(), 1);
            assert_eq!(tools[0].name, ToolName::WebSearch);

            assert!(
                to_genai_request_for_provider(&request, "kimi", adapter)
                    .unwrap_err()
                    .to_string()
                    .contains("requires provider"),
                "compatible wire must not inherit {provider} capability"
            );
        }

        let request = ChatRequest {
            model_binding: ModelBinding::new("route", "model", "native"),
            inference: Default::default(),
            messages: Vec::new(),
            tools: vec![
                weather_tool().with_provider_server_tool(ProviderServerTool::OpenAiWebSearch),
            ],
        };
        assert!(
            to_genai_request_for_provider(&request, "openai", AdapterKind::OpenAI)
                .unwrap_err()
                .to_string()
                .contains("not supported by the selected provider dialect"),
            "OpenAI Chat must not masquerade as Responses hosted search"
        );

        let configured = ProviderServerTool::openai_web_search_with(
            awaken_runtime_contract::resolved::OpenAiWebSearchParameters {
                allowed_domains: vec!["docs.rs".into()],
                ..Default::default()
            },
        );
        let configured_req = ChatRequest {
            model_binding: ModelBinding::parse("route", "model", "native")
                .expect("valid fixture binding"),
            inference: Default::default(),
            messages: Vec::new(),
            tools: vec![weather_tool().with_provider_server_tool(configured)],
        };
        for (provider, adapter) in [
            ("openai", AdapterKind::OpenAI),
            ("anthropic", AdapterKind::Anthropic),
            ("gemini", AdapterKind::Gemini),
            ("vertex", AdapterKind::Vertex),
        ] {
            assert!(
                to_genai_request_for_provider(&configured_req, provider, adapter).is_err(),
                "OpenAiWebSearchConfigured must fail closed outside OpenAI Responses ({provider}/{adapter:?})"
            );
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn streaming_tool_args_de_accumulate_into_suffix_deltas() {
        // Test design — Causes: an Anthropic SSE stream sends cumulative tool
        // argument snapshots split across multibyte characters. Effects: live
        // output emits coalesced, non-overlapping suffixes that concatenate to
        // the committed JSON tool call. Constraints: the adapter alone removes
        // cumulative prefixes and slices only UTF-8 boundaries. Rule A1:
        // cumulative snapshots=>exact concatenation, one committed object.
        let base_url = spawn_sse_server(tool_stream_body()).await;
        let executor =
            GenaiExecutor::from_materialized_endpoint(AdapterKind::Anthropic, base_url, "test-key")
                .expect("explicit client construction");

        let request = ChatRequest {
            model_binding: ModelBinding::new(
                "p".to_string(),
                "claude-test".to_string(),
                "b".to_string(),
            ),
            inference: Default::default(),
            messages: vec![ChatMessage {
                role: Role::User,
                content: vec![ContentBlock::text("weather in Sao Paulo?")],
            }],
            tools: vec![weather_tool()],
        };

        let recorder = Recorder::default();
        let response = tokio::time::timeout(
            Duration::from_secs(5),
            executor.infer_streaming(request, &recorder),
        )
        .await
        .expect("the stream self-terminates on message_stop")
        .expect("a well-formed tool stream is a response, not an error");

        // Committed truth (G13): genai parsed the accumulated fragments into an
        // object with the multi-byte value intact.
        let calls = response.output.tool_calls();
        assert_eq!(calls.len(), 1, "one committed tool call");
        assert_eq!(calls[0].tool_id, "get_weather");
        assert_eq!(calls[0].call_id, "toolu_1");
        let expected_args = serde_json::json!({"city": "São Paulo 😀"});
        assert_eq!(calls[0].arguments, expected_args);
        assert_eq!(response.stop_reason, Some(StopReason::ToolUse));

        // The live plane: the adapter is the single de-accumulation owner. The
        // adjacent suffixes may share one live emission, but never repeat a
        // cumulative prefix. Their concatenation must still reconstruct the
        // full JSON, including the multi-byte characters.
        let deltas = recorder.tool_deltas.lock().unwrap().clone();
        assert!(
            !deltas.is_empty(),
            "at least one live tool-call delta arrived"
        );
        for (call_id, tool_id, _) in &deltas {
            assert_eq!(call_id, "toolu_1");
            assert_eq!(tool_id, "get_weather");
        }
        let suffixes: Vec<String> = deltas.iter().map(|(_, _, d)| d.clone()).collect();
        assert_eq!(suffixes.len(), 1, "A1 adjacent tool suffixes coalesce");
        let joined: String = suffixes.concat();
        assert_eq!(joined, "{\"city\":\"São Paulo 😀\"}");
        let reparsed: serde_json::Value =
            serde_json::from_str(&joined).expect("concatenated live suffixes are valid JSON");
        assert_eq!(
            reparsed, expected_args,
            "the concatenated live suffixes reconstruct the committed object"
        );
        // No text was streamed on a pure tool response.
        assert!(recorder.text.lock().unwrap().is_empty());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn probe_credential_classifies_http_401_as_invalid() {
        // Probe cause/effect decision table: P1=2xx -> Valid; P2=401/403 auth
        // rejection -> Invalid; P3=transport/5xx/bad endpoint -> Unknown. FMECA:
        // false Valid admits a bad credential (critical), false Invalid can retire
        // a good one during outage (high); exact P2 classification and P3 fail-safe
        // prevent both. This test owns P2; the next owns P3; the ignored live test
        // owns P1 through the same canonical Anthropic ACL.
        let base_url = spawn_status_server(
            "HTTP/1.1 401 Unauthorized",
            r#"{"error":{"type":"authentication_error","message":"invalid x-api-key"}}"#,
        )
        .await;
        let outcome = probe_credential(base_url, "bogus-key", "claude-test").await;
        assert_eq!(
            outcome,
            CredentialProbe::Invalid,
            "a 401 must probe Invalid"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn probe_credential_classifies_http_503_as_unknown() {
        // A transient server fault is inconclusive (fail-safe): the credential is
        // neither confirmed nor refuted, so a flaky endpoint never marks a good
        // key invalid.
        let base_url = spawn_status_server(
            "HTTP/1.1 503 Service Unavailable",
            r#"{"error":{"type":"overloaded_error","message":"service unavailable"}}"#,
        )
        .await;
        let outcome = probe_credential(base_url, "some-key", "claude-test").await;
        assert_eq!(
            outcome,
            CredentialProbe::Unknown,
            "a transient 503 must probe Unknown, not Invalid"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn probe_credential_reads_the_status_not_digits_in_a_server_error_body() {
        // P3 regression: a 5xx whose body quotes "401" is a server fault, so
        // the probe stays Unknown and never retires the key.
        let base_url = spawn_status_server(
            "HTTP/1.1 502 Bad Gateway",
            r#"{"error":{"message":"upstream returned 401 to the gateway"}}"#,
        )
        .await;
        let outcome = probe_credential(base_url, "good-key", "claude-test").await;
        assert_eq!(outcome, CredentialProbe::Unknown, "P3");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn credential_probe_uses_one_token_and_no_tools_on_the_provider_wire() {
        // Cause/effect decision table:
        // C1 a credential probe is requested; C2 the selected endpoint answers
        // successfully. E1 exactly one output token is requested; E2 no tool is
        // exposed; E3 the tiny probe prompt is the only message; E4 success is
        // Valid. Constraint: normal inference options are unchanged because the
        // bound is applied only by the canonical non-streaming executor path's
        // probe override. Rule P1=C1+C2=>E1+E2+E3+E4.
        let response = r#"{"id":"msg_probe","type":"message","role":"assistant","content":[{"type":"text","text":"p"}],"model":"claude-test","stop_reason":"end_turn","stop_sequence":null,"usage":{"input_tokens":1,"output_tokens":1}}"#;
        let (base_url, requests) = spawn_capturing_status_server("HTTP/1.1 200 OK", response).await;

        let outcome = probe_credential(base_url, "probe-secret", "claude-test").await;
        assert_eq!(outcome, CredentialProbe::Valid, "P1/E4");

        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 1, "one bounded probe request");
        let (_, body) = requests[0]
            .split_once("\r\n\r\n")
            .expect("HTTP request has a body");
        let request: serde_json::Value = serde_json::from_str(body).expect("JSON probe body");
        assert_eq!(request["max_tokens"], 1, "P1/E1");
        assert_eq!(
            request["messages"].as_array().map(Vec::len),
            Some(1),
            "P1/E3"
        );
        assert_eq!(request["messages"][0]["content"], "ping", "P1/E3");
        assert!(request.get("tools").is_none(), "P1/E2");
        assert!(
            !body.contains("probe-secret"),
            "secret stays in the auth header"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn openai_compatible_path_prefix_without_trailing_slash_hits_exact_wire_endpoint() {
        // Real loopback HTTP proof: DashScope / vLLM / LiteLLM style URLs with
        // a non-root path prefix and NO trailing slash must send POST to
        // `/compatible-mode/v1/chat/completions`, not drop `v1`.
        let response = r#"{"id":"chatcmpl-1","object":"chat.completion","created":1,"model":"qwen3.8-27b","choices":[{"index":0,"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}],"usage":{"prompt_tokens":5,"completion_tokens":2,"total_tokens":7}}"#;
        let (base_url, requests) = spawn_capturing_status_server("HTTP/1.1 200 OK", response).await;
        let prefixed = format!("{}/compatible-mode/v1", base_url.trim_end_matches('/'));
        let executor =
            GenaiExecutor::from_materialized_endpoint(AdapterKind::OpenAI, prefixed, "test-key")
                .expect("executor builds");

        let req = ChatRequest {
            model_binding: ModelBinding::parse("openai", "qwen3.8-27b", "openai")
                .expect("valid model binding"),
            inference: Default::default(),
            messages: vec![ChatMessage {
                role: Role::User,
                content: vec![ContentBlock::text("ping")],
            }],
            tools: vec![],
        };
        let reply = executor
            .infer(req)
            .await
            .expect("path-prefixed OpenAI endpoint succeeds");
        assert_eq!(reply.output.text_content(), "ok");

        let captured = requests.lock().unwrap();
        assert_eq!(captured.len(), 1);
        let first_line = captured[0].lines().next().unwrap_or("");
        assert!(
            first_line.starts_with("POST /compatible-mode/v1/chat/completions "),
            "expected preserved path prefix on wire, got request line: {first_line:?}"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn prompt_cache_breakpoints_and_structured_output_reach_anthropic_wire() {
        use awaken_runtime_contract::agent_bindings::{PromptCacheControl, ResponseFormat};
        use awaken_runtime_contract::llm::{InferenceCallControls, scope_inference_call_controls};

        // 1. Unit check: Auto/ExtendedTtl place <= 3 breakpoints (system, tool,
        //    second-to-last non-system history message); Disabled/None place 0.
        let req = ChatRequest {
            model_binding: ModelBinding::parse("anthropic", "claude-sonnet-4-5", "anthropic")
                .expect("valid binding"),
            inference: Default::default(),
            messages: vec![
                ChatMessage {
                    role: Role::System,
                    content: vec![ContentBlock::text("You are helpful.")],
                },
                ChatMessage {
                    role: Role::User,
                    content: vec![ContentBlock::text("first turn")],
                },
                ChatMessage {
                    role: Role::Assistant,
                    content: vec![ContentBlock::text("first answer")],
                },
                ChatMessage {
                    role: Role::User,
                    content: vec![ContentBlock::text("latest turn")],
                },
            ],
            tools: vec![weather_tool()],
        };

        let disabled = super::to_genai_request_with_controls(
            &req,
            Some(AdapterKind::Anthropic),
            Some("anthropic"),
            &InferenceCallControls::default().with_prompt_cache(PromptCacheControl::Disabled),
        )
        .unwrap();
        assert!(disabled.messages.iter().all(|m| m.options.is_none()));
        assert!(
            disabled
                .tools
                .as_ref()
                .unwrap()
                .iter()
                .all(|t| t.cache_control.is_none())
        );

        let auto = super::to_genai_request_with_controls(
            &req,
            Some(AdapterKind::Anthropic),
            Some("anthropic"),
            &InferenceCallControls::default().with_prompt_cache(PromptCacheControl::Auto),
        )
        .unwrap();
        let cached_msg_indices: Vec<usize> = auto
            .messages
            .iter()
            .enumerate()
            .filter(|(_, m)| {
                m.options
                    .as_ref()
                    .and_then(|o| o.cache_control.as_ref())
                    .is_some()
            })
            .map(|(i, _)| i)
            .collect();
        // Index 0 = leading system; index 2 = stable assistant turn before newest user msg (3).
        assert_eq!(cached_msg_indices, vec![0, 2]);
        assert_eq!(
            auto.tools.as_ref().unwrap()[0].cache_control,
            Some(genai::chat::CacheControl::Ephemeral)
        );

        // 2. Real loopback HTTP wire proof for Anthropic payload with prompt_cache + json_schema.
        let response = r#"{"id":"msg_1","type":"message","role":"assistant","content":[{"type":"text","text":"{\"verdict\":\"pass\"}"}],"model":"claude-sonnet-4-5","stop_reason":"end_turn","stop_sequence":null,"usage":{"input_tokens":10,"output_tokens":5,"cache_creation_input_tokens":8}}"#;
        let (base_url, requests) = spawn_capturing_status_server("HTTP/1.1 200 OK", response).await;
        let executor =
            GenaiExecutor::from_materialized_endpoint(AdapterKind::Anthropic, base_url, "test-key")
                .expect("executor builds")
                .with_default_prompt_cache(PromptCacheControl::ExtendedTtl);

        let controls =
            InferenceCallControls::default().with_response_format(ResponseFormat::json_schema(
                "judge_verdict",
                serde_json::json!({
                    "type": "object",
                    "properties": { "verdict": { "type": "string" } },
                    "required": ["verdict"],
                    "additionalProperties": false
                }),
            ));
        let reply = scope_inference_call_controls(controls, executor.infer(req))
            .await
            .expect("structured output request succeeds");
        assert_eq!(reply.output.text_content(), r#"{"verdict":"pass"}"#);

        let captured = requests.lock().unwrap();
        assert_eq!(captured.len(), 1);
        let (_, body) = captured[0]
            .split_once("\r\n\r\n")
            .expect("HTTP body present");
        assert!(
            body.contains("\"cache_control\""),
            "Anthropic wire payload must include explicit cache_control breakpoints: {body}"
        );
    }

    #[test]
    fn tool_result_document_projects_natively_for_anthropic_and_lifts_for_gemini() {
        use crate::transcript_projection;
        use awaken_agent_contract::agent::content::DocumentSource;

        let doc_request = ChatRequest {
            model_binding: ModelBinding::parse("google", "gemini-2.5-pro", "gemini")
                .expect("valid binding"),
            inference: Default::default(),
            messages: vec![
                ChatMessage {
                    role: Role::Assistant,
                    content: vec![ContentBlock::tool_use(
                        "call_pdf",
                        "web_fetch",
                        serde_json::json!({"url": "https://example.com/report.pdf"}),
                    )],
                },
                ChatMessage {
                    role: Role::Tool,
                    content: vec![ContentBlock::tool_result(
                        "call_pdf",
                        vec![
                            ContentBlock::text(
                                "[web_fetch] final_url=https://example.com/report.pdf format=native_document",
                            ),
                            ContentBlock::Document {
                                source: DocumentSource::Base64 {
                                    media_type: "application/pdf".into(),
                                    data: "JVBERi0xLjQK".into(),
                                },
                                title: Some("report.pdf".into()),
                                context: None,
                            },
                        ],
                    )],
                },
            ],
            tools: Vec::new(),
        };

        // 1. Anthropic dialect: native document block inside tool_result, no lifted user message
        let anthropic_req = super::to_genai_request_with_controls(
            &doc_request,
            Some(AdapterKind::Anthropic),
            Some("anthropic"),
            &Default::default(),
        )
        .expect("anthropic request builds");
        assert_eq!(anthropic_req.messages.len(), 2);
        let anthropic_json = serde_json::to_string(&anthropic_req.messages[1]).unwrap();
        assert!(
            anthropic_json.contains("\"type\":\"document\"")
                && anthropic_json.contains("\"media_type\":\"application/pdf\"")
                && anthropic_json.contains("JVBERi0xLjQK"),
            "Anthropic tool_result must embed native base64 document: {anthropic_json}"
        );

        // 2. Gemini dialect: tool message gets follow-up note + user message carries Binary PDF
        let gemini_req = super::to_genai_request_with_controls(
            &doc_request,
            Some(AdapterKind::Gemini),
            Some("gemini"),
            &Default::default(),
        )
        .expect("gemini request builds");
        assert_eq!(
            gemini_req.messages.len(),
            3,
            "Gemini must emit assistant, tool response, and lifted user document message"
        );
        let tool_json = serde_json::to_string(&gemini_req.messages[1]).unwrap();
        assert!(
            tool_json.contains(transcript_projection::TOOL_DOCUMENT_FOLLOWS_NOTE),
            "tool message must announce lifted document: {tool_json}"
        );
        assert_eq!(gemini_req.messages[2].role, genai::chat::ChatRole::User);
        let lifted_json = serde_json::to_string(&gemini_req.messages[2]).unwrap();
        assert!(
            lifted_json.contains(transcript_projection::TOOL_ATTACHMENT_MESSAGE_LABEL)
                && lifted_json.contains("report.pdf")
                && lifted_json.contains("application/pdf")
                && lifted_json.contains("JVBERi0xLjQK"),
            "lifted user message must carry data framing + PDF binary: {lifted_json}"
        );

        // 3. Image-only backward compatibility: keeps TOOL_IMAGE_MESSAGE_LABEL unchanged
        let img_request = ChatRequest {
            messages: vec![
                doc_request.messages[0].clone(),
                ChatMessage {
                    role: Role::Tool,
                    content: vec![ContentBlock::tool_result(
                        "call_img",
                        vec![
                            ContentBlock::text("caption"),
                            ContentBlock::image_base64("image/png", "iVBORw0KGgo="),
                        ],
                    )],
                },
            ],
            ..doc_request
        };
        let gemini_img = super::to_genai_request_with_controls(
            &img_request,
            Some(AdapterKind::Gemini),
            Some("gemini"),
            &Default::default(),
        )
        .expect("gemini image request builds");
        assert_eq!(gemini_img.messages.len(), 3);
        let img_lifted_json = serde_json::to_string(&gemini_img.messages[2]).unwrap();
        assert!(
            img_lifted_json.contains(transcript_projection::TOOL_IMAGE_MESSAGE_LABEL),
            "image-only tool results must preserve exact TOOL_IMAGE_MESSAGE_LABEL: {img_lifted_json}"
        );
    }

    #[test]
    fn tool_result_mixed_image_and_document_and_all_document_sources_on_genai() {
        use crate::transcript_projection;
        use awaken_agent_contract::agent::content::DocumentSource;

        // 1. Same turn with two web_fetch results (one Image + one Document) coalesced
        //    into one follow-up user attachment message on Gemini.
        let mixed_req = ChatRequest {
            model_binding: ModelBinding::parse("google", "gemini-2.5-pro", "gemini")
                .expect("valid binding"),
            inference: Default::default(),
            messages: vec![
                ChatMessage {
                    role: Role::Assistant,
                    content: vec![
                        ContentBlock::tool_use("call_img", "web_fetch", serde_json::json!({})),
                        ContentBlock::tool_use("call_pdf", "web_fetch", serde_json::json!({})),
                    ],
                },
                ChatMessage {
                    role: Role::Tool,
                    content: vec![ContentBlock::tool_result(
                        "call_img",
                        vec![
                            ContentBlock::text("png caption"),
                            ContentBlock::image_base64("image/png", "iVBORw0KGgo="),
                        ],
                    )],
                },
                ChatMessage {
                    role: Role::Tool,
                    content: vec![ContentBlock::tool_result(
                        "call_pdf",
                        vec![
                            ContentBlock::text("pdf caption"),
                            ContentBlock::Document {
                                source: DocumentSource::Base64 {
                                    media_type: "application/pdf".into(),
                                    data: "JVBERi0xLjQK".into(),
                                },
                                title: Some("spec.pdf".into()),
                                context: None,
                            },
                        ],
                    )],
                },
            ],
            tools: Vec::new(),
        };
        let built = super::to_genai_request_with_controls(
            &mixed_req,
            Some(AdapterKind::Gemini),
            Some("gemini"),
            &Default::default(),
        )
        .expect("mixed image + document request builds");
        // Assistant + coalesced Tool message + single lifted User message
        assert_eq!(built.messages.len(), 3);
        let tool_json = serde_json::to_string(&built.messages[1]).unwrap();
        assert!(tool_json.contains(transcript_projection::TOOL_IMAGE_FOLLOWS_NOTE));
        assert!(tool_json.contains(transcript_projection::TOOL_DOCUMENT_FOLLOWS_NOTE));
        let user_json = serde_json::to_string(&built.messages[2]).unwrap();
        assert!(user_json.contains(transcript_projection::TOOL_ATTACHMENT_MESSAGE_LABEL));
        assert!(user_json.contains("iVBORw0KGgo="));
        assert!(user_json.contains("JVBERi0xLjQK"));
        assert!(user_json.contains("spec.pdf"));

        // 2. Remaining DocumentSource variants in ToolResult on non-Anthropic path:
        //    Text -> inline text part; Url -> binary URL part; unmaterialized File -> Err
        let make_doc_req = |source: DocumentSource| ChatRequest {
            messages: vec![
                ChatMessage {
                    role: Role::Assistant,
                    content: vec![ContentBlock::tool_use(
                        "c1",
                        "web_fetch",
                        serde_json::json!({}),
                    )],
                },
                ChatMessage {
                    role: Role::Tool,
                    content: vec![ContentBlock::tool_result(
                        "c1",
                        vec![ContentBlock::Document {
                            source,
                            title: None,
                            context: None,
                        }],
                    )],
                },
            ],
            ..mixed_req.clone()
        };

        let text_doc = super::to_genai_request_with_controls(
            &make_doc_req(DocumentSource::Text {
                media_type: "text/plain".into(),
                data: "inline doc text".into(),
            }),
            Some(AdapterKind::Gemini),
            Some("gemini"),
            &Default::default(),
        )
        .expect("Text document lifts cleanly");
        assert!(
            serde_json::to_string(&text_doc.messages[2])
                .unwrap()
                .contains("inline doc text")
        );

        let url_doc = super::to_genai_request_with_controls(
            &make_doc_req(DocumentSource::Url {
                url: "https://example.com/doc.pdf".into(),
            }),
            Some(AdapterKind::Gemini),
            Some("gemini"),
            &Default::default(),
        )
        .expect("Url document lifts cleanly");
        assert!(
            serde_json::to_string(&url_doc.messages[2])
                .unwrap()
                .contains("https://example.com/doc.pdf")
        );

        let file_err = super::to_genai_request_with_controls(
            &make_doc_req(DocumentSource::File {
                file_id: "res:unmaterialized".into(),
            }),
            Some(AdapterKind::Gemini),
            Some("gemini"),
            &Default::default(),
        )
        .expect_err("unmaterialized File in ToolResult must fail closed");
        assert!(file_err.to_string().contains("res:unmaterialized"));
    }
}
