// @formal surface exclude=composition_adapter
// @formal owner crates/apps/awaken-process-startup/src/web_search_publication.rs
// @formal reason: Delegates publication validation to the WebSearch plugin's canonical validator and
// @formal reason: returns the unchanged validated configuration; it introduces no independent policy.
//! Control-side adapter for WebSearch publication validation.

use std::sync::Arc;

use awaken_agent_contract::credential::CredentialPurpose;
use awaken_agent_contract::credential::{
    CredentialExecutionPolicy, CredentialTarget, ModelExposurePolicy, PlaintextBoundary,
    PlaintextHolder,
};
use awaken_config_service::PluginPublicationResolver;
use awaken_credential_contract::CredentialMaterialBinding;
use awaken_credential_contract::CredentialSourceId;
use awaken_credential_vault::repo::CredentialRepo;
use awaken_credential_vault::{ExactCredentialAccessRequest, compile_exact_credential_access};
use awaken_time::{WallClock, WallClockExt as _};

async fn compile_target_access(
    credentials: &dyn CredentialRepo,
    workspace: &awaken_agent_contract::ScopeId,
    target: &mut awaken_ext_builtin_tools::WebProviderTarget,
    requirement: awaken_ext_builtin_tools::WebSearchCredentialRequirement,
    now_ms: u64,
) -> Result<(), String> {
    let usage = match requirement {
        awaken_ext_builtin_tools::WebSearchCredentialRequirement::None => return Ok(()),
        awaken_ext_builtin_tools::WebSearchCredentialRequirement::Exact(usage) => usage,
        awaken_ext_builtin_tools::WebSearchCredentialRequirement::Optional(usage) => {
            if target.credential.is_none() {
                return Ok(());
            }
            usage
        }
    };
    let reference = target
        .credential
        .take()
        .ok_or_else(|| "web provider credential source pin is missing".to_string())?;
    let source = credentials
        .get(&CredentialSourceId(reference.id.clone()))
        .await
        .map_err(|_| "web provider credential is unavailable in this Workspace".to_string())?;
    if u64::try_from(source.version).ok() != Some(reference.revision) {
        return Err("web provider credential revision changed before publication".into());
    }
    let holder = PlaintextHolder::new(
        PlaintextBoundary::Worker,
        awaken_agent_contract::credential::SELF_HOSTED_WORKER_TRUST_DOMAIN,
    );
    let provider_target = CredentialTarget::new(
        CredentialPurpose::WebProviderAuthorization,
        target.provider_id.clone(),
    );
    let binding = CredentialMaterialBinding::for_target(
        workspace.as_str(),
        &(&target.provider_id, &usage),
        &usage,
    );
    let access = compile_exact_credential_access(
        &source,
        ExactCredentialAccessRequest {
            workspace_id: Some(workspace.as_str()),
            target: Some(provider_target),
            usage,
            policy: CredentialExecutionPolicy::exact(
                holder.clone(),
                ModelExposurePolicy::Forbidden,
            ),
            selected_holder: &holder,
            binding: &binding,
            now_unix_ms: now_ms,
        },
    )
    .map_err(|_| "web provider credential is not authorized for this provider".to_string())?;
    target.credential_access = Some(access);
    Ok(())
}

async fn compile_config_accesses(
    credentials: &dyn CredentialRepo,
    workspace: &awaken_agent_contract::ScopeId,
    providers: &awaken_ext_builtin_tools::WebSearchProviderRegistry,
    config: &mut awaken_ext_builtin_tools::WebSearchConfig,
    fetch: bool,
    now_ms: u64,
) -> Result<(), String> {
    let requirement = if fetch {
        providers.fetch_credential_requirement(&config.provider_id)
    } else {
        providers.search_credential_requirement(&config.provider_id)
    };
    if let Some(requirement) = requirement {
        let mut primary = awaken_ext_builtin_tools::WebProviderTarget {
            provider_id: config.provider_id.clone(),
            credential: config.credential.take(),
            credential_access: config.credential_access.take(),
            options: std::mem::take(&mut config.options),
        };
        compile_target_access(credentials, workspace, &mut primary, requirement, now_ms).await?;
        config.credential = primary.credential;
        config.credential_access = primary.credential_access;
        config.options = primary.options;
    }
    for target in &mut config.fallbacks {
        let requirement = if fetch {
            providers.fetch_credential_requirement(&target.provider_id)
        } else {
            providers.search_credential_requirement(&target.provider_id)
        }
        .ok_or_else(|| "web provider disappeared during publication".to_string())?;
        compile_target_access(credentials, workspace, target, requirement, now_ms).await?;
    }
    Ok(())
}

