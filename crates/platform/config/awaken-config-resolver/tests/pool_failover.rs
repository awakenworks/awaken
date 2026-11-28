//! `OneOfCredentialPool` selection + failover (ADR-0043 / oversight-next account
//! grouping): the resolver walks a pool's selection order and returns the first
//! member it can materialize, skipping disabled members, absent sources, and
//! sources that fail to materialize — and fails closed only when none work.

use std::collections::HashMap;

use awaken_agent_contract::RedactedString;
use awaken_config_resolver::{
    InferenceProfile, ModelTarget, ProfileCandidate, ResolveError, SourceLookup, resolve_inference,
    resolve_profile, resolve_profile_candidates,
};

fn profile_candidate(model_id: &str, credential_binding: CredentialBinding) -> ProfileCandidate {
    ProfileCandidate {
        target: ModelTarget::unqualified(model_id),
        credential_binding,
    }
}
use awaken_credential_contract::CredentialSourceId;
use awaken_credential_vault::CredentialSourceRead;
use awaken_credential_vault::repo::{InMemoryCredentialRepo, enter_credential};
use awaken_credential_vault::{
    CredentialBinding, CredentialCreateParams, CredentialKind, CredentialPool, CredentialPoolId,
    CredentialPoolMember, CredentialSource, CredentialStatus, InMemorySecretStore, SelectionPolicy,
};
use awaken_model_catalog::repo::{CatalogRepo, InMemoryCatalogRepo};
use awaken_model_catalog::{
    ApiDialect, Offering, ProtocolEndpoint, ProtocolEndpointId, Provider, ProviderCatalog,
    ProviderId,
};

/// A lookup exposing both individual sources and one pool.
struct PoolCtx {
    sources: HashMap<String, CredentialSource>,
    pool: CredentialPool,
}

impl SourceLookup for PoolCtx {
    fn get(&self, id: &str) -> Option<&CredentialSource> {
        self.sources.get(id)
    }
    fn get_pool(&self, id: &str) -> Option<&CredentialPool> {
        (self.pool.id.0 == id).then_some(&self.pool)
    }
}

async fn catalog() -> ProviderCatalog {
    let repo = InMemoryCatalogRepo::new();
    repo.put_provider(Provider {
        id: ProviderId::new("anthropic"),
        slug: "anthropic".into(),
        display_name: "Anthropic".into(),
        version: 1,
    })
    .await
    .unwrap();
    repo.put_endpoint(ProtocolEndpoint {
        workspace_id: None,
        id: ProtocolEndpointId::new("ep1"),
        provider_id: ProviderId::new("anthropic"),
        dialect: ApiDialect::AnthropicMessages,
        base_url: Some("https://api.anthropic.com/v1/".into()),
        timeout_secs: 300,
        display_name: "prod".into(),
        version: 1,
    })
    .await
    .unwrap();
    repo.put_offering(Offering {
        model_id: "claude-opus-4-8".into(),
        provider_id: ProviderId::new("anthropic"),
        protocol_endpoint_id: ProtocolEndpointId::new("ep1"),
        dialect: ApiDialect::AnthropicMessages,
        upstream_model: None,
        source: Default::default(),
        status: Default::default(),
        last_seen_at_unix_ms: None,
    })
    .await
    .unwrap();
    repo.snapshot().await.unwrap()
}

fn disabled_source(id: &str) -> CredentialSource {
    CredentialSource {
        id: CredentialSourceId(id.into()),
        replacement_of: None,
        workspace_id: "ws".into(),
        kind: CredentialKind::Vault,
        descriptor: None,
        provider_id: None,
        protocol_endpoint_id: None,
        env_key: None,
        material_ref: None,
        auxiliary_material_refs: Default::default(),
        oauth_command: None,
        worker_local_binding: None,
        status: CredentialStatus::Disabled,
        version: 1,
    }
}

async fn enter(store: &InMemorySecretStore, repo: &InMemoryCredentialRepo, secret: &str) -> String {
    let src = enter_credential(
        CredentialCreateParams {
            workspace_id: "ws".into(),
            kind: CredentialKind::Vault,
            provider_id: Some("anthropic".into()),
            env_key: Some("ANTHROPIC_API_KEY".into()),
            secret: Some(RedactedString::new(secret)),
            oauth_command: None,
        },
        store,
        repo,
        awaken_time::system_clock().as_ref(),
    )
    .await
    .unwrap();
    src.id.0
}

