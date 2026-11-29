//! Session update CAS and its original realization retry are one authority.
use super::*;
mod mcp_work_wake;

#[derive(Default)]
struct FailOnceMcpRealizer {
    stage_calls: AtomicUsize,
}

#[async_trait::async_trait]
impl McpAttachmentRealizer for FailOnceMcpRealizer {
    async fn stage_mcp_attachment(
        &self,
        request: crate::session_mcp::StageMcpAttachment,
    ) -> Result<crate::session_mcp::McpRealizationReceipt, RunError> {
        if self.stage_calls.fetch_add(1, Ordering::SeqCst) == 0 {
            return Err(RunError::unavailable("injected MCP stage outage"));
        }
        McpAttachmentRealizer::stage_mcp_attachment(&NoopMcpRealizer, request).await
    }

    async fn publish_mcp_generation(
        &self,
        generation: crate::session_mcp::McpGenerationRef,
    ) -> Result<(), RunError> {
        McpAttachmentRealizer::publish_mcp_generation(&NoopMcpRealizer, generation).await
    }

    async fn drain_mcp_generation(
        &self,
        generation: crate::session_mcp::McpGenerationRef,
    ) -> Result<(), RunError> {
        McpAttachmentRealizer::drain_mcp_generation(&NoopMcpRealizer, generation).await
    }
}

#[tokio::test]
async fn external_mcp_update_preserves_the_worker_lease_and_queues_the_same_root() {
    // Cause/effect graph: C1 an Idle, externally placed Session retains a live
    // registered Worker lease; C2 this Coordinator also has co-located roles;
    // C3 one MCP replacement commits; C4 its exact command is replayed.
    // E1 C1+C2+C3 persists the new desired generation without trying a local
    // realization or replacing the Worker's lease; E2 the SAME Session root
    // becomes Worker preparation work without creating a Run; E3 C4 retains
    // the command revision, generation and lease without another local effect.
    // Rules U1=C1+C2+C3=>E1+E2; U2=U1+C4=>E3. The existing mixed-update test
    // covers the co-located success/failure/replay rows over the same command.
    let id = SessionId::from("external-mcp-update");
    let repo = authority_repository("external MCP update repository").await;
    let mut root = persisted(id.as_str(), false, "idle");
    let awaken_session_configuration_contract::SessionBaselineState::Frozen(baseline) =
        &mut root.baseline
    else {
        panic!("frozen fixture");
    };
    baseline.runtime_placement = SessionRuntimePlacement::Worker;
    let lease = crate::session_resource::SessionRealizationLease {
        owner: "registered-worker".into(),
        runtime_incarnation: "registered-worker:1:boot".into(),
        epoch: 3,
        expires_at_unix_ms: u64::MAX,
    };
    root.realization = Some(lease.clone());
    create(repo.as_ref(), root).await;
    let local_effects = Arc::new(FailOnceMcpRealizer::default());
    let app = SessionApplicationBuilder::fixture(
        Arc::new(NoopRuntime),
        local_effects.clone(),
        crate::SessionPersistence::new(repo.clone(), awaken_time::system_clock()),
        Arc::new(RecordingEnvironmentSource::default()),
        {
            let probe = std::sync::Arc::new(crate::ExecutionObservationProbe::default());
            crate::SessionExecutionAdmission::new(probe.clone(), probe.clone(), probe)
        },
        Arc::new(awaken_ext_builtin_tools::WebToolConfigurationCompiler),
    )
    .build()
    .expect("valid co-located process fixture");
    let command = SessionUpdateCommand {
        title: None,
        metadata: None,
        budget: None,
        tools: None,
        mcp_update: Some(SessionMcpUpdate::PublicReplacement(vec![
            McpAttachmentCandidate {
                name: "docs".into(),
                target: McpAttachmentCandidateTarget::HttpUrl(
                    "https://docs.example.test/mcp".into(),
                ),
                prompts_as_skills: false,
                published_credential: None,
                origin: crate::session_mcp::McpAttachmentOrigin::Session,
            },
        ])),
        idempotency_key: Some("external-update-key".into()),
        request_fingerprint: awaken_agent_contract::stable_fingerprint(&(
            "external-mcp-update-v1",
            id.as_str(),
        )),
        if_match: None,
    };
    let first = app
        .update_commands
        .update_session(&id, command.clone())
        .await
        .expect("U1 external desired state awaits its registered Worker");
    assert!(first.command_applied, "U1/E1");
    assert_eq!(first.session.realization.as_ref(), Some(&lease), "U1/E1");
    assert_eq!(local_effects.stage_calls.load(Ordering::SeqCst), 0, "U1/E1");
    assert!(
        first.session.is_run_free_preparation_candidate(),
        "U1/E2 pending MCP is root-owned Worker preparation"
    );
    let replay = app
        .update_commands
        .update_session(&id, command)
        .await
        .expect("U2 exact replay retains pending preparation");
    assert!(!replay.command_applied, "U2/E3");
    assert_eq!(replay.command_revision, first.command_revision, "U2/E3");
    assert_eq!(replay.session.mcp, first.session.mcp, "U2/E3");
    assert_eq!(replay.session.realization.as_ref(), Some(&lease), "U2/E3");
    assert_eq!(local_effects.stage_calls.load(Ordering::SeqCst), 0, "U2/E3");
}

