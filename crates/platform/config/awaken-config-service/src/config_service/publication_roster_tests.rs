//! Unversioned native roster regression through real publication/registration.
use super::*;
use awaken_agent_config::{MultiagentConfig, MultiagentTarget};

fn coordinator(id: &str, version: Option<u64>) -> AgentConfig {
    let mut config = agent_config(id);
    config.multiagent = Some(MultiagentConfig {
        agents: vec![MultiagentTarget::Agent {
            id: "specialist".into(),
            version,
        }],
    });
    config
}

async fn plane() -> (ConfigPlane, Arc<ExecutableAgentCatalog>) {
    let (service, catalog) = test_service_and_catalog();
    (
        ConfigPlane::new(
            Arc::new(service),
            Arc::new(SqliteConfigStore::open_in_memory().await.unwrap()),
            Arc::new(crate::tool_catalog::StaticToolCatalog(vec![
                ToolDescriptor::pinned(
                    "test",
                    "agent_run",
                    "Delegate",
                    serde_json::json!({"type":"object"}),
                )
                .with_kind(awaken_runtime_contract::resolved::ToolKind::AgentDelegation),
            ])),
        ),
        catalog,
    )
}

fn pinned(publication: &StoredPublication) -> Option<u64> {
    publication
        .snapshot
        .resolved_spec
        .plugin_config
        .agent
        .delegates[0]
        .source_revision
}

#[tokio::test]
async fn native_roster_freezes_published_child_in_preview_and_publication_not_a_newer_draft() {
    // CEG: C1 one child publication r1; C2 a newer unpublised draft r2;
    // C3 native unversioned coordinator; C4 validation/Preview/publication;
    // C5 later child publication r3; C6 explicit historical pin.
    // R1 C1+C2+C3+C4 -> exact child r1 in Preview AND durable snapshot AND
    // registered Session profile, source draft remains unversioned.
    // R2 same reviewed source/dependencies -> identical replay, no extra row.
    // R3 C5 -> prior snapshot stays r1; a new reviewed parent revision pins r3.
    // R4 C6 -> historical r1 is retained despite current child r3.
    // Constraint: assertions inspect production outputs, never the resolver's
    // loop or a duplicate mock catalog. No display configuration drives execution.
    let (plane, catalog) = plane().await;
    let workspace = scope("roster-owner");
    let mut child = agent_config("specialist");
    plane.put(&workspace, &child).await.unwrap();
    let child1 = plane.publish(&workspace, &child.id).await.unwrap();
    assert_eq!(child1.source_revision, 1);
    child.instructions = "A newer draft that has not been published".into();
    plane.put(&workspace, &child).await.unwrap();
    let mut parent = coordinator("coordinator", None);
    plane.put(&workspace, &parent).await.unwrap();
    plane.validate(&workspace, &parent).await.unwrap();
    let preview = coordinator("preview-coordinator", None);
    let snapshot = plane
        .preview_for_execution_workspace(
            &workspace,
            workspace.as_str(),
            &preview.id,
            &preview,
            AgentInputConfig {
                agent_id: preview.id.clone(),
                environment: None,
                inputs: vec![],
                revision: 0,
            },
        )
        .await
        .unwrap();
    assert_eq!(
        snapshot.resolved_spec.plugin_config.agent.delegates[0].source_revision,
        Some(1),
        "R1 Preview"
    );
    let original = plane.publish(&workspace, &parent.id).await.unwrap();
    assert_eq!(pinned(&original), Some(1), "R1 publication");
    assert_eq!(
        plane
            .get(&workspace, &parent.id)
            .await
            .unwrap()
            .unwrap()
            .multiagent,
        parent.multiagent,
        "R1 source policy retained"
    );
    assert_eq!(
        catalog
            .current(workspace.as_str(), &parent.id)
            .unwrap()
            .session_profile
            .delegates[0]
            .source_revision,
        Some(1),
        "R1 registration"
    );
    assert_eq!(
        plane
            .publish(&workspace, &parent.id)
            .await
            .unwrap()
            .fingerprint,
        original.fingerprint,
        "R2 replay"
    );
    assert_eq!(
        plane.publications(&workspace).await.unwrap().len(),
        2,
        "R2 no duplicate rows"
    );
    child.instructions = "A later published specialist".into();
    plane.put(&workspace, &child).await.unwrap();
    let child3 = plane.publish(&workspace, &child.id).await.unwrap();
    assert_eq!(child3.source_revision, 3);
    assert_eq!(
        pinned(
            &plane
                .publication(&workspace, &original.fingerprint)
                .await
                .unwrap()
                .unwrap()
        ),
        Some(1),
        "R3 old snapshot"
    );
    parent.instructions = "A newly reviewed coordinator revision".into();
    plane.put(&workspace, &parent).await.unwrap();
    assert_eq!(
        pinned(&plane.publish(&workspace, &parent.id).await.unwrap()),
        Some(3),
        "R3 new revision"
    );
    let explicit = coordinator("explicit-coordinator", Some(1));
    plane.put(&workspace, &explicit).await.unwrap();
    assert_eq!(
        pinned(&plane.publish(&workspace, &explicit.id).await.unwrap()),
        Some(1),
        "R4 explicit pin"
    );
}

