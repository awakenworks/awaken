// @formal surface requirement=model.routing.exact_binding
// @formal reason: This source implements the repository-controlled routing product boundary and is
// @formal reason: classified against its product requirement; this link is not a formal-proof claim.
//! Model catalog — the management-plane config store answering "what models
//! exist and through which provider/endpoint are they reachable" (ADR-0043,
//! ADR-0088 style, agents bucket). Declarative, orthogonal to execution: this
//! crate is *queried* by the resolver, never depended on by the runtime.
//!
//! Aggregates: [`Provider`] (vendor), [`ProtocolEndpoint`] (a wire surface + URL),
//! [`Offering`] (a model reachable on an endpoint). The routing policy aggregate
//! (`InferenceProfile`) lands here in P1; P0 is the flat catalog + invariants.
//!
//! Secret-free by construction (G22): endpoints/offerings carry no credential
//! material — only a credential *reference* is resolved elsewhere.

#![forbid(unsafe_code)]

pub mod repo;

use std::collections::{BTreeMap, BTreeSet};

macro_rules! id_newtype {
    ($(#[$m:meta])* $name:ident) => {
        $(#[$m])*
        #[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize, serde::Deserialize)]
        #[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
        #[serde(transparent)]
        pub struct $name(pub String);

        impl $name {
            #[must_use]
            pub fn new(s: impl Into<String>) -> Self { Self(s.into()) }
            #[must_use]
            pub fn as_str(&self) -> &str { &self.0 }
        }
        impl std::fmt::Display for $name {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str(&self.0)
            }
        }
    };
}

id_newtype!(
    /// Stable id of a [`Provider`] (vendor namespace).
    ProviderId
);
id_newtype!(
    /// Stable id of a [`ProtocolEndpoint`].
    ProtocolEndpointId
);

impl ProtocolEndpointId {
    /// The one logical Offering identity of one broker/provider/dialect surface.
    #[must_use]
    pub fn for_brokered(broker_id: &str, provider_id: &str, api_dialect: &str) -> Self {
        Self::new(format!(
            "{}{provider_id}:{api_dialect}",
            brokered_endpoint_prefix(broker_id)
        ))
    }
}

fn brokered_endpoint_prefix(broker_id: &str) -> String {
    format!("brokered:{broker_id}:")
}

/// The wire/model-API dialect a surface speaks. Replaces oversight's `WireFormat`;
/// the credential/model bindings are resolved against this dialect (ADR-0043).
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize, serde::Deserialize,
)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum ApiDialect {
    /// The `claude` adapter's wire.
    AnthropicMessages,
    /// The `codex`/OpenAI chat wire.
    OpenAiChat,
    /// The OpenAI Responses API wire. This remains distinct from Chat
    /// Completions even though both are served by the OpenAI adapter family.
    OpenAiResponses,
    /// The Gemini wire.
    Gemini,
    /// Gemini on Vertex AI: native Gemini payloads with OAuth Bearer auth and
    /// a project/location endpoint.
    VertexGemini,
    /// System One decision wire (`POST /v1/systemone`): TypeSafe Jev, NVIDIA
    /// Nemotron Decision (NIM/vLLM), OpenRouter Decisions, Microsoft-Decision-1.
    SystemOne,
}

impl ApiDialect {
    /// Stable wire token carried into immutable runtime publications.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::AnthropicMessages => "anthropic_messages",
            Self::OpenAiChat => "open_ai_chat",
            Self::OpenAiResponses => "open_ai_responses",
            Self::Gemini => "gemini",
            Self::VertexGemini => "vertex_gemini",
            Self::SystemOne => "system_one",
        }
    }

    /// The adapter kind that speaks this dialect.
    #[must_use]
    pub fn adapter_kind(self) -> &'static str {
        match self {
            Self::AnthropicMessages => "anthropic",
            Self::OpenAiChat => "openai",
            Self::OpenAiResponses => "openai",
            Self::Gemini => "gemini",
            Self::VertexGemini => "vertex",
            Self::SystemOne => "system_one",
        }
    }
}

impl ProtocolEndpointId {
    /// Qualify the existing protocol coordinate by its owning Workspace.
    /// Length framing preserves exact identity for namespaced Workspace ids.
    #[must_use]
    pub fn for_workspace_surface(
        workspace: &str,
        provider_id: &ProviderId,
        dialect: ApiDialect,
        endpoint_name: Option<&str>,
    ) -> Self {
        Self(format!(
            "workspace:{}:{workspace}:{}",
            workspace.len(),
            Self::for_surface(provider_id, dialect, endpoint_name).as_str()
        ))
    }

    /// Canonical identity of one provider's protocol surface. The unnamed
    /// endpoint uses `(provider, dialect)`; an optional name qualifies a second
    /// endpoint speaking the same dialect without replacing either axis.
    #[must_use]
    pub fn for_surface(
        provider_id: &ProviderId,
        dialect: ApiDialect,
        endpoint_name: Option<&str>,
    ) -> Self {
        let base = format!("{}.{}", provider_id.as_str(), dialect.as_str());
        match endpoint_name.map(str::trim).filter(|name| !name.is_empty()) {
            Some(name) => Self(format!("{base}.{name}")),
            None => Self(base),
        }
    }
}

/// A vendor namespace (`anthropic`, `openai`, …).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct Provider {
    pub id: ProviderId,
    /// URL-safe vendor slug, unique in the catalog.
    pub slug: String,
    pub display_name: String,
    /// Append-only version bumped on change.
    pub version: i64,
}

/// A concrete protocol surface of a provider: which wire + which URL. Distinct
/// flavors of one provider typically have distinct `base_url`s.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct ProtocolEndpoint {
    /// None denotes an operator-owned or brokered endpoint. Workspace commands
    /// may only create and update their own explicitly scoped endpoints.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_id: Option<String>,
    pub id: ProtocolEndpointId,
    pub provider_id: ProviderId,
    pub dialect: ApiDialect,
    /// `http(s)` base URL override (proxy / self-hosted / compat endpoint).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
    /// Request timeout in seconds.
    pub timeout_secs: u64,
    pub display_name: String,
    pub version: i64,
}

/// The published intrinsic attributes of a catalog model, keyed by `model_id`. This is
/// the control plane's OWN projection of what a console publishes — deliberately not the
/// agent-domain `ModelSpec` (a runtime type the control plane must not depend on, per the
/// dependency-direction ban); it carries only what the catalog's consumers read. Extended
/// as the console publishes more attributes.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct ModelAttributes {
    /// Max context window in tokens — the single budget both the ACP CLIs' auto-compact
    /// window and the native compaction ext derive from. Absent → the consumer falls back.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u32>,
    /// Max output tokens the model emits, when published.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_output_tokens: Option<u32>,
    /// Whether the model accepts image input. `Some(false)` makes every route to
    /// this model answer a tool's image with an explicit error; absent means the
    /// catalog does not say, and images are sent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supports_image_input: Option<bool>,
    /// Field-level origin. Values stay flat and convenient for runtime consumers;
    /// management surfaces use this map to explain whether each fact was authored,
    /// observed from a provider API, or supplied by Awaken's curated registry.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub provenance: BTreeMap<String, ModelAttributeProvenance>,
}

/// Authentication input a provider connection can request. This describes the
/// authoring UI only; credential material remains owned by the vault.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum ProviderAuthMethod {
    ApiKey,
    // `rename_all = "snake_case"` would split this initialism into `o_auth`,
    // creating a second spelling beside CredentialKind::Oauth and the Console
    // contract. Keep one public vocabulary.
    #[serde(rename = "oauth")]
    OAuth,
}

/// Input widget rendered from a provider descriptor. Descriptors are static
/// adapter capabilities, not user configuration and not another model catalog.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum ProviderFieldKind {
    Secret,
    Text,
    Url,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct ProviderConfigurationField {
    pub key: String,
    pub label: String,
    pub kind: ProviderFieldKind,
    pub required: bool,
    pub advanced: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub placeholder: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct DefaultProtocolEndpoint {
    pub dialect: ApiDialect,
    pub base_url: String,
    /// Optional provider-owned model-directory base when discovery is exposed
    /// separately from the inference protocol surface.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_discovery_base_url: Option<String>,
    /// Provider-verified model ids for this protocol surface. An empty list
    /// means every model returned by the provider directory is compatible.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub supported_model_ids: Vec<String>,
}

/// One operator instruction step inside a [`ProviderAuthSetupGuide`].
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct ProviderAuthSetupStep {
    pub instruction: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
}

/// Secret-free onboarding guide attached to one [`ProviderDriverDescriptor`].
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct ProviderAuthSetupGuide {
    pub auth_method: ProviderAuthMethod,
    pub title: String,
    pub summary: String,
    pub steps: Vec<ProviderAuthSetupStep>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expiry_note: Option<String>,
}

/// One supported provider driver's authoring capabilities. The list returned by
/// [`provider_driver_descriptors`] is the single source used by API clients to
/// render provider cards and forms.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct ProviderDriverDescriptor {
    pub provider_kind: String,
    pub display_name: String,
    pub supported_dialects: Vec<ApiDialect>,
    pub auth_methods: Vec<ProviderAuthMethod>,
    pub configuration_fields: Vec<ProviderConfigurationField>,
    pub default_endpoints: Vec<DefaultProtocolEndpoint>,
    pub supports_model_discovery: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub documentation_url: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub auth_setup_guides: Vec<ProviderAuthSetupGuide>,
}

