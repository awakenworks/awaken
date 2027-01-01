// @formal surface exclude=test_only
// @formal owner crates/apps/awaken-control/src/managed_agents.rs
// @formal reason: Regression for exact revision visibility and bounded publication reads.
use super::test_support::{create_params, plane_with_catalog, plane_with_store, update_params};
use super::*;
use awaken_agent_config::{
    ConfigStoreError, PublicationWrite, ScopedConfigRegistry, StoredPublication,
};
use awaken_config_store::SqliteConfigStore;
use std::sync::{
    Mutex,
    atomic::{AtomicBool, Ordering},
};

struct PublicationReadProbe {
    inner: Arc<SqliteConfigStore>,
    reads: Mutex<BTreeMap<String, usize>>,
    fail_publications: AtomicBool,
}

impl PublicationReadProbe {
    fn take_reads(&self) -> BTreeMap<String, usize> {
        std::mem::take(&mut *self.reads.lock().unwrap())
    }
}

#[async_trait::async_trait]
impl ScopedConfigRegistry for PublicationReadProbe {
    async fn list_config_scopes(&self) -> Result<Vec<ScopeId>, ConfigStoreError> {
        self.inner.list_config_scopes().await
    }
    async fn put_config_scoped(
        &self,
        scope: &ScopeId,
        config: &AgentConfig,
    ) -> Result<(), ConfigStoreError> {
        self.inner.put_config_scoped(scope, config).await
    }
    async fn get_config_scoped(
        &self,
        scope: &ScopeId,
        id: &str,
    ) -> Result<Option<AgentConfig>, ConfigStoreError> {
        self.inner.get_config_scoped(scope, id).await
    }
    async fn get_config_revision_scoped(
        &self,
        scope: &ScopeId,
        id: &str,
    ) -> Result<Option<AgentConfigRevision>, ConfigStoreError> {
        self.inner.get_config_revision_scoped(scope, id).await
    }
    async fn list_config_revisions_scoped(
        &self,
        scope: &ScopeId,
        id: &str,
    ) -> Result<Vec<AgentConfigRevision>, ConfigStoreError> {
        self.inner.list_config_revisions_scoped(scope, id).await
    }
    async fn list_configs_scoped(
        &self,
        scope: &ScopeId,
    ) -> Result<Vec<AgentConfig>, ConfigStoreError> {
        self.inner.list_configs_scoped(scope).await
    }
    async fn put_publication_if_source_current_scoped(
        &self,
        scope: &ScopeId,
        publication: &StoredPublication,
    ) -> Result<PublicationWrite, ConfigStoreError> {
        self.inner
            .put_publication_if_source_current_scoped(scope, publication)
            .await
    }
    async fn get_publication_scoped(
        &self,
        scope: &ScopeId,
        fingerprint: &str,
    ) -> Result<Option<StoredPublication>, ConfigStoreError> {
        self.inner.get_publication_scoped(scope, fingerprint).await
    }
    async fn list_published_scoped(
        &self,
        scope: &ScopeId,
    ) -> Result<Vec<StoredPublication>, ConfigStoreError> {
        *self
            .reads
            .lock()
            .unwrap()
            .entry(scope.0.clone())
            .or_default() += 1;
        if self.fail_publications.load(Ordering::SeqCst) {
            return Err(ConfigStoreError("publication read unavailable".into()));
        }
        self.inner.list_published_scoped(scope).await
    }
    async fn list_published_for_agent_scoped(
        &self,
        scope: &ScopeId,
        agent_id: &str,
    ) -> Result<Vec<StoredPublication>, ConfigStoreError> {
        *self
            .reads
            .lock()
            .unwrap()
            .entry(scope.0.clone())
            .or_default() += 1;
        if self.fail_publications.load(Ordering::SeqCst) {
            return Err(ConfigStoreError("publication read unavailable".into()));
        }
        self.inner
            .list_published_for_agent_scoped(scope, agent_id)
            .await
    }
}