#[tokio::test]
async fn unusable_unversioned_native_roster_fails_without_publication_or_registration() {
    // Decision table over independent failure causes:
    // U1 missing target; U2 same-scope draft only; U3 publication in another
    // authoring scope; U4 own authoring scope but foreign execution Workspace;
    // U5/U6 disabled/archived current target with retained published history;
    // U7 first entry resolves but a later entry is missing -> no partial effect.
    // Every row -> validate/Preview/publish refuse; original parent unchanged,
    // no parent publication or registration. A historical row is not readiness.
    for rule in [
        "missing",
        "draft_only",
        "foreign_scope",
        "foreign_execution",
        "disabled",
        "archived",
        "partial_roster",
    ] {
        let (plane, catalog) = plane().await;
        let owner = scope("roster-owner");
        let foreign = scope("roster-foreign");
        let mut child = agent_config("specialist");
        match rule {
            "missing" => {}
            "draft_only" => plane.put(&owner, &child).await.unwrap(),
            "foreign_scope" => {
                plane.put(&foreign, &child).await.unwrap();
                plane.publish(&foreign, &child.id).await.unwrap();
            }
            "foreign_execution" => {
                plane.put(&owner, &child).await.unwrap();
                plane
                    .publish_for_execution_workspace(&owner, foreign.as_str(), &child.id)
                    .await
                    .unwrap();
            }
            "partial_roster" => {
                plane.put(&owner, &child).await.unwrap();
                plane.publish(&owner, &child.id).await.unwrap();
            }
            "disabled" | "archived" => {
                plane.put(&owner, &child).await.unwrap();
                plane.publish(&owner, &child.id).await.unwrap();
                if rule == "disabled" {
                    child.disabled_at = Some("2026-10-27T00:00:00Z".into());
                } else {
                    child.archived_at = Some("2026-10-27T00:00:00Z".into());
                }
                // Seed the retained lifecycle input through the original
                // repository CAS. Lifecycle command admission is separately
                // tested; ordinary mutable authoring correctly refuses it.
                plane
                    .registry_for(&owner)
                    .put_config_if_revision(&child, 1)
                    .await
                    .unwrap();
            }
            _ => unreachable!(),
        }
        let mut parent = coordinator("refused-coordinator", None);
        if rule == "partial_roster" {
            parent
                .multiagent
                .as_mut()
                .unwrap()
                .agents
                .push(MultiagentTarget::Agent {
                    id: "missing-second-specialist".into(),
                    version: None,
                });
        }
        plane.put(&owner, &parent).await.unwrap();
        let before = plane.get(&owner, &parent.id).await.unwrap();
        let issue = plane.validate(&owner, &parent).await.unwrap_err();
        assert_eq!(issue.path, "multiagent", "{rule}");
        let mut preview = parent.clone();
        preview.id = "refused-preview".into();
        assert!(
            plane
                .preview_for_execution_workspace(
                    &owner,
                    owner.as_str(),
                    &preview.id,
                    &preview,
                    AgentInputConfig {
                        agent_id: preview.id.clone(),
                        environment: None,
                        inputs: vec![],
                        revision: 0
                    }
                )
                .await
                .is_err(),
            "{rule} Preview"
        );
        assert!(
            plane.publish(&owner, &parent.id).await.is_err(),
            "{rule} publish"
        );
        assert_eq!(
            plane.get(&owner, &parent.id).await.unwrap(),
            before,
            "{rule} source"
        );
        assert!(
            plane
                .publications(&owner)
                .await
                .unwrap()
                .iter()
                .all(|value| value.agent_id != parent.id),
            "{rule} durable state"
        );
        assert!(
            catalog.current(owner.as_str(), &parent.id).is_none(),
            "{rule} registration"
        );
        assert!(
            catalog.current(owner.as_str(), &preview.id).is_none(),
            "{rule} Preview registration"
        );
    }
}

#[tokio::test]
async fn roster_resolution_refuses_an_unwired_directory_but_does_not_read_it_for_exact_or_builtin_targets()
 {
    // D1 unversioned target + unwired directory and D1b wired read failure ->
    // typed storage refusal, never
    // interpreted as no models/agents. D2 explicit pin, D3 self, D4 advisor,
    // D5 no roster -> unchanged and no dependency read required. Constraints:
    // built-in entries are not named Agent publications; exact SDK-save pins
    // retain their already-authored semantics and are not reselected here.
    let workspace = scope("roster-owner");
    let mut pending = coordinator("pending", None);
    let before = pending.clone();
    let error =
        crate::publication::resolve_unpinned_roster(&FailingRegistry, &workspace, &mut pending)
            .await
            .unwrap_err();
    assert!(
        matches!(error, PublishError::Store(message) if message.contains("directory is unavailable"))
    );
    assert_eq!(pending, before);
    let unavailable = ScopedConfig::new(Arc::new(FailingScopedRegistry), workspace.clone());
    let error = crate::publication::resolve_unpinned_roster(&unavailable, &workspace, &mut pending)
        .await
        .unwrap_err();
    assert!(matches!(error, PublishError::Store(message) if message.contains("boom")));
    assert_eq!(pending, before);
    for mut config in [
        coordinator("explicit", Some(1)),
        AgentConfig {
            multiagent: Some(MultiagentConfig {
                agents: vec![MultiagentTarget::SelfReference],
            }),
            ..agent_config("self-owner")
        },
        AgentConfig {
            multiagent: Some(MultiagentConfig {
                agents: vec![MultiagentTarget::Advisor {
                    model: "claude-opus-5".into(),
                }],
            }),
            ..agent_config("advisor-owner")
        },
        agent_config("single"),
    ] {
        let before = config.clone();
        crate::publication::resolve_unpinned_roster(&FailingRegistry, &workspace, &mut config)
            .await
            .unwrap();
        assert_eq!(config, before);
    }
}
