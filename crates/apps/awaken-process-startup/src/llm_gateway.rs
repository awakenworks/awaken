// @formal surface requirement=model.routing.exact_binding
// @formal reason: Composition-root adapter bridging Awaken's catalog, publication resolver, and
// @formal reason: Vault material authority to the stateless LLM Gateway port; fails closed on ACP/A2A.
//! Composition-root adapter implementing [`LlmGatewayTargetResolver`] over
//! Awaken's single-source-of-truth `ModelPublicationResolver`, `CatalogRepo`,
//! and `VaultLocalMaterialAuthority`.

use std::sync::Arc;

use async_trait::async_trait;
use awaken_agent_config::ModelSelection;
use awaken_agent_contract::{RedactedString, ScopeId};
use awaken_config_resolver::derive_vendor_pool;
use awaken_config_service::{
    ModelPublicationResolver, PublicationResolutionError, parse_managed_model_id,
};
use awaken_credential_contract::{
    CredentialMaterialRequest, CredentialMaterialResolver, CredentialRealizationProfile,
    candidate_credential_material_binding, candidate_provider_expectation,
};
use awaken_credential_vault::VaultLocalMaterialAuthority;
use awaken_credential_vault::repo::CredentialRepo;
use awaken_inference_endpoint::brokered_inference::{
    BrokeredCandidateExecutor, BrokeredInferenceClient,
};
use awaken_inference_endpoint::executor_from_materialized_endpoint_for_provider;
use awaken_model_catalog::repo::CatalogRepo;
use awaken_model_catalog::{OfferingSource, OfferingStatus};
use awaken_protocol_llm_gateway::{
    GatewayChatRequest, GatewayChatResponse, GatewayCrossDialectExecutor, GatewayExecutionError,
    GatewayExecutionErrorKind, GatewayModelEntry, GatewayResolveError, GatewayStopReason,
    GatewayStreamSink, GatewayUsageTokens, InboundDialect, LlmGatewayTargetResolver,
    PassthroughEndpoint, ResolvedGatewayTarget, UpstreamAuth, UpstreamDialect,
    reject_non_llm_executor_selector,
};
use awaken_runtime_contract::agent_bindings::InferenceOptions;
use awaken_runtime_contract::llm::{
    ChatMessage, ChatRequest, ChatResponse, DeltaSink, Error as LlmError, LlmExecutor, StopReason,
};
use awaken_runtime_contract::resolved::{
    Backend, ModelBinding, ModelProvisioning, ProviderAccessKind, ResolvedModelCandidate,
    ToolDescriptor,
};
use awaken_runtime_contract::{InferenceEndpoint, UnspecifiedReasoning};

/// AllInOne adapter resolving Workspace-scoped stateless LLM requests against
/// the live catalog, credential pools, and Vault secret store.
pub(crate) struct CatalogLlmGatewayTargetResolver {
    catalog: Arc<dyn CatalogRepo>,
    credentials: Arc<dyn CredentialRepo>,
    publication_resolver: Arc<dyn ModelPublicationResolver>,
    credential_authority: Option<Arc<VaultLocalMaterialAuthority>>,
    brokered_client: Option<Arc<dyn BrokeredInferenceClient>>,
    cloud_models_enabled: bool,
}

impl CatalogLlmGatewayTargetResolver {
    pub(crate) fn new(
        catalog: Arc<dyn CatalogRepo>,
        credentials: Arc<dyn CredentialRepo>,
        publication_resolver: Arc<dyn ModelPublicationResolver>,
        credential_authority: Option<Arc<VaultLocalMaterialAuthority>>,
        brokered_client: Option<Arc<dyn BrokeredInferenceClient>>,
        cloud_models_enabled: bool,
    ) -> Self {
        Self {
            catalog,
            credentials,
            publication_resolver,
            credential_authority,
            brokered_client,
            cloud_models_enabled,
        }
    }

    async fn materialize_direct_secret(
        &self,
        candidate: &ResolvedModelCandidate,
        public_model_id: &str,
    ) -> Result<Option<RedactedString>, GatewayResolveError> {
        let Some((access, binding)) = candidate_credential_material_binding(candidate) else {
            return Ok(None);
        };
        let authority = self.credential_authority.as_ref().ok_or_else(|| {
            GatewayResolveError::Unavailable(
                "local Vault credential material authority is unavailable".into(),
            )
        })?;
        let holder = CredentialRealizationProfile::self_hosted_native().inference_holder;
        let expected_provider = candidate_provider_expectation(candidate).map_err(|reason| {
            GatewayResolveError::CredentialUnavailable {
                model: public_model_id.to_string(),
                reason: reason.to_string(),
            }
        })?;
        let resolved_material = authority
            .resolve_exact(CredentialMaterialRequest {
                access,
                selected_holder: &holder,
                binding: &binding,
                expected_provider: expected_provider.as_ref().map(|e| e.as_borrowed()),
            })
            .await
            .map_err(|error| GatewayResolveError::CredentialUnavailable {
                model: public_model_id.to_string(),
                reason: error.to_string(),
            })?;
        resolved_material
            .material
            .into_secret()
            .map(Some)
            .map_err(|error| GatewayResolveError::CredentialUnavailable {
                model: public_model_id.to_string(),
                reason: error.to_string(),
            })
    }

