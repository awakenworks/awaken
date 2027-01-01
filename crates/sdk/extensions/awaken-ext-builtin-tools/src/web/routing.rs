// @formal surface requirement=runtime.builtin_tools.tool_registration
// @formal reason: Pure capability matrix and cross-model `auto` routing negotiator; never performs
// @formal reason: I/O or drops safety constraints. Unenforceable policies always fail back to host.
//! Cross-model `auto` routing and provider-native web capability matrix.

use awaken_runtime_contract::resolved::{
    ModelProvisioning, OpenAiWebSearchParameters, OpenRouterSearchContextSize,
    OpenRouterWebFetchParameters, OpenRouterWebSearchParameters, ProviderServerTool,
    ProviderWebSearchUserLocation, ResolvedModelCandidate,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{
    ANTHROPIC_PROVIDER_ID, DEEPSEEK_ANTHROPIC_PROVIDER_ID, DEEPSEEK_RESPONSES_PROVIDER_ID,
    EffectiveWebFetchConfiguration, EffectiveWebSearchConfiguration, GEMINI_PROVIDER_ID,
    OPENAI_PROVIDER_ID, OPENROUTER_PROVIDER_ID, VERTEX_PROVIDER_ID, WebContentSafetyMode,
    WebDomainFilter, domains_permit_any_url, url_matches_filters,
};

/// Canonical route identifier selecting cross-model adaptive routing (`auto`).
pub const AUTO_PROVIDER_ID: &str = "auto";

/// Active model route identity supplied by the executing runtime when
/// materializing `auto`-configured web plugins for one Run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActiveModelRoute {
    pub provider_kind: String,
    pub api_dialect: String,
    /// True when the tool's effective permission policy requires per-call
    /// confirmation (`always_ask`), which black-box provider-native execution
    /// cannot pause for.
    pub requires_approval: bool,
}

impl ActiveModelRoute {
    #[must_use]
    pub fn new(provider_kind: impl Into<String>, api_dialect: impl Into<String>) -> Self {
        Self {
            provider_kind: provider_kind.into(),
            api_dialect: api_dialect.into(),
            requires_approval: false,
        }
    }

    #[must_use]
    pub const fn with_requires_approval(mut self, requires_approval: bool) -> Self {
        self.requires_approval = requires_approval;
        self
    }

    /// Derive the active route from a frozen [`ResolvedModelCandidate`].
    /// Returns `None` for non-Provider candidates (`HostExecutor`,
    /// `BackendOwned`, `Remote`), causing `auto` to select governed host
    /// execution deterministically.
    #[must_use]
    pub fn from_candidate(
        candidate: &ResolvedModelCandidate,
        requires_approval: bool,
    ) -> Option<Self> {
        let ModelProvisioning::Provider { endpoint, .. } = candidate.provisioning() else {
            return None;
        };
        let provider_kind = candidate.binding().identity().0.to_owned();
        let api_dialect = if !endpoint.api_dialect.is_empty() {
            endpoint.api_dialect.clone()
        } else {
            endpoint.adapter_kind.clone()
        };
        Some(Self {
            provider_kind,
            api_dialect,
            requires_approval,
        })
    }
}

/// Level of domain-filter enforcement actually lowered on the wire by a
/// provider-native adapter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NativeDomainEnforcement {
    None,
    AllowOnly,
    AllowAndBlock,
}

/// Authoritative capability descriptor for one `(provider_kind, api_dialect)` pair.
/// Only claims capabilities that Awaken's actual wire adapters lower and enforce.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NativeWebCapabilities {
    pub provider_server_id: &'static str,
    pub web_search: bool,
    pub web_fetch: bool,
    pub search_domains: NativeDomainEnforcement,
    pub fetch_domains: NativeDomainEnforcement,
    pub user_location: bool,
    pub max_content_tokens: bool,
    pub url_sources: bool,
    pub content_safety_screener: bool,
    pub approval_gate_per_call: bool,
}

