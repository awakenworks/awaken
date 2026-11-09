//! Regression cut from MCP credential renewal after a Worker restart.
use super::*;
use awaken_agent_contract::credential::PlaintextBoundary;

fn claim(id: &str) -> McpRealizationClaim {
    McpRealizationClaim {
        realization_id: id.into(),
        runtime_incarnation: "worker-1".into(),
        lease_epoch: 1,
        lease_expires_at_unix_ms: 10_000,
        stage_idempotency_key: id.into(),
    }
}

#[test]
fn staging_never_restores_a_superseded_credential_pin() {
    // Cause graph: C1 older Active generation needs Worker recovery; C2 latest
    // desired generation pins the SAME source at a strictly greater revision;
    // C3 latest is Realizing/Failed; C4 an unrelated name needs recovery.
    // R1 no replacement -> recover current. R2 C2+Realizing -> only newer pin.
    // R3 C2+Failed -> the previous Active generation still requires Stage.
    // R4 anonymous, R5 same revision,
    // R6 different source -> ordinary atomic replacement retains both clients.
    // R7 C2+C4 -> retain the unrelated client. Exact pins, history and visibility
    // are unchanged. This proves aggregate selection, not material delivery.
    for (rule, replacement, next_source, next_revision, authenticated, other, expected) in [
        ("R1", None, "source", 1, true, false, vec![("browser", 1)]),
        (
            "R2",
            Some(McpAttachmentState::Realizing),
            "source",
            2,
            true,
            false,
            vec![("browser", 2)],
        ),
        (
            "R3",
            Some(McpAttachmentState::Failed),
            "source",
            2,
            true,
            false,
            vec![("browser", 1)],
        ),
        (
            "R4",
            Some(McpAttachmentState::Realizing),
            "source",
            1,
            false,
            false,
            vec![("browser", 1), ("browser", 2)],
        ),
        (
            "R5",
            Some(McpAttachmentState::Realizing),
            "source",
            1,
            true,
            false,
            vec![("browser", 1), ("browser", 2)],
        ),
        (
            "R6",
            Some(McpAttachmentState::Realizing),
            "other-source",
            2,
            true,
            false,
            vec![("browser", 1), ("browser", 2)],
        ),
        (
            "R7",
            Some(McpAttachmentState::Realizing),
            "source",
            2,
            true,
            true,
            vec![("browser", 2), ("search", 1)],
        ),
    ] {
        let holder = PlaintextHolder::new(PlaintextBoundary::Worker, "awaken.worker");
        let mut credential = tests::credential(holder.clone());
        credential.credential.id = "source".into();
        credential.credential.revision = 1;
        let original = tests::draft(
            "browser",
            "https://browser.example.test/mcp",
            authenticated.then_some(credential.clone()),
        );
        let mut set =
            SessionMcpAttachmentSet::from_initial(vec![original.clone()], Some(holder.clone()))
                .unwrap();
        let first = set.attachments[0].generation.clone();
        set.claim_realization(&first, claim("original")).unwrap();
        set.activate(&first, "original").unwrap();
        if let Some(state) = replacement {
            credential.credential.id = next_source.into();
            credential.credential.revision = next_revision;
            let mut next = McpAttachmentDraft {
                credential: authenticated.then_some(credential),
                ..original
            };
            if !authenticated || (next_source == "source" && next_revision == 1) {
                next.prompts_as_skills = !next.prompts_as_skills;
            }
            let mut drafts = vec![next];
            if other {
                drafts.push(tests::draft(
                    "search",
                    "https://search.example.test/mcp",
                    None,
                ));
            }
            let plan = set.request_full_replacement(drafts, Some(holder)).unwrap();
            for generation in plan.requested {
                let id = format!("new-{}", generation.attachment_id().0);
                set.claim_realization(&generation, claim(&id)).unwrap();
                if state == McpAttachmentState::Failed {
                    set.fail_realization(&generation, &id, "source refused")
                        .unwrap();
                }
                if other
                    && set
                        .attachments
                        .iter()
                        .any(|a| a.generation == generation && a.name == "search")
                {
                    set.activate(&generation, &id).unwrap();
                }
            }
        }
        assert_eq!(
            set.visible().iter().filter(|a| a.name == "browser").count(),
            1,
            "{rule}: selection does not mutate visibility"
        );
        assert_eq!(
            set.staging_attachments()
                .iter()
                .map(|a| (a.name.as_str(), a.generation.version()))
                .collect::<Vec<_>>(),
            expected,
            "{rule}: only a viable successor retires the credential predecessor",
        );
    }
}