fn api_key_setup_guides(
    display_name: &str,
    key_creation_instruction: &str,
) -> Vec<ProviderAuthSetupGuide> {
    vec![ProviderAuthSetupGuide {
        auth_method: ProviderAuthMethod::ApiKey,
        title: format!("Connect {display_name} with API Key"),
        summary: format!(
            "Seal your {display_name} API key in Awaken Vault with an optional custom endpoint URL; native `genai` and every dialect-compatible ACP CLI reuse the same connection."
        ),
        steps: vec![
            ProviderAuthSetupStep {
                instruction: key_creation_instruction.into(),
                command: None,
            },
            ProviderAuthSetupStep {
                instruction: "Paste the API key into `api_key` and optionally override `base_url` for a private gateway or proxy.".into(),
                command: None,
            },
        ],
        expiry_note: Some("API keys remain valid until rotated or revoked in the provider console.".into()),
    }]
}

fn vertex_oauth_setup_guides() -> Vec<ProviderAuthSetupGuide> {
    vec![ProviderAuthSetupGuide {
        auth_method: ProviderAuthMethod::OAuth,
        title: "Connect Google Cloud Vertex AI".into(),
        summary: "Authenticate with Google Cloud OAuth/ADC and specify your GCP `project_id` and `location`.".into(),
        steps: vec![
            ProviderAuthSetupStep {
                instruction: "Enable the Vertex AI API in Google Cloud Console (https://console.cloud.google.com/vertex-ai) and authenticate with Application Default Credentials on the host or configure an OAuth helper.".into(),
                command: Some("gcloud auth application-default login".into()),
            },
            ProviderAuthSetupStep {
                instruction: "Enter your Google Cloud `project_id` and `location` (e.g. `global` or `us-central1`).".into(),
                command: None,
            },
        ],
        expiry_note: Some("Short-lived Google OAuth access tokens are refreshed automatically by the configured OAuth helper.".into()),
    }]
}

/// Built-in provider-driver descriptors. This is capability metadata only: it
/// never creates a Provider, endpoint, credential, offering, or executable route.
#[must_use]
pub fn provider_driver_descriptors() -> Vec<ProviderDriverDescriptor> {
    let api_key = || ProviderConfigurationField {
        key: "api_key".into(),
        label: "API key".into(),
        kind: ProviderFieldKind::Secret,
        required: true,
        advanced: false,
        placeholder: None,
    };
    let custom_url = || ProviderConfigurationField {
        key: "base_url".into(),
        label: "Custom endpoint".into(),
        kind: ProviderFieldKind::Url,
        required: false,
        advanced: true,
        placeholder: Some("https://…/v1".into()),
    };
    vec![
        ProviderDriverDescriptor {
            provider_kind: "anthropic".into(),
            display_name: "Anthropic".into(),
            supported_dialects: vec![ApiDialect::AnthropicMessages],
            auth_methods: vec![ProviderAuthMethod::ApiKey],
            configuration_fields: vec![api_key(), custom_url()],
            default_endpoints: vec![DefaultProtocolEndpoint {
                dialect: ApiDialect::AnthropicMessages,
                base_url: "https://api.anthropic.com/v1".into(),
                model_discovery_base_url: None,
                supported_model_ids: Vec::new(),
            }],
            supports_model_discovery: true,
            documentation_url: Some("https://docs.anthropic.com/en/api/getting-started".into()),
            auth_setup_guides: api_key_setup_guides(
                "Anthropic",
                "Open Anthropic Console → Settings → API keys (https://console.anthropic.com/settings/keys) and create an API key (ensure billing credits are enabled).",
            ),
        },
        ProviderDriverDescriptor {
            provider_kind: "openai".into(),
            display_name: "OpenAI".into(),
            supported_dialects: vec![ApiDialect::OpenAiResponses, ApiDialect::OpenAiChat],
            auth_methods: vec![ProviderAuthMethod::ApiKey],
            configuration_fields: vec![api_key(), custom_url()],
            default_endpoints: vec![
                DefaultProtocolEndpoint {
                    dialect: ApiDialect::OpenAiResponses,
                    base_url: "https://api.openai.com/v1".into(),
                    model_discovery_base_url: None,
                    supported_model_ids: Vec::new(),
                },
                DefaultProtocolEndpoint {
                    dialect: ApiDialect::OpenAiChat,
                    base_url: "https://api.openai.com/v1".into(),
                    model_discovery_base_url: None,
                    supported_model_ids: Vec::new(),
                },
            ],
            supports_model_discovery: true,
            documentation_url: Some("https://developers.openai.com/api/docs".into()),
            auth_setup_guides: api_key_setup_guides(
                "OpenAI",
                "Open OpenAI Platform → API keys (https://platform.openai.com/api-keys) and create a secret key (ensure billing credits are enabled for the selected project).",
            ),
        },
        ProviderDriverDescriptor {
            provider_kind: "openrouter".into(),
            display_name: "OpenRouter".into(),
            supported_dialects: vec![
                ApiDialect::OpenAiResponses,
                ApiDialect::OpenAiChat,
                ApiDialect::SystemOne,
            ],
            auth_methods: vec![ProviderAuthMethod::ApiKey],
            configuration_fields: vec![api_key(), custom_url()],
            default_endpoints: vec![
                DefaultProtocolEndpoint {
                    dialect: ApiDialect::OpenAiResponses,
                    base_url: "https://openrouter.ai/api/v1".into(),
                    model_discovery_base_url: Some("https://openrouter.ai/api/v1".into()),
                    supported_model_ids: Vec::new(),
                },
                DefaultProtocolEndpoint {
                    dialect: ApiDialect::OpenAiChat,
                    base_url: "https://openrouter.ai/api/v1".into(),
                    model_discovery_base_url: Some("https://openrouter.ai/api/v1".into()),
                    supported_model_ids: Vec::new(),
                },
                DefaultProtocolEndpoint {
                    dialect: ApiDialect::SystemOne,
                    base_url: "https://openrouter.ai/api/v1".into(),
                    model_discovery_base_url: None,
                    supported_model_ids: vec![
                        "typesafe/jev-latest".into(),
                        "nvidia/nemotron-decision-8b".into(),
                    ],
                },
            ],
            supports_model_discovery: true,
            documentation_url: Some("https://openrouter.ai/docs".into()),
            auth_setup_guides: api_key_setup_guides(
                "OpenRouter",
                "Open OpenRouter → Settings → Keys (https://openrouter.ai/settings/keys) and create an API key.",
            ),
        },
        ProviderDriverDescriptor {
            provider_kind: "deepseek".into(),
            display_name: "DeepSeek".into(),
            supported_dialects: vec![
                ApiDialect::OpenAiChat,
                ApiDialect::AnthropicMessages,
                ApiDialect::OpenAiResponses,
            ],
            auth_methods: vec![ProviderAuthMethod::ApiKey],
            configuration_fields: vec![api_key(), custom_url()],
            default_endpoints: vec![
                DefaultProtocolEndpoint {
                    dialect: ApiDialect::OpenAiChat,
                    base_url: "https://api.deepseek.com".into(),
                    model_discovery_base_url: None,
                    supported_model_ids: Vec::new(),
                },
                DefaultProtocolEndpoint {
                    dialect: ApiDialect::AnthropicMessages,
                    base_url: "https://api.deepseek.com/anthropic".into(),
                    model_discovery_base_url: Some("https://api.deepseek.com".into()),
                    supported_model_ids: Vec::new(),
                },
                DefaultProtocolEndpoint {
                    dialect: ApiDialect::OpenAiResponses,
                    base_url: "https://api.deepseek.com/v1".into(),
                    model_discovery_base_url: Some("https://api.deepseek.com".into()),
                    supported_model_ids: vec!["deepseek-flash".into()],
                },
            ],
            supports_model_discovery: true,
            documentation_url: Some("https://api-docs.deepseek.com/".into()),
            auth_setup_guides: api_key_setup_guides(
                "DeepSeek",
                "Open DeepSeek Platform → API keys (https://platform.deepseek.com/api_keys) and create an API key.",
            ),
        },
        ProviderDriverDescriptor {
            provider_kind: "kimi".into(),
            display_name: "Kimi".into(),
            supported_dialects: vec![ApiDialect::AnthropicMessages],
            auth_methods: vec![ProviderAuthMethod::ApiKey],
            configuration_fields: vec![api_key(), custom_url()],
            default_endpoints: vec![DefaultProtocolEndpoint {
                dialect: ApiDialect::AnthropicMessages,
                base_url: "https://api.kimi.com/coding/v1".into(),
                model_discovery_base_url: None,
                supported_model_ids: Vec::new(),
            }],
            supports_model_discovery: true,
            documentation_url: Some("https://platform.moonshot.ai/docs/guide/agent-support".into()),
            auth_setup_guides: api_key_setup_guides(
                "Kimi",
                "Open Moonshot / Kimi Console → API Keys (https://platform.moonshot.ai/console/api-keys) and create an API key.",
            ),
        },
        ProviderDriverDescriptor {
            provider_kind: "gemini".into(),
            display_name: "Google AI Studio".into(),
            supported_dialects: vec![ApiDialect::Gemini],
            auth_methods: vec![ProviderAuthMethod::ApiKey],
            configuration_fields: vec![api_key(), custom_url()],
            default_endpoints: vec![DefaultProtocolEndpoint {
                dialect: ApiDialect::Gemini,
                base_url: "https://generativelanguage.googleapis.com/v1beta".into(),
                model_discovery_base_url: None,
                supported_model_ids: Vec::new(),
            }],
            supports_model_discovery: true,
            documentation_url: Some("https://ai.google.dev/gemini-api/docs".into()),
            auth_setup_guides: api_key_setup_guides(
                "Google AI Studio",
                "Open Google AI Studio → API keys (https://aistudio.google.com/apikey) and create a Gemini API key.",
            ),
        },
        ProviderDriverDescriptor {
            provider_kind: "vertex".into(),
            display_name: "Vertex AI".into(),
            supported_dialects: vec![ApiDialect::VertexGemini],
            auth_methods: vec![ProviderAuthMethod::OAuth],
            configuration_fields: vec![
                ProviderConfigurationField {
                    key: "project_id".into(),
                    label: "Google Cloud project".into(),
                    kind: ProviderFieldKind::Text,
                    required: true,
                    advanced: false,
                    placeholder: None,
                },
                ProviderConfigurationField {
                    key: "location".into(),
                    label: "Location".into(),
                    kind: ProviderFieldKind::Text,
                    required: true,
                    advanced: false,
                    placeholder: Some("global".into()),
                },
            ],
            default_endpoints: Vec::new(),
            supports_model_discovery: true,
            documentation_url: Some("https://cloud.google.com/vertex-ai/generative-ai/docs".into()),
            auth_setup_guides: vertex_oauth_setup_guides(),
        },
        ProviderDriverDescriptor {
            provider_kind: "typesafe".into(),
            display_name: "TypeSafe AI / System One".into(),
            supported_dialects: vec![ApiDialect::SystemOne],
            auth_methods: vec![ProviderAuthMethod::ApiKey],
            configuration_fields: vec![api_key(), custom_url()],
            default_endpoints: vec![DefaultProtocolEndpoint {
                dialect: ApiDialect::SystemOne,
                base_url: "https://api.typesafe.ai/v1".into(),
                model_discovery_base_url: None,
                supported_model_ids: vec!["jev-latest".into()],
            }],
            supports_model_discovery: false,
            documentation_url: Some("https://typesafe.ai".into()),
            auth_setup_guides: api_key_setup_guides(
                "TypeSafe AI / System One",
                "Open TypeSafe AI (https://typesafe.ai) to create an API key (or point Custom URL to a self-hosted NVIDIA Nemotron Decision / OpenRouter `/v1/systemone` endpoint).",
            ),
        },
    ]
}