#[tokio::test]
async fn pool_skips_disabled_absent_and_unhealthy_then_uses_the_first_good_member() {
    let store = InMemorySecretStore::new();
    let repo = InMemoryCredentialRepo::new();
    let good = enter(&store, &repo, "sk-good").await;

    let mut sources: HashMap<String, CredentialSource> = HashMap::new();
    sources.insert(
        good.clone(),
        repo.get(&CredentialSourceId(good.clone())).await.unwrap(),
    );
    // A source that exists but is Disabled -> materialize fails, must fail over.
    sources.insert("src_disabled".into(), disabled_source("src_disabled"));

    let pool = CredentialPool {
        id: CredentialPoolId("pool1".into()),
        workspace_id: "ws".into(),
        members: vec![
            // ordinal 0 but disabled *in the pool* -> skipped before lookup.
            CredentialPoolMember {
                credential_source_id: CredentialSourceId(good.clone()),
                ordinal: 0,
                enabled: false,
                selection_weight: 0,
            },
            // ordinal 1, absent source -> skipped.
            CredentialPoolMember {
                credential_source_id: CredentialSourceId("src_missing".into()),
                ordinal: 1,
                enabled: true,
                selection_weight: 0,
            },
            // ordinal 2, present but Disabled -> materialize fails, skipped.
            CredentialPoolMember {
                credential_source_id: CredentialSourceId("src_disabled".into()),
                ordinal: 2,
                enabled: true,
                selection_weight: 0,
            },
            // ordinal 3, the healthy source -> chosen.
            CredentialPoolMember {
                credential_source_id: CredentialSourceId(good.clone()),
                ordinal: 3,
                enabled: true,
                selection_weight: 0,
            },
        ],
        policy: SelectionPolicy::FirstHealthy,
    };
    let ctx = PoolCtx { sources, pool };

    let resolved = resolve_inference(
        &catalog().await,
        "claude-opus-4-8",
        &CredentialBinding::OneOfCredentialPool {
            credential_pool_id: CredentialPoolId("pool1".into()),
        },
        &ctx,
        &store,
    )
    .await
    .expect("pool resolves to the first healthy member");
    assert_eq!(
        resolved.credential.as_ref().unwrap().expose_secret(),
        "sk-good"
    );
}

#[tokio::test]
async fn pool_with_no_usable_member_fails_closed() {
    let store = InMemorySecretStore::new();
    let mut sources: HashMap<String, CredentialSource> = HashMap::new();
    sources.insert("src_disabled".into(), disabled_source("src_disabled"));

    let pool = CredentialPool {
        id: CredentialPoolId("pool1".into()),
        workspace_id: "ws".into(),
        members: vec![CredentialPoolMember {
            credential_source_id: CredentialSourceId("src_disabled".into()),
            ordinal: 0,
            enabled: true,
            selection_weight: 0,
        }],
        policy: SelectionPolicy::FirstHealthy,
    };
    let ctx = PoolCtx { sources, pool };

    let err = resolve_inference(
        &catalog().await,
        "claude-opus-4-8",
        &CredentialBinding::OneOfCredentialPool {
            credential_pool_id: CredentialPoolId("pool1".into()),
        },
        &ctx,
        &store,
    )
    .await
    .expect_err("no usable member");
    assert!(matches!(err, ResolveError::NoEligibleCredential { .. }));
}

/// A catalog with two endpoints (primary `ep1`, backup `ep2`) both offering the
/// same model, so a profile can toggle one off and select the other.
async fn dual_endpoint_catalog() -> ProviderCatalog {
    let repo = InMemoryCatalogRepo::new();
    repo.put_provider(Provider {
        id: ProviderId::new("anthropic"),
        slug: "anthropic".into(),
        display_name: "Anthropic".into(),
        version: 1,
    })
    .await
    .unwrap();
    for (ep, url) in [
        ("ep1", "https://primary/v1/"),
        ("ep2", "https://backup/v1/"),
    ] {
        repo.put_endpoint(ProtocolEndpoint {
            workspace_id: None,
            id: ProtocolEndpointId::new(ep),
            provider_id: ProviderId::new("anthropic"),
            dialect: ApiDialect::AnthropicMessages,
            base_url: Some(url.into()),
            timeout_secs: 300,
            display_name: ep.into(),
            version: 1,
        })
        .await
        .unwrap();
        repo.put_offering(Offering {
            model_id: "claude-opus-4-8".into(),
            provider_id: ProviderId::new("anthropic"),
            protocol_endpoint_id: ProtocolEndpointId::new(ep),
            dialect: ApiDialect::AnthropicMessages,
            upstream_model: None,
            source: Default::default(),
            status: Default::default(),
            last_seen_at_unix_ms: None,
        })
        .await
        .unwrap();
    }
    repo.snapshot().await.unwrap()
}