#[tokio::test]
async fn mixed_update_commits_one_receipted_root_before_realization_and_replays_the_effect() {
    // Cause/effect graph: C1 one command mixes title, metadata, budget, and MCP
    // Agent desired state; C2 its root CAS and durable command receipt commit;
    // C3 MCP realization succeeds or fails retryably; C4 the caller replays the
    // exact command after C3 failure. Effects: E1 every desired field and MCP
    // generation share the single next root revision named by the receipt; E2 a
    // C3 failure is ProjectionAfterCommit carrying that complete committed
    // outcome; E3 C4 keeps the original command revision and allocates exactly
    // the aggregate-owned N+1 recovery generation, then realizes durable truth
    // without re-authoring any public field.
    // Constraint: normalization is pure before C2; no title/metadata/budget or
    // MCP intent may commit through an independent command mutation.
    // Refactoring coverage: preparing the MCP replacement borrows this same
    // aggregate; M1's single revision/receipt assertions prove preparation adds
    // no commit, and M2 proves it is not repeated after a committed command.
    //
    // | Rule | C1 | C2 | C3 | C4 | Effect |
    // |---|---|---|---|---|---|
    // | M1 | yes | commits | retryable failure | no | E1 + E2 |
    // | M2 | same command | already committed | succeeds | exact | E3 |
    let session_id = "mixed-update-one-root";
    let repo = authority_repository("mixed update repository").await;
    let mut session = persisted(session_id, false, "idle");
    session.budget = awaken_session_contract::SessionBudgetState::Active {
        max_list_cost_minor: 10,
        consumed_numerator: 0,
        usage_cursor: Default::default(),
        snapshot: awaken_session_contract::ManagedListPriceSnapshot {
            snapshot_id: "mixed-prices-v1".into(),
            version: 1,
            effective_at_unix_ms: 1,
            arithmetic_version: 1,
            model_rates: Default::default(),
            runtime_rates: Default::default(),
            fingerprint: "mixed-prices-v1-fingerprint".into(),
        },
        reach_transitions: Vec::new(),
    };
    create(repo.as_ref(), session).await;
    let before = repo
        .get(&SessionId::from(session_id))
        .await
        .expect("initial mixed Session");
    let command_revision = awaken_session_types::SessionRevision(
        before
            .revision
            .0
            .checked_add(1)
            .expect("test command revision"),
    );
    let realizer = Arc::new(FailOnceMcpRealizer::default());
    let app = SessionApplicationBuilder::fixture(
        Arc::new(NoopRuntime),
        realizer.clone(),
        crate::SessionPersistence::new(repo.clone(), awaken_time::system_clock()),
        Arc::new(RecordingEnvironmentSource::default()),
        {
            let probe = std::sync::Arc::new(crate::ExecutionObservationProbe::default());
            crate::SessionExecutionAdmission::new(probe.clone(), probe.clone(), probe)
        },
        Arc::new(awaken_ext_builtin_tools::WebToolConfigurationCompiler),
    )
    .build()
    .expect("valid fixture Session application");
    let idempotency_key = "mixed-update-key";
    let command = SessionUpdateCommand {
        title: Some(SessionFieldUpdate::Replace("one root".into())),
        metadata: Some(SessionMetadataUpdate::Patch(
            std::collections::BTreeMap::from([("owner".into(), Some("session".into()))]),
        )),
        budget: Some(SessionFieldUpdate::Replace(20)),
        tools: None,
        mcp_update: Some(SessionMcpUpdate::PublicReplacement(vec![
            McpAttachmentCandidate {
                name: "docs".into(),
                target: McpAttachmentCandidateTarget::HttpUrl(
                    "https://docs.example.test/mcp".into(),
                ),
                prompts_as_skills: false,
                published_credential: None,
                origin: crate::session_mcp::McpAttachmentOrigin::Session,
            },
        ])),
        idempotency_key: Some(idempotency_key.into()),
        request_fingerprint: awaken_agent_contract::stable_fingerprint(&(
            "mixed-update-one-root-v1",
            session_id,
        )),
        if_match: None,
    };

    let (committed, failure) = match app
        .update_commands
        .update_session(&SessionId::from(session_id), command.clone())
        .await
    {
        Err(SessionUpdateError::ProjectionAfterCommit { outcome, source }) => (*outcome, source),
        other => panic!("M1/E2 expected committed realization failure, got {other:?}"),
    };
    assert_eq!(
        failure.kind,
        awaken_runtime_contract::runs::RunErrorKind::Unavailable,
        "M1/E2"
    );
    assert_eq!(committed.command_revision, command_revision, "M1/E1");
    assert!(committed.command_applied, "M1/E1");
    assert_eq!(
        [
            committed.changes.title(),
            committed.changes.metadata(),
            committed.changes.tools(),
            committed.changes.mcp(),
            committed.changes.budget(),
        ],
        [true, true, false, true, true],
        "M1/E1 complete mixed command"
    );
    assert_eq!(
        committed.session.revision, command_revision,
        "M1/E1 one command CAS"
    );
    assert_eq!(
        committed.session.title.as_deref(),
        Some("one root"),
        "M1/E1"
    );
    assert_eq!(
        committed.session.metadata.get("owner").map(String::as_str),
        Some("session"),
        "M1/E1"
    );
    assert_eq!(
        committed.session.budget.max_list_cost_minor(),
        Some(20),
        "M1/E1"
    );
    assert_eq!(
        committed.session.mcp.desired_attachments().len(),
        1,
        "M1/E1"
    );

    let receipt_key = format!(
        "managed:update-command:{session_id}:{}",
        SessionUpdateCommands::update_operation_id(session_id, idempotency_key)
    );
    let receipt = repo
        .idempotency_receipt(&SessionId::from(session_id), &receipt_key)
        .await
        .expect("M1 receipt read")
        .expect("M1 durable command receipt");
    assert_eq!(receipt.committed_revision, command_revision, "M1/E1");
    let durable_after_failure = repo
        .get(&SessionId::from(session_id))
        .await
        .expect("M1 durable mixed truth");
    assert_eq!(
        durable_after_failure.title.as_deref(),
        Some("one root"),
        "M1/E2"
    );
    assert_eq!(
        durable_after_failure.budget.max_list_cost_minor(),
        Some(20),
        "M1/E2"
    );
    assert_eq!(realizer.stage_calls.load(Ordering::SeqCst), 1, "M1/E2");
    // The effect was Unavailable, not terminal: the common budget keeps the
    // logical MCP generation Realizing while closing only this physical lease.
    // Exact command replay must recover that SAME desired generation under a
    // successor claim, without inventing another failed configuration version.
    let pending = durable_after_failure.mcp.desired_attachments();
    assert_eq!(pending.len(), 1, "M1/E2 one desired generation");
    assert_eq!(
        pending[0].state,
        crate::session_mcp::McpAttachmentState::Realizing,
        "M1/E2 transient remains pending"
    );
    let pending_generation = pending[0].generation.clone();
    let old_claim = pending[0].realization.clone().unwrap();
    assert_eq!(
        durable_after_failure
            .realization
            .as_ref()
            .unwrap()
            .expires_at_unix_ms,
        0,
        "M1/E2 exact failed lease closed"
    );

    let replayed = app
        .update_commands
        .update_session(&SessionId::from(session_id), command)
        .await
        .expect("M2 exact replay repairs realization");
    assert!(!replayed.command_applied, "M2/E3");
    assert_eq!(replayed.command_revision, command_revision, "M2/E3");
    assert_eq!(replayed.changes, SessionUpdateChanges::default(), "M2/E3");
    assert_eq!(replayed.session.title.as_deref(), Some("one root"), "M2/E3");
    assert_eq!(
        replayed.session.budget.max_list_cost_minor(),
        Some(20),
        "M2/E3"
    );
    let desired = replayed.session.mcp.desired_attachments();
    assert_eq!(desired.len(), 1, "M2/E3");
    assert_eq!(
        replayed.session.mcp.attachments.len(),
        1,
        "M2/E3 one retained transient generation, no redundant failed version"
    );
    assert_eq!(
        desired[0].generation.version(),
        1,
        "M2/E3 a transient attempt does not become a new logical version"
    );
    assert_eq!(
        desired[0].state,
        crate::session_mcp::McpAttachmentState::Active,
        "M2/E3"
    );
    assert!(desired[0].publication_acknowledged, "M2/E3");
    assert_eq!(
        desired[0].generation, pending_generation,
        "M2/E3 immutable definition preserved"
    );
    assert!(
        desired[0].realization.as_ref().unwrap().lease_epoch > old_claim.lease_epoch,
        "M2/E3 fresh physical authority"
    );
    assert_ne!(
        desired[0].realization.as_ref().unwrap().realization_id,
        old_claim.realization_id,
        "M2/E3 old closed attempt cannot reopen"
    );
    assert_eq!(realizer.stage_calls.load(Ordering::SeqCst), 2, "M2/E3");
    assert_eq!(
        repo.idempotency_receipt(&SessionId::from(session_id), &receipt_key)
            .await
            .expect("M2 receipt read")
            .expect("M2 durable command receipt")
            .committed_revision,
        command_revision,
        "M2/E3 receipt remains the original command CAS"
    );
}