    fn resolve_brokered_target(
        &self,
        public_model_id: String,
        provider_ref: &str,
        endpoint: &InferenceEndpoint,
        upstream_dialect: UpstreamDialect,
        unspecified_reasoning: UnspecifiedReasoning,
    ) -> Result<ResolvedGatewayTarget, GatewayResolveError> {
        if !self.cloud_models_enabled {
            return Err(GatewayResolveError::CredentialUnavailable {
                model: public_model_id,
                reason: "cloud_models_disabled: brokered model supply is disabled".into(),
            });
        }
        let client = self.brokered_client.clone().ok_or_else(|| {
            GatewayResolveError::CredentialUnavailable {
                model: public_model_id.clone(),
                reason: "cloud_sign_in_required: brokered inference requires Awaken Cloud sign-in"
                    .into(),
            }
        })?;
        let executor = BrokeredCandidateExecutor::new(
            client,
            provider_ref,
            &public_model_id,
            endpoint,
            unspecified_reasoning,
            None,
            None,
        )
        .map_err(|error| GatewayResolveError::Unavailable(error.to_string()))?;
        Ok(ResolvedGatewayTarget {
            public_model_id,
            upstream_model: endpoint.upstream_model.clone(),
            provider_id: provider_ref.to_string(),
            upstream_dialect,
            passthrough: None,
            executor: Some(Arc::new(LlmExecutorBridge(Arc::new(executor)))),
        })
    }
}

#[async_trait]
impl LlmGatewayTargetResolver for CatalogLlmGatewayTargetResolver {
    async fn resolve_target(
        &self,
        workspace_id: &str,
        requested_model: &str,
        _inbound_dialect: InboundDialect,
    ) -> Result<ResolvedGatewayTarget, GatewayResolveError> {
        reject_non_llm_executor_selector(requested_model)?;

        let selection = parse_managed_model_id(requested_model)
            .map_err(|error| GatewayResolveError::InvalidModel(error.to_string()))?;
        if let ModelSelection::Pinned(ref binding) = selection
            && !matches!(binding.backend(), Backend::Native)
        {
            return Err(GatewayResolveError::UnsupportedExecutor {
                model: requested_model.to_string(),
                executor: binding.identity().2.to_string(),
            });
        }

        let resolved = self
            .publication_resolver
            .resolve_models(&ScopeId::from(workspace_id), &selection, &[])
            .await
            .map_err(|error| map_publication_error(requested_model, error))?;

        let candidate = resolved.primary;
        let public_model_id = candidate.binding().identity().1.to_string();

        let ModelProvisioning::Provider {
            provider_ref,
            access_kind,
            endpoint,
            unspecified_reasoning,
            ..
        } = candidate.provisioning()
        else {
            return Err(GatewayResolveError::UnsupportedExecutor {
                model: requested_model.to_string(),
                executor: candidate.binding().identity().2.to_string(),
            });
        };

        let upstream_dialect = UpstreamDialect::parse(&endpoint.api_dialect).ok_or_else(|| {
            GatewayResolveError::InvalidModel(format!(
                "unsupported upstream API dialect `{}`",
                endpoint.api_dialect
            ))
        })?;

        if *access_kind == ProviderAccessKind::Brokered {
            return self.resolve_brokered_target(
                public_model_id,
                provider_ref,
                endpoint,
                upstream_dialect,
                *unspecified_reasoning,
            );
        }

        let secret = self
            .materialize_direct_secret(&candidate, &public_model_id)
            .await?;
        let auth = match (&secret, upstream_dialect) {
            (Some(secret), UpstreamDialect::AnthropicMessages) => {
                UpstreamAuth::AnthropicApiKey(secret.clone())
            }
            (Some(secret), _) => UpstreamAuth::Bearer(secret.clone()),
            (None, _) => UpstreamAuth::None,
        };
        let passthrough = Some(PassthroughEndpoint {
            base_url: endpoint.base_url.clone(),
            auth,
            extra_headers: Vec::new(),
            allow_loopback: awaken_outbound_http::target_is_loopback(&endpoint.base_url),
            allow_private_http: !self.cloud_models_enabled,
        });
        // `genai` concatenates relative endpoint paths onto `base_url`; ensure a
        // trailing slash so custom `/v1` prefixes work uniformly across adapters.
        let executor_base_url = if endpoint.base_url.ends_with('/') {
            endpoint.base_url.clone()
        } else {
            format!("{}/", endpoint.base_url)
        };
        let executor = executor_from_materialized_endpoint_for_provider(
            provider_ref,
            &endpoint.api_dialect,
            &endpoint.adapter_kind,
            Some(&executor_base_url),
            secret.as_ref(),
            *unspecified_reasoning,
        )
        .ok()
        .map(|inner| Arc::new(LlmExecutorBridge(inner)) as Arc<dyn GatewayCrossDialectExecutor>);

        Ok(ResolvedGatewayTarget {
            public_model_id,
            upstream_model: endpoint.upstream_model.clone(),
            provider_id: provider_ref.clone(),
            upstream_dialect,
            passthrough,
            executor,
        })
    }