/// Authority behind one published model-attribute value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum ModelAttributeSource {
    Manual,
    ProviderApi,
    Curated,
    Brokered,
}

/// Explainability metadata for one field in [`ModelAttributes`].
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct ModelAttributeProvenance {
    pub source: ModelAttributeSource,
    pub observed_at_unix_ms: u64,
}

impl ModelAttributes {
    /// Stamp every populated field with one trusted application-side source.
    /// Omitted fields and their old provenance disappear because PUT is replace,
    /// keeping an explicit unknown distinct from a stale known value.
    #[must_use]
    pub fn stamped(mut self, source: ModelAttributeSource, observed_at_unix_ms: u64) -> Self {
        self.provenance.clear();
        let provenance = ModelAttributeProvenance {
            source,
            observed_at_unix_ms,
        };
        if self.context_window.is_some() {
            self.provenance
                .insert("context_window".into(), provenance.clone());
        }
        if self.max_output_tokens.is_some() {
            self.provenance
                .insert("max_output_tokens".into(), provenance.clone());
        }
        if self.supports_image_input.is_some() {
            self.provenance
                .insert("supports_image_input".into(), provenance);
        }
        self
    }

    pub fn validate(&self, model_id: &str) -> Result<(), CatalogError> {
        if self.context_window == Some(0) {
            return Err(CatalogError::InvalidModelAttributes {
                model: model_id.into(),
                reason: "context_window must be greater than zero".into(),
            });
        }
        if self.max_output_tokens == Some(0) {
            return Err(CatalogError::InvalidModelAttributes {
                model: model_id.into(),
                reason: "max_output_tokens must be greater than zero".into(),
            });
        }
        if matches!(
            (self.context_window, self.max_output_tokens),
            (Some(context), Some(output)) if output > context
        ) {
            return Err(CatalogError::InvalidModelAttributes {
                model: model_id.into(),
                reason: "max_output_tokens cannot exceed context_window".into(),
            });
        }
        for field in self.provenance.keys() {
            let populated = match field.as_str() {
                "context_window" => self.context_window.is_some(),
                "max_output_tokens" => self.max_output_tokens.is_some(),
                "supports_image_input" => self.supports_image_input.is_some(),
                _ => false,
            };
            if !populated {
                return Err(CatalogError::InvalidModelAttributes {
                    model: model_id.into(),
                    reason: format!("provenance references unknown or absent field `{field}`"),
                });
            }
        }
        Ok(())
    }
}

/// A model reachable on a protocol surface. `model_id` references the catalog's
/// [`ModelAttributes`] (the intrinsic model attributes the control plane publishes).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct Offering {
    /// The protocol-agnostic catalog model id (e.g. `claude-opus-4-8`).
    pub model_id: String,
    pub provider_id: ProviderId,
    pub protocol_endpoint_id: ProtocolEndpointId,
    pub dialect: ApiDialect,
    /// Provider-canonical model name sent upstream when it differs from `model_id`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub upstream_model: Option<String>,
    /// Who owns the catalog fact. Manually authored rows are never demoted by a
    /// provider refresh; provider-discovered rows follow the provider's latest
    /// complete listing.
    #[serde(default, skip_serializing_if = "OfferingSource::is_manual")]
    pub source: OfferingSource,
    /// Whether this route may be selected for a new publication. Provider sync is
    /// non-destructive: a missing discovered model becomes unavailable instead of
    /// being deleted, so existing immutable publications remain explainable.
    #[serde(default)]
    pub status: OfferingStatus,
    /// Unix timestamp (milliseconds) of the most recent complete provider listing
    /// that contained this route. Manual offerings never carry this observation.
    /// When a later complete listing omits the model, the timestamp is retained so
    /// operators can distinguish "last seen then" from "never observed".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_seen_at_unix_ms: Option<u64>,
}

/// Authority that published an [`Offering`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum OfferingSource {
    /// Explicit UI/API authoring is authoritative over provider discovery.
    #[default]
    Manual,
    /// Observed from the configured endpoint's provider API.
    ProviderApi,
    /// Rebuildable projection of an authenticated managed model service. Access
    /// is authorized just in time; the catalog row carries no entitlement,
    /// Provider credential, internal route, or pricing fact.
    Brokered,
}

impl OfferingSource {
    fn is_manual(&self) -> bool {
        *self == Self::Manual
    }
}

/// Admission status for new publications using an offering.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum OfferingStatus {
    #[default]
    Active,
    Unavailable,
}

/// Provider-neutral model observation returned by a discovery adapter. It carries
/// no provider, endpoint, credential, or authorization decision; the catalog
/// application service supplies those from its already-authored endpoint.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct DiscoveredModel {
    pub model_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub upstream_model: Option<String>,
}

/// One public Provider-native model returned by an authenticated managed model
/// service. It deliberately excludes entitlement, price, internal route,
/// Provider account and credential coordinates.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct BrokeredModelProjection {
    pub provider_id: String,
    pub model_id: String,
    pub dialect: ApiDialect,
    pub context_window: Option<u32>,
    pub max_output_tokens: Option<u32>,
    pub publication_revision: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BrokeredCatalogProjection {
    pub broker_id: String,
    pub control_base_url: String,
    pub models: Vec<BrokeredModelProjection>,
    pub observed_at_unix_ms: u64,
}

/// Durable outcome of reconciling one complete provider model listing.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct CatalogSyncResult {
    pub discovered: usize,
    pub activated: usize,
    pub marked_unavailable: usize,
    /// Observation time shared by every row in this successful atomic refresh.
    pub observed_at_unix_ms: u64,
}

/// The catalog aggregate: providers, their endpoints, and the offerings across
/// them. The in-memory projection the resolver queries.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct ProviderCatalog {
    pub providers: BTreeMap<String, Provider>,
    pub endpoints: BTreeMap<String, ProtocolEndpoint>,
    pub offerings: Vec<Offering>,
    /// The published attributes of the models the offerings reference, keyed by
    /// `model_id`. Absent for a model whose attributes aren't published (the consumer
    /// then falls back — e.g. compaction stays message-count based).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub model_attributes: BTreeMap<String, ModelAttributes>,
}