/// Look up the verified native web capabilities for one exact model route.
#[must_use]
pub fn native_web_capabilities(
    provider_kind: &str,
    api_dialect: &str,
) -> Option<NativeWebCapabilities> {
    let kind = provider_kind.trim().to_ascii_lowercase();
    let dialect = api_dialect.trim().to_ascii_lowercase();
    match (kind.as_str(), dialect.as_str()) {
        ("openai", "open_ai_responses" | "openai_responses") => Some(NativeWebCapabilities {
            provider_server_id: OPENAI_PROVIDER_ID,
            web_search: true,
            web_fetch: false,
            search_domains: NativeDomainEnforcement::AllowOnly,
            fetch_domains: NativeDomainEnforcement::None,
            user_location: true,
            max_content_tokens: false,
            url_sources: false,
            content_safety_screener: false,
            approval_gate_per_call: false,
        }),
        ("openrouter", "open_ai_responses" | "openai_responses" | "") => {
            Some(NativeWebCapabilities {
                provider_server_id: OPENROUTER_PROVIDER_ID,
                web_search: true,
                web_fetch: true,
                search_domains: NativeDomainEnforcement::None,
                fetch_domains: NativeDomainEnforcement::None,
                user_location: false,
                max_content_tokens: false,
                url_sources: false,
                content_safety_screener: false,
                approval_gate_per_call: false,
            })
        }
        ("deepseek", "open_ai_responses" | "openai_responses") => Some(NativeWebCapabilities {
            provider_server_id: DEEPSEEK_RESPONSES_PROVIDER_ID,
            web_search: true,
            web_fetch: false,
            search_domains: NativeDomainEnforcement::None,
            fetch_domains: NativeDomainEnforcement::None,
            user_location: false,
            max_content_tokens: false,
            url_sources: false,
            content_safety_screener: false,
            approval_gate_per_call: false,
        }),
        ("anthropic", "anthropic_messages" | "anthropic" | "") => Some(NativeWebCapabilities {
            provider_server_id: ANTHROPIC_PROVIDER_ID,
            web_search: true,
            web_fetch: false,
            search_domains: NativeDomainEnforcement::None,
            fetch_domains: NativeDomainEnforcement::None,
            user_location: false,
            max_content_tokens: false,
            url_sources: false,
            content_safety_screener: false,
            approval_gate_per_call: false,
        }),
        ("deepseek", "anthropic_messages" | "anthropic") => Some(NativeWebCapabilities {
            provider_server_id: DEEPSEEK_ANTHROPIC_PROVIDER_ID,
            web_search: true,
            web_fetch: false,
            search_domains: NativeDomainEnforcement::None,
            fetch_domains: NativeDomainEnforcement::None,
            user_location: false,
            max_content_tokens: false,
            url_sources: false,
            content_safety_screener: false,
            approval_gate_per_call: false,
        }),
        ("gemini", "gemini_generate_content" | "gemini" | "") => Some(NativeWebCapabilities {
            provider_server_id: GEMINI_PROVIDER_ID,
            web_search: true,
            web_fetch: false,
            search_domains: NativeDomainEnforcement::None,
            fetch_domains: NativeDomainEnforcement::None,
            user_location: false,
            max_content_tokens: false,
            url_sources: false,
            content_safety_screener: false,
            approval_gate_per_call: false,
        }),
        ("vertex", "vertex_generate_content" | "vertex" | "") => Some(NativeWebCapabilities {
            provider_server_id: VERTEX_PROVIDER_ID,
            web_search: true,
            web_fetch: false,
            search_domains: NativeDomainEnforcement::None,
            fetch_domains: NativeDomainEnforcement::None,
            user_location: false,
            max_content_tokens: false,
            url_sources: false,
            content_safety_screener: false,
            approval_gate_per_call: false,
        }),
        _ => None,
    }
}

/// Typed OpenAI-specific customization knobs accepted in `auto` `provider_overrides.openai`
/// or explicit `provider_id: "openai"` options.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OpenAiWebSearchOverrides {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub search_context_size: Option<OpenRouterSearchContextSize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external_web_access: Option<bool>,
}

/// Per-vendor typed overrides applied only when `auto` selects that exact vendor.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AutoSearchProviderOverrides {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub openai: Option<OpenAiWebSearchOverrides>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub openrouter: Option<OpenRouterWebSearchParameters>,
}

/// Per-vendor typed overrides for `auto` `web_fetch`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AutoFetchProviderOverrides {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub openrouter: Option<OpenRouterWebFetchParameters>,
}

fn default_prefer_native() -> bool {
    true
}

/// Options accepted by `provider_id: "auto"` on `web_search`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AutoWebSearchOptions {
    #[serde(default = "default_prefer_native")]
    pub prefer_provider_native: bool,
    #[serde(default)]
    pub provider_overrides: AutoSearchProviderOverrides,
}