    async fn list_models(
        &self,
        workspace_id: &str,
    ) -> Result<Vec<GatewayModelEntry>, GatewayResolveError> {
        let catalog = self
            .catalog
            .snapshot()
            .await
            .map_err(|error| GatewayResolveError::Unavailable(error.to_string()))?;
        let sources = self
            .credentials
            .list(workspace_id)
            .await
            .map_err(|error| GatewayResolveError::Unavailable(error.to_string()))?;
        let brokered_ready = self.cloud_models_enabled && self.brokered_client.is_some();
        let mut seen = std::collections::BTreeSet::new();
        let mut entries = Vec::new();
        for offering in catalog.offerings {
            if offering.status != OfferingStatus::Active {
                continue;
            }
            let dialect = offering.dialect.as_str();
            if UpstreamDialect::parse(dialect).is_none() {
                continue;
            }
            let authorized = match offering.source {
                OfferingSource::Brokered => brokered_ready,
                OfferingSource::Manual | OfferingSource::ProviderApi => {
                    let pool = derive_vendor_pool(
                        workspace_id,
                        offering.provider_id.as_str(),
                        Some(offering.protocol_endpoint_id.as_str()),
                        "genai",
                        &sources,
                    );
                    !pool.members.is_empty()
                }
            };
            if !authorized {
                continue;
            }
            if !seen.insert(offering.model_id.clone()) {
                continue;
            }
            let attrs = catalog.model_attributes.get(&offering.model_id);
            entries.push(GatewayModelEntry {
                id: offering.model_id,
                owned_by: offering.provider_id.0,
                created_unix_secs: offering
                    .last_seen_at_unix_ms
                    .map_or(0, |ms| (ms / 1_000) as i64),
                display_name: None,
                api_dialect: Some(dialect.to_string()),
                context_window: attrs.and_then(|a| a.context_window),
                max_output_tokens: attrs.and_then(|a| a.max_output_tokens),
            });
        }
        Ok(entries)
    }
}

/// Composition-root bridge from Runtime SDK's [`LlmExecutor`] to the protocol-owned
/// [`GatewayCrossDialectExecutor`] port.
struct LlmExecutorBridge(Arc<dyn LlmExecutor>);

#[async_trait]
impl GatewayCrossDialectExecutor for LlmExecutorBridge {
    async fn infer(
        &self,
        request: GatewayChatRequest,
    ) -> Result<GatewayChatResponse, GatewayExecutionError> {
        let chat_req = to_runtime_chat_request(request)?;
        self.0
            .infer(chat_req)
            .await
            .map(from_runtime_chat_response)
            .map_err(map_llm_error)
    }

    async fn infer_streaming(
        &self,
        request: GatewayChatRequest,
        sink: &dyn GatewayStreamSink,
    ) -> Result<GatewayChatResponse, GatewayExecutionError> {
        let chat_req = to_runtime_chat_request(request)?;
        let bridge_sink = StreamSinkBridge { inner: sink };
        self.0
            .infer_streaming(chat_req, &bridge_sink)
            .await
            .map(from_runtime_chat_response)
            .map_err(map_llm_error)
    }
}

struct StreamSinkBridge<'a> {
    inner: &'a dyn GatewayStreamSink,
}

#[async_trait]
impl DeltaSink for StreamSinkBridge<'_> {
    async fn on_text(&self, chunk: &str) {
        self.inner.on_text(chunk).await;
    }

    async fn on_tool_call_delta(&self, call_id: &str, tool_id: &str, args_delta: &str) {
        self.inner
            .on_tool_call_delta(call_id, tool_id, args_delta)
            .await;
    }
}