const RENEWAL_SOURCE: &str = "unkeyed-renewal-source";

fn renewal_access(
    revision: u64,
    holder: &awaken_agent_contract::credential::PlaintextHolder,
) -> awaken_agent_contract::credential::CredentialAccess {
    use awaken_agent_contract::{
        credential::CredentialAccess, credential::CredentialExecutionPolicy,
        credential::CredentialMaterialSource, credential::CredentialRef,
        credential::CredentialUsage, credential::ModelExposurePolicy,
    };
    CredentialAccess::new(
        CredentialRef {
            id: RENEWAL_SOURCE.into(),
            revision,
        },
        CredentialMaterialSource::ControlPlaneReference,
        CredentialUsage::HttpHeader {
            name: "authorization".into(),
            scheme: Some("Bearer".into()),
        },
        CredentialExecutionPolicy::exact(holder.clone(), ModelExposurePolicy::VirtualOnly),
    )
}

struct RenewedMcpCredentialSource;

#[async_trait::async_trait]
impl awaken_credential_contract::SessionCredentialPinSource for RenewedMcpCredentialSource {
    async fn credential_access_for_source(
        &self,
        _: &awaken_credential_contract::CredentialSourceId,
        _: &str,
        _: awaken_credential_contract::SessionCredentialAccessRequest,
    ) -> Result<awaken_agent_contract::credential::CredentialAccess, String> {
        unreachable!("MCP renewal must use its existing MCP credential role")
    }
}