#[test]
fn staging_requires_an_unpublished_realization_claim() {
    // Decision table: Requested -> no stage (claim must come first);
    // Realizing -> stage; Active/unacknowledged -> recover; Active/acknowledged
    // -> no stage. Failed and Draining have their own retry/cleanup commands.
    let mut set = SessionMcpAttachmentSet::from_initial(
        vec![tests::draft(
            "browser",
            "https://browser.example.test/mcp",
            None,
        )],
        None,
    )
    .unwrap();
    let generation = set.attachments[0].generation.clone();
    assert!(set.staging_attachments().is_empty(), "Requested");
    set.claim_realization(&generation, claim("stage")).unwrap();
    assert_eq!(set.staging_attachments().len(), 1, "Realizing");
    set.activate(&generation, "stage").unwrap();
    assert_eq!(set.staging_attachments().len(), 1, "Active/unacknowledged");
    set.acknowledge_publication(&generation, "stage").unwrap();
    assert!(set.staging_attachments().is_empty(), "Active/acknowledged");
    set.request_full_replacement(vec![], None).unwrap();
    assert!(set.staging_attachments().is_empty(), "Draining");
}

#[test]
fn staging_failed_rotation_retries_through_the_same_desired_set() {
    // Recovery cut: C1 old Active source1 is unacknowledged; C2 source2's
    // replacement failed; C3 ordinary exact desired-set retry. C1+C2 keeps
    // the existing Active Stage requirement. With C3, stage only the new
    // successor, activate it, and drain the old generation. Publication ACK
    // clears staging demand, with the failed generation retained as history.
    let holder = PlaintextHolder::new(PlaintextBoundary::Worker, "awaken.worker");
    let mut access = tests::credential(holder.clone());
    access.credential.revision = 1;
    let mut draft = tests::draft("browser", "https://browser.example.test/mcp", Some(access));
    let mut set =
        SessionMcpAttachmentSet::from_initial(vec![draft.clone()], Some(holder.clone())).unwrap();
    let old = set.attachments[0].generation.clone();
    set.claim_realization(&old, claim("old")).unwrap();
    set.activate(&old, "old").unwrap();
    draft.credential.as_mut().unwrap().credential.revision = 2;
    let failed = set
        .request_full_replacement(vec![draft.clone()], Some(holder.clone()))
        .unwrap()
        .requested
        .remove(0);
    set.claim_realization(&failed, claim("failed")).unwrap();
    set.fail_realization(&failed, "failed", "source refused")
        .unwrap();
    let stages = set.staging_attachments();
    assert_eq!(stages.len(), 1, "the failed successor preserves fallback");
    assert_eq!(stages[0].generation, old);
    let plan = set
        .request_full_replacement(vec![draft], Some(holder))
        .unwrap();
    assert_eq!(plan.requested.len(), 1, "one canonical retry");
    let next = &plan.requested[0];
    assert_eq!(next.version(), 3, "failed generation remains history");
    set.claim_realization(next, claim("retry")).unwrap();
    let stages = set.staging_attachments();
    assert_eq!(stages.len(), 1);
    assert_eq!(&stages[0].generation, next);
    assert_eq!(
        stages[0].credential.as_ref().unwrap().credential.revision,
        2
    );
    set.activate(next, "retry").unwrap();
    assert_eq!(set.attachments[0].state, McpAttachmentState::Draining);
    assert_eq!(set.attachments[1].state, McpAttachmentState::Failed);
    set.acknowledge_publication(next, "retry").unwrap();
    assert!(set.staging_attachments().is_empty(), "acknowledged retry");
}