fn to_runtime_chat_request(
    request: GatewayChatRequest,
) -> Result<ChatRequest, GatewayExecutionError> {
    let model_binding = ModelBinding::parse(&request.provider_id, &request.upstream_model, "genai")
        .map_err(|_| GatewayExecutionError {
            kind: GatewayExecutionErrorKind::InvalidRequest,
            code: "binding_rejected".into(),
        })?;
    let tools = request
        .tools
        .into_iter()
        .map(|tool| {
            ToolDescriptor::try_pinned(
                "llm-gateway",
                tool.name,
                tool.description,
                tool.input_schema,
            )
            .map_err(|_| GatewayExecutionError {
                kind: GatewayExecutionErrorKind::InvalidRequest,
                code: "invalid_tool_schema".into(),
            })
        })
        .collect::<Result<Vec<_>, _>>()?;
    Ok(ChatRequest {
        model_binding,
        inference: InferenceOptions::default(),
        messages: request
            .messages
            .into_iter()
            .map(|msg| ChatMessage {
                role: msg.role,
                content: msg.content,
            })
            .collect(),
        tools,
    })
}

fn from_runtime_chat_response(response: ChatResponse) -> GatewayChatResponse {
    GatewayChatResponse {
        blocks: response.output.blocks,
        usage: response.usage.map(|u| GatewayUsageTokens {
            input_tokens: u.prompt_tokens,
            output_tokens: u.completion_tokens,
            cache_read_tokens: (u.cache_read_tokens > 0).then_some(u.cache_read_tokens),
            cache_creation_tokens: (u.cache_creation_tokens > 0).then_some(u.cache_creation_tokens),
        }),
        stop_reason: response.stop_reason.map(|reason| match reason {
            StopReason::NaturalEnd => GatewayStopReason::NaturalEnd,
            StopReason::MaxTokens => GatewayStopReason::MaxTokens,
            StopReason::ToolUse => GatewayStopReason::ToolUse,
            StopReason::StopSequence => GatewayStopReason::StopSequence,
            StopReason::ContentFilter => GatewayStopReason::ContentFilter,
        }),
    }
}

fn map_llm_error(error: LlmError) -> GatewayExecutionError {
    let kind = match error.classification() {
        LlmError::InvalidRequest(_) | LlmError::Binding(_) | LlmError::ContextOverflow(_) => {
            GatewayExecutionErrorKind::InvalidRequest
        }
        LlmError::ModelNotFound(_) => GatewayExecutionErrorKind::ModelNotFound,
        LlmError::RateLimited { .. } | LlmError::UsageLimit { .. } => {
            GatewayExecutionErrorKind::RateLimited
        }
        LlmError::Overloaded { .. } => GatewayExecutionErrorKind::Overloaded,
        LlmError::Timeout(_) => GatewayExecutionErrorKind::Timeout,
        LlmError::ContentFiltered(_) => GatewayExecutionErrorKind::ContentFiltered,
        _ => GatewayExecutionErrorKind::UpstreamError,
    };
    GatewayExecutionError {
        kind,
        code: error.code().to_string(),
    }
}

fn map_publication_error(
    requested_model: &str,
    error: PublicationResolutionError,
) -> GatewayResolveError {
    match error {
        PublicationResolutionError::CatalogUnavailable(reason)
        | PublicationResolutionError::CredentialInventoryUnavailable(reason) => {
            GatewayResolveError::Unavailable(reason)
        }
        PublicationResolutionError::MissingPrimary => {
            GatewayResolveError::ModelNotFound(requested_model.to_string())
        }
        PublicationResolutionError::CandidateUnavailable { reason, .. } => {
            let lower = reason.to_ascii_lowercase();
            if lower.contains("not found") || lower.contains("no offering") {
                GatewayResolveError::ModelNotFound(requested_model.to_string())
            } else if lower.contains("credential") || lower.contains("cloud_models_disabled") {
                GatewayResolveError::CredentialUnavailable {
                    model: requested_model.to_string(),
                    reason,
                }
            } else {
                GatewayResolveError::InvalidModel(reason)
            }
        }
        PublicationResolutionError::DuplicateBinding(_)
        | PublicationResolutionError::InvalidBinding { .. }
        | PublicationResolutionError::Invalid(_) => {
            GatewayResolveError::InvalidModel(error.to_string())
        }
    }
}

#[cfg(test)]
#[path = "llm_gateway_tests.rs"]
mod tests;