#[async_trait::async_trait]
impl awaken_credential_contract::SessionCredentialSource for RenewedMcpCredentialSource {
    fn prepare_pin_source(
        self: std::sync::Arc<Self>,
        resource: Option<std::sync::Arc<dyn std::any::Any + Send + Sync>>,
    ) -> Result<std::sync::Arc<dyn awaken_credential_contract::SessionCredentialPinSource>, String>
    {
        if resource.is_some() {
            return Err("fixture has no retained credential source".into());
        }
        Ok(self)
    }

    async fn has_vault(&self, _: &str, _: &str) -> Result<bool, String> {
        unreachable!("the explicit credential pin does not discover Vaults")
    }

    async fn mcp_credential_source_for_url(
        &self,
        _: &str,
        _: &[String],
        _: &str,
    ) -> Result<Option<awaken_credential_contract::CredentialSourceId>, String> {
        unreachable!("the explicit pin must not fall back to URL discovery")
    }

    async fn mcp_access_for_source(
        &self,
        source: &awaken_credential_contract::CredentialSourceId,
        workspace: &str,
        target: &McpTarget,
        holder: &awaken_agent_contract::credential::PlaintextHolder,
        binding: &awaken_credential_contract::CredentialMaterialBinding,
    ) -> Result<awaken_agent_contract::credential::CredentialAccess, String> {
        assert_eq!(source.0, RENEWAL_SOURCE);
        assert_eq!(target.http_url(), Some("https://docs.example.test/mcp"));
        let usage = awaken_agent_contract::credential::CredentialUsage::HttpHeader {
            name: "authorization".into(),
            scheme: Some("Bearer".into()),
        };
        assert_eq!(
            binding,
            &awaken_credential_contract::CredentialMaterialBinding::for_target(
                workspace, target, &usage,
            )
        );
        Ok(renewal_access(4, holder))
    }
}