#[test]
fn ordinary_and_governed_policy_views_share_frozen_source_projection() {
    // Decision table: V1 Auto/Profile + exact revision + valid frozen Native
    // refs -> full public provider/API/endpoint, not private account; V2 invalid
    // source refs -> Storage in both readers. V3 missing/stale publication ->
    // original Auto Invalid/Profile policy id; a newer draft is never pinned.
    // V4 authored Pinned remains intent. The original async read-probe test
    // owns publication-read bounds and storage faults; this is its pure mapper.
    use awaken_executable_agent_contract::CanonicalPublishedModelReferenceProjector;
    let projector = &CanonicalPublishedModelReferenceProjector;
    let clock = awaken_time::system_clock();
    let candidate = |route: &str| {
        awaken_runtime_contract::resolved::ResolvedModelCandidate::try_brokered_provider(
            awaken_runtime_contract::resolved::ModelBinding::parse(
                "private-account",
                "chat",
                "gateway",
            )
            .unwrap(),
            "public-vendor@2",
            route,
            "workspace",
            awaken_runtime_contract::InferenceEndpoint {
                adapter_kind: "openai".into(),
                api_dialect: "open_ai_chat".into(),
                base_url: "https://provider.example.invalid".into(),
                upstream_model: "chat".into(),
                processing_placement: None,
            },
        )
        .unwrap()
    };
    let publication = |route| {
        StoredPublication::published_at_revision(
            awaken_runtime_contract::ExecutableAgentSnapshot::builder("agent")
                .resolved_model(candidate(route))
                .build(),
            "agent",
            7,
            "workspace",
        )
    };
    let valid = publication("public-endpoint@4");
    let broken = publication("unowned-opaque-route");
    let public_id = "chat;provider=public-vendor;api=open_ai_chat;endpoint=public-endpoint";
    for selection in [
        ModelSelection::Auto,
        ModelSelection::Profile {
            profile_id: "policy".into(),
        },
    ] {
        let revision = AgentConfigRevision {
            config: AgentConfig {
                id: "agent".into(),
                model_binding: selection.clone(),
                ..Default::default()
            },
            revision: 7,
            created_at_unix_ms: Some(1_000),
            updated_at_unix_ms: Some(2_000),
        };
        let ordinary = project_revision_with_publication(
            revision.clone(),
            Some(&valid),
            clock.as_ref(),
            projector,
        )
        .unwrap();
        let governed = project_catalog_entry(
            awaken_agent_config::catalog_snapshot::AgentCatalogEntry {
                head: revision.clone(),
                published: None,
                publication: Some(valid.clone()),
            },
            clock.as_ref(),
            projector,
        )
        .unwrap();
        assert_eq!(ordinary.model.id, public_id, "V1");
        assert_eq!(
            serde_json::to_value(ordinary).unwrap(),
            serde_json::to_value(governed).unwrap(),
            "V1 same original DTO"
        );
        assert!(
            matches!(
                project_revision_with_publication(
                    revision.clone(),
                    Some(&broken),
                    clock.as_ref(),
                    projector
                ),
                Err(ManagedAgentError::Storage(_))
            ),
            "V2"
        );
        assert!(
            matches!(
                project_catalog_entry(
                    awaken_agent_config::catalog_snapshot::AgentCatalogEntry {
                        head: revision.clone(),
                        published: None,
                        publication: Some(broken.clone())
                    },
                    clock.as_ref(),
                    projector,
                ),
                Err(ManagedAgentError::Storage(_))
            ),
            "V2 governed"
        );
        let mut stale = broken.clone();
        stale.source_revision = 6;
        for receipt in [None, Some(&stale)] {
            let projected = project_revision_with_publication(
                revision.clone(),
                receipt,
                clock.as_ref(),
                projector,
            );
            if matches!(selection, ModelSelection::Auto) {
                assert!(
                    matches!(projected, Err(ManagedAgentError::Invalid(_))),
                    "V3"
                );
            } else {
                assert_eq!(projected.unwrap().model.id, "profile=policy", "V3");
            }
        }
    }
    let authored = AgentConfigRevision {
        config: AgentConfig {
            id: "agent".into(),
            model_binding: ModelSelection::pinned("authored", "model", "genai").unwrap(),
            ..Default::default()
        },
        revision: 7,
        created_at_unix_ms: Some(1_000),
        updated_at_unix_ms: Some(2_000),
    };
    assert_eq!(
        project_revision_with_publication(authored, Some(&valid), clock.as_ref(), projector)
            .unwrap()
            .model
            .id,
        "model;provider=authored",
        "V4"
    );
}