pub(crate) struct WebSearchPublicationResolver {
    providers: awaken_ext_builtin_tools::WebSearchProviderRegistry,
    credentials: Arc<dyn CredentialRepo>,
    clock: Arc<dyn WallClock>,
}

impl WebSearchPublicationResolver {
    pub(crate) fn new(
        providers: awaken_ext_builtin_tools::WebSearchProviderRegistry,
        credentials: Arc<dyn CredentialRepo>,
        clock: Arc<dyn WallClock>,
    ) -> Self {
        Self {
            providers,
            credentials,
            clock,
        }
    }
}

#[async_trait::async_trait]
impl PluginPublicationResolver for WebSearchPublicationResolver {
    fn plugin_id(&self) -> &str {
        awaken_ext_builtin_tools::WEB_SEARCH_PLUGIN_ID
    }

    async fn resolve(
        &self,
        workspace: &awaken_agent_contract::ScopeId,
        toolsets: &[awaken_agent_contract::ToolsetPolicy],
        config: Option<&serde_json::Value>,
    ) -> Result<serde_json::Value, String> {
        awaken_ext_builtin_tools::WebSearchPlugin::new(self.providers.clone(), None)
            .with_execution_configuration(
                awaken_ext_builtin_tools::web_search_execution_configuration(toolsets)?,
            )
            .validate_config(config)
            .map_err(|error| error.to_string())?;
        let mut config: awaken_ext_builtin_tools::WebSearchConfig = serde_json::from_value(
            config
                .cloned()
                .expect("validated WebSearch config is present"),
        )
        .map_err(|error| error.to_string())?;
        compile_config_accesses(
            self.credentials.as_ref(),
            workspace,
            &self.providers,
            &mut config,
            false,
            self.clock.now_ms(),
        )
        .await?;
        serde_json::to_value(config).map_err(|error| error.to_string())
    }
}

pub(crate) struct WebFetchPublicationResolver {
    providers: awaken_ext_builtin_tools::WebSearchProviderRegistry,
    credentials: Arc<dyn CredentialRepo>,
    clock: Arc<dyn WallClock>,
}

impl WebFetchPublicationResolver {
    pub(crate) fn new(
        providers: awaken_ext_builtin_tools::WebSearchProviderRegistry,
        credentials: Arc<dyn CredentialRepo>,
        clock: Arc<dyn WallClock>,
    ) -> Self {
        Self {
            providers,
            credentials,
            clock,
        }
    }
}

#[async_trait::async_trait]
impl PluginPublicationResolver for WebFetchPublicationResolver {
    fn plugin_id(&self) -> &str {
        awaken_ext_builtin_tools::WEB_FETCH_PLUGIN_ID
    }