async fn assert_unkeyed_credential_renewal(legacy: bool) {
    // C1 fresh accepted versus genuinely absent legacy history; C2 only the
    // exact credential revision changes; C3 no idempotency key and no authoring
    // field change. Both rows must commit through the application before any
    // realization, retaining identical Agent/history values. Replacing the
    // mcp_changed commit predicate with changes.mcp() must fail these rows;
    // command_record.is_some() cannot conceal that regression here.
    let id = format!("unkeyed-credential-renewal-{legacy}");
    let repo = authority_repository("unkeyed renewal SQLite repository").await;
    let original = persisted(&id, false, "idle");
    let baseline = original.frozen_baseline().unwrap().clone();
    let holder = baseline
        .environment
        .credential_realization
        .mcp_holder
        .clone();
    let target = McpTarget::parse_http("https://docs.example.test/mcp").unwrap();
    let mcp = crate::session_mcp::SessionMcpAttachmentSet::from_initial(
        vec![
            awaken_session_configuration_contract::mcp::McpAttachmentDraft {
                name: "docs".into(),
                target: target.clone(),
                prompts_as_skills: false,
                credential: Some(renewal_access(3, &holder)),
                origin: crate::session_mcp::McpAttachmentOrigin::Session,
            },
        ],
        Some(holder),
    )
    .unwrap();
    let mut root =
        awaken_session_contract::SessionAggregate::try_from(PersistedSession::frozen_with_budget(
            &id,
            baseline.clone(),
            original.resources,
            mcp,
            original.title,
            original.metadata,
            original.tools,
            original.budget,
        ))
        .unwrap();
    let mut configuration = crate::agent_configuration::agent_configuration_from_profile(
        &baseline.agent_id,
        awaken_executable_agent_contract::ExecutableAgentSessionProfile {
            source_revision: baseline.agent_revision.unwrap_or(0),
            model: Some(baseline.model.clone()),
            ..Default::default()
        },
    );
    if let Some(selected) = &baseline.model_override {
        configuration.model.inference = selected.inference.clone();
        configuration.model.source =
            awaken_session_configuration_contract::SessionModelSource::Override;
    }
    root.record_initial_agent_configuration(Box::new(configuration))
        .unwrap();
    let mut session = root.into_snapshot();
    session.execution = SessionExecutionState::Idle;
    if legacy {
        let mut wire = serde_json::to_value(session).unwrap();
        for field in ["initial_agent_configuration", "update_history"] {
            wire.as_object_mut().unwrap().remove(field);
        }
        session = serde_json::from_value(wire).unwrap();
    }
    create(repo.as_ref(), session).await;
    let session_id = SessionId::from(id.as_str());
    let before = repo.get(&session_id).await.unwrap();
    assert_eq!(
        awaken_session_contract::SessionUpdateHistory::agent_configuration(&before).is_some(),
        !legacy,
    );
    let generation_before = before.mcp.desired_attachments()[0].generation.version();
    let mut app = SessionApplicationBuilder::fixture(
        Arc::new(NoopRuntime),
        Arc::new(NoopMcpRealizer),
        crate::SessionPersistence::new(repo.clone(), awaken_time::system_clock()),
        Arc::new(RecordingEnvironmentSource::default()),
        {
            let probe = std::sync::Arc::new(crate::ExecutionObservationProbe::default());
            crate::SessionExecutionAdmission::new(probe.clone(), probe.clone(), probe)
        },
        Arc::new(awaken_ext_builtin_tools::WebToolConfigurationCompiler),
    )
    .build()
    .unwrap();
    app.set_credential_source(Arc::new(RenewedMcpCredentialSource));
    let outcome = app
        .update_commands
        .update_session(
            &session_id,
            SessionUpdateCommand {
                title: None,
                metadata: None,
                budget: None,
                tools: None,
                mcp_update: Some(SessionMcpUpdate::CredentialLifecycle {
                    source_id: RENEWAL_SOURCE.into(),
                    revoked: false,
                    candidates: vec![McpAttachmentCandidate {
                        name: "docs".into(),
                        target: McpAttachmentCandidateTarget::Normalized(target),
                        prompts_as_skills: false,
                        published_credential: Some((RENEWAL_SOURCE.into(), 4)),
                        origin: crate::session_mcp::McpAttachmentOrigin::Session,
                    }],
                }),
                idempotency_key: None,
                request_fingerprint: "unkeyed-credential-revision-4".into(),
                if_match: Some(before.revision),
            },
        )
        .await
        .expect("credential-only update commits through its application owner");
    assert_eq!(outcome.changes, SessionUpdateChanges::default());
    assert!(outcome.command_applied);
    assert_eq!(
        outcome.command_revision.0,
        before.revision.0 + 1,
        "credential-only command must commit before realization"
    );
    let after = repo.get(&session_id).await.unwrap();
    let desired = after.mcp.desired_attachments();
    assert_eq!(desired.len(), 1);
    let pin = desired[0].credential.as_ref().unwrap();
    assert_eq!(pin.credential.id, RENEWAL_SOURCE);
    assert_eq!(
        pin.credential.revision, 4,
        "actual durable credential advance"
    );
    assert!(desired[0].generation.version() > generation_before);
    assert_ne!(
        after.mcp.desired_fingerprint,
        before.mcp.desired_fingerprint
    );
    assert_eq!(
        after.configured_mcp_servers(),
        before.configured_mcp_servers()
    );
    assert_eq!(
        awaken_session_contract::SessionUpdateHistory::for_session(&after),
        awaken_session_contract::SessionUpdateHistory::for_session(&before),
    );
    assert_eq!(
        awaken_session_contract::SessionUpdateHistory::agent_configuration(&after),
        awaken_session_contract::SessionUpdateHistory::agent_configuration(&before),
    );
}