impl ProviderCatalog {
    /// One read projection for authoring and publication. Unscoped operator
    /// facts remain shared; a Workspace never observes a sibling's endpoints.
    #[must_use]
    pub fn for_workspace(mut self, workspace: &str) -> Self {
        self.endpoints.retain(|_, endpoint| {
            endpoint
                .workspace_id
                .as_deref()
                .is_none_or(|owner| owner == workspace)
        });
        self.offerings.retain(|offering| {
            self.endpoints
                .contains_key(offering.protocol_endpoint_id.as_str())
        });
        self
    }

    /// The published context window (max tokens) of `model_id`, when the catalog carries
    /// its [`ModelAttributes`]. This is the single source of truth both the ACP CLIs'
    /// auto-compact window and the native compaction ext derive their token budget from.
    #[must_use]
    pub fn context_window(&self, model_id: &str) -> Option<u32> {
        self.model_attributes
            .get(model_id)
            .and_then(|a| a.context_window)
    }

    /// A model's published output-token ceiling from its [`ModelAttributes`] — the headroom
    /// the compaction window reserves so input + output stays within `context_window`.
    #[must_use]
    pub fn max_output_tokens(&self, model_id: &str) -> Option<u32> {
        self.model_attributes
            .get(model_id)
            .and_then(|a| a.max_output_tokens)
    }

    /// Whether a model's [`ModelAttributes`] declare image input. `None` means the
    /// catalog does not say, which stays distinct from a declared `Some(false)`.
    #[must_use]
    pub fn supports_image_input(&self, model_id: &str) -> Option<bool> {
        self.model_attributes
            .get(model_id)
            .and_then(|a| a.supports_image_input)
    }
}

/// A write/publish-time invariant violation (fail-closed, G22 / ADR-0043).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CatalogError {
    #[error("endpoint `{0}` references unknown provider `{1}`")]
    EndpointProviderUnknown(String, String),
    #[error("offering `{model}` references unknown endpoint `{endpoint}`")]
    OfferingEndpointUnknown { model: String, endpoint: String },
    #[error("offering `{model}` dialect {offering:?} disagrees with endpoint dialect {endpoint:?}")]
    OfferingDialectMismatch {
        model: String,
        offering: ApiDialect,
        endpoint: ApiDialect,
    },
    #[error(
        "offering `{model}` provider `{offering}` disagrees with endpoint provider `{endpoint}`"
    )]
    OfferingProviderMismatch {
        model: String,
        offering: String,
        endpoint: String,
    },
    #[error("provider discovery returned an empty model id")]
    EmptyDiscoveredModelId,
    #[error("provider discovery references unknown endpoint `{0}`")]
    DiscoveryEndpointUnknown(String),
    #[error("managed model projection is invalid: {0}")]
    InvalidBrokeredProjection(String),
    #[error("model `{model}` has invalid attributes: {reason}")]
    InvalidModelAttributes { model: String, reason: String },
    /// Not an invariant: a durable-backend failure (I/O, serde, poisoned lock)
    /// surfaced by a persistent [`repo::CatalogRepo`] such as the sqlite one. It
    /// lives here rather than on [`repo::RepoError`] so downstream exhaustive
    /// matches on `RepoError` (admin config API) stay valid; it reaches callers
    /// as `RepoError::Invariant(CatalogError::Storage(_))` and is still
    /// fail-closed. [`ProviderCatalog::validate`] never returns it.
    #[error("catalog storage: {0}")]
    Storage(String),
}

impl ProviderCatalog {
    /// Fail-closed reference-integrity check run before a catalog is published:
    /// every endpoint's provider and every offering's endpoint must resolve, and
    /// an offering's dialect must match its endpoint (so `Offering(model) ∩ dialect`
    /// resolution — ADR-0043 — is well-defined).
    pub fn validate(&self) -> Result<(), CatalogError> {
        for ep in self.endpoints.values() {
            if !self.providers.contains_key(ep.provider_id.as_str()) {
                return Err(CatalogError::EndpointProviderUnknown(
                    ep.id.0.clone(),
                    ep.provider_id.0.clone(),
                ));
            }
        }
        for off in &self.offerings {
            let ep = self
                .endpoints
                .get(off.protocol_endpoint_id.as_str())
                .ok_or_else(|| CatalogError::OfferingEndpointUnknown {
                    model: off.model_id.clone(),
                    endpoint: off.protocol_endpoint_id.0.clone(),
                })?;
            if ep.dialect != off.dialect {
                return Err(CatalogError::OfferingDialectMismatch {
                    model: off.model_id.clone(),
                    offering: off.dialect,
                    endpoint: ep.dialect,
                });
            }
            if ep.provider_id != off.provider_id {
                return Err(CatalogError::OfferingProviderMismatch {
                    model: off.model_id.clone(),
                    offering: off.provider_id.0.clone(),
                    endpoint: ep.provider_id.0.clone(),
                });
            }
        }
        for (model_id, attributes) in &self.model_attributes {
            attributes.validate(model_id)?;
        }
        Ok(())
    }

    /// Resolve a `model_id` to the offering on the endpoint speaking `dialect`
    /// (`Offering(model) ∩ dialect` — the `Derive` endpoint axis of ADR-0043).
    #[must_use]
    pub fn resolve_offering(&self, model_id: &str, dialect: ApiDialect) -> Option<&Offering> {
        self.offerings.iter().find(|o| {
            o.status == OfferingStatus::Active && o.model_id == model_id && o.dialect == dialect
        })
    }

    /// Reconcile a complete provider listing into this aggregate. Only rows owned
    /// by provider discovery are changed; explicit authoring wins on the same key.
    /// Missing discovered rows are retained as unavailable rather than deleted.
    pub fn reconcile_discovered_models(
        &mut self,
        endpoint_id: &ProtocolEndpointId,
        models: Vec<DiscoveredModel>,
        observed_at_unix_ms: u64,
    ) -> Result<CatalogSyncResult, CatalogError> {
        let endpoint = self
            .endpoints
            .get(endpoint_id.as_str())
            .cloned()
            .ok_or_else(|| CatalogError::DiscoveryEndpointUnknown(endpoint_id.0.clone()))?;
        let mut normalized = BTreeMap::new();
        for model in models {
            let model_id = model.model_id.trim();
            if model_id.is_empty() {
                return Err(CatalogError::EmptyDiscoveredModelId);
            }
            normalized.insert(model_id.to_string(), model.upstream_model);
        }

        let mut result = CatalogSyncResult {
            discovered: normalized.len(),
            observed_at_unix_ms,
            ..CatalogSyncResult::default()
        };
        for offering in self.offerings.iter_mut().filter(|offering| {
            offering.protocol_endpoint_id == *endpoint_id
                && offering.source == OfferingSource::ProviderApi
        }) {
            if let Some(upstream_model) = normalized.remove(&offering.model_id) {
                if offering.status != OfferingStatus::Active {
                    result.activated += 1;
                }
                offering.status = OfferingStatus::Active;
                offering.upstream_model = upstream_model;
                offering.last_seen_at_unix_ms = Some(observed_at_unix_ms);
            } else if offering.status != OfferingStatus::Unavailable {
                offering.status = OfferingStatus::Unavailable;
                result.marked_unavailable += 1;
            }
        }

        let manual_models: std::collections::HashSet<String> = self
            .offerings
            .iter()
            .filter(|offering| {
                offering.protocol_endpoint_id == *endpoint_id
                    && offering.source == OfferingSource::Manual
            })
            .map(|offering| offering.model_id.clone())
            .collect();
        self.offerings.reserve(normalized.len());
        for (model_id, upstream_model) in normalized {
            if manual_models.contains(&model_id) {
                continue;
            }
            self.offerings.push(Offering {
                model_id,
                provider_id: endpoint.provider_id.clone(),
                protocol_endpoint_id: endpoint.id.clone(),
                dialect: endpoint.dialect,
                upstream_model,
                source: OfferingSource::ProviderApi,
                status: OfferingStatus::Active,
                last_seen_at_unix_ms: Some(observed_at_unix_ms),
            });
            result.activated += 1;
        }
        self.offerings.sort_by(|left, right| {
            (left.model_id.as_str(), left.protocol_endpoint_id.as_str())
                .cmp(&(right.model_id.as_str(), right.protocol_endpoint_id.as_str()))
        });
        self.validate()?;
        Ok(result)
    }