#[test]
fn a_non_model_primary_never_borrows_a_fallback_model_id() {
    // N1 a typed Remote primary has no local model; N2 a separate local model
    // exists in the snapshot's fallback vector. The primary view retains its
    // original executor-only representation, never the fallback's public ID.
    // This is projection evidence, not qualification of mixed-pool execution.
    use awaken_runtime_contract::resolved::{ModelBinding, ResolvedModelCandidate};
    let remote = ResolvedModelCandidate::try_remote(
        ModelBinding::parse("", "", "a2a:https://remote.example").unwrap(),
        "workspace",
        None,
        "security-v1",
    )
    .unwrap();
    let snapshot = awaken_runtime_contract::ExecutableAgentSnapshot::builder("agent")
        .resolved_model(remote)
        .resolved_model_candidates(vec![ResolvedModelCandidate::host(
            ModelBinding::parse("fallback", "fallback-model", "genai").unwrap(),
        )])
        .build();
    let publication = StoredPublication::published_at_revision(snapshot, "agent", 7, "workspace");
    let revision = AgentConfigRevision {
        config: AgentConfig {
            id: "agent".into(),
            model_binding: ModelSelection::Auto,
            ..Default::default()
        },
        revision: 7,
        created_at_unix_ms: Some(1_000),
        updated_at_unix_ms: Some(2_000),
    };
    assert_eq!(
        project_revision_with_publication(
            revision,
            Some(&publication),
            awaken_time::system_clock().as_ref(),
            &awaken_executable_agent_contract::CanonicalPublishedModelReferenceProjector,
        )
        .unwrap()
        .model
        .id,
        "executor=a2a:https://remote.example"
    );
}