#[tokio::test]
async fn credential_renewal_without_idempotency_commits_operational_mcp_without_agent_fact() {
    assert_unkeyed_credential_renewal(false).await;
}

#[tokio::test]
async fn legacy_credential_renewal_without_idempotency_commits_operational_mcp_without_agent_fact()
{
    assert_unkeyed_credential_renewal(true).await;
}

/// A Vault double whose OAuth refresh published `successor` of the pinned
/// revision 3 (or nothing): the only receipt the adoption may follow.
struct RefreshedMcpCredentialSource {
    successor: Option<u64>,
}

#[async_trait::async_trait]
impl awaken_credential_contract::SessionCredentialPinSource for RefreshedMcpCredentialSource {
    async fn credential_access_for_source(
        &self,
        _: &awaken_credential_contract::CredentialSourceId,
        _: &str,
        _: awaken_credential_contract::SessionCredentialAccessRequest,
    ) -> Result<awaken_agent_contract::credential::CredentialAccess, String> {
        unreachable!("MCP adoption uses the MCP credential role")
    }
}

#[async_trait::async_trait]
impl awaken_credential_contract::SessionCredentialSource for RefreshedMcpCredentialSource {
    fn prepare_pin_source(
        self: std::sync::Arc<Self>,
        resource: Option<std::sync::Arc<dyn std::any::Any + Send + Sync>>,
    ) -> Result<std::sync::Arc<dyn awaken_credential_contract::SessionCredentialPinSource>, String>
    {
        // Same inert pin-only boundary as the existing renewal fixture: this
        // MCP adoption recorder has no retained resource/PG qualification.
        if resource.is_some() {
            return Err("fixture has no retained credential source".into());
        }
        Ok(self)
    }

    async fn has_vault(&self, _: &str, _: &str) -> Result<bool, String> {
        unreachable!("an exact pin never discovers Vaults")
    }

    async fn mcp_credential_source_for_url(
        &self,
        _: &str,
        _: &[String],
        _: &str,
    ) -> Result<Option<awaken_credential_contract::CredentialSourceId>, String> {
        unreachable!("an exact pin never falls back to URL discovery")
    }