    async fn resolve(
        &self,
        workspace: &awaken_agent_contract::ScopeId,
        toolsets: &[awaken_agent_contract::ToolsetPolicy],
        config: Option<&serde_json::Value>,
    ) -> Result<serde_json::Value, String> {
        awaken_ext_builtin_tools::WebFetchPlugin::new(self.providers.clone(), None)
            .with_execution_configuration(
                awaken_ext_builtin_tools::web_fetch_execution_configuration(toolsets)?,
            )
            .validate_config(config)
            .map_err(|error| error.to_string())?;
        let mut config: awaken_ext_builtin_tools::WebSearchConfig = serde_json::from_value(
            config
                .cloned()
                .unwrap_or_else(awaken_ext_builtin_tools::WebFetchPlugin::default_config),
        )
        .map_err(|error| error.to_string())?;
        compile_config_accesses(
            self.credentials.as_ref(),
            workspace,
            &self.providers,
            &mut config,
            true,
            self.clock.now_ms(),
        )
        .await?;
        serde_json::to_value(config).map_err(|error| error.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use awaken_agent_contract::RedactedString;
    use awaken_credential_vault::repo::{InMemoryCredentialRepo, enter_credential_described};
    use awaken_credential_vault::{
        CredentialCreateParams, CredentialKind, CredentialStatus, InMemorySecretStore,
    };

    struct PaidFetch;

    #[async_trait::async_trait]
    impl awaken_ext_builtin_tools::WebFetchProvider for PaidFetch {
        fn descriptor(&self) -> awaken_ext_builtin_tools::WebFetchProviderDescriptor {
            awaken_ext_builtin_tools::WebFetchProviderDescriptor {
                id: "brave".into(),
                label: "Paid fetch probe".into(),
                credential: awaken_ext_builtin_tools::WebSearchCredentialRequirement::Exact(
                    awaken_agent_contract::credential::CredentialUsage::HttpHeader {
                        name: "X-Subscription-Token".into(),
                        scheme: None,
                    },
                ),
                options_schema: serde_json::json!({"type":"object"}),
            }
        }

        async fn fetch(
            &self,
            _request: awaken_ext_builtin_tools::WebFetchRequest,
            _credential: Option<&awaken_agent_contract::credential::Credential>,
            _domain_filters: &[awaken_ext_builtin_tools::WebDomainFilter],
        ) -> Result<String, awaken_tool_contract::tool::ToolError> {
            unreachable!("publication never executes a provider")
        }
    }

    async fn described_web_credential(
        credentials: Arc<dyn CredentialRepo>,
        workspace: &str,
        provider: &str,
    ) -> awaken_credential_vault::CredentialSource {
        let usage = awaken_agent_contract::credential::CredentialUsage::HttpHeader {
            name: "X-Subscription-Token".into(),
            scheme: None,
        };
        enter_credential_described(
            CredentialCreateParams {
                workspace_id: workspace.into(),
                kind: CredentialKind::Vault,
                provider_id: None,
                env_key: None,
                secret: Some(RedactedString::new("never-published")),
                oauth_command: None,
            },
            awaken_credential_contract::CredentialDescriptor::new(
                provider,
                awaken_credential_contract::CredentialMaterialDescriptor::secret(
                    awaken_credential_contract::OPAQUE_SECRET_MATERIAL_TYPE,
                ),
                [awaken_credential_contract::CredentialTargetContract::new(
                    CredentialTarget::new(CredentialPurpose::WebProviderAuthorization, provider),
                    usage,
                )],
            ),
            &InMemorySecretStore::new(),
            credentials.as_ref(),
            awaken_time::system_clock().as_ref(),
        )
        .await
        .unwrap()
    }

    fn agent_policy(
        name: &str,
        configuration: serde_json::Value,
    ) -> awaken_agent_contract::ToolsetPolicy {
        awaken_agent_contract::ToolsetPolicy {
            source: awaken_agent_contract::ToolsetSource::Agent,
            default: awaken_agent_contract::ToolExecutionPolicy::default(),
            overrides: vec![
                awaken_agent_contract::ToolPolicyOverride::with_optional_configuration(
                    name,
                    awaken_agent_contract::ToolExecutionPolicy::default(),
                    Some(configuration),
                ),
            ],
        }
    }

    #[tokio::test]
    async fn publication_validation_follows_provider_semantics() {
        // Causes: C1 host provider with complete config; C2 paid host provider
        // lacks a credential pin; C3 provider-server route plus a restrictive
        // Agent execution policy. Effects: E1 unchanged frozen config; E2/E3
        // rejection before publication. R1=C1=>E1; R2=C2=>E2; R3/R4=C3 for
        // Search/Fetch=>E3. The extension's one plugin validator owns both
        // publication and runtime semantics; no credential is materialized.
        //
        // | Rule | realization | policy | Effect |
        // | R1 | host/free | none | frozen unchanged |
        // | R2 | host/paid | missing credential | reject |
        // | R3 | provider Search | user location | reject |
        // | R4 | provider Fetch | content cap | reject |
        let resolver = WebSearchPublicationResolver::new(
            awaken_ext_builtin_tools::WebSearchProviderRegistry::builtins(),
            Arc::new(InMemoryCredentialRepo::new()),
            awaken_time::system_clock(),
        );
        assert_eq!(
            resolver
                .resolve(
                    &awaken_agent_contract::ScopeId::from("workspace-a"),
                    &[],
                    Some(&serde_json::json!({ "provider_id": "duckduckgo", "options": {} })),
                )
                .await,
            Ok(serde_json::json!({ "provider_id": "duckduckgo", "options": {} })),
            "R1"
        );
        assert!(
            resolver
                .resolve(
                    &awaken_agent_contract::ScopeId::from("workspace-a"),
                    &[],
                    Some(&serde_json::json!({ "provider_id": "brave", "options": {} })),
                )
                .await
                .is_err(),
            "R2"
        );
        assert!(
            resolver
                .resolve(
                    &awaken_agent_contract::ScopeId::from("workspace-a"),
                    &[agent_policy(
                        "web_search",
                        serde_json::json!({
                            "type": "web_search",
                            "user_location": {"country": "US"}
                        }),
                    )],
                    Some(&serde_json::json!({ "provider_id": "openrouter", "options": {} })),
                )
                .await
                .is_err(),
            "R3"
        );
        let fetch = WebFetchPublicationResolver::new(
            awaken_ext_builtin_tools::WebSearchProviderRegistry::builtins(),
            Arc::new(InMemoryCredentialRepo::new()),
            awaken_time::system_clock(),
        );
        assert!(
            fetch
                .resolve(
                    &awaken_agent_contract::ScopeId::from("workspace-a"),
                    &[agent_policy(
                        "web_fetch",
                        serde_json::json!({"type": "web_fetch", "max_content_tokens": 512}),
                    )],
                    Some(&serde_json::json!({ "provider_id": "openrouter", "options": {} })),
                )
                .await
                .is_err(),
            "R4"
        );
    }

    #[tokio::test]
    async fn publication_compiles_exact_web_access_and_rejects_authority_drift() {
        // Cause/effect graph: C1 exact active source revision in the publishing
        // Workspace with the provider's target/usage; C2 stale revision; C3
        // foreign Workspace; C4 inactive source; C5 provider-target mismatch.
        // Effects: E1 replace the authoring ref with one secret-free exact
        // CredentialAccess; E2 reject before a snapshot exists and publish no
        // secret/header value. Decision table: P1=C1=>E1;
        // P2=C2=>E2; P3=C3=>E2; P4=C4=>E2; P5=C5=>E2.
        //
        // | Rule | revision | workspace | state | target | Effect |
        // | P1 | exact | same | active | brave | exact access only |
        // | P2 | stale | same | active | brave | reject |
        // | P3 | exact | other | active | brave | reject |
        // | P4 | exact | same | inactive | brave | reject |
        // | P5 | exact | same | active | other | reject |
        let credentials: Arc<dyn CredentialRepo> = Arc::new(InMemoryCredentialRepo::new());
        let source = described_web_credential(credentials.clone(), "workspace-a", "brave").await;
        let resolver = WebSearchPublicationResolver::new(
            awaken_ext_builtin_tools::WebSearchProviderRegistry::builtins(),
            credentials.clone(),
            awaken_time::system_clock(),
        );
        let authored = serde_json::json!({
            "provider_id": "brave",
            "credential": {"id": source.id.0, "revision": 1},
            "options": {"safesearch": "strict"}
        });
        let published = resolver
            .resolve(
                &awaken_agent_contract::ScopeId::from("workspace-a"),
                &[],
                Some(&authored),
            )
            .await
            .expect("P1");
        assert!(published.get("credential").is_none(), "P1/E1");
        let access: awaken_agent_contract::credential::CredentialAccess =
            serde_json::from_value(published["credential_access"].clone()).unwrap();
        assert_eq!(access.credential.revision, 1, "P1/E1");
        assert_eq!(
            access.target,
            Some(CredentialTarget::new(
                CredentialPurpose::WebProviderAuthorization,
                "brave"
            )),
            "P1/E1"
        );
        assert_eq!(access.policy.model_exposure, ModelExposurePolicy::Forbidden);
        assert!(!published.to_string().contains("never-published"));

        let mut fetch_providers = awaken_ext_builtin_tools::WebSearchProviderRegistry::default();
        fetch_providers.register_fetch(Arc::new(PaidFetch)).unwrap();
        let fetch_published = WebFetchPublicationResolver::new(
            fetch_providers,
            credentials.clone(),
            awaken_time::system_clock(),
        )
        .resolve(
            &awaken_agent_contract::ScopeId::from("workspace-a"),
            &[],
            Some(&authored),
        )
        .await
        .expect("P1 applies identically to WebFetch");
        assert!(fetch_published.get("credential").is_none());
        assert!(fetch_published.get("credential_access").is_some());

        let mut stale = authored.clone();
        stale["credential"]["revision"] = 2.into();
        assert!(
            resolver
                .resolve(
                    &awaken_agent_contract::ScopeId::from("workspace-a"),
                    &[],
                    Some(&stale)
                )
                .await
                .is_err(),
            "P2/E2"
        );
        assert!(
            resolver
                .resolve(
                    &awaken_agent_contract::ScopeId::from("workspace-b"),
                    &[],
                    Some(&authored)
                )
                .await
                .is_err(),
            "P3/E2"
        );

        let mut inactive = source.clone();
        inactive.status = CredentialStatus::Disabled;
        credentials.put(inactive).await.unwrap();
        assert!(
            resolver
                .resolve(
                    &awaken_agent_contract::ScopeId::from("workspace-a"),
                    &[],
                    Some(&authored)
                )
                .await
                .is_err(),
            "P4/E2"
        );

        let other_credentials: Arc<dyn CredentialRepo> = Arc::new(InMemoryCredentialRepo::new());
        let other =
            described_web_credential(other_credentials.clone(), "workspace-a", "other-provider")
                .await;
        let other_authored = serde_json::json!({
            "provider_id": "brave",
            "credential": {"id": other.id.0, "revision": 1},
            "options": {}
        });
        assert!(
            WebSearchPublicationResolver::new(
                awaken_ext_builtin_tools::WebSearchProviderRegistry::builtins(),
                other_credentials,
                awaken_time::system_clock(),
            )
            .resolve(
                &awaken_agent_contract::ScopeId::from("workspace-a"),
                &[],
                Some(&other_authored)
            )
            .await
            .is_err(),
            "P5/E2"
        );
    }

    #[tokio::test]
    async fn search_and_fetch_publication_judge_expiry_on_the_composed_clock() {
        // Causes: C1 an exact active Brave credential expires at 200; C2 the
        // injected clock reads 199 or 200; C3 Search or Fetch uses the same
        // source, Workspace and revision; C4 Search selects that source as a
        // fallback behind a free provider. Effects: E1 a secret-free access is
        // published before expiry; E2 no access is published at expiry.
        // Constraint: the real host clock and repository contents do not
        // change between rules. Decision table: R1 Search+199 -> E1,
        // R2 Fetch+199 -> E1, R3 fallback+199 -> E1; R4 Search+200 -> E2,
        // R5 Fetch+200 -> E2, R6 fallback+200 -> E2.
        let credentials: Arc<dyn CredentialRepo> = Arc::new(InMemoryCredentialRepo::new());
        let mut source =
            described_web_credential(credentials.clone(), "workspace-a", "brave").await;
        source
            .descriptor
            .as_mut()
            .expect("described credential")
            .expires_at_unix_ms = Some(200);
        credentials.put(source.clone()).await.unwrap();
        let authored = serde_json::json!({
            "provider_id": "brave",
            "credential": {"id": source.id.0, "revision": source.version},
            "options": {"safesearch": "strict"}
        });
        let workspace = awaken_agent_contract::ScopeId::from("workspace-a");
        let clock = Arc::new(awaken_lease_testkit::ManualClock::new(199));
        let search = WebSearchPublicationResolver::new(
            awaken_ext_builtin_tools::WebSearchProviderRegistry::builtins(),
            credentials.clone(),
            clock.clone(),
        );
        let mut fetch_providers = awaken_ext_builtin_tools::WebSearchProviderRegistry::default();
        fetch_providers.register_fetch(Arc::new(PaidFetch)).unwrap();
        let fetch = WebFetchPublicationResolver::new(fetch_providers, credentials, clock.clone());
        let fallback_authored = serde_json::json!({
            "provider_id": "duckduckgo",
            "options": {},
            "fallbacks": [{
                "provider_id": "brave",
                "credential": authored["credential"],
                "options": {"safesearch": "strict"}
            }]
        });

        assert!(
            search
                .resolve(&workspace, &[], Some(&authored))
                .await
                .is_ok(),
            "R1"
        );
        assert!(
            fetch
                .resolve(&workspace, &[], Some(&authored))
                .await
                .is_ok(),
            "R2"
        );
        let fallback_published = search
            .resolve(&workspace, &[], Some(&fallback_authored))
            .await
            .expect("R3");
        assert!(
            fallback_published["fallbacks"][0]
                .get("credential_access")
                .is_some(),
            "R3"
        );
        clock.set(200);
        assert!(
            search
                .resolve(&workspace, &[], Some(&authored))
                .await
                .is_err(),
            "R4"
        );
        assert!(
            fetch
                .resolve(&workspace, &[], Some(&authored))
                .await
                .is_err(),
            "R5"
        );
        assert!(
            search
                .resolve(&workspace, &[], Some(&fallback_authored))
                .await
                .is_err(),
            "R6"
        );
    }

    async fn described_web_credential_with_usage(
        credentials: Arc<dyn CredentialRepo>,
        workspace: &str,
        provider: &str,
        usage: awaken_agent_contract::credential::CredentialUsage,
    ) -> awaken_credential_vault::CredentialSource {
        enter_credential_described(
            CredentialCreateParams {
                workspace_id: workspace.into(),
                kind: CredentialKind::Vault,
                provider_id: None,
                env_key: None,
                secret: Some(RedactedString::new("never-published")),
                oauth_command: None,
            },
            awaken_credential_contract::CredentialDescriptor::new(
                provider,
                awaken_credential_contract::CredentialMaterialDescriptor::secret(
                    awaken_credential_contract::OPAQUE_SECRET_MATERIAL_TYPE,
                ),
                [awaken_credential_contract::CredentialTargetContract::new(
                    CredentialTarget::new(CredentialPurpose::WebProviderAuthorization, provider),
                    usage,
                )],
            ),
            &InMemorySecretStore::new(),
            credentials.as_ref(),
            awaken_time::system_clock().as_ref(),
        )
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn l4_publication_compiles_tavily_bocha_serper_optional_searxng_and_auto_fallbacks() {
        let credentials = Arc::new(InMemoryCredentialRepo::new());
        let workspace = awaken_agent_contract::ScopeId::from("ws_multi");
        let bearer = awaken_agent_contract::credential::CredentialUsage::HttpHeader {
            name: "Authorization".into(),
            scheme: Some("Bearer".into()),
        };
        let x_api_key = awaken_agent_contract::credential::CredentialUsage::HttpHeader {
            name: "X-API-Key".into(),
            scheme: None,
        };
        let tavily_cred = described_web_credential_with_usage(
            credentials.clone(),
            "ws_multi",
            "tavily",
            bearer.clone(),
        )
        .await;
        let bocha_cred = described_web_credential_with_usage(
            credentials.clone(),
            "ws_multi",
            "bocha",
            bearer.clone(),
        )
        .await;
        let serper_cred = described_web_credential_with_usage(
            credentials.clone(),
            "ws_multi",
            "serper",
            x_api_key,
        )
        .await;
        let searxng_cred =
            described_web_credential_with_usage(credentials.clone(), "ws_multi", "searxng", bearer)
                .await;

        let resolver = WebSearchPublicationResolver::new(
            awaken_ext_builtin_tools::WebSearchProviderRegistry::builtins(),
            credentials,
            awaken_time::system_clock(),
        );

        // 1. Direct paid backends (tavily, bocha, serper) compile Vault pin -> CredentialAccess
        for (provider_id, cred_id) in [
            ("tavily", tavily_cred.id.0.as_str()),
            ("bocha", bocha_cred.id.0.as_str()),
            ("serper", serper_cred.id.0.as_str()),
        ] {
            let published = resolver
                .resolve(
                    &workspace,
                    &[],
                    Some(&serde_json::json!({
                        "provider_id": provider_id,
                        "credential": { "id": cred_id, "revision": 1 },
                        "options": {}
                    })),
                )
                .await
                .unwrap_or_else(|e| panic!("publish {provider_id}: {e}"));
            assert!(published.get("credential").is_none());
            assert!(published.get("credential_access").is_some());
            assert!(!published.to_string().contains("never-published"));
        }

        // 2. SearXNG publishes both credential-free and with optional Vault Bearer credential
        let searx_free = resolver
            .resolve(
                &workspace,
                &[],
                Some(&serde_json::json!({
                    "provider_id": "searxng",
                    "options": { "base_url": "https://search.internal:8080" }
                })),
            )
            .await
            .expect("credential-free searxng");
        assert!(searx_free.get("credential_access").is_none());

        let searx_auth = resolver
            .resolve(
                &workspace,
                &[],
                Some(&serde_json::json!({
                    "provider_id": "searxng",
                    "credential": { "id": searxng_cred.id.0, "revision": 1 },
                    "options": { "base_url": "https://search.internal:8080" }
                })),
            )
            .await
            .expect("authenticated searxng");
        assert!(searx_auth.get("credential_access").is_some());

        // 3. `auto` compiles every paid fallback target's Vault credential cleanly
        let auto_published = resolver
            .resolve(
                &workspace,
                &[],
                Some(&serde_json::json!({
                    "provider_id": "auto",
                    "options": {
                        "prefer_provider_native": true,
                        "provider_overrides": {
                            "openai": { "search_context_size": "high" }
                        }
                    },
                    "fallbacks": [
                        {
                            "provider_id": "bocha",
                            "credential": { "id": bocha_cred.id.0, "revision": 1 },
                            "options": { "freshness": "oneWeek" }
                        },
                        {
                            "provider_id": "tavily",
                            "credential": { "id": tavily_cred.id.0, "revision": 1 },
                            "options": { "search_depth": "advanced" }
                        }
                    ]
                })),
            )
            .await
            .expect("auto with paid fallbacks");
        assert!(auto_published.get("credential_access").is_none());
        assert!(
            auto_published["fallbacks"][0]
                .get("credential_access")
                .is_some()
        );
        assert!(
            auto_published["fallbacks"][1]
                .get("credential_access")
                .is_some()
        );
        assert!(auto_published["fallbacks"][0].get("credential").is_none());
        assert!(auto_published["fallbacks"][1].get("credential").is_none());
    }
}