impl Default for AutoWebSearchOptions {
    fn default() -> Self {
        Self {
            prefer_provider_native: true,
            provider_overrides: AutoSearchProviderOverrides::default(),
        }
    }
}

/// Options accepted by `provider_id: "auto"` on `web_fetch`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AutoWebFetchOptions {
    #[serde(default = "default_prefer_native")]
    pub prefer_provider_native: bool,
    #[serde(default)]
    pub provider_overrides: AutoFetchProviderOverrides,
}

impl Default for AutoWebFetchOptions {
    fn default() -> Self {
        Self {
            prefer_provider_native: true,
            provider_overrides: AutoFetchProviderOverrides::default(),
        }
    }
}

/// Why `auto` cross-model routing selected governed host/broker execution instead
/// of provider-native execution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WebFallbackReason {
    PreferNativeDisabled,
    NoActiveModelRoute,
    ModelLacksNativeCapability {
        provider_kind: String,
        api_dialect: String,
    },
    ApprovalGateRequired,
    DomainPolicyNotEnforceableNatively,
    UserLocationNotSupportedNatively,
    UrlSourcesGuardRequired,
    ContentSafetyGuardRequired,
    MaxContentTokensNotSupportedNatively,
}

/// Deterministic outcome of `auto` cross-model routing negotiation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WebRoutingDecision {
    ProviderNative {
        provider_server_id: &'static str,
        projection: ProviderServerTool,
    },
    HostFallback {
        reason: WebFallbackReason,
    },
}

/// Compute the exact host-only allowlist intersection when every filter is an
/// allowlist without path prefixes; returns `None` if any blocklist, path rule,
/// or empty intersection prevents exact host-only native enforcement.
pub(super) fn exact_host_only_allowlist(filters: &[WebDomainFilter]) -> Option<Vec<String>> {
    if filters.is_empty() {
        return Some(Vec::new());
    }
    if !domains_permit_any_url(filters) {
        return None;
    }
    let mut candidates = Vec::new();
    for filter in filters {
        match filter {
            WebDomainFilter::Allow(domains) => {
                for domain in domains {
                    if domain.contains('/') {
                        return None;
                    }
                    candidates.push(domain.to_ascii_lowercase());
                }
            }
            WebDomainFilter::Block(_) => return None,
        }
    }
    candidates.sort();
    candidates.dedup();
    let effective: Vec<String> = candidates
        .into_iter()
        .filter(|host| {
            url::Url::parse(&format!("https://{host}/"))
                .is_ok_and(|url| url_matches_filters(&url, filters))
        })
        .collect();
    if effective.is_empty() {
        None
    } else {
        Some(effective)
    }
}

pub(super) fn compile_openai_search_projection(
    overrides: Option<&OpenAiWebSearchOverrides>,
    policy: Option<&EffectiveWebSearchConfiguration>,
) -> Result<ProviderServerTool, String> {
    let allowed_domains = match policy.filter(|p| !p.domains.is_empty()) {
        Some(policy) => exact_host_only_allowlist(&policy.domains).ok_or_else(|| {
            "OpenAI native web_search only enforces non-empty host-only allowed_domains without blocked_domains or path filters"
                .to_owned()
        })?,
        None => Vec::new(),
    };
    let user_location = policy
        .and_then(|p| p.user_location.as_ref())
        .map(|loc| ProviderWebSearchUserLocation {
            country: loc.country.clone(),
            city: loc.city.clone(),
            region: loc.region.clone(),
            timezone: loc.timezone.clone(),
        })
        .filter(|loc| !loc.is_empty());

    let params = OpenAiWebSearchParameters {
        allowed_domains,
        search_context_size: overrides.and_then(|o| o.search_context_size),
        external_web_access: overrides.and_then(|o| o.external_web_access),
        user_location,
    };
    Ok(ProviderServerTool::openai_web_search_with(params))
}

