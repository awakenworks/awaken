// @formal surface requirement=model.routing.exact_binding
// @formal reason: This source implements the repository-controlled routing product boundary and is
// @formal reason: classified against its product requirement; this link is not a formal-proof claim.
//! Control-owned provider model-directory discovery adapter.

use std::sync::Arc;

use awaken_admin_config_api::{ModelCatalogDiscovery, ModelCatalogDiscoveryError};
use awaken_agent_contract::RedactedString;
use awaken_credential_vault::{CredentialSource, SecretStore};
use awaken_model_catalog::{ApiDialect, DiscoveredModel, ProtocolEndpoint};
use awaken_provider_genai::AdapterKind;

pub struct GenaiModelDiscovery {
    secrets: Arc<dyn SecretStore>,
}

impl GenaiModelDiscovery {
    #[must_use]
    pub fn new(secrets: Arc<dyn SecretStore>) -> Self {
        Self { secrets }
    }

    fn adapter(endpoint: &ProtocolEndpoint) -> Result<AdapterKind, ModelCatalogDiscoveryError> {
        match endpoint.dialect {
            ApiDialect::AnthropicMessages => Ok(AdapterKind::Anthropic),
            ApiDialect::OpenAiChat | ApiDialect::OpenAiResponses => Ok(AdapterKind::OpenAI),
            ApiDialect::Gemini => Ok(AdapterKind::Gemini),
            ApiDialect::VertexGemini => Ok(AdapterKind::Vertex),
            ApiDialect::SystemOne => Err(ModelCatalogDiscoveryError::Provider(
                "System One endpoints do not support generative model directory discovery".into(),
            )),
        }
    }

    async fn discover_ids(
        endpoint: &ProtocolEndpoint,
        secret: &RedactedString,
    ) -> Result<Vec<DiscoveredModel>, ModelCatalogDiscoveryError> {
        if endpoint.dialect == ApiDialect::SystemOne {
            let base_url = endpoint.base_url.as_deref().ok_or_else(|| {
                ModelCatalogDiscoveryError::Provider(
                    "System One endpoint requires a materialized endpoint URL".into(),
                )
            })?;
            // Self-hosted vLLM/NIM and OpenRouter expose `/models`; try it first
            // and fall back to built-in provider descriptor models (e.g. TypeSafe Jev).
            if let Ok(Ok(ids)) = tokio::time::timeout(
                std::time::Duration::from_secs(endpoint.timeout_secs.min(10)),
                awaken_provider_genai::discover_model_ids(
                    AdapterKind::OpenAI,
                    base_url,
                    secret.expose_secret(),
                ),
            )
            .await
                && !ids.is_empty()
            {
                return Ok(ids
                    .into_iter()
                    .map(|model_id| DiscoveredModel {
                        model_id,
                        upstream_model: None,
                    })
                    .collect());
            }
            let known: Vec<DiscoveredModel> = awaken_model_catalog::provider_driver_descriptors()
                .into_iter()
                .find(|d| d.provider_kind == endpoint.provider_id.as_str())
                .and_then(|d| {
                    d.default_endpoints
                        .into_iter()
                        .find(|ep| ep.dialect == ApiDialect::SystemOne)
                })
                .map(|ep| {
                    ep.supported_model_ids
                        .into_iter()
                        .map(|model_id| DiscoveredModel {
                            model_id,
                            upstream_model: None,
                        })
                        .collect()
                })
                .unwrap_or_default();
            if !known.is_empty() {
                return Ok(known);
            }
            return Err(ModelCatalogDiscoveryError::Provider(
                "System One endpoint did not expose `/models`; specify `configuration.model_ids` or use a built-in System One provider".into(),
            ));
        }
        let adapter = Self::adapter(endpoint)?;
        tokio::time::timeout(
            std::time::Duration::from_secs(endpoint.timeout_secs),
            awaken_provider_genai::discover_model_ids(
                adapter,
                endpoint.base_url.as_deref().ok_or_else(|| {
                    ModelCatalogDiscoveryError::Provider(
                        "model discovery requires a materialized endpoint URL".into(),
                    )
                })?,
                secret.expose_secret(),
            ),
        )
        .await
        .map_err(|_| {
            ModelCatalogDiscoveryError::Provider("provider model discovery timed out".into())
        })?
        .map(|ids| {
            ids.into_iter()
                .map(|model_id| DiscoveredModel {
                    model_id,
                    upstream_model: None,
                })
                .collect()
        })
        .map_err(|error| ModelCatalogDiscoveryError::Provider(error.to_string()))
    }
}