#[tokio::test]
async fn managed_archive_projection_refusal_has_no_lifecycle_effect() {
    // Cause/effect graph: C1 a Config-authored current model has no Managed
    // representation (Auto or catalog Target); C2 the prior immutable
    // publication remains executable; C3 the request names another Workspace.
    // R1 C3 -> NotFound, no owner effect. R2 C1+C2 -> Invalid before any CAS or
    // withdrawal: exact authoring revision/config and executable registration
    // remain unchanged. A 400 after applying archive is not a refusal.
    // Valid Managed models and interrupted withdrawal/idempotent replay retain
    // coverage in managed_agent_archive_retains_immutable_publication (L1..L3).
    for model in [
        ModelSelection::Auto,
        serde_json::from_value(serde_json::json!({
            "mode": "target", "backend_ref": "genai",
            "target": {"model_id": "selected", "protocol_endpoint_id": "chat"}
        }))
        .unwrap(),
    ] {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("config.sqlite");
        let (plane, catalog) = plane_with_catalog(path.to_str().unwrap()).await;
        let repository = ConfigPlaneManagedAgentRepository::new(
            plane.clone(),
            "workspace-a",
            awaken_time::system_clock(),
        );
        let created = repository
            .create("workspace-a", create_params("published source"))
            .await
            .unwrap();
        let scope = ScopeId::from("workspace-a");
        let mut edited = plane
            .get_versioned(&scope, &created.id)
            .await
            .unwrap()
            .unwrap();
        edited.config.model_binding = model;
        plane
            .put_if_revision(&scope, &edited.config, edited.revision)
            .await
            .unwrap();
        let before = plane
            .get_versioned(&scope, &created.id)
            .await
            .unwrap()
            .unwrap();
        let fingerprint = catalog
            .current("workspace-a", &created.id)
            .unwrap()
            .snapshot
            .fingerprint;
        assert!(
            matches!(
                repository.archive("workspace-b", &created.id).await,
                Err(ManagedAgentError::NotFound)
            ),
            "R1 foreign Workspace"
        );
        assert!(
            matches!(
                repository.archive("workspace-a", &created.id).await,
                Err(ManagedAgentError::Invalid(_))
            ),
            "R2 unsupported projection"
        );
        let after = plane
            .get_versioned(&scope, &created.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(after.revision, before.revision, "R2 zero-write refusal");
        assert_eq!(after.config, before.config, "R2 exact config retained");
        assert_eq!(
            catalog
                .current("workspace-a", &created.id)
                .unwrap()
                .snapshot
                .fingerprint,
            fingerprint,
            "R2 executable registration retained"
        );
    }
}

#[tokio::test]
async fn immutable_agent_reads_do_not_repeat_published_table_loads() {
    // Cause/effect graph: growing immutable history H + requested revision V +
    // durable publication P + request scope S + store availability A determine
    // exact returned version, draft/tenant visibility, bounded reads, and error.
    // Rules (each operation starts a fresh request; no cross-request cache):
    // R1 H=2,V=1,P=yes,S=owner,A=yes => exact r1; one owner read, no unused
    // reserved read. R2 H=2,V=all/current/list,P=yes,S=owner => r1..r2/r2,
    // <=1 read per needed scope; the unpublished draft needs reserved fallback.
    // R3 V=3,P=no => NotFound; saving a draft cannot expose or hide r2.
    // R4 S=foreign => NotFound; no owner or reserved-scope read.
    // R5 A=no => Storage error; never an empty/successful response.
    // The probe wraps the real SQLite store. Publication-table read count is a
    // deterministic workload bound; elapsed-time assertions would be flaky and
    // could pass the 204-version incident on an unusually fast machine.
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("config.sqlite");
    let path = path.to_str().unwrap();
    let (authored, _) = plane_with_catalog(path).await;
    let writer = ConfigPlaneManagedAgentRepository::new(
        authored.clone(),
        "workspace-a",
        awaken_time::system_clock(),
    );
    let mut agent = writer
        .create("workspace-a", create_params("revision 1"))
        .await
        .unwrap();
    for revision in 2..=2 {
        let mut params = update_params(agent.version);
        params.name = Some(format!("revision {revision}"));
        agent = writer
            .update("workspace-a", &agent.id, params)
            .await
            .unwrap();
    }
    let scope = ScopeId::from("workspace-a");
    let mut draft = authored
        .get_versioned(&scope, &agent.id)
        .await
        .unwrap()
        .unwrap()
        .config;
    draft.name = Some("unpublished revision 3".into());
    authored.put_if_revision(&scope, &draft, 2).await.unwrap();
    let probe = Arc::new(PublicationReadProbe {
        inner: Arc::new(SqliteConfigStore::open(path).await.unwrap()),
        reads: Mutex::new(BTreeMap::new()),
        fail_publications: AtomicBool::new(false),
    });
    let (read_plane, _) = plane_with_store(probe.clone());
    let reader = ConfigPlaneManagedAgentRepository::new(
        read_plane,
        "workspace-a",
        awaken_time::system_clock(),
    );
    let expected_reads =
        BTreeMap::from([("workspace-a".into(), 1), (RESERVED_ADMIN_SCOPE.into(), 1)]);
    let exact = reader
        .retrieve("workspace-a", &agent.id, Some(1))
        .await
        .unwrap();
    assert_eq!(
        (exact.version, exact.name.as_str()),
        (1, "revision 1"),
        "R1 exact immutable version"
    );
    assert_eq!(
        probe.take_reads(),
        BTreeMap::from([("workspace-a".into(), 1)]),
        "R1 bounded publication reads"
    );
    // R6 native read retains exact visible publication r2 despite draft r3,
    // with one publication read per needed scope, no secrets or SDK wire change.
    let rows = reader
        .execution_evidence("workspace-a", None)
        .await
        .unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].agent_id, agent.id);
    assert_eq!(rows[0].version, 2);
    let execution = serde_json::to_value(rows[0].execution.as_ref().unwrap()).unwrap();
    assert_eq!(execution["backend_ref"], "genai");
    assert_eq!(execution["provisioning"], "provider");
    assert_eq!(execution.as_object().unwrap().len(), 3);
    assert_eq!(probe.take_reads(), expected_reads);
    // R7 selecting the older Project pin uses that same one lazy publication
    // view: one owning-scope read, no repeat Agent lookup or platform scan.
    let pinned = reader
        .execution_evidence("workspace-a", Some((&agent.id, 1)))
        .await
        .unwrap();
    assert_eq!(pinned[0].version, 1);
    assert_eq!(
        probe.take_reads(),
        BTreeMap::from([("workspace-a".into(), 1)])
    );
    assert!(
        serde_json::to_value(&exact)
            .unwrap()
            .get("execution")
            .is_none()
    );
    let versions = reader.versions("workspace-a", &agent.id).await.unwrap();
    assert_eq!(
        versions.iter().map(|v| v.version).collect::<Vec<_>>(),
        vec![1, 2],
        "R2 history excludes draft"
    );
    assert_eq!(probe.take_reads(), expected_reads, "R2 version list bound");
    assert_eq!(
        reader
            .retrieve("workspace-a", &agent.id, None)
            .await
            .unwrap()
            .version,
        2,
        "R2 current remains published r2"
    );
    assert_eq!(probe.take_reads(), expected_reads, "R2 current bound");
    let listed = reader
        .list("workspace-a", &AgentListParams::default())
        .await
        .unwrap();
    assert_eq!(
        listed.iter().map(|agent| agent.version).collect::<Vec<_>>(),
        vec![2],
        "R2 list excludes draft"
    );
    assert_eq!(probe.take_reads(), expected_reads, "R2 list bound");
    assert!(
        matches!(
            reader.retrieve("workspace-a", &agent.id, Some(3)).await,
            Err(ManagedAgentError::NotFound)
        ),
        "R3 exact draft remains hidden"
    );
    assert_eq!(
        probe.take_reads(),
        expected_reads,
        "R3 missing revision bound"
    );
    assert!(
        matches!(
            reader.retrieve("workspace-b", &agent.id, Some(1)).await,
            Err(ManagedAgentError::NotFound)
        ),
        "R4 foreign scope"
    );
    assert!(
        probe.take_reads().is_empty(),
        "R4 no publication read for absent scoped history"
    );
    probe.fail_publications.store(true, Ordering::SeqCst);
    assert!(
        matches!(
            reader.retrieve("workspace-a", &agent.id, Some(1)).await,
            Err(ManagedAgentError::Storage(_))
        ),
        "R5 fail closed"
    );
}