/// Deterministically decide whether `auto` `web_search` uses the active model's
/// native server tool or falls back to governed host/broker targets.
#[must_use]
pub fn decide_auto_search(
    options: &AutoWebSearchOptions,
    active_model: Option<&ActiveModelRoute>,
    policy: Option<&EffectiveWebSearchConfiguration>,
) -> WebRoutingDecision {
    if !options.prefer_provider_native {
        return WebRoutingDecision::HostFallback {
            reason: WebFallbackReason::PreferNativeDisabled,
        };
    }
    let Some(route) = active_model else {
        return WebRoutingDecision::HostFallback {
            reason: WebFallbackReason::NoActiveModelRoute,
        };
    };
    if route.requires_approval {
        return WebRoutingDecision::HostFallback {
            reason: WebFallbackReason::ApprovalGateRequired,
        };
    }
    let Some(caps) = native_web_capabilities(&route.provider_kind, &route.api_dialect) else {
        return WebRoutingDecision::HostFallback {
            reason: WebFallbackReason::ModelLacksNativeCapability {
                provider_kind: route.provider_kind.clone(),
                api_dialect: route.api_dialect.clone(),
            },
        };
    };
    if !caps.web_search {
        return WebRoutingDecision::HostFallback {
            reason: WebFallbackReason::ModelLacksNativeCapability {
                provider_kind: route.provider_kind.clone(),
                api_dialect: route.api_dialect.clone(),
            },
        };
    }

    let has_domains = policy.is_some_and(|p| !p.domains.is_empty());
    if has_domains {
        match caps.search_domains {
            NativeDomainEnforcement::None => {
                return WebRoutingDecision::HostFallback {
                    reason: WebFallbackReason::DomainPolicyNotEnforceableNatively,
                };
            }
            NativeDomainEnforcement::AllowOnly => {
                if exact_host_only_allowlist(&policy.unwrap().domains).is_none() {
                    return WebRoutingDecision::HostFallback {
                        reason: WebFallbackReason::DomainPolicyNotEnforceableNatively,
                    };
                }
            }
            NativeDomainEnforcement::AllowAndBlock => {}
        }
    }

    let has_location = policy.is_some_and(|p| p.user_location.is_some());
    if has_location && !caps.user_location {
        return WebRoutingDecision::HostFallback {
            reason: WebFallbackReason::UserLocationNotSupportedNatively,
        };
    }

    let projection = match caps.provider_server_id {
        OPENAI_PROVIDER_ID => {
            match compile_openai_search_projection(
                options.provider_overrides.openai.as_ref(),
                policy,
            ) {
                Ok(projection) => projection,
                Err(_) => {
                    return WebRoutingDecision::HostFallback {
                        reason: WebFallbackReason::DomainPolicyNotEnforceableNatively,
                    };
                }
            }
        }
        OPENROUTER_PROVIDER_ID => ProviderServerTool::openrouter_web_search(
            options
                .provider_overrides
                .openrouter
                .clone()
                .unwrap_or_default(),
        ),
        DEEPSEEK_RESPONSES_PROVIDER_ID => ProviderServerTool::deepseek_responses_web_search(),
        ANTHROPIC_PROVIDER_ID => ProviderServerTool::anthropic_web_search(),
        DEEPSEEK_ANTHROPIC_PROVIDER_ID => ProviderServerTool::deepseek_anthropic_web_search(),
        GEMINI_PROVIDER_ID => ProviderServerTool::gemini_web_search(),
        VERTEX_PROVIDER_ID => ProviderServerTool::vertex_web_search(),
        _ => {
            return WebRoutingDecision::HostFallback {
                reason: WebFallbackReason::ModelLacksNativeCapability {
                    provider_kind: route.provider_kind.clone(),
                    api_dialect: route.api_dialect.clone(),
                },
            };
        }
    };

    WebRoutingDecision::ProviderNative {
        provider_server_id: caps.provider_server_id,
        projection,
    }
}