    async fn mcp_access_for_source(
        &self,
        source: &awaken_credential_contract::CredentialSourceId,
        _: &str,
        _: &McpTarget,
        holder: &awaken_agent_contract::credential::PlaintextHolder,
        _: &awaken_credential_contract::CredentialMaterialBinding,
    ) -> Result<awaken_agent_contract::credential::CredentialAccess, String> {
        assert_eq!(source.0, RENEWAL_SOURCE);
        Ok(renewal_access(
            self.successor
                .expect("only an adopted successor is re-pinned"),
            holder,
        ))
    }

    async fn refresh_successor(
        &self,
        _: &str,
        pinned: &awaken_agent_contract::credential::CredentialRef,
    ) -> Result<Option<u64>, String> {
        assert_eq!(pinned.id, RENEWAL_SOURCE);
        Ok(self.successor.filter(|_| pinned.revision == 3))
    }
}

#[tokio::test]
async fn a_new_realization_adopts_exactly_the_refresh_successor_of_each_mcp_pin() {
    // Causes: C1 the Vault's refresh receipt names the pin (3 -> 4) or none;
    // C2 the ordinary pass begins a new lease or continues a live one;
    // C3 the Environment is ordinary or closed Restoring. P5 supplies a
    // legitimate registered Worker and a live exact lease, so refusal cannot
    // hide an erroneous credential refresh on the closed continuation path.
    // Effects: E1 the begin's root CAS re-pins the attachment to exactly 4
    // through a new MCP generation, so the directive stages the successor;
    // E2 the pin and generation stay unchanged; E3 repeated Restore admission
    // leaves the entire root unchanged. P5's credentialed pin and Some(4) distinguish it from
    // empty-MCP continuation cases and expose removal of the ordinary guard.
    //
    // | Rule | receipt | live lease | Environment | effect |
    // |---|---|---|---|---|
    // | P3 | 3 -> 4 | no | ordinary | E1 |
    // | P3c | 3 -> 4 | yes | ordinary | E1 |
    // | P4 | none | no | ordinary | E2 (later Stage refuses stale pin) |
    // | P5 | 3 -> 4 | yes | Restoring | E2 + E3 |
    // Unexpired Hibernated Begin refusal and unchanged Root are already owned
    // by assignment_begin_tests::begin_refusals_change_nothing (B1 continuation).
    // P5 uses the original begin_restore command, then its first legal Begin
    // admits the pending target before the before-snapshot. Released zero-I/O
    // remains owned by worker_protocol W4/W8.
    for (rule, successor, continuation, closed) in [
        ("P3", Some(4), false, false),
        ("P3c", Some(4), true, false),
        ("P4", None, false, false),
        ("P5", Some(4), true, true),
    ] {
        let id = format!("refresh-adoption-{rule}");
        let repo = authority_repository("refresh adoption SQLite repository").await;
        let original = if closed {
            crate::tests::continuation::hibernated_session(&id, u64::MAX)
        } else {
            persisted(&id, false, "idle")
        };
        let closed_environment = closed.then(|| original.environment.clone());
        let baseline = original.frozen_baseline().unwrap().clone();
        let holder = baseline
            .environment
            .credential_realization
            .mcp_holder
            .clone();
        let target = McpTarget::parse_http("https://docs.example.test/mcp").unwrap();
        let mcp = crate::session_mcp::SessionMcpAttachmentSet::from_initial(
            vec![
                awaken_session_configuration_contract::mcp::McpAttachmentDraft {
                    name: "docs".into(),
                    target,
                    prompts_as_skills: false,
                    credential: Some(renewal_access(3, &holder)),
                    origin: crate::session_mcp::McpAttachmentOrigin::Session,
                },
            ],
            Some(holder),
        )
        .unwrap();
        let mut session = PersistedSession::frozen_with_budget(
            &id,
            baseline,
            original.resources,
            mcp,
            original.title,
            original.metadata,
            original.tools,
            original.budget,
        );
        session.execution = SessionExecutionState::Idle;
        let target = awaken_session_execution_contract::SessionRealizationTarget {
            owner: "worker".into(),
            runtime_incarnation: if closed { "worker:1:boot" } else { "worker/1" }.into(),
            lease_expires_at_unix_ms: u64::MAX,
            reassign_existing_lease: false,
        };
        if let Some(environment) = closed_environment {
            session.environment = environment;
            session.realization = Some(crate::session_resource::SessionRealizationLease {
                owner: target.owner.clone(),
                runtime_incarnation: target.runtime_incarnation.clone(),
                epoch: 4,
                expires_at_unix_ms: target.lease_expires_at_unix_ms,
            });
            let mut aggregate = awaken_session_contract::SessionAggregate::try_from(session)
                .expect("P5 original Hibernated aggregate");
            aggregate
                .environment()
                .begin_restore(
                    "workspace",
                    awaken_time::WallClockExt::now_ms(awaken_time::system_clock().as_ref()),
                )
                .expect("P5 original restore-intent command");
            session = aggregate.into_snapshot();
        }
        create(repo.as_ref(), session).await;
        let session_id = SessionId::from(id.as_str());
        let workers = Arc::new(RecordingWorkerObservations::default());
        if closed {
            let mut manifest = terminal_cleanup_manifest();
            manifest
                .capabilities
                .insert(awaken_worker_contract::SESSION_ENVIRONMENT_CONTINUATION_CAPABILITY.into());
            manifest
                .checkpoint_formats
                .insert("awaken-fs-tar-v1".into());
            workers.replace(vec![terminal_cleanup_worker(&target, manifest)]);
        }
        let mut app = SessionApplicationBuilder::fixture(
            Arc::new(NoopRuntime),
            Arc::new(NoopMcpRealizer),
            crate::SessionPersistence::new(repo.clone(), awaken_time::system_clock()),
            Arc::new(RecordingEnvironmentSource::default()),
            {
                let probe = std::sync::Arc::new(crate::ExecutionObservationProbe::default());
                crate::SessionExecutionAdmission::new(probe.clone(), workers, probe)
            },
            Arc::new(awaken_ext_builtin_tools::WebToolConfigurationCompiler),
        )
        .build()
        .unwrap();
        app.set_credential_source(Arc::new(RefreshedMcpCredentialSource { successor }));
        let begin = |app: &crate::SessionApplication| {
            let request = awaken_session_execution_contract::BeginSessionRealization {
                expected_resources: None,
                session_id: id.as_str().into(),
                target: target.clone(),
            };
            let realizations = app.realizations.clone();
            async move {
                awaken_session_execution_contract::SessionRealizationControl::begin_session_realization(
                    realizations.as_ref(),
                    request,
                )
                .await
            }
        };
        if continuation {
            // A live lease already owns this realization before the refresh.
            app.set_credential_source(Arc::new(RefreshedMcpCredentialSource { successor: None }));
            begin(&app)
                .await
                .unwrap_or_else(|error| panic!("{rule} first begin: {error:?}"));
            app.set_credential_source(Arc::new(RefreshedMcpCredentialSource { successor }));
        }
        let before = repo.get(&session_id).await.unwrap();
        let generation_before = before.mcp.desired_attachments()[0].generation.clone();
        let directive = begin(&app)
            .await
            .unwrap_or_else(|error| panic!("{rule} begin: {error:?}"));
        let after = repo.get(&session_id).await.unwrap();
        if closed {
            assert_eq!(
                directive.action,
                awaken_session_execution_contract::SessionRealizationAction::Continue {
                    instruction: awaken_session_contract::SessionEnvironmentInstruction::Restore,
                },
                "P5 closed restore owns no ordinary realization effects"
            );
            assert_eq!(
                after, before,
                "P5 no root CAS, credential or generation mutation"
            );
            assert_eq!(
                after.mcp.desired_attachments()[0]
                    .credential
                    .as_ref()
                    .unwrap()
                    .credential
                    .revision,
                3,
                "P5 retain frozen pin"
            );
            assert_eq!(
                after.mcp.desired_attachments()[0].generation,
                generation_before,
                "P5 retain generation"
            );
            continue;
        }
        let desired = after.mcp.desired_attachments();
        assert_eq!(desired.len(), 1, "{rule}");
        let pin = desired[0].credential.as_ref().unwrap();
        assert_eq!(pin.credential.id, RENEWAL_SOURCE, "{rule}");
        if successor.is_some() {
            assert_eq!(pin.credential.revision, 4, "{rule} exactly the successor");
            assert_ne!(
                desired[0].generation, generation_before,
                "{rule} a new generation stages the successor"
            );
            assert_eq!(
                after.configured_mcp_servers(),
                before.configured_mcp_servers(),
                "{rule} topology unchanged"
            );
        } else {
            assert_eq!(pin.credential.revision, 3, "{rule} the pin stays");
            assert_eq!(desired[0].generation, generation_before, "{rule}");
        }
    }
}