    /// Atomically replace one broker's rebuildable public model projection.
    /// Existing direct/manual/provider-discovered facts are untouched. Missing
    /// brokered rows become unavailable so immutable publications remain
    /// explainable without permitting new use.
    pub fn reconcile_brokered_projection(
        &mut self,
        projection: BrokeredCatalogProjection,
    ) -> Result<CatalogSyncResult, CatalogError> {
        let broker_id = projection.broker_id.trim();
        if broker_id.is_empty() || projection.control_base_url.trim().is_empty() {
            return Err(CatalogError::InvalidBrokeredProjection(
                "broker id and control base URL are required".into(),
            ));
        }
        let endpoint_prefix = brokered_endpoint_prefix(broker_id);
        let mut normalized = BTreeMap::new();
        let previous_model_ids = self
            .offerings
            .iter()
            .filter(|offering| {
                offering.source == OfferingSource::Brokered
                    && offering
                        .protocol_endpoint_id
                        .0
                        .starts_with(&endpoint_prefix)
            })
            .map(|offering| offering.model_id.clone())
            .collect::<BTreeSet<_>>();
        let mut projected_attributes = BTreeMap::new();
        for model in projection.models {
            let provider = model.provider_id.trim();
            let model_id = model.model_id.trim();
            if provider.is_empty() || model_id.is_empty() || model.publication_revision == 0 {
                return Err(CatalogError::InvalidBrokeredProjection(
                    "provider, model and positive publication revision are required".into(),
                ));
            }
            let endpoint_id =
                ProtocolEndpointId::for_brokered(broker_id, provider, model.dialect.as_str());
            let revision = i64::try_from(model.publication_revision).map_err(|_| {
                CatalogError::InvalidBrokeredProjection(
                    "publication revision exceeds the local catalog range".into(),
                )
            })?;
            let attributes = projected_attributes
                .entry(model_id.to_owned())
                .or_insert((None, None));
            attributes.0 = minimum_known(attributes.0, model.context_window);
            attributes.1 = minimum_known(attributes.1, model.max_output_tokens);
            self.providers
                .entry(provider.into())
                .or_insert_with(|| Provider {
                    id: ProviderId::new(provider),
                    slug: provider.into(),
                    display_name: provider.into(),
                    version: 1,
                });
            self.endpoints.insert(
                endpoint_id.0.clone(),
                ProtocolEndpoint {
                    workspace_id: None,
                    id: endpoint_id.clone(),
                    provider_id: ProviderId::new(provider),
                    dialect: model.dialect,
                    base_url: Some(projection.control_base_url.clone()),
                    timeout_secs: 300,
                    display_name: format!("Awaken Cloud · {provider}"),
                    version: revision,
                },
            );
            normalized.insert(
                (model_id.to_owned(), endpoint_id.0),
                (provider.to_owned(), model.dialect),
            );
        }
        let mut result = CatalogSyncResult {
            discovered: normalized.len(),
            observed_at_unix_ms: projection.observed_at_unix_ms,
            ..CatalogSyncResult::default()
        };
        for offering in self.offerings.iter_mut().filter(|offering| {
            offering.source == OfferingSource::Brokered
                && offering
                    .protocol_endpoint_id
                    .0
                    .starts_with(&endpoint_prefix)
        }) {
            let key = (
                offering.model_id.clone(),
                offering.protocol_endpoint_id.0.clone(),
            );
            if normalized.remove(&key).is_some() {
                if offering.status != OfferingStatus::Active {
                    result.activated += 1;
                }
                offering.status = OfferingStatus::Active;
                offering.last_seen_at_unix_ms = Some(projection.observed_at_unix_ms);
            } else if offering.status == OfferingStatus::Active {
                offering.status = OfferingStatus::Unavailable;
                result.marked_unavailable += 1;
            }
        }
        for ((model_id, endpoint_id), (provider_id, dialect)) in normalized {
            self.offerings.push(Offering {
                model_id,
                provider_id: ProviderId::new(provider_id),
                protocol_endpoint_id: ProtocolEndpointId::new(endpoint_id),
                dialect,
                upstream_model: None,
                source: OfferingSource::Brokered,
                status: OfferingStatus::Active,
                last_seen_at_unix_ms: Some(projection.observed_at_unix_ms),
            });
            result.activated += 1;
        }
        let projected_model_ids = projected_attributes
            .keys()
            .cloned()
            .collect::<BTreeSet<_>>();
        for (model_id, (context_window, max_output_tokens)) in projected_attributes {
            let attributes = self.model_attributes.entry(model_id).or_default();
            merge_brokered_attribute(
                attributes,
                "context_window",
                context_window,
                projection.observed_at_unix_ms,
            );
            merge_brokered_attribute(
                attributes,
                "max_output_tokens",
                max_output_tokens,
                projection.observed_at_unix_ms,
            );
        }
        for model_id in previous_model_ids.difference(&projected_model_ids) {
            if let Some(attributes) = self.model_attributes.get_mut(model_id) {
                merge_brokered_attribute(
                    attributes,
                    "context_window",
                    None,
                    projection.observed_at_unix_ms,
                );
                merge_brokered_attribute(
                    attributes,
                    "max_output_tokens",
                    None,
                    projection.observed_at_unix_ms,
                );
            }
        }
        self.model_attributes.retain(|_, attributes| {
            attributes.context_window.is_some() || attributes.max_output_tokens.is_some()
        });
        self.validate()?;
        Ok(result)
    }
}

fn minimum_known(current: Option<u32>, incoming: Option<u32>) -> Option<u32> {
    match (current, incoming) {
        (Some(left), Some(right)) => Some(left.min(right)),
        (known @ Some(_), None) | (None, known @ Some(_)) => known,
        (None, None) => None,
    }
}

fn merge_brokered_attribute(
    attributes: &mut ModelAttributes,
    field: &str,
    incoming: Option<u32>,
    observed_at_unix_ms: u64,
) {
    let existing_source = attributes.provenance.get(field).map(|value| value.source);
    let field_is_empty = match field {
        "context_window" => attributes.context_window.is_none(),
        "max_output_tokens" => attributes.max_output_tokens.is_none(),
        _ => return,
    };
    if !field_is_empty && existing_source != Some(ModelAttributeSource::Brokered) {
        return;
    }
    match field {
        "context_window" => attributes.context_window = incoming,
        "max_output_tokens" => attributes.max_output_tokens = incoming,
        _ => return,
    }
    if incoming.is_some() {
        attributes.provenance.insert(
            field.into(),
            ModelAttributeProvenance {
                source: ModelAttributeSource::Brokered,
                observed_at_unix_ms,
            },
        );
    } else {
        attributes.provenance.remove(field);
    }
}

/// A provider catalog whose reference integrity has been checked. The ONLY way
/// to obtain one is `parse`, so any `ValidCatalog` in hand is guaranteed valid —
/// the integrity check lives at this single construction boundary, not at every read.
///
/// This makes the illegal state (a stored catalog with a dangling reference)
/// unrepresentable past construction: write paths store a `ValidCatalog` and read
/// paths hand back its inner without re-validating; a durable backend funnels its
/// load-time integrity guard (against corrupt rows) through the same `parse`.
#[derive(Debug, Clone)]
pub struct ValidCatalog(ProviderCatalog);

impl ValidCatalog {
    /// Check reference integrity and, on success, seal the catalog behind the type.
    /// The single construction boundary — the only place the invariant is enforced.
    pub fn parse(cat: ProviderCatalog) -> Result<Self, CatalogError> {
        cat.validate()?;
        Ok(Self(cat))
    }

    /// Borrow the checked catalog (read path — no re-validation needed).
    #[must_use]
    pub fn get(&self) -> &ProviderCatalog {
        &self.0
    }

    /// Unwrap the checked catalog by value.
    #[must_use]
    pub fn into_inner(self) -> ProviderCatalog {
        self.0
    }
}

#[cfg(test)]
mod tests {
    //! Brokered projection cause graph: C1 authenticated listing is structurally
    //! valid; C2 a prior brokered row is present in the new complete listing;
    //! C3 direct/manual facts share the catalog. E1 activate/upsert public facts;
    //! E2 retain missing brokered rows as unavailable; E3 leave direct facts
    //! byte-equivalent; E4 reject the replacement with no valid aggregate.
    //!
    //! Decision table:
    //! | Rule | C1 | C2 | C3 | Effect |
    //! | B1   | Y  | Y  | Y  | E1+E3 |
    //! | B2   | Y  | N  | Y  | E2+E3 |
    //! | B3   | N  | -  | -  | E4 |
    use super::*;

    fn provider(id: &str) -> Provider {
        Provider {
            id: ProviderId::new(id),
            slug: id.into(),
            display_name: id.into(),
            version: 1,
        }
    }
    fn endpoint(id: &str, provider: &str, dialect: ApiDialect) -> ProtocolEndpoint {
        ProtocolEndpoint {
            workspace_id: None,
            id: ProtocolEndpointId::new(id),
            provider_id: ProviderId::new(provider),
            dialect,
            base_url: None,
            timeout_secs: 300,
            display_name: id.into(),
            version: 1,
        }
    }

    fn catalog() -> ProviderCatalog {
        let mut c = ProviderCatalog::default();
        c.providers
            .insert("anthropic".into(), provider("anthropic"));
        c.endpoints.insert(
            "ep1".into(),
            endpoint("ep1", "anthropic", ApiDialect::AnthropicMessages),
        );
        c.offerings.push(Offering {
            model_id: "claude-opus-4-8".into(),
            provider_id: ProviderId::new("anthropic"),
            protocol_endpoint_id: ProtocolEndpointId::new("ep1"),
            dialect: ApiDialect::AnthropicMessages,
            upstream_model: None,
            source: Default::default(),
            status: Default::default(),
            last_seen_at_unix_ms: None,
        });
        c
    }