#[tokio::test]
async fn profile_skips_a_disabled_endpoint_and_selects_the_next() {
    // Test design — Causes: duplicate Offerings exist and the Profile disables
    // one exact endpoint. Effect: the sole enabled Offering resolves with its
    // exact base URL. Constraints: disabled routes are removed before ambiguity
    // classification, not used as fallback candidates. Decision rule T7:
    // duplicate+one disabled=>the remaining exact triple.
    let store = InMemorySecretStore::new();
    let repo = InMemoryCredentialRepo::new();
    let good = enter(&store, &repo, "sk-good").await;
    let mut sources: HashMap<String, CredentialSource> = HashMap::new();
    sources.insert(
        good.clone(),
        repo.get(&CredentialSourceId(good.clone())).await.unwrap(),
    );
    let ctx = PoolCtx {
        sources,
        pool: CredentialPool {
            id: CredentialPoolId("unused".into()),
            workspace_id: "ws".into(),
            members: vec![],
            policy: SelectionPolicy::FirstHealthy,
        },
    };

    let profile = InferenceProfile {
        workspace_id: "ws".into(),
        primary: profile_candidate(
            "claude-opus-4-8",
            CredentialBinding::Exact {
                credential_source_id: CredentialSourceId(good.clone()),
            },
        ),
        fallbacks: Vec::new(),
        disabled_endpoint_ids: vec!["ep1".into()],
    };
    let resolved = resolve_profile(&dual_endpoint_catalog().await, &profile, &ctx, &store)
        .await
        .expect("profile resolves via the enabled endpoint");
    // ep1 is toggled off, so the backup ep2 is selected.
    assert_eq!(resolved.triple.protocol_endpoint_id, "ep2");
    assert_eq!(resolved.base_url.as_deref(), Some("https://backup/v1/"));
}

#[tokio::test]
async fn profile_candidates_resolve_the_model_axis_in_order_and_skip_unresolvable() {
    let store = InMemorySecretStore::new();
    let repo = InMemoryCredentialRepo::new();
    let good = enter(&store, &repo, "sk-good").await;
    let mut sources: HashMap<String, CredentialSource> = HashMap::new();
    sources.insert(
        good.clone(),
        repo.get(&CredentialSourceId(good.clone())).await.unwrap(),
    );
    let ctx = PoolCtx {
        sources,
        pool: CredentialPool {
            id: CredentialPoolId("unused".into()),
            workspace_id: "ws".into(),
            members: vec![],
            policy: SelectionPolicy::FirstHealthy,
        },
    };
    let cat = catalog().await;

    // A single unresolvable primary but a resolvable fallback: the primary is
    // skipped, the fallback still yields a candidate (one bad model ≠ dead profile).
    let profile = InferenceProfile {
        workspace_id: "ws".into(),
        primary: profile_candidate(
            "no-such-model",
            CredentialBinding::Exact {
                credential_source_id: CredentialSourceId(good.clone()),
            },
        ),
        fallbacks: vec![profile_candidate(
            "claude-opus-4-8",
            CredentialBinding::Exact {
                credential_source_id: CredentialSourceId(good.clone()),
            },
        )],
        disabled_endpoint_ids: Vec::new(),
    };
    let candidates = resolve_profile_candidates(&cat, &profile, &ctx, &store)
        .await
        .expect("the fallback model resolves");
    assert_eq!(candidates.len(), 1);
    assert_eq!(candidates[0].triple.model_id, "claude-opus-4-8");

    // Every model unresolvable → fail-closed, not an empty Ok.
    let dead = InferenceProfile {
        workspace_id: "ws".into(),
        primary: profile_candidate(
            "no-such-model",
            CredentialBinding::Exact {
                credential_source_id: CredentialSourceId(good.clone()),
            },
        ),
        fallbacks: vec![profile_candidate(
            "also-missing",
            CredentialBinding::Exact {
                credential_source_id: CredentialSourceId(good.clone()),
            },
        )],
        disabled_endpoint_ids: Vec::new(),
    };
    let err = resolve_profile_candidates(&cat, &dead, &ctx, &store)
        .await
        .unwrap_err();
    assert!(matches!(err, ResolveError::ModelUnresolved(_)));
}

/// A catalog offering two distinct models on the same endpoint, so a profile axis
/// can carry two resolvable candidates.
async fn two_model_catalog() -> ProviderCatalog {
    let repo = InMemoryCatalogRepo::new();
    repo.put_provider(Provider {
        id: ProviderId::new("anthropic"),
        slug: "anthropic".into(),
        display_name: "Anthropic".into(),
        version: 1,
    })
    .await
    .unwrap();
    repo.put_endpoint(ProtocolEndpoint {
        workspace_id: None,
        id: ProtocolEndpointId::new("ep1"),
        provider_id: ProviderId::new("anthropic"),
        dialect: ApiDialect::AnthropicMessages,
        base_url: Some("https://api.anthropic.com/v1/".into()),
        timeout_secs: 300,
        display_name: "prod".into(),
        version: 1,
    })
    .await
    .unwrap();
    for model in ["claude-opus-4-8", "claude-haiku"] {
        repo.put_offering(Offering {
            model_id: model.into(),
            provider_id: ProviderId::new("anthropic"),
            protocol_endpoint_id: ProtocolEndpointId::new("ep1"),
            dialect: ApiDialect::AnthropicMessages,
            upstream_model: None,
            source: Default::default(),
            status: Default::default(),
            last_seen_at_unix_ms: None,
        })
        .await
        .unwrap();
    }
    repo.snapshot().await.unwrap()
}