/// Deterministically decide whether `auto` `web_fetch` uses the active model's
/// native server tool or falls back to governed host/broker targets.
#[must_use]
pub fn decide_auto_fetch(
    options: &AutoWebFetchOptions,
    active_model: Option<&ActiveModelRoute>,
    policy: Option<&EffectiveWebFetchConfiguration>,
    safety_mode: WebContentSafetyMode,
    has_custom_screener: bool,
) -> WebRoutingDecision {
    if !options.prefer_provider_native {
        return WebRoutingDecision::HostFallback {
            reason: WebFallbackReason::PreferNativeDisabled,
        };
    }
    let Some(route) = active_model else {
        return WebRoutingDecision::HostFallback {
            reason: WebFallbackReason::NoActiveModelRoute,
        };
    };
    if route.requires_approval {
        return WebRoutingDecision::HostFallback {
            reason: WebFallbackReason::ApprovalGateRequired,
        };
    }
    if has_custom_screener
        || matches!(
            safety_mode,
            WebContentSafetyMode::Redact | WebContentSafetyMode::Block
        )
    {
        return WebRoutingDecision::HostFallback {
            reason: WebFallbackReason::ContentSafetyGuardRequired,
        };
    }
    if policy.is_some_and(|p| !p.url_sources.is_empty()) {
        return WebRoutingDecision::HostFallback {
            reason: WebFallbackReason::UrlSourcesGuardRequired,
        };
    }
    let Some(caps) = native_web_capabilities(&route.provider_kind, &route.api_dialect) else {
        return WebRoutingDecision::HostFallback {
            reason: WebFallbackReason::ModelLacksNativeCapability {
                provider_kind: route.provider_kind.clone(),
                api_dialect: route.api_dialect.clone(),
            },
        };
    };
    if !caps.web_fetch {
        return WebRoutingDecision::HostFallback {
            reason: WebFallbackReason::ModelLacksNativeCapability {
                provider_kind: route.provider_kind.clone(),
                api_dialect: route.api_dialect.clone(),
            },
        };
    }
    if policy.is_some_and(|p| !p.domains.is_empty())
        && caps.fetch_domains == NativeDomainEnforcement::None
    {
        return WebRoutingDecision::HostFallback {
            reason: WebFallbackReason::DomainPolicyNotEnforceableNatively,
        };
    }
    if policy.is_some_and(|p| p.max_content_tokens.is_some()) && !caps.max_content_tokens {
        return WebRoutingDecision::HostFallback {
            reason: WebFallbackReason::MaxContentTokensNotSupportedNatively,
        };
    }

    match caps.provider_server_id {
        OPENROUTER_PROVIDER_ID => WebRoutingDecision::ProviderNative {
            provider_server_id: caps.provider_server_id,
            projection: ProviderServerTool::openrouter_web_fetch(
                options
                    .provider_overrides
                    .openrouter
                    .clone()
                    .unwrap_or_default(),
            ),
        },
        _ => WebRoutingDecision::HostFallback {
            reason: WebFallbackReason::ModelLacksNativeCapability {
                provider_kind: route.provider_kind.clone(),
                api_dialect: route.api_dialect.clone(),
            },
        },
    }
}

pub(super) fn auto_search_options_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "prefer_provider_native": { "type": "boolean", "default": true },
            "provider_overrides": {
                "type": "object",
                "properties": {
                    "openai": openai_search_options_schema(),
                    "openrouter": {
                        "type": "object",
                        "properties": {
                            "engine": { "type": "string", "enum": ["auto", "native", "exa", "firecrawl", "parallel", "perplexity"] },
                            "max_results": { "type": "integer", "minimum": 1 },
                            "max_total_results": { "type": "integer", "minimum": 1 },
                            "search_context_size": { "type": "string", "enum": ["low", "medium", "high"] }
                        },
                        "additionalProperties": false
                    }
                },
                "additionalProperties": false
            }
        },
        "additionalProperties": false
    })
}

pub(super) fn auto_fetch_options_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "prefer_provider_native": { "type": "boolean", "default": true },
            "provider_overrides": {
                "type": "object",
                "properties": {
                    "openrouter": {
                        "type": "object",
                        "properties": {
                            "engine": { "type": "string", "enum": ["auto", "native", "exa", "openrouter", "firecrawl", "parallel"] },
                            "max_uses": { "type": "integer", "minimum": 1 },
                            "max_content_tokens": { "type": "integer", "minimum": 1 }
                        },
                        "additionalProperties": false
                    }
                },
                "additionalProperties": false
            }
        },
        "additionalProperties": false
    })
}

pub(super) fn openai_search_options_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "search_context_size": { "type": "string", "enum": ["low", "medium", "high"] },
            "external_web_access": { "type": "boolean" }
        },
        "additionalProperties": false
    })
}