    #[test]
    fn valid_catalog_passes() {
        assert!(catalog().validate().is_ok());
    }

    #[test]
    fn protocol_surface_identity_defaults_to_provider_plus_dialect() {
        // Cause/effect decision table:
        // R1 same provider + same dialect -> the same stable endpoint id;
        // R2 same provider + different dialect -> distinct endpoint ids;
        // R3 different provider + same dialect -> distinct endpoint ids;
        // R4 same provider + dialect + explicit name -> a qualified endpoint id.
        let openai = ProviderId::new("openai");
        let another = ProviderId::new("another");
        assert_eq!(
            ProtocolEndpointId::for_surface(&openai, ApiDialect::OpenAiChat, None).as_str(),
            "openai.open_ai_chat",
            "R1"
        );
        assert_ne!(
            ProtocolEndpointId::for_surface(&openai, ApiDialect::OpenAiChat, None),
            ProtocolEndpointId::for_surface(&openai, ApiDialect::OpenAiResponses, None),
            "R2"
        );
        assert_ne!(
            ProtocolEndpointId::for_surface(&openai, ApiDialect::OpenAiChat, None),
            ProtocolEndpointId::for_surface(&another, ApiDialect::OpenAiChat, None),
            "R3"
        );
        assert_ne!(
            ProtocolEndpointId::for_surface(&openai, ApiDialect::OpenAiChat, None),
            ProtocolEndpointId::for_surface(&openai, ApiDialect::OpenAiChat, Some("enterprise")),
            "R4"
        );
    }

    #[test]
    fn context_window_reads_the_model_attributes_or_falls_back_to_none() {
        let mut c = catalog();
        c.model_attributes.insert(
            "claude-opus-4-8".into(),
            ModelAttributes {
                context_window: Some(200_000),
                max_output_tokens: Some(64_000),
                supports_image_input: None,
                provenance: Default::default(),
            },
        );
        // Published window is returned…
        assert_eq!(c.context_window("claude-opus-4-8"), Some(200_000));
        // …an unknown model, or one with no published window, is None (the consumer
        // then falls back — compaction stays message-count based).
        assert_eq!(c.context_window("no-such-model"), None);
        c.model_attributes
            .insert("bare".into(), ModelAttributes::default());
        assert_eq!(c.context_window("bare"), None);
    }

    #[test]
    fn image_input_is_a_tri_state_and_stamps_only_when_declared() {
        // Decision table: declared true/false => that value, one provenance entry,
        // and provenance validates; absent or unknown model => None, none stamped;
        // false is not collapsed into absent. Provenance naming the absent field
        // is rejected like every other attribute's.
        let mut c = catalog();
        for (model, declared) in [
            ("vision", Some(true)),
            ("text-only", Some(false)),
            ("bare", None),
        ] {
            let attributes = ModelAttributes {
                supports_image_input: declared,
                ..Default::default()
            }
            .stamped(ModelAttributeSource::Manual, 1);
            assert_eq!(
                attributes.provenance.contains_key("supports_image_input"),
                declared.is_some()
            );
            attributes.validate(model).unwrap();
            c.model_attributes.insert(model.into(), attributes);
            assert_eq!(c.supports_image_input(model), declared);
        }
        assert_eq!(c.supports_image_input("no-such-model"), None);

        let forged = ModelAttributes {
            provenance: BTreeMap::from([(
                "supports_image_input".into(),
                ModelAttributeProvenance {
                    source: ModelAttributeSource::Manual,
                    observed_at_unix_ms: 1,
                },
            )]),
            ..Default::default()
        };
        assert!(forged.validate("m").is_err());
    }

    #[test]
    fn populated_attributes_are_stamped_per_field_and_unknown_stays_unknown() {
        // Test design — Causes: C1 neither token limit is known; C2 context only;
        // C3 output only; C4 both are known and the caller supplies one trusted
        // source/time. Effects: C1 has no provenance; C2-C4 stamp exactly the
        // populated fields and replace forged/unrelated keys. Constraints:
        // absence means unknown, never zero/default, and provenance cannot name
        // an absent field. Decision rules A1=C1=>empty; A2-A4=C2/C3/C4=>the
        // corresponding one/two exact provenance entries.
        let stamped = ModelAttributes {
            context_window: Some(200_000),
            max_output_tokens: Some(32_000),
            supports_image_input: None,
            provenance: BTreeMap::from([(
                "forged".into(),
                ModelAttributeProvenance {
                    source: ModelAttributeSource::ProviderApi,
                    observed_at_unix_ms: 1,
                },
            )]),
        }
        .stamped(ModelAttributeSource::Manual, 42);
        assert_eq!(
            stamped
                .provenance
                .keys()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            vec!["context_window", "max_output_tokens"]
        );
        assert!(stamped.provenance.values().all(|item| {
            item.source == ModelAttributeSource::Manual && item.observed_at_unix_ms == 42
        }));

        let unknown = ModelAttributes::default().stamped(ModelAttributeSource::Curated, 43);
        assert!(unknown.provenance.is_empty());

        for (attributes, expected_field) in [
            (
                ModelAttributes {
                    context_window: Some(128_000),
                    ..Default::default()
                },
                "context_window",
            ),
            (
                ModelAttributes {
                    max_output_tokens: Some(8_192),
                    ..Default::default()
                },
                "max_output_tokens",
            ),
        ] {
            let stamped = attributes.stamped(ModelAttributeSource::ProviderApi, 44);
            assert_eq!(stamped.provenance.len(), 1);
            assert_eq!(
                stamped.provenance[expected_field].source,
                ModelAttributeSource::ProviderApi
            );
        }
    }