#[test]
fn protocol_endpoint_target_uses_frozen_publication_in_ordinary_and_governed_views() {
    // DT-MODEL-PROJ (Equivalence Partitioning + Decision Table):
    // Console UI model picker authors `ModelSelection::Target` with `protocol_endpoint_id: Some(...)`.
    // | Rule | ModelSelection                           | Publication state   | Expected Managed model.id               |
    // | T1   | Target(protocol_endpoint_id=Some)        | valid matched rev   | canonical published ref (both readers)  |
    // | T2   | Target(protocol_endpoint_id=Some)        | broken route        | Err(Storage) fail-closed                |
    // | T3   | Target(protocol_endpoint_id=Some)        | absent / stale rev  | Err(Invalid) fail-closed (no bare loss) |
    // | T4   | Target(protocol_endpoint_id=None)        | valid matched rev   | preserves authored wire target          |
    use awaken_executable_agent_contract::CanonicalPublishedModelReferenceProjector;
    let projector = &CanonicalPublishedModelReferenceProjector;
    let clock = awaken_time::system_clock();
    let candidate = |route: &str| {
        awaken_runtime_contract::resolved::ResolvedModelCandidate::try_brokered_provider(
            awaken_runtime_contract::resolved::ModelBinding::parse(
                "private-account",
                "deepseek-chat-byok",
                "genai",
            )
            .unwrap(),
            "anthropic@2",
            route,
            "workspace",
            awaken_runtime_contract::InferenceEndpoint {
                adapter_kind: "anthropic".into(),
                api_dialect: "anthropic_messages".into(),
                base_url: "https://provider.example.invalid".into(),
                upstream_model: "deepseek-chat-byok".into(),
                processing_placement: None,
            },
        )
        .unwrap()
    };
    let make_pub = |route| {
        StoredPublication::published_at_revision(
            awaken_runtime_contract::ExecutableAgentSnapshot::builder("ui-agent")
                .resolved_model(candidate(route))
                .build(),
            "ui-agent",
            3,
            "workspace",
        )
    };
    let valid = make_pub("ep-primary@1");
    let broken = make_pub("opaque-without-revision");
    let expected_public_id =
        "deepseek-chat-byok;provider=anthropic;api=anthropic_messages;endpoint=ep-primary";

    let ui_target: ModelSelection = serde_json::from_value(serde_json::json!({
        "mode": "target",
        "backend_ref": "genai",
        "target": {
            "model_id": "deepseek-chat-byok",
            "provider_id": "anthropic",
            "protocol_endpoint_id": "workspace:1:ws:anthropic.anthropic_messages",
            "api_dialect": "anthropic_messages"
        }
    }))
    .unwrap();
    let revision = AgentConfigRevision {
        config: AgentConfig {
            id: "ui-agent".into(),
            model_binding: ui_target,
            ..Default::default()
        },
        revision: 3,
        created_at_unix_ms: Some(1_000),
        updated_at_unix_ms: Some(2_000),
    };

    // T1: valid matched publication projects identically in ordinary and governed views
    let ordinary = project_revision_with_publication(
        revision.clone(),
        Some(&valid),
        clock.as_ref(),
        projector,
    )
    .unwrap();
    let governed = project_catalog_entry(
        awaken_agent_config::catalog_snapshot::AgentCatalogEntry {
            head: revision.clone(),
            published: None,
            publication: Some(valid.clone()),
        },
        clock.as_ref(),
        projector,
    )
    .unwrap();
    assert_eq!(ordinary.model.id, expected_public_id, "T1 ordinary");
    assert_eq!(governed.model.id, expected_public_id, "T1 governed");

    // T2: broken publication fails closed with Storage
    assert!(
        matches!(
            project_revision_with_publication(
                revision.clone(),
                Some(&broken),
                clock.as_ref(),
                projector
            ),
            Err(ManagedAgentError::Storage(_))
        ),
        "T2"
    );

    // T3: absent or stale publication fails closed with Invalid (never loses endpoint identity)
    let mut stale = valid.clone();
    stale.source_revision = 2;
    for receipt in [None, Some(&stale)] {
        assert!(
            matches!(
                project_revision_with_publication(
                    revision.clone(),
                    receipt,
                    clock.as_ref(),
                    projector
                ),
                Err(ManagedAgentError::Invalid(_))
            ),
            "T3"
        );
    }

    // T4: authored Managed Target without protocol_endpoint_id preserves its authored wire id
    let wire_target: ModelSelection = serde_json::from_value(serde_json::json!({
        "mode": "target",
        "backend_ref": "genai",
        "target": {
            "model_id": "deepseek-chat-byok",
            "provider_id": "anthropic",
            "api_dialect": "anthropic_messages"
        }
    }))
    .unwrap();
    let wire_revision = AgentConfigRevision {
        config: AgentConfig {
            id: "ui-agent".into(),
            model_binding: wire_target,
            ..Default::default()
        },
        revision: 3,
        created_at_unix_ms: Some(1_000),
        updated_at_unix_ms: Some(2_000),
    };
    assert_eq!(
        project_revision_with_publication(wire_revision, Some(&valid), clock.as_ref(), projector)
            .unwrap()
            .model
            .id,
        "deepseek-chat-byok;provider=anthropic;api=anthropic_messages",
        "T4 authored wire target preserved"
    );
}