#[async_trait::async_trait]
impl ModelCatalogDiscovery for GenaiModelDiscovery {
    async fn discover(
        &self,
        endpoint: &ProtocolEndpoint,
        credential: &CredentialSource,
    ) -> Result<Vec<DiscoveredModel>, ModelCatalogDiscoveryError> {
        let secret = awaken_credential_vault::materialize(credential, self.secrets.as_ref())
            .await
            .map_err(|error| {
                ModelCatalogDiscoveryError::CredentialUnavailable(error.to_string())
            })?;
        Self::discover_ids(endpoint, &secret).await
    }

    async fn discover_with_secret(
        &self,
        endpoint: &ProtocolEndpoint,
        secret: &RedactedString,
    ) -> Result<Vec<DiscoveredModel>, ModelCatalogDiscoveryError> {
        Self::discover_ids(endpoint, secret).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn api_dialect_selects_exact_discovery_adapter() {
        // Causes: the authored endpoint uses one of the five closed API
        // dialects. Effects: Anthropic, OpenAI Chat/Responses, Gemini, and
        // Vertex select their corresponding provider discovery adapters.
        // Decision rules D1-D5 enumerate every enum variant, so a new dialect
        // cannot compile until its discovery behavior is deliberately chosen.
        for (dialect, expected) in [
            (ApiDialect::AnthropicMessages, AdapterKind::Anthropic),
            (ApiDialect::OpenAiChat, AdapterKind::OpenAI),
            (ApiDialect::OpenAiResponses, AdapterKind::OpenAI),
            (ApiDialect::Gemini, AdapterKind::Gemini),
            (ApiDialect::VertexGemini, AdapterKind::Vertex),
        ] {
            let provider_id = awaken_model_catalog::ProviderId::new("provider");
            let endpoint = ProtocolEndpoint {
                workspace_id: None,
                id: awaken_model_catalog::ProtocolEndpointId::for_surface(
                    &provider_id,
                    dialect,
                    None,
                ),
                provider_id,
                dialect,
                base_url: None,
                timeout_secs: 30,
                display_name: "Provider".into(),
                version: 1,
            };
            assert_eq!(GenaiModelDiscovery::adapter(&endpoint).unwrap(), expected);
        }
    }

    #[tokio::test]
    async fn discovery_requires_the_control_materialized_endpoint() {
        // Cause/effect decision table:
        // | endpoint URL | effect |
        // | present      | transport adapter receives that exact URL (covered by provider tests) |
        // | absent       | Control fails before transport; GenAI does not choose a default |
        // This test owns the second rule. The first is covered by the GenAI HTTP
        // request-capture tests, which assert the exact path and authentication.
        let provider_id = awaken_model_catalog::ProviderId::new("provider");
        let endpoint = ProtocolEndpoint {
            workspace_id: None,
            id: awaken_model_catalog::ProtocolEndpointId::for_surface(
                &provider_id,
                ApiDialect::AnthropicMessages,
                None,
            ),
            provider_id,
            dialect: ApiDialect::AnthropicMessages,
            base_url: None,
            timeout_secs: 30,
            display_name: "Provider".into(),
            version: 1,
        };
        let secret = RedactedString::new("unused");

        let error = GenaiModelDiscovery::discover_ids(&endpoint, &secret)
            .await
            .expect_err("an unresolved endpoint must fail before HTTP");

        assert!(
            error
                .to_string()
                .contains("requires a materialized endpoint URL")
        );
    }
}