    #[test]
    fn legacy_model_attributes_without_provenance_remain_readable() {
        // Test design — Cause: a legacy stored attribute has a positive context
        // value but no provenance member. Effect: the value remains readable and
        // provenance remains unknown/empty. Constraints: compatibility never
        // fabricates manual or provider authority. Decision rule L1=legacy
        // omission=>decode value plus empty provenance.
        let attrs: ModelAttributes = serde_json::from_str(r#"{"context_window":128000}"#).unwrap();
        assert_eq!(attrs.context_window, Some(128_000));
        assert!(attrs.provenance.is_empty());
    }

    #[test]
    fn resolve_offering_intersects_model_and_flavor() {
        let c = catalog();
        assert!(
            c.resolve_offering("claude-opus-4-8", ApiDialect::AnthropicMessages)
                .is_some()
        );
        // Same model, wrong dialect → no offering (the intersection is empty).
        assert!(
            c.resolve_offering("claude-opus-4-8", ApiDialect::OpenAiChat)
                .is_none()
        );
    }

    #[test]
    fn resolve_offering_returns_first_match_and_none_for_unknown() {
        let mut c = catalog();
        // A second offering for the same model+dialect on a second endpoint. The
        // first-inserted offering (ep1) must win the intersection ("Some 首个").
        c.endpoints.insert(
            "ep2".into(),
            endpoint("ep2", "anthropic", ApiDialect::AnthropicMessages),
        );
        c.offerings.push(Offering {
            model_id: "claude-opus-4-8".into(),
            provider_id: ProviderId::new("anthropic"),
            protocol_endpoint_id: ProtocolEndpointId::new("ep2"),
            dialect: ApiDialect::AnthropicMessages,
            upstream_model: None,
            source: Default::default(),
            status: Default::default(),
            last_seen_at_unix_ms: None,
        });
        let got = c
            .resolve_offering("claude-opus-4-8", ApiDialect::AnthropicMessages)
            .expect("first matching offering");
        assert_eq!(got.protocol_endpoint_id.as_str(), "ep1");
        // An unknown model has no offering at all (empty intersection).
        assert!(
            c.resolve_offering("ghost-model", ApiDialect::AnthropicMessages)
                .is_none()
        );
    }

    #[test]
    fn dangling_offering_endpoint_fails_closed() {
        let mut c = catalog();
        c.offerings.push(Offering {
            model_id: "orphan".into(),
            provider_id: ProviderId::new("anthropic"),
            protocol_endpoint_id: ProtocolEndpointId::new("ghost"),
            dialect: ApiDialect::AnthropicMessages,
            upstream_model: None,
            source: Default::default(),
            status: Default::default(),
            last_seen_at_unix_ms: None,
        });
        assert!(matches!(
            c.validate(),
            Err(CatalogError::OfferingEndpointUnknown { model, endpoint })
                if model == "orphan" && endpoint == "ghost"
        ));
    }

    #[test]
    fn valid_catalog_parse_rejects_a_dangling_offering() {
        // The read-path integrity guard, now testable at its single construction
        // boundary: a catalog carrying an offering that references an unknown
        // endpoint cannot be sealed into a `ValidCatalog`.
        let mut c = catalog();
        c.offerings.push(Offering {
            model_id: "orphan".into(),
            provider_id: ProviderId::new("anthropic"),
            protocol_endpoint_id: ProtocolEndpointId::new("ghost"),
            dialect: ApiDialect::AnthropicMessages,
            upstream_model: None,
            source: Default::default(),
            status: Default::default(),
            last_seen_at_unix_ms: None,
        });
        assert!(matches!(
            ValidCatalog::parse(c),
            Err(CatalogError::OfferingEndpointUnknown { model, endpoint })
                if model == "orphan" && endpoint == "ghost"
        ));
    }

    #[test]
    fn valid_catalog_parse_seals_a_sound_catalog() {
        let sealed = ValidCatalog::parse(catalog()).expect("sound catalog parses");
        assert_eq!(sealed.get().offerings.len(), 1);
        assert_eq!(sealed.into_inner().providers.len(), 1);
    }

    #[test]
    fn dangling_endpoint_provider_fails_closed() {
        let mut c = catalog();
        c.endpoints.insert(
            "bad".into(),
            endpoint("bad", "ghost", ApiDialect::OpenAiChat),
        );
        assert!(matches!(
            c.validate(),
            Err(CatalogError::EndpointProviderUnknown(..))
        ));
    }

    #[test]
    fn offering_flavor_must_match_endpoint() {
        let mut c = catalog();
        c.offerings[0].dialect = ApiDialect::OpenAiChat;
        assert!(matches!(
            c.validate(),
            Err(CatalogError::OfferingDialectMismatch { .. })
        ));
    }

    #[test]
    fn api_dialect_adapter_kind_maps_each_variant() {
        // Test design — Causes: the five closed dialect variants are selected.
        // Effects: Anthropic=>anthropic, Chat/Responses=>openai, Gemini=>gemini,
        // Vertex=>vertex. Constraints: Chat and Responses share a family but
        // remain distinct dialect values; no unknown/default branch exists.
        // Decision rules P1-P5 enumerate the complete enum partition.
        assert_eq!(ApiDialect::AnthropicMessages.adapter_kind(), "anthropic");
        assert_eq!(ApiDialect::OpenAiChat.adapter_kind(), "openai");
        assert_eq!(ApiDialect::OpenAiResponses.adapter_kind(), "openai");
        assert_eq!(ApiDialect::Gemini.adapter_kind(), "gemini");
        assert_eq!(ApiDialect::VertexGemini.adapter_kind(), "vertex");
    }

    #[test]
    fn provider_descriptors_are_unique_and_internally_consistent() {
        // Test design — Causes: every static descriptor exposes a provider kind,
        // supported dialects, auth methods, fields, and default endpoints.
        // Effects: provider/field keys are unique and every HTTPS default refers
        // to a declared dialect. Constraints: descriptors are secret-free static
        // capabilities and hold no catalog/vault mutation port. Decision rule D1:
        // exhaustively validate every descriptor and nested field/endpoint.
        let descriptors = provider_driver_descriptors();
        assert!(!descriptors.is_empty());
        let mut kinds = std::collections::BTreeSet::new();
        for descriptor in &descriptors {
            assert!(kinds.insert(descriptor.provider_kind.as_str()));
            assert!(!descriptor.supported_dialects.is_empty());
            assert!(!descriptor.auth_methods.is_empty());
            let mut fields = std::collections::BTreeSet::new();
            for field in &descriptor.configuration_fields {
                assert!(fields.insert(field.key.as_str()));
            }
            for endpoint in &descriptor.default_endpoints {
                assert!(descriptor.supported_dialects.contains(&endpoint.dialect));
                assert!(endpoint.base_url.starts_with("https://"));
            }
        }
    }

    #[test]
    fn openai_descriptor_prefers_responses_without_hiding_chat() {
        // Test design — Cause: the OpenAI descriptor declares multiple protocols
        // and a default endpoint. Effects: Responses is first, Chat remains
        // declared, discovery stays enabled, and the base URL has no parallel
        // endpoint-id suffix. Constraints: stable preference cannot alias the
        // two dialects. Decision rule D2=OpenAI descriptor=>all four facts.
        let openai = provider_driver_descriptors()
            .into_iter()
            .find(|descriptor| descriptor.provider_kind == "openai")
            .unwrap();
        assert_eq!(openai.supported_dialects[0], ApiDialect::OpenAiResponses);
        assert!(openai.supported_dialects.contains(&ApiDialect::OpenAiChat));
        assert_eq!(
            openai.default_endpoints[0].base_url,
            "https://api.openai.com/v1"
        );
        assert!(openai.supports_model_discovery);
    }

    #[test]
    fn deepseek_descriptor_exposes_only_models_verified_for_each_interface() {
        // Cause graph / decision table: DeepSeek selected -> DeepSeek card,
        // shared /models discovery, and two distinct compatible inference
        // surfaces. Responses is narrower than Chat/Messages and therefore
        // carries an explicit model allowlist rather than over-advertising Pro.
        let deepseek = provider_driver_descriptors()
            .into_iter()
            .find(|descriptor| descriptor.provider_kind == "deepseek")
            .unwrap();
        assert_eq!(deepseek.display_name, "DeepSeek");
        assert_eq!(
            deepseek.supported_dialects,
            vec![
                ApiDialect::OpenAiChat,
                ApiDialect::AnthropicMessages,
                ApiDialect::OpenAiResponses
            ]
        );
        assert_eq!(
            deepseek.default_endpoints[0].base_url,
            "https://api.deepseek.com"
        );
        assert_eq!(
            deepseek.default_endpoints[1].base_url,
            "https://api.deepseek.com/anthropic"
        );
        assert_eq!(
            deepseek.default_endpoints[1]
                .model_discovery_base_url
                .as_deref(),
            Some("https://api.deepseek.com")
        );
        assert_eq!(
            deepseek.default_endpoints[2].base_url,
            "https://api.deepseek.com/v1"
        );
        assert_eq!(
            deepseek.default_endpoints[2].supported_model_ids,
            ["deepseek-flash"]
        );
        assert!(deepseek.supports_model_discovery);
    }

    fn brokered(models: &[(&str, &str, ApiDialect, u64)]) -> BrokeredCatalogProjection {
        BrokeredCatalogProjection {
            broker_id: "awaken-cloud".into(),
            control_base_url: "https://cloud.invalid".into(),
            models: models
                .iter()
                .map(
                    |(provider, model, dialect, revision)| BrokeredModelProjection {
                        provider_id: (*provider).into(),
                        model_id: (*model).into(),
                        dialect: *dialect,
                        context_window: None,
                        max_output_tokens: None,
                        publication_revision: *revision,
                    },
                )
                .collect(),
            observed_at_unix_ms: 100,
        }
    }

    #[test]
    fn b1_b2_brokered_replacement_is_non_destructive_and_marks_missing_unavailable() {
        let mut catalog = catalog();
        let direct_before = catalog.offerings[0].clone();
        let first = catalog
            .reconcile_brokered_projection(brokered(&[
                ("openai", "gpt-5", ApiDialect::OpenAiResponses, 7),
                ("openai", "gpt-5-mini", ApiDialect::OpenAiResponses, 7),
            ]))
            .unwrap();
        assert_eq!(first.discovered, 2);
        assert_eq!(first.activated, 2);

        let second = catalog
            .reconcile_brokered_projection(brokered(&[(
                "openai",
                "gpt-5",
                ApiDialect::OpenAiResponses,
                8,
            )]))
            .unwrap();
        assert_eq!(second.marked_unavailable, 1);
        assert_eq!(catalog.offerings[0], direct_before);
        let managed = catalog
            .offerings
            .iter()
            .filter(|offering| offering.source == OfferingSource::Brokered)
            .map(|offering| (offering.model_id.as_str(), offering.status))
            .collect::<BTreeMap<_, _>>();
        assert_eq!(managed["gpt-5"], OfferingStatus::Active);
        assert_eq!(managed["gpt-5-mini"], OfferingStatus::Unavailable);
    }

    #[test]
    fn b3_invalid_brokered_projection_is_rejected() {
        let mut catalog = ProviderCatalog::default();
        let error = catalog
            .reconcile_brokered_projection(brokered(&[(
                "openai",
                "",
                ApiDialect::OpenAiResponses,
                7,
            )]))
            .unwrap_err();
        assert!(matches!(error, CatalogError::InvalidBrokeredProjection(_)));
        assert!(catalog.offerings.is_empty());
    }

    #[test]
    fn b4_brokered_attributes_are_explainable_stale_safe_and_never_override_manual() {
        // Test design — Causes: C1 Cloud publishes known limits with no local
        // fact; C2 a later complete projection omits/removes them; C3 a manual
        // fact exists at refresh. Effects: C1 stores brokered provenance/time;
        // C2 clears only stale brokered facts; C3 preserves manual authority.
        // Constraints: Cloud omission cannot clear manual values and unknown is
        // never guessed. Decision rules B1=C1=>brokered, B2=C1+C2=>clear,
        // B3=C1+C3=>preserve manual.
        let mut catalog = catalog();
        let projection = |models| BrokeredCatalogProjection {
            broker_id: "awaken-cloud".into(),
            control_base_url: "https://cloud.invalid".into(),
            models,
            observed_at_unix_ms: 200,
        };
        catalog
            .reconcile_brokered_projection(projection(vec![
                BrokeredModelProjection {
                    provider_id: "openai".into(),
                    model_id: "cloud-only".into(),
                    dialect: ApiDialect::OpenAiResponses,
                    context_window: Some(400_000),
                    max_output_tokens: Some(128_000),
                    publication_revision: 7,
                },
                BrokeredModelProjection {
                    provider_id: "openai".into(),
                    model_id: "ephemeral".into(),
                    dialect: ApiDialect::OpenAiResponses,
                    context_window: Some(128_000),
                    max_output_tokens: None,
                    publication_revision: 7,
                },
            ]))
            .unwrap();
        let attributes = &catalog.model_attributes["cloud-only"];
        assert_eq!(attributes.context_window, Some(400_000));
        assert_eq!(
            attributes.provenance["context_window"].source,
            ModelAttributeSource::Brokered
        );

        catalog.model_attributes.insert(
            "cloud-only".into(),
            ModelAttributes {
                context_window: Some(300_000),
                max_output_tokens: Some(64_000),
                supports_image_input: None,
                provenance: BTreeMap::new(),
            }
            .stamped(ModelAttributeSource::Manual, 201),
        );
        catalog
            .reconcile_brokered_projection(projection(Vec::new()))
            .unwrap();
        assert!(!catalog.model_attributes.contains_key("ephemeral"));
        assert_eq!(
            catalog.model_attributes["cloud-only"].context_window,
            Some(300_000)
        );
        assert_eq!(
            catalog.model_attributes["cloud-only"].provenance["context_window"].source,
            ModelAttributeSource::Manual
        );
    }

    #[test]
    fn api_dialect_serde_is_snake_case_on_the_wire() {
        // Test design — Causes: C1-C5 each declared dialect token; C6 an unknown
        // token. Effects: C1-C5 serialize/parse without aliasing; C6 is rejected.
        // Constraints: unknown never defaults to Chat, and Responses/Chat retain
        // distinct snake-case tokens. Decision rules W1-W5=exact round trips;
        // W6=unknown=>fail closed.
        for (dialect, wire) in [
            (ApiDialect::AnthropicMessages, "\"anthropic_messages\""),
            (ApiDialect::OpenAiChat, "\"open_ai_chat\""),
            (ApiDialect::OpenAiResponses, "\"open_ai_responses\""),
            (ApiDialect::Gemini, "\"gemini\""),
            (ApiDialect::VertexGemini, "\"vertex_gemini\""),
        ] {
            assert_eq!(serde_json::to_string(&dialect).unwrap(), wire);
            assert_eq!(dialect.as_str(), wire.trim_matches('"'));
            assert_eq!(serde_json::from_str::<ApiDialect>(wire).unwrap(), dialect);
        }
        // An unknown dialect token is rejected (fail-closed), not silently defaulted.
        assert!(serde_json::from_str::<ApiDialect>("\"cohere\"").is_err());
    }

    #[test]
    fn id_newtype_accessors_display_and_transparent_serde() {
        let id = ProviderId::new("anthropic");
        assert_eq!(id.as_str(), "anthropic");
        assert_eq!(id.to_string(), "anthropic");
        // `serde(transparent)` ⇒ the id is a bare string on the wire, not `{"0": …}`.
        assert_eq!(serde_json::to_string(&id).unwrap(), "\"anthropic\"");
        assert_eq!(
            serde_json::from_str::<ProtocolEndpointId>("\"ep1\"").unwrap(),
            ProtocolEndpointId::new("ep1")
        );
    }

    #[test]
    fn catalog_error_display_messages_are_stable() {
        assert_eq!(
            CatalogError::EndpointProviderUnknown("ep1".into(), "ghost".into()).to_string(),
            "endpoint `ep1` references unknown provider `ghost`"
        );
        assert_eq!(
            CatalogError::OfferingEndpointUnknown {
                model: "m".into(),
                endpoint: "ghost".into(),
            }
            .to_string(),
            "offering `m` references unknown endpoint `ghost`"
        );
        assert_eq!(
            CatalogError::OfferingDialectMismatch {
                model: "m".into(),
                offering: ApiDialect::OpenAiChat,
                endpoint: ApiDialect::AnthropicMessages,
            }
            .to_string(),
            "offering `m` dialect OpenAiChat disagrees with endpoint dialect AnthropicMessages"
        );
        assert_eq!(
            CatalogError::Storage("disk full".into()).to_string(),
            "catalog storage: disk full"
        );
    }

    #[test]
    fn optional_fields_are_omitted_when_absent_and_round_trip() {
        // ProtocolEndpoint: absent `base_url` is skipped on the wire; ModelAttributes
        // defaults skip both; Offering skips absent `upstream_model`.
        let ep = endpoint("ep1", "anthropic", ApiDialect::AnthropicMessages);
        let json = serde_json::to_string(&ep).unwrap();
        assert!(
            !json.contains("base_url"),
            "absent base_url must be omitted"
        );
        assert_eq!(serde_json::from_str::<ProtocolEndpoint>(&json).unwrap(), ep);

        let attrs = ModelAttributes::default();
        assert_eq!(serde_json::to_string(&attrs).unwrap(), "{}");

        let off = Offering {
            model_id: "m".into(),
            provider_id: ProviderId::new("anthropic"),
            protocol_endpoint_id: ProtocolEndpointId::new("ep1"),
            dialect: ApiDialect::AnthropicMessages,
            upstream_model: None,
            source: Default::default(),
            status: Default::default(),
            last_seen_at_unix_ms: None,
        };
        assert!(
            !serde_json::to_string(&off)
                .unwrap()
                .contains("upstream_model")
        );
    }

    #[test]
    fn catalog_omits_empty_model_attributes_but_carries_populated_ones() {
        let mut c = catalog();
        // Empty map ⇒ the whole field is skipped (older consumers see no key).
        assert!(
            !serde_json::to_string(&c)
                .unwrap()
                .contains("model_attributes")
        );
        c.model_attributes.insert(
            "claude-opus-4-8".into(),
            ModelAttributes {
                context_window: Some(200_000),
                max_output_tokens: None,
                supports_image_input: None,
                provenance: Default::default(),
            },
        );
        let json = serde_json::to_string(&c).unwrap();
        assert!(json.contains("model_attributes"));
        // A populated attribute round-trips; the absent max_output_tokens stays absent.
        let back: ProviderCatalog = serde_json::from_str(&json).unwrap();
        assert_eq!(back.context_window("claude-opus-4-8"), Some(200_000));
        assert_eq!(
            back.model_attributes["claude-opus-4-8"].max_output_tokens,
            None
        );
        assert_eq!(back, c);
    }

    #[test]
    fn gemini_offering_and_endpoint_validate_and_resolve() {
        // Exercises the third dialect end-to-end through validate + resolve.
        let mut c = ProviderCatalog::default();
        c.providers.insert("google".into(), provider("google"));
        c.endpoints
            .insert("g1".into(), endpoint("g1", "google", ApiDialect::Gemini));
        c.offerings.push(Offering {
            model_id: "gemini-2.5-pro".into(),
            provider_id: ProviderId::new("google"),
            protocol_endpoint_id: ProtocolEndpointId::new("g1"),
            dialect: ApiDialect::Gemini,
            upstream_model: Some("models/gemini-2.5-pro".into()),
            source: Default::default(),
            status: Default::default(),
            last_seen_at_unix_ms: None,
        });
        assert!(c.validate().is_ok());
        let got = c
            .resolve_offering("gemini-2.5-pro", ApiDialect::Gemini)
            .expect("gemini offering resolves");
        assert_eq!(got.upstream_model.as_deref(), Some("models/gemini-2.5-pro"));
    }

    #[test]
    fn every_built_in_provider_descriptor_supplies_verified_key_provisioning_guidance() {
        let descriptors = provider_driver_descriptors();
        assert!(!descriptors.is_empty());
        for descriptor in &descriptors {
            let doc_url = descriptor.documentation_url.as_deref().unwrap_or_else(|| {
                panic!(
                    "provider `{}` must declare documentation_url",
                    descriptor.provider_kind
                )
            });
            assert!(
                doc_url.starts_with("https://") && !doc_url.contains('@'),
                "provider `{}` documentation_url must be a safe HTTPS URL: {doc_url}",
                descriptor.provider_kind
            );
            assert!(
                !descriptor.auth_setup_guides.is_empty(),
                "provider `{}` must declare auth_setup_guides",
                descriptor.provider_kind
            );
            for guide in &descriptor.auth_setup_guides {
                assert!(!guide.title.trim().is_empty());
                assert!(!guide.summary.trim().is_empty());
                let first_step = guide.steps.first().unwrap_or_else(|| {
                    panic!(
                        "provider `{}` guide `{}` must have at least one step",
                        descriptor.provider_kind, guide.title
                    )
                });
                assert!(
                    first_step.instruction.contains("https://")
                        && !first_step.instruction.contains("http://")
                        && !first_step.instruction.contains('@'),
                    "provider `{}` first setup step must include a safe official HTTPS portal URL: {}",
                    descriptor.provider_kind,
                    first_step.instruction
                );
            }
        }
    }
}