pub(super) fn auto_route_variant_schema(
    label: &str,
    options_schema: Value,
    host_variants: &[Value],
    require_fallbacks: bool,
) -> Value {
    let mut required = vec!["provider_id"];
    if require_fallbacks {
        required.push("fallbacks");
    }
    json!({
        "type": "object",
        "title": label,
        "x-awaken-realization": "auto_adaptive",
        "properties": {
            "provider_id": { "type": "string", "const": AUTO_PROVIDER_ID, "title": label },
            "options": options_schema,
            "fallbacks": {
                "type": "array",
                "title": "Governed host / broker fallbacks",
                "minItems": if require_fallbacks { 1 } else { 0 },
                "items": { "oneOf": host_variants },
            }
        },
        "required": required,
        "additionalProperties": false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::web::{
        WebFetchExecutionConfiguration, WebSearchExecutionConfiguration, WebSearchUserLocation,
    };
    use awaken_web_policy_contract::{WebFetchUrlSources, WebUrlSourceFilter};

    #[test]
    fn auto_search_decision_table_enforces_capability_and_safety_boundaries() {
        // Decision table:
        // R1 OpenAI Responses + host-only allowed_domains + user_location + overrides => ProviderNative(OpenAiWebSearchConfigured)
        // R2 OpenAI Responses + blocked_domains => HostFallback(DomainPolicyNotEnforceableNatively)
        // R3 OpenAI Responses + path-scoped allowed_domains => HostFallback(DomainPolicyNotEnforceableNatively)
        // R4 OpenAI Responses + AlwaysAsk => HostFallback(ApprovalGateRequired)
        // R5 OpenAI Chat Completions => HostFallback(ModelLacksNativeCapability)
        // R6 Anthropic Messages + no policy => ProviderNative(AnthropicWebSearch)
        // R7 Anthropic Messages + allowed_domains => HostFallback(DomainPolicyNotEnforceableNatively)
        // R8 Self-hosted vLLM => HostFallback(ModelLacksNativeCapability)
        // R9 prefer_provider_native=false => HostFallback(PreferNativeDisabled)
        // R10 No active model route => HostFallback(NoActiveModelRoute)
        let opts = AutoWebSearchOptions {
            prefer_provider_native: true,
            provider_overrides: AutoSearchProviderOverrides {
                openai: Some(OpenAiWebSearchOverrides {
                    search_context_size: Some(OpenRouterSearchContextSize::High),
                    external_web_access: Some(true),
                }),
                openrouter: None,
            },
        };
        let openai_resp = ActiveModelRoute::new("openai", "open_ai_responses");
        let openai_chat = ActiveModelRoute::new("openai", "open_ai_chat");
        let anthropic = ActiveModelRoute::new("anthropic", "anthropic_messages");
        let vllm = ActiveModelRoute::new("vllm", "open_ai_chat");

        // R1
        let policy_allow_loc: EffectiveWebSearchConfiguration = WebSearchExecutionConfiguration {
            domains: Some(WebDomainFilter::Allow(vec!["docs.rs".into()])),
            user_location: Some(WebSearchUserLocation {
                country: Some("US".into()),
                city: Some("Seattle".into()),
                region: None,
                timezone: None,
            }),
        }
        .into();
        let r1 = decide_auto_search(&opts, Some(&openai_resp), Some(&policy_allow_loc));
        match r1 {
            WebRoutingDecision::ProviderNative {
                provider_server_id,
                projection: ProviderServerTool::OpenAiWebSearchConfigured { parameters },
            } => {
                assert_eq!(provider_server_id, "openai");
                assert_eq!(parameters.allowed_domains, vec!["docs.rs"]);
                assert_eq!(
                    parameters.search_context_size,
                    Some(OpenRouterSearchContextSize::High)
                );
                assert_eq!(parameters.external_web_access, Some(true));
                assert_eq!(
                    parameters.user_location.unwrap().country.as_deref(),
                    Some("US")
                );
            }
            other => panic!("R1 expected OpenAiWebSearchConfigured, got {other:?}"),
        }

        // R2 blocked_domains
        let policy_block: EffectiveWebSearchConfiguration = WebSearchExecutionConfiguration {
            domains: Some(WebDomainFilter::Block(vec!["spam.test".into()])),
            user_location: None,
        }
        .into();
        assert_eq!(
            decide_auto_search(&opts, Some(&openai_resp), Some(&policy_block)),
            WebRoutingDecision::HostFallback {
                reason: WebFallbackReason::DomainPolicyNotEnforceableNatively,
            }
        );

        // R3 path-scoped allowlist
        let policy_path: EffectiveWebSearchConfiguration = WebSearchExecutionConfiguration {
            domains: Some(WebDomainFilter::Allow(vec!["docs.rs/tokio".into()])),
            user_location: None,
        }
        .into();
        assert_eq!(
            decide_auto_search(&opts, Some(&openai_resp), Some(&policy_path)),
            WebRoutingDecision::HostFallback {
                reason: WebFallbackReason::DomainPolicyNotEnforceableNatively,
            }
        );

        // R4 AlwaysAsk
        assert_eq!(
            decide_auto_search(
                &opts,
                Some(&openai_resp.clone().with_requires_approval(true)),
                None
            ),
            WebRoutingDecision::HostFallback {
                reason: WebFallbackReason::ApprovalGateRequired,
            }
        );

        // R5 OpenAI Chat Completions lacks Responses web_search
        assert!(matches!(
            decide_auto_search(&opts, Some(&openai_chat), None),
            WebRoutingDecision::HostFallback {
                reason: WebFallbackReason::ModelLacksNativeCapability { .. }
            }
        ));

        // R6 Anthropic no policy -> AnthropicWebSearch
        assert_eq!(
            decide_auto_search(&opts, Some(&anthropic), None),
            WebRoutingDecision::ProviderNative {
                provider_server_id: "anthropic",
                projection: ProviderServerTool::AnthropicWebSearch,
            }
        );

        // R7 Anthropic with domains -> HostFallback
        assert_eq!(
            decide_auto_search(&opts, Some(&anthropic), Some(&policy_allow_loc)),
            WebRoutingDecision::HostFallback {
                reason: WebFallbackReason::DomainPolicyNotEnforceableNatively,
            }
        );

        // R8 vLLM -> HostFallback
        assert!(matches!(
            decide_auto_search(&opts, Some(&vllm), None),
            WebRoutingDecision::HostFallback {
                reason: WebFallbackReason::ModelLacksNativeCapability { .. }
            }
        ));

        // R9 prefer_provider_native=false
        let disabled = AutoWebSearchOptions {
            prefer_provider_native: false,
            ..Default::default()
        };
        assert_eq!(
            decide_auto_search(&disabled, Some(&openai_resp), None),
            WebRoutingDecision::HostFallback {
                reason: WebFallbackReason::PreferNativeDisabled,
            }
        );

        // R10 no active model route
        assert_eq!(
            decide_auto_search(&opts, None, None),
            WebRoutingDecision::HostFallback {
                reason: WebFallbackReason::NoActiveModelRoute,
            }
        );
    }

    #[test]
    fn auto_fetch_decision_table_protects_url_sources_content_safety_and_domains() {
        // F1 OpenRouter + no restrictive policy + Annotate => ProviderNative(OpenRouterWebFetch)
        // F2 OpenRouter + content_safety=Block => HostFallback(ContentSafetyGuardRequired)
        // F3 OpenRouter + custom screener => HostFallback(ContentSafetyGuardRequired)
        // F4 OpenRouter + url_sources => HostFallback(UrlSourcesGuardRequired)
        // F5 OpenRouter + domains => HostFallback(DomainPolicyNotEnforceableNatively)
        // F6 OpenRouter + max_content_tokens => HostFallback(MaxContentTokensNotSupportedNatively)
        // F7 OpenAI Responses (no native fetch) => HostFallback(ModelLacksNativeCapability)
        let opts = AutoWebFetchOptions::default();
        let openrouter = ActiveModelRoute::new("openrouter", "open_ai_responses");
        let openai = ActiveModelRoute::new("openai", "open_ai_responses");

        assert!(matches!(
            decide_auto_fetch(
                &opts,
                Some(&openrouter),
                None,
                WebContentSafetyMode::Annotate,
                false
            ),
            WebRoutingDecision::ProviderNative {
                provider_server_id: "openrouter",
                projection: ProviderServerTool::OpenRouterWebFetch { .. }
            }
        ));

        assert_eq!(
            decide_auto_fetch(
                &opts,
                Some(&openrouter),
                None,
                WebContentSafetyMode::Block,
                false
            ),
            WebRoutingDecision::HostFallback {
                reason: WebFallbackReason::ContentSafetyGuardRequired,
            }
        );

        assert_eq!(
            decide_auto_fetch(
                &opts,
                Some(&openrouter),
                None,
                WebContentSafetyMode::Annotate,
                true
            ),
            WebRoutingDecision::HostFallback {
                reason: WebFallbackReason::ContentSafetyGuardRequired,
            }
        );

        let with_sources: EffectiveWebFetchConfiguration = WebFetchExecutionConfiguration {
            domains: None,
            max_content_tokens: None,
            url_sources: Some(WebFetchUrlSources {
                user_input: Some(WebUrlSourceFilter::All {}),
                client_tool_results: Some(WebUrlSourceFilter::None {}),
                server_tool_results: Some(WebUrlSourceFilter::None {}),
            }),
        }
        .into();
        assert_eq!(
            decide_auto_fetch(
                &opts,
                Some(&openrouter),
                Some(&with_sources),
                WebContentSafetyMode::Annotate,
                false
            ),
            WebRoutingDecision::HostFallback {
                reason: WebFallbackReason::UrlSourcesGuardRequired,
            }
        );

        let with_domains: EffectiveWebFetchConfiguration = WebFetchExecutionConfiguration {
            domains: Some(WebDomainFilter::Allow(vec!["docs.rs".into()])),
            max_content_tokens: None,
            url_sources: None,
        }
        .into();
        assert_eq!(
            decide_auto_fetch(
                &opts,
                Some(&openrouter),
                Some(&with_domains),
                WebContentSafetyMode::Annotate,
                false
            ),
            WebRoutingDecision::HostFallback {
                reason: WebFallbackReason::DomainPolicyNotEnforceableNatively,
            }
        );

        let with_tokens: EffectiveWebFetchConfiguration = WebFetchExecutionConfiguration {
            domains: None,
            max_content_tokens: Some(4096),
            url_sources: None,
        }
        .into();
        assert_eq!(
            decide_auto_fetch(
                &opts,
                Some(&openrouter),
                Some(&with_tokens),
                WebContentSafetyMode::Annotate,
                false
            ),
            WebRoutingDecision::HostFallback {
                reason: WebFallbackReason::MaxContentTokensNotSupportedNatively,
            }
        );

        assert!(matches!(
            decide_auto_fetch(
                &opts,
                Some(&openai),
                None,
                WebContentSafetyMode::Annotate,
                false
            ),
            WebRoutingDecision::HostFallback {
                reason: WebFallbackReason::ModelLacksNativeCapability { .. }
            }
        ));
    }

    #[test]
    fn l3_inherited_domain_intersections_narrow_safely_and_never_widen_empty_set_to_openai() {
        // I1 parent Allow(["example.com"]) + child Allow(["docs.example.com", "other.org"])
        //    => exact intersection ["docs.example.com"] lowered to OpenAI Responses!
        // I2 parent Allow(["a.com"]) + child Allow(["b.com"]) (disjoint / empty)
        //    => MUST fallback to Host (NEVER pass empty allowed_domains to OpenAI!).
        // I3 parent Allow(["example.com"]) + child Block(["ads.example.com"])
        //    => MUST fallback to Host because OpenAI cannot enforce blocklists.
        let opts = AutoWebSearchOptions::default();
        let openai = ActiveModelRoute::new("openai", "open_ai_responses");

        // I1
        let narrowed = EffectiveWebSearchConfiguration {
            domains: vec![
                WebDomainFilter::Allow(vec!["docs.example.com".into(), "other.org".into()]),
                WebDomainFilter::Allow(vec!["example.com".into()]),
            ],
            user_location: None,
        };
        match decide_auto_search(&opts, Some(&openai), Some(&narrowed)) {
            WebRoutingDecision::ProviderNative {
                projection: ProviderServerTool::OpenAiWebSearchConfigured { parameters },
                ..
            } => assert_eq!(parameters.allowed_domains, vec!["docs.example.com"]),
            other => panic!("I1 expected narrowed OpenAiWebSearchConfigured, got {other:?}"),
        }

        // I2 disjoint -> empty intersection must NOT widen!
        let disjoint = EffectiveWebSearchConfiguration {
            domains: vec![
                WebDomainFilter::Allow(vec!["b.com".into()]),
                WebDomainFilter::Allow(vec!["a.com".into()]),
            ],
            user_location: None,
        };
        assert_eq!(
            decide_auto_search(&opts, Some(&openai), Some(&disjoint)),
            WebRoutingDecision::HostFallback {
                reason: WebFallbackReason::DomainPolicyNotEnforceableNatively,
            },
            "I2 disjoint intersection must fallback to host"
        );

        // I3 Allow + Block -> fallback to host
        let mixed = EffectiveWebSearchConfiguration {
            domains: vec![
                WebDomainFilter::Block(vec!["ads.example.com".into()]),
                WebDomainFilter::Allow(vec!["example.com".into()]),
            ],
            user_location: None,
        };
        assert_eq!(
            decide_auto_search(&opts, Some(&openai), Some(&mixed)),
            WebRoutingDecision::HostFallback {
                reason: WebFallbackReason::DomainPolicyNotEnforceableNatively,
            },
            "I3 allow+block mix must fallback to host"
        );
    }
}