#[tokio::test]
async fn list_excludes_archived_unprojectable_drafts_without_poisoning_workspace() {
    // Regression guard: an archived unpublished Auto draft in the same workspace must not
    // cause `GET /v1/agents?limit=100` (include_archived=false) to fail with HTTP 400.
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("config.sqlite");
    let (plane, _catalog) = plane_with_catalog(path.to_str().unwrap()).await;
    let repository = ConfigPlaneManagedAgentRepository::new(
        plane.clone(),
        "workspace-a",
        awaken_time::system_clock(),
    );

    let published = repository
        .create("workspace-a", create_params("healthy published agent"))
        .await
        .unwrap();
    let scope = ScopeId::from("workspace-a");
    let mut archived_auto = AgentConfig {
        id: "archived-auto-draft".into(),
        instructions: "draft".into(),
        model_binding: ModelSelection::Auto,
        ..Default::default()
    };
    archived_auto.name = Some("Archived Auto Draft".into());
    plane
        .put_if_revision(&scope, &archived_auto, 0)
        .await
        .unwrap();
    archived_auto.archived_at = Some("2026-12-30T00:00:00Z".into());
    plane
        .archive_if_revision(&scope, &archived_auto, 1)
        .await
        .unwrap();

    let listed = repository
        .list(
            "workspace-a",
            &AgentListParams {
                limit: Some(100),
                include_archived: false,
                ..Default::default()
            },
        )
        .await
        .expect("non-archived list must not be poisoned by archived unprojectable draft");
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].id, published.id);
}

#[test]
fn visible_managed_revision_typestate_enforces_filter_before_project() {
    let active = AgentConfigRevision {
        config: AgentConfig {
            id: "active-agent".into(),
            ..Default::default()
        },
        revision: 1,
        created_at_unix_ms: Some(1_000),
        updated_at_unix_ms: Some(1_000),
    };
    let archived = AgentConfigRevision {
        config: AgentConfig {
            id: "archived-agent".into(),
            archived_at: Some("2026-12-30T00:00:00Z".into()),
            model_binding: ModelSelection::Auto,
            ..Default::default()
        },
        revision: 2,
        created_at_unix_ms: Some(1_000),
        updated_at_unix_ms: Some(2_000),
    };

    assert!(VisibleManagedRevision::admit(active.clone(), false).is_some());
    assert!(VisibleManagedRevision::admit(active, true).is_some());
    assert!(VisibleManagedRevision::admit(archived.clone(), false).is_none());
    assert!(VisibleManagedRevision::admit(archived, true).is_some());
}