#[tokio::test]
async fn profile_candidates_all_resolvable_preserve_axis_order() {
    // A4(a): every model in the axis resolves → one candidate each, in axis order.
    let store = InMemorySecretStore::new();
    let repo = InMemoryCredentialRepo::new();
    let good = enter(&store, &repo, "sk-good").await;
    let mut sources: HashMap<String, CredentialSource> = HashMap::new();
    sources.insert(
        good.clone(),
        repo.get(&CredentialSourceId(good.clone())).await.unwrap(),
    );
    let ctx = PoolCtx {
        sources,
        pool: CredentialPool {
            id: CredentialPoolId("unused".into()),
            workspace_id: "ws".into(),
            members: vec![],
            policy: SelectionPolicy::FirstHealthy,
        },
    };
    let profile = InferenceProfile {
        workspace_id: "ws".into(),
        primary: profile_candidate(
            "claude-opus-4-8",
            CredentialBinding::Exact {
                credential_source_id: CredentialSourceId(good.clone()),
            },
        ),
        fallbacks: vec![profile_candidate(
            "claude-haiku",
            CredentialBinding::Exact {
                credential_source_id: CredentialSourceId(good.clone()),
            },
        )],
        disabled_endpoint_ids: Vec::new(),
    };
    let candidates = resolve_profile_candidates(&two_model_catalog().await, &profile, &ctx, &store)
        .await
        .expect("both models resolve");
    let ids: Vec<_> = candidates
        .iter()
        .map(|c| c.triple.model_id.clone())
        .collect();
    assert_eq!(ids, vec!["claude-opus-4-8", "claude-haiku"]);
}

#[tokio::test]
async fn profile_candidates_mixed_keeps_only_the_resolvable_in_order() {
    // A4(d): a resolvable primary with an unresolvable fallback keeps the primary
    // (a per-candidate failure is non-terminal — unlike an MCP batch).
    let store = InMemorySecretStore::new();
    let repo = InMemoryCredentialRepo::new();
    let good = enter(&store, &repo, "sk-good").await;
    let mut sources: HashMap<String, CredentialSource> = HashMap::new();
    sources.insert(
        good.clone(),
        repo.get(&CredentialSourceId(good.clone())).await.unwrap(),
    );
    let ctx = PoolCtx {
        sources,
        pool: CredentialPool {
            id: CredentialPoolId("unused".into()),
            workspace_id: "ws".into(),
            members: vec![],
            policy: SelectionPolicy::FirstHealthy,
        },
    };
    let profile = InferenceProfile {
        workspace_id: "ws".into(),
        primary: profile_candidate(
            "claude-opus-4-8",
            CredentialBinding::Exact {
                credential_source_id: CredentialSourceId(good.clone()),
            },
        ),
        fallbacks: vec![profile_candidate(
            "no-such-model",
            CredentialBinding::Exact {
                credential_source_id: CredentialSourceId(good.clone()),
            },
        )],
        disabled_endpoint_ids: Vec::new(),
    };
    let candidates = resolve_profile_candidates(&two_model_catalog().await, &profile, &ctx, &store)
        .await
        .expect("the resolvable primary survives");
    assert_eq!(candidates.len(), 1);
    assert_eq!(candidates[0].triple.model_id, "claude-opus-4-8");
}

#[tokio::test]
async fn missing_pool_fails_closed() {
    let store = InMemorySecretStore::new();
    let ctx = PoolCtx {
        sources: HashMap::new(),
        pool: CredentialPool {
            id: CredentialPoolId("other".into()),
            workspace_id: "ws".into(),
            members: vec![],
            policy: SelectionPolicy::FirstHealthy,
        },
    };
    let err = resolve_inference(
        &catalog().await,
        "claude-opus-4-8",
        &CredentialBinding::OneOfCredentialPool {
            credential_pool_id: CredentialPoolId("pool1".into()),
        },
        &ctx,
        &store,
    )
    .await
    .expect_err("unknown pool");
    assert!(matches!(err, ResolveError::PoolMissing(_)));
}
