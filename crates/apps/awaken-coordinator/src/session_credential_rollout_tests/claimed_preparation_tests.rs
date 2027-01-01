//! Root/Dispatch SQLite conformance for the claimed preparation boundary.
//! Physical MCP receipts are an explicit fixture; the phase reducer and both
//! persistence owners remain real. This is not deployment acceptance evidence.

use super::*;
use awaken_credential_contract::ManagedCredentialRolloutTarget as _;
use awaken_dispatch_contract::{
    DispatchClaims as _, DispatchCommitAuthority as _, DispatchEnqueue as _, DispatchExecution as _,
};
use awaken_session_execution_contract::{
    ClaimedSessionCredentialPreparationContext, SessionRealizationControl as _,
};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

struct ExpiringSource;

#[async_trait::async_trait]
impl awaken_credential_contract::SessionCredentialPinSource for ExpiringSource {
    async fn credential_access_for_source(
        &self,
        id: &awaken_credential_contract::CredentialSourceId,
        workspace: &str,
        request: awaken_credential_contract::SessionCredentialAccessRequest,
    ) -> Result<awaken_agent_contract::credential::CredentialAccess, String> {
        awaken_credential_contract::SessionCredentialPinSource::credential_access_for_source(
            &RolloutCredentialSource,
            id,
            workspace,
            request,
        )
        .await
    }
}

#[async_trait::async_trait]
impl awaken_credential_contract::SessionCredentialSource for ExpiringSource {
    fn prepare_pin_source(
        self: std::sync::Arc<Self>,
        resource: Option<std::sync::Arc<dyn std::any::Any + Send + Sync>>,
    ) -> Result<std::sync::Arc<dyn awaken_credential_contract::SessionCredentialPinSource>, String>
    {
        // Pin-only access was always the canonical inert rollout role. Its
        // existing selector rejects retained input; ordinary MCP selection
        // below keeps this fixture's unchanged 40_000ms expiry decorator.
        awaken_credential_contract::SessionCredentialSource::prepare_pin_source(
            std::sync::Arc::new(RolloutCredentialSource),
            resource,
        )
    }
    async fn has_vault(&self, workspace: &str, id: &str) -> Result<bool, String> {
        RolloutCredentialSource.has_vault(workspace, id).await
    }
    async fn mcp_credential_source_for_url(
        &self,
        workspace: &str,
        vaults: &[String],
        url: &str,
    ) -> Result<Option<awaken_credential_contract::CredentialSourceId>, String> {
        RolloutCredentialSource
            .mcp_credential_source_for_url(workspace, vaults, url)
            .await
    }
    async fn mcp_access_for_source(
        &self,
        id: &awaken_credential_contract::CredentialSourceId,
        workspace: &str,
        target: &awaken_agent_contract::McpTarget,
        holder: &awaken_agent_contract::credential::PlaintextHolder,
        binding: &awaken_credential_contract::CredentialMaterialBinding,
    ) -> Result<awaken_agent_contract::credential::CredentialAccess, String> {
        Ok(RolloutCredentialSource
            .mcp_access_for_source(id, workspace, target, holder, binding)
            .await?
            .with_expiry(40_000))
    }
}

/// Owns a real SQLite exact-row exclusion. No bool or timer impersonates a
/// stopped predecessor; the original locked physical slot is checked each time.
struct SqlitePreparation<'a> {
    commit: &'a dyn awaken_session_execution_contract::SessionRootCommit,
    guard: Mutex<awaken_dispatch_contract::CommitEpochGuard>,
    request: awaken_dispatch_contract::RunDispatch,
    claim: awaken_worker_contract::RunClaim,
    work: awaken_session_application_contract::SessionWorkAuthorityReceipt,
}

#[async_trait::async_trait]
impl ClaimedSessionCredentialPreparationContext for SqlitePreparation<'_> {
    fn root_commit<'a>(
        &'a self,
        _original: &'a dyn awaken_session_execution_contract::SessionRootCommit,
    ) -> &'a dyn awaken_session_execution_contract::SessionRootCommit {
        self.commit
    }

    async fn validate_root_revision(
        &self,
        id: &SessionId,
        revision: awaken_session_types::SessionRevision,
    ) -> Result<bool, awaken_session_execution_contract::SessionMutationError> {
        self.commit.validate(id, revision).await
    }
    fn claim(&self) -> &awaken_worker_contract::RunClaim {
        &self.claim
    }
    fn session_id(&self) -> &str {
        &self.request.session_thread_id().0
    }
    fn thread_id(&self) -> &awaken_agent_contract::ThreadId {
        self.request.thread_id()
    }
    fn activation(&self) -> &awaken_runtime_contract::activation::RunActivation {
        &self.request.activation
    }
    fn execution_scope(&self) -> Option<&awaken_agent_contract::ExecutionScopeRef> {
        self.request.execution_scope.as_ref()
    }
    fn session_work_authority(
        &self,
    ) -> &awaken_session_application_contract::SessionWorkAuthorityReceipt {
        &self.work
    }
    fn verify_at(
        &self,
        now: u64,
    ) -> Result<(), awaken_session_execution_contract::SessionRealizationControlFailure> {
        use awaken_session_execution_contract::SessionRealizationControlFailure as Failure;
        let guard = self.guard.lock().unwrap();
        assert_eq!(guard.request(), &self.request);
        if !guard.is_live_at(now) || guard.cancellation_requested() {
            return Err(Failure::StaleOwnership);
        }
        if !guard.permits_settlement() {
            return Err(Failure::NotReady);
        }
        Ok(())
    }
}

/// Records the original Root boundary while the real SQLite Dispatch guard is held.
struct RecordingRootCommit<'a> {
    original: &'a dyn awaken_session_execution_contract::SessionRootCommit,
    reject: AtomicBool,
    runtime_failure: Mutex<Option<awaken_runtime_contract::runs::RunErrorKind>>,
    commits: AtomicUsize,
    validations: AtomicUsize,
}

impl RecordingRootCommit<'_> {
    fn refuse(&self) -> Result<(), awaken_session_execution_contract::SessionMutationError> {
        if self.reject.load(Ordering::SeqCst) {
            return Err(
                awaken_session_execution_contract::SessionRealizationControlFailure::StaleOwnership
                    .into(),
            );
        }
        match *self.runtime_failure.lock().unwrap() {
            Some(kind) => Err(
                awaken_session_execution_contract::SessionMutationError::admission(
                    awaken_runtime_contract::runs::RunError {
                        kind,
                        code: "fixture_root_admission".into(),
                        message: "original Root admission fixture refusal".into(),
                    },
                ),
            ),
            None => Ok(()),
        }
    }
}

#[async_trait::async_trait]
impl awaken_session_execution_contract::SessionRootCommit for RecordingRootCommit<'_> {
    async fn validate_claim(
        &self,
    ) -> Result<(), awaken_session_execution_contract::SessionMutationError> {
        self.original.validate_claim().await
    }

    async fn commit(
        &self,
        owner_scope: &str,
        mutation: awaken_session_contract::SessionMutation,
    ) -> Result<
        awaken_session_contract::SessionMutationResult,
        awaken_session_execution_contract::SessionMutationError,
    > {
        self.commits.fetch_add(1, Ordering::SeqCst);
        self.refuse()?;
        self.original.commit(owner_scope, mutation).await
    }

    async fn validate(
        &self,
        session_id: &SessionId,
        revision: awaken_session_types::SessionRevision,
    ) -> Result<bool, awaken_session_execution_contract::SessionMutationError> {
        self.validations.fetch_add(1, Ordering::SeqCst);
        self.refuse()?;
        self.original.validate(session_id, revision).await
    }
}

#[tokio::test]
async fn claimed_busy_credential_rotation_reaches_exact_ack_and_blocks_peer_activity() {
    use awaken_session_configuration_contract::mcp::McpAttachmentState;
    use awaken_session_execution_contract::{
        AcknowledgeSessionRealization, ActivateSessionRealization, BeginSessionRealization,
        SessionRealizationAction,
    };
    // Root and repair share the same parent Session but retain different raw
    // Run/Thread identities. Expired v1 must advance through the same phase
    // owner, never by blessing a Requested pin as adoption.
    for (case, repair) in [
        ("root", false),
        ("repair", true),
        ("failed_replay", false),
        ("peer", false),
        ("unknown", false),
        ("foreign_run", false),
        ("physical", false),
        ("predecessor", false),
        ("expired", false),
        ("cas_denied", false),
        ("runtime_unavailable", false),
        ("runtime_invalid", false),
        ("runtime_conflict", false),
    ] {
        let clock = Arc::new(awaken_lease_testkit::ManualClock::new(1_000));
        let repo: Arc<dyn awaken_session_application::SessionStore> =
            Arc::new(ephemeral_session_repo().await);
        let session_id = SessionId::from("preparing");
        let mut activation = awaken_dispatch_testkit::worker_http::activation("claimed-credential");
        activation.run_id = awaken_agent_contract::RunId("current-run".into());
        activation.thread_id = awaken_agent_contract::ThreadId(
            if repair { "repair-thread" } else { "preparing" }.into(),
        );
        let mut dto = awaken_protocol_managed_testkit::preparing_session_with_mcp_source(false);
        dto.mcp.attachments[0]
            .credential
            .as_mut()
            .unwrap()
            .expires_at_unix_ms = Some(900);
        let mut root = awaken_session_contract::SessionAggregate::try_from(dto).unwrap();
        root.assignment()
            .begin(
                awaken_session_contract::SessionRealizationBeginRequest::new(
                    "workspace-a",
                    "worker",
                    "worker/boot",
                    100_000,
                    false,
                    None,
                ),
                1_000,
            )
            .unwrap();
        let old = root.mcp.attachments[0].clone();
        let realization_id = old.realization.as_ref().unwrap().realization_id.clone();
        root.mcp()
            .activate(&old.generation, &realization_id)
            .unwrap();
        root.mcp()
            .acknowledge_publication(&old.generation, &realization_id)
            .unwrap();
        root.activity().realization_ready(1_000).unwrap();
        assert_eq!(
            root.activity().open(
                None,
                false,
                false,
                1_000,
                0,
                Some((
                    "current-operation",
                    &activation.thread_id,
                    &activation.run_id
                ))
            ),
            awaken_session_contract::SessionActivityAdmissionPlan::Open(1)
        );
        if case == "peer" {
            assert_eq!(
                root.activity().open(
                    None,
                    false,
                    false,
                    1_000,
                    0,
                    Some((
                        "peer",
                        &awaken_agent_contract::ThreadId("peer".into()),
                        &awaken_agent_contract::RunId("peer".into())
                    ))
                ),
                awaken_session_contract::SessionActivityAdmissionPlan::Open(2)
            );
        }
        let mut dto = root.into_snapshot();
        if case == "unknown" {
            let mut wire = serde_json::to_value(dto).unwrap();
            wire.as_object_mut().unwrap().remove("run_activities");
            dto = serde_json::from_value(wire).unwrap();
        }
        create_session_fixture(repo.as_ref(), "workspace-a", dto).await;
        let runtime = Arc::new(RehydrateFake::default());
        let managed = Arc::new(
            awaken_protocol_managed_testkit::managed_state_from_parts(
                runtime.clone(),
                Some(runtime),
                repo.clone(),
                awaken_protocol_managed_testkit::environment_fixture(clock.clone()).execution,
                clock.clone(),
                Arc::new(awaken_ext_builtin_tools::WebToolConfigurationCompiler),
            )
            .with_credential_source(Arc::new(ExpiringSource)),
        );
        let app = managed.session_application();
        let target = SessionCredentialRolloutAdoption::over_managed(&app, &managed);
        let event = rollout_event(
            "claimed-current",
            2,
            awaken_credential_contract::ManagedCredentialOperation::Update,
        );
        let before = repo.get(&session_id).await.unwrap();
        assert_eq!(
            target.rollout(&event).await.unwrap(),
            awaken_credential_contract::ManagedCredentialAdoptionProgress::Pending
        );
        assert_eq!(
            repo.get(&session_id).await.unwrap(),
            before,
            "ordinary busy rule is retained"
        );
        let queue = awaken_dispatch_store::open_sqlite_dispatch_store_in_memory(clock.clone())
            .await
            .unwrap();
        let mut request = awaken_dispatch_contract::RunDispatch::new(activation.clone());
        if case == "foreign_run" {
            request.activation.run_id = awaken_agent_contract::RunId("another-run".into());
        }
        if repair {
            request.session_thread_id =
                Some(awaken_agent_contract::ThreadId(session_id.to_string()));
        }
        queue.enqueue(request).await.unwrap();
        let mut claimed = queue
            .claim("worker/boot", 10_000, &Default::default())
            .await
            .unwrap()
            .unwrap();
        if case == "physical" || case == "predecessor" {
            let first = awaken_worker_contract::RunClaim::from(&claimed.lease);
            assert_eq!(
                queue.begin_attempt(&first, None).await.unwrap(),
                awaken_dispatch_contract::AttemptAdmission::Applied
            );
            if case == "predecessor" {
                clock.set(11_000);
                claimed = queue
                    .claim("replacement/boot", 10_000, &Default::default())
                    .await
                    .unwrap()
                    .unwrap();
            }
        }
        if case == "expired" {
            clock.set(11_000);
        }
        let claim = awaken_worker_contract::RunClaim::from(&claimed.lease);
        let work = awaken_session_application_contract::acquire_session_work_receipt(
            app.work_assignments().as_ref(),
            &session_id,
            &claim.owner,
            awaken_session_application_contract::SessionWorkAcquisition::RealizationRenewal,
        )
        .await
        .unwrap()
        .unwrap();
        let gate = RecordingRootCommit {
            original: app.mutations(),
            reject: AtomicBool::new(case == "cas_denied"),
            runtime_failure: Mutex::new(match case {
                "runtime_unavailable" => {
                    Some(awaken_runtime_contract::runs::RunErrorKind::Unavailable)
                }
                "runtime_invalid" => Some(awaken_runtime_contract::runs::RunErrorKind::BadRequest),
                "runtime_conflict" => Some(awaken_runtime_contract::runs::RunErrorKind::Conflict),
                _ => None,
            }),
            commits: AtomicUsize::new(0),
            validations: AtomicUsize::new(0),
        };
        let context = SqlitePreparation {
            commit: &gate,
            request: claimed.request,
            guard: Mutex::new(queue.lock_commit_epoch(&claim).await.unwrap().unwrap()),
            claim,
            work,
        };
        let scoped = target.for_claimed_preparation(&context);
        assert_eq!(
            scoped.rollout(&event).await.unwrap(),
            awaken_credential_contract::ManagedCredentialAdoptionProgress::Pending
        );
        if !matches!(case, "root" | "repair" | "failed_replay") {
            assert_eq!(
                repo.get(&session_id).await.unwrap(),
                before,
                "{case}: no desired update without native authority"
            );
            assert_eq!(
                scoped.outcome(),
                Some(Err(
                    if matches!(case, "expired" | "cas_denied" | "runtime_unavailable") {
                        crate::ClaimedCredentialPreparationFailure::Unavailable
                    } else if matches!(
                        case,
                        "unknown" | "foreign_run" | "runtime_invalid" | "runtime_conflict"
                    ) {
                        crate::ClaimedCredentialPreparationFailure::Invalid
                    } else {
                        crate::ClaimedCredentialPreparationFailure::NotReady
                    }
                )),
                "{case}: typed failure survives Vault Pending"
            );
            if matches!(
                case,
                "cas_denied" | "runtime_unavailable" | "runtime_invalid" | "runtime_conflict"
            ) {
                assert_eq!(
                    gate.commits.load(Ordering::SeqCst),
                    1,
                    "typed admission refusal is not retried as a CAS conflict"
                );
            }
            context.guard.into_inner().unwrap().release().await.unwrap();
            continue;
        }
        assert_eq!(
            scoped.outcome(),
            Some(Ok(
                crate::ClaimedCredentialPreparationProgress::DesiredCommitted
            ))
        );
        let pending = repo.get(&session_id).await.unwrap();
        let first_commit_count = gate.commits.load(Ordering::SeqCst);
        assert!(
            first_commit_count > 0,
            "desired update uses selected final Root CAS"
        );
        assert!(
            gate.validations.load(Ordering::SeqCst) > 0,
            "result validates current Root revision"
        );
        gate.reject.store(true, Ordering::SeqCst);
        assert_eq!(
            scoped.rollout(&event).await.unwrap(),
            awaken_credential_contract::ManagedCredentialAdoptionProgress::Pending
        );
        assert_eq!(
            scoped.outcome(),
            Some(Err(crate::ClaimedCredentialPreparationFailure::Unavailable)),
            "receipt/no-change result keeps typed final admission refusal"
        );
        assert_eq!(repo.get(&session_id).await.unwrap(), pending);
        assert_eq!(
            gate.commits.load(Ordering::SeqCst),
            first_commit_count,
            "receipt replay cannot write before its current-revision check"
        );
        gate.reject.store(false, Ordering::SeqCst);
        assert_eq!(
            scoped.rollout(&event).await.unwrap(),
            awaken_credential_contract::ManagedCredentialAdoptionProgress::Pending
        );
        assert_eq!(
            repo.get(&session_id).await.unwrap(),
            pending,
            "exact duplicate preserves desired generation and original receipt"
        );
        let desired = pending.mcp.desired_attachments()[0];
        assert_eq!(desired.state, McpAttachmentState::Requested);
        assert_eq!(desired.credential.as_ref().unwrap().credential.revision, 2);
        assert_eq!(
            desired.credential.as_ref().unwrap().expires_at_unix_ms,
            Some(40_000)
        );
        assert_eq!(
            pending.active_activity_epochs,
            before.active_activity_epochs
        );
        assert_eq!(pending.run_activities(), before.run_activities());
        let mut peer = awaken_session_contract::SessionAggregate::try_from(pending).unwrap();
        assert_eq!(
            peer.activity().open(
                None,
                false,
                false,
                1_000,
                0,
                Some((
                    "peer",
                    &awaken_agent_contract::ThreadId("peer".into()),
                    &awaken_agent_contract::RunId("peer".into())
                ))
            ),
            awaken_session_contract::SessionActivityAdmissionPlan::NotReady
        );
        let control = app.realizations();
        let mut directive = control
            .begin_claimed_session_realization(
                &context,
                BeginSessionRealization {
                    session_id: session_id.clone(),
                    expected_resources: None,
                    target: awaken_session_execution_contract::SessionRealizationTarget {
                        owner: "worker".into(),
                        runtime_incarnation: "worker/boot".into(),
                        lease_expires_at_unix_ms: 100_000,
                        reassign_existing_lease: false,
                    },
                },
            )
            .await
            .unwrap();
        if case == "failed_replay" {
            // Fail the MCP generation through its aggregate law while the
            // original current Run remains nonterminal. Terminal Session failure
            // has a separate owner and correctly removes it from adoption.
            let SessionRealizationAction::Stage { mcp_stages, .. } = &directive.action else {
                panic!("fixture needs the issued MCP generation");
            };
            let stage = &mcp_stages[0];
            let mut failed_root = awaken_session_contract::SessionAggregate::try_from(
                repo.get(&session_id).await.unwrap(),
            )
            .unwrap();
            let failed_generation = failed_root.mcp.desired_attachments()[0].generation.clone();
            failed_root
                .mcp()
                .fail_realization(
                    &failed_generation,
                    &stage.realization_id,
                    "permanent fixture MCP failure",
                )
                .unwrap();
            let failed_commit = app
                .mutations()
                .commit_session_snapshot_with_outcome(
                    "workspace-a",
                    failed_root,
                    "fixture-failed-mcp-generation",
                    Vec::new(),
                )
                .await
                .unwrap();
            assert!(failed_commit.transitioned());
            let failed = repo.get(&session_id).await.unwrap();
            assert_eq!(
                failed.mcp.desired_attachments()[0].state,
                McpAttachmentState::Failed
            );
            let commits_before = gate.commits.load(Ordering::SeqCst);
            gate.reject.store(true, Ordering::SeqCst);
            assert_eq!(
                scoped.rollout(&event).await.unwrap(),
                awaken_credential_contract::ManagedCredentialAdoptionProgress::Pending
            );
            assert_eq!(
                scoped.outcome(),
                Some(Err(crate::ClaimedCredentialPreparationFailure::Unavailable)),
                "retry-generation CAS preserves final admission failure"
            );
            assert_eq!(
                gate.commits.load(Ordering::SeqCst),
                commits_before + 1,
                "retry-generation uses the original final gate once"
            );
            assert_eq!(repo.get(&session_id).await.unwrap(), failed);
            gate.reject.store(false, Ordering::SeqCst);
            assert_eq!(
                scoped.rollout(&event).await.unwrap(),
                awaken_credential_contract::ManagedCredentialAdoptionProgress::Pending
            );
            let retried = repo.get(&session_id).await.unwrap();
            assert!(
                retried.mcp.desired_attachments()[0].generation.version()
                    > failed.mcp.desired_attachments()[0].generation.version()
            );
            assert_eq!(
                retried.mcp.desired_attachments()[0]
                    .credential
                    .as_ref()
                    .unwrap()
                    .credential
                    .revision,
                2
            );
            directive = control
                .begin_claimed_session_realization(
                    &context,
                    BeginSessionRealization {
                        session_id: session_id.clone(),
                        expected_resources: None,
                        target: awaken_session_execution_contract::SessionRealizationTarget {
                            owner: "worker".into(),
                            runtime_incarnation: "worker/boot".into(),
                            lease_expires_at_unix_ms: 100_000,
                            reassign_existing_lease: false,
                        },
                    },
                )
                .await
                .unwrap();
        }
        let SessionRealizationAction::Stage { mcp_stages, .. } = directive.action else {
            panic!("new exact credential needs Stage")
        };
        assert_eq!(mcp_stages.len(), 1);
        let stage = &mcp_stages[0];
        assert_eq!(stage.credential.as_ref().unwrap().credential.revision, 2);
        let receipt = awaken_session_configuration_contract::mcp::McpRealizationReceipt {
            generation: stage.generation.clone(),
            realization_id: stage.realization_id.clone(),
            selected_plaintext_holder: stage.selected_plaintext_holder.clone(),
            actual_realization_kind: None,
            receipt_fingerprint: stage.fingerprint(),
        };
        let published = control
            .activate_session_realization(ActivateSessionRealization {
                session_id: session_id.clone(),
                lease: directive.authority.lease,
                prepared_resource_revision: None,
                mcp_receipts: vec![receipt],
            })
            .await
            .unwrap();
        assert_eq!(
            scoped.rollout(&event).await.unwrap(),
            awaken_credential_contract::ManagedCredentialAdoptionProgress::Pending,
            "Active without exact publication acknowledgement remains pending"
        );
        let SessionRealizationAction::Publish { publish, drain } = published.action else {
            panic!("exact Publish expected")
        };
        let complete = control
            .acknowledge_session_realization(AcknowledgeSessionRealization {
                session_id: session_id.clone(),
                lease: published.authority.lease,
                published: publish,
                drained: drain,
                continuation: None,
            })
            .await
            .unwrap();
        assert!(matches!(
            complete.action,
            SessionRealizationAction::Complete
        ));
        assert_eq!(
            scoped.rollout(&event).await.unwrap(),
            awaken_credential_contract::ManagedCredentialAdoptionProgress::Converged
        );
        assert_eq!(
            scoped.outcome(),
            Some(Ok(
                crate::ClaimedCredentialPreparationProgress::AlreadyAdopted
            ))
        );
        let after = repo.get(&session_id).await.unwrap();
        assert!(!after.mcp.needs_realization());
        assert!(
            after
                .mcp
                .desired_attachments()
                .iter()
                .all(|a| a.state == McpAttachmentState::Active && a.publication_acknowledged)
        );
        for (kind, expected) in [
            (
                awaken_runtime_contract::runs::RunErrorKind::Unavailable,
                crate::ClaimedCredentialPreparationFailure::Unavailable,
            ),
            (
                awaken_runtime_contract::runs::RunErrorKind::BadRequest,
                crate::ClaimedCredentialPreparationFailure::Invalid,
            ),
            (
                awaken_runtime_contract::runs::RunErrorKind::Conflict,
                crate::ClaimedCredentialPreparationFailure::Invalid,
            ),
        ] {
            *gate.runtime_failure.lock().unwrap() = Some(kind);
            assert_eq!(
                scoped.rollout(&event).await.unwrap(),
                awaken_credential_contract::ManagedCredentialAdoptionProgress::Pending
            );
            assert_eq!(
                scoped.outcome(),
                Some(Err(expected)),
                "AlreadyAdopted and desired updates preserve the same admission class"
            );
            assert_eq!(repo.get(&session_id).await.unwrap(), after);
        }
        *gate.runtime_failure.lock().unwrap() = None;
        // An older event observes the current pin without moving it backward.
        let older = rollout_event(
            "older-claimed-event",
            1,
            awaken_credential_contract::ManagedCredentialOperation::Update,
        );
        assert_eq!(
            scoped.rollout(&older).await.unwrap(),
            awaken_credential_contract::ManagedCredentialAdoptionProgress::Converged,
        );
        assert_eq!(repo.get(&session_id).await.unwrap(), after);
        // AlreadyAdopted still belongs to this exact current claim. Reaching
        // its expiry equality cannot acknowledge the old event or change Root.
        clock.set(11_000);
        assert_eq!(
            scoped.rollout(&event).await.unwrap(),
            awaken_credential_contract::ManagedCredentialAdoptionProgress::Pending,
        );
        assert_eq!(
            scoped.outcome(),
            Some(Err(crate::ClaimedCredentialPreparationFailure::Unavailable)),
        );
        assert_eq!(repo.get(&session_id).await.unwrap(), after);
        context.guard.into_inner().unwrap().release().await.unwrap();
    }
}

async fn seed_real_vault_and_running_session(
    clock: Arc<awaken_lease_testkit::ManualClock>,
    session_ids: &[&str],
    peer_on_first: bool,
) -> (
    Arc<awaken_credential_vault::VaultApplication>,
    Arc<awaken_credential_vault::repo::InMemoryCredentialRepo>,
    Arc<dyn awaken_session_application::SessionStore>,
    Arc<awaken_protocol_managed::ManagedState>,
    Arc<awaken_session_application::SessionApplication>,
    awaken_dispatch::AnyCoordinatorDispatch,
    Arc<AtomicUsize>,
    awaken_credential_contract::CredentialSourceId,
    String,
) {
    use awaken_credential_vault::{ApplicationMcpBearerEntry, McpCredentialTarget};
    use awaken_session_execution_contract::{
        AcknowledgeSessionRealization, ActivateSessionRealization, BeginSessionRealization,
        SessionRealizationAction,
    };

    let secrets: Arc<dyn awaken_credential_vault::SecretStore> =
        Arc::new(awaken_credential_vault::InMemorySecretStore::new());
    let cred_repo = Arc::new(awaken_credential_vault::repo::InMemoryCredentialRepo::new());
    let vault = Arc::new(awaken_credential_vault::VaultApplication::new(
        secrets,
        cred_repo.clone(),
        clock.clone(),
        None,
    ));
    let mcp_url = "http://127.0.0.1:17985/api/agent-runs/hot-rotate/mcp".to_string();
    let initial = vault
        .enter_application_mcp_bearer(ApplicationMcpBearerEntry {
            workspace_id: "workspace-a".into(),
            application_authority_id: "hot-rotate".into(),
            mcp_server_url: mcp_url.clone(),
            target: McpCredentialTarget::parse_http(&mcp_url).unwrap(),
            idempotency_key: "gen-1".into(),
            credential_generation: 1,
            expires_at_unix_ms: None,
            bearer: awaken_agent_contract::RedactedString::new("bearer-gen-1"),
        })
        .await
        .unwrap();
    assert!(initial.adoption.is_converged());
    let source_id = initial.source_id;

    let session_repo: Arc<dyn awaken_session_application::SessionStore> =
        Arc::new(ephemeral_session_repo().await);
    let runtime = Arc::new(RehydrateFake::default());
    let managed = Arc::new(
        awaken_protocol_managed_testkit::managed_state_from_parts(
            runtime.clone(),
            Some(runtime),
            session_repo.clone(),
            awaken_protocol_managed_testkit::environment_fixture(clock.clone()).execution,
            clock.clone(),
            Arc::new(awaken_ext_builtin_tools::WebToolConfigurationCompiler),
        )
        .with_credential_source(vault.credential_access()),
    );
    let app = managed.session_application();
    let adoption = SessionCredentialRolloutAdoption::over_managed(&app, &managed);
    vault.set_rollout_target(adoption.clone());
    app.realizations()
        .set_claimed_credential_preparer(adoption.claimed_preparer(vault.clone()));
    let wakeups = Arc::new(AtomicUsize::new(0));
    let wakeups_cb = wakeups.clone();
    app.lifecycle().add_reconciliation_wakeup(Arc::new(move || {
        wakeups_cb.fetch_add(1, Ordering::SeqCst);
    }));

    let queue = awaken_dispatch_store::open_sqlite_dispatch_store_in_memory(clock.clone())
        .await
        .unwrap();

    let holder =
        awaken_credential_contract::CredentialRealizationProfile::self_hosted_native().mcp_holder;
    let target = awaken_agent_contract::McpTarget::parse_http(&mcp_url).unwrap();
    let access = vault
        .credential_access()
        .mcp_access(
            &source_id,
            Some("workspace-a"),
            mcp_url.clone(),
            &holder,
            &awaken_credential_contract::CredentialMaterialBinding::for_target(
                "workspace-a",
                &target,
                &awaken_agent_contract::credential::CredentialUsage::HttpHeader {
                    name: "authorization".into(),
                    scheme: Some("Bearer".into()),
                },
            ),
        )
        .await
        .unwrap();

    for (idx, sid) in session_ids.iter().enumerate() {
        let mut dto = awaken_protocol_managed_testkit::preparing_session_with_mcp_source(false);
        dto.session_id = (*sid).into();
        let mut baseline = dto.frozen_baseline().unwrap().clone();
        baseline.mcp_authoring.ordered_vault_ids = vec![initial.vault_id.clone()];
        let mcp = awaken_session_configuration_contract::mcp::SessionMcpAttachmentSet::from_initial(
            vec![
                awaken_session_configuration_contract::mcp::McpAttachmentDraft {
                    name: "flow".into(),
                    target: target.clone(),
                    prompts_as_skills: false,
                    credential: Some(access.clone()),
                    origin: awaken_session_configuration_contract::mcp::McpAttachmentOrigin::Session,
                },
            ],
            Some(holder.clone()),
        )
        .unwrap();
        let dto = awaken_session_contract::PersistedSession::frozen_with_budget(
            *sid,
            baseline,
            dto.resources,
            mcp,
            dto.title,
            dto.metadata,
            dto.tools,
            dto.budget,
        );
        create_session_fixture(session_repo.as_ref(), "workspace-a", dto).await;

        let control = app.realizations();
        let begin = control
            .begin_session_realization(BeginSessionRealization {
                session_id: (*sid).into(),
                expected_resources: None,
                target: awaken_session_execution_contract::SessionRealizationTarget {
                    owner: "worker".into(),
                    runtime_incarnation: "worker/boot".into(),
                    lease_expires_at_unix_ms: 100_000,
                    reassign_existing_lease: false,
                },
            })
            .await
            .unwrap();
        let SessionRealizationAction::Stage { mcp_stages, .. } = begin.action else {
            panic!("initial Stage expected");
        };
        let stage = &mcp_stages[0];
        let receipt = awaken_session_configuration_contract::mcp::McpRealizationReceipt {
            generation: stage.generation.clone(),
            realization_id: stage.realization_id.clone(),
            selected_plaintext_holder: stage.selected_plaintext_holder.clone(),
            actual_realization_kind: None,
            receipt_fingerprint: stage.fingerprint(),
        };
        let activated = control
            .activate_session_realization(ActivateSessionRealization {
                session_id: (*sid).into(),
                lease: begin.authority.lease,
                prepared_resource_revision: None,
                mcp_receipts: vec![receipt],
            })
            .await
            .unwrap();
        let SessionRealizationAction::Publish { publish, drain } = activated.action else {
            panic!("initial Publish expected");
        };
        control
            .acknowledge_session_realization(AcknowledgeSessionRealization {
                session_id: (*sid).into(),
                lease: activated.authority.lease,
                published: publish,
                drained: drain,
                continuation: None,
            })
            .await
            .unwrap();

        let mut root = awaken_session_contract::SessionAggregate::try_from(
            session_repo.get(&(*sid).into()).await.unwrap(),
        )
        .unwrap();
        let run_id = awaken_agent_contract::RunId(format!("run-{sid}"));
        let thread_id = awaken_agent_contract::ThreadId((*sid).into());
        assert_eq!(
            root.activity().open(
                None,
                false,
                false,
                1_000,
                0,
                Some(("op-main", &thread_id, &run_id))
            ),
            awaken_session_contract::SessionActivityAdmissionPlan::Open(1)
        );
        if idx == 0 && peer_on_first {
            assert_eq!(
                root.activity().open(
                    None,
                    false,
                    false,
                    1_000,
                    0,
                    Some((
                        "op-peer",
                        &awaken_agent_contract::ThreadId(format!("peer-{sid}")),
                        &awaken_agent_contract::RunId(format!("peer-run-{sid}")),
                    ))
                ),
                awaken_session_contract::SessionActivityAdmissionPlan::Open(2)
            );
        }
        let _ = app
            .mutations()
            .commit_session_snapshot_with_outcome("workspace-a", root, "open-test-run", Vec::new())
            .await
            .unwrap();

        let mut activation = awaken_dispatch_testkit::worker_http::activation(sid);
        activation.run_id = run_id;
        activation.thread_id = thread_id;
        queue
            .enqueue(
                awaken_dispatch_contract::RunDispatch::new(activation)
                    .for_session(awaken_agent_contract::ThreadId((*sid).into()))
                    .with_session_activity_epoch(1),
            )
            .await
            .unwrap();
    }

    (
        vault,
        cred_repo,
        session_repo,
        managed,
        app,
        queue,
        wakeups,
        source_id,
        mcp_url,
    )
}

#[tokio::test]
async fn claimed_preparer_adopts_pending_vault_update_on_busy_session_and_converges_after_ack() {
    use awaken_credential_vault::repo::ManagedCredentialRepository as _;
    use awaken_credential_vault::{ApplicationMcpBearerEntry, McpCredentialTarget};
    use awaken_session_configuration_contract::mcp::McpAttachmentState;
    use awaken_session_execution_contract::{
        AcknowledgeSessionRealization, ActivateSessionRealization, BeginSessionRealization,
        SessionRealizationAction, SessionRealizationControlFailure,
    };

    // Decision table for Bug 1 (hot MCP credential rollout during active Run):
    // | Case | Active sessions | Pending updates | Peer run | Expected |
    // | single_hot_rotation | 1 Running | rev 2 | no | ordinary rollout Pending; begin_claimed adopts & stages rev 2; Ack fires wakeup; reconcile -> delivered=1 & replay Converged |
    // | multi_revision_monotonic | 1 Running | rev 2, rev 3 | no | monotonic adoption to rev 3; all pending rollouts converge to delivered=1 |
    // | peer_activity_defers_not_ready | 1 Running | rev 2 | yes | begin_claimed returns NotReady (maps to ResolutionNotReady/Defer, 0 retry spent); root untouched |
    // | shared_source_second_busy_session | 2 Running | rev 2 | no | session-1 adopts & stages rev 2 cleanly while Vault retains delivered=0 until session-2 also settles & adopts |
    for case in [
        "single_hot_rotation",
        "multi_revision_monotonic",
        "peer_activity_defers_not_ready",
        "shared_source_second_busy_session",
    ] {
        let clock = Arc::new(awaken_lease_testkit::ManualClock::new(1_000));
        let sessions: &[&str] = if case == "shared_source_second_busy_session" {
            &["session-1", "session-2"]
        } else {
            &["session-1"]
        };
        let (vault, cred_repo, session_repo, _managed, app, queue, wakeups, _source_id, mcp_url) =
            seed_real_vault_and_running_session(
                clock.clone(),
                sessions,
                case == "peer_activity_defers_not_ready",
            )
            .await;

        // Rotate credential while Session(s) are Running -> ordinary rollout stays Pending.
        let rotate = |generation: u64| {
            let vault = vault.clone();
            let mcp_url = mcp_url.clone();
            async move {
                vault
                    .enter_application_mcp_bearer(ApplicationMcpBearerEntry {
                        workspace_id: "workspace-a".into(),
                        application_authority_id: "hot-rotate".into(),
                        mcp_server_url: mcp_url.clone(),
                        target: McpCredentialTarget::parse_http(&mcp_url).unwrap(),
                        idempotency_key: format!("gen-{generation}"),
                        credential_generation: generation,
                        expires_at_unix_ms: None,
                        bearer: awaken_agent_contract::RedactedString::new(format!(
                            "bearer-gen-{generation}"
                        )),
                    })
                    .await
                    .unwrap()
            }
        };

        let rev2 = rotate(2).await;
        assert_eq!(rev2.revision, 2, "{case}");
        assert!(
            !rev2.adoption.is_converged(),
            "{case}: ordinary rollout on Running Session must stay Pending"
        );
        let expected_rev = if case == "multi_revision_monotonic" {
            let rev3 = rotate(3).await;
            assert_eq!(rev3.revision, 3);
            assert!(!rev3.adoption.is_converged());
            3
        } else {
            2
        };
        assert!(
            !cred_repo
                .pending_managed_rollouts()
                .await
                .unwrap()
                .is_empty(),
            "{case}: rollout remains undelivered while Running"
        );

        let claimed = queue
            .claim("worker/boot", 10_000, &Default::default())
            .await
            .unwrap()
            .unwrap();
        let claim = awaken_worker_contract::RunClaim::from(&claimed.lease);
        let session_id = SessionId::from("session-1");
        let work = awaken_session_application_contract::acquire_session_work_receipt(
            app.work_assignments().as_ref(),
            &session_id,
            &claim.owner,
            awaken_session_application_contract::SessionWorkAcquisition::RealizationRenewal,
        )
        .await
        .unwrap()
        .unwrap();
        let gate = RecordingRootCommit {
            original: app.mutations(),
            reject: AtomicBool::new(false),
            runtime_failure: Mutex::new(None),
            commits: AtomicUsize::new(0),
            validations: AtomicUsize::new(0),
        };
        let context = SqlitePreparation {
            commit: &gate,
            request: claimed.request,
            guard: Mutex::new(queue.lock_commit_epoch(&claim).await.unwrap().unwrap()),
            claim,
            work,
        };
        let begin_cmd = BeginSessionRealization {
            session_id: session_id.clone(),
            expected_resources: None,
            target: awaken_session_execution_contract::SessionRealizationTarget {
                owner: "worker".into(),
                runtime_incarnation: "worker/boot".into(),
                lease_expires_at_unix_ms: 100_000,
                reassign_existing_lease: false,
            },
        };
        let control = app.realizations();

        if case == "peer_activity_defers_not_ready" {
            let before = session_repo.get(&session_id).await.unwrap();
            let err = control
                .begin_claimed_session_realization(&context, begin_cmd)
                .await
                .expect_err("peer activity must refuse claimed credential update as NotReady");
            assert_eq!(err, SessionRealizationControlFailure::NotReady);
            // Verify dispatch worker classifies NotReady as ResolutionNotReady (Defer, 0 retry spent).
            let mapped = awaken_dispatch_execution::session_worker_resolver::claimed_session::map_claimed_session_control_error("run-session-1", err.into());
            assert!(
                matches!(
                    mapped,
                    awaken_dispatch_execution::Error::ResolutionNotReady(_)
                ),
                "NotReady must defer without spending retry budget"
            );
            assert_eq!(session_repo.get(&session_id).await.unwrap(), before);
            context.guard.into_inner().unwrap().release().await.unwrap();
            continue;
        }

        let directive = control
            .begin_claimed_session_realization(&context, begin_cmd)
            .await
            .unwrap_or_else(|err| {
                panic!(
                    "{case}: claimed preparer commits pending Vault update and Begin stages it: {err:?}"
                )
            });
        let SessionRealizationAction::Stage { mcp_stages, .. } = directive.action else {
            panic!("{case}: expected Stage directive for newly adopted MCP credential");
        };
        assert_eq!(mcp_stages.len(), 1, "{case}");
        let stage = &mcp_stages[0];
        assert_eq!(
            stage.credential.as_ref().unwrap().credential.revision,
            expected_rev,
            "{case}: staged credential matches latest pending Vault revision"
        );
        let receipt = awaken_session_configuration_contract::mcp::McpRealizationReceipt {
            generation: stage.generation.clone(),
            realization_id: stage.realization_id.clone(),
            selected_plaintext_holder: stage.selected_plaintext_holder.clone(),
            actual_realization_kind: None,
            receipt_fingerprint: stage.fingerprint(),
        };
        let published = control
            .activate_session_realization(ActivateSessionRealization {
                session_id: session_id.clone(),
                lease: directive.authority.lease,
                prepared_resource_revision: None,
                mcp_receipts: vec![receipt],
            })
            .await
            .unwrap();
        let SessionRealizationAction::Publish { publish, drain } = published.action else {
            panic!("{case}: expected Publish");
        };
        let wakeups_before_ack = wakeups.load(Ordering::SeqCst);
        let complete = control
            .acknowledge_session_realization(AcknowledgeSessionRealization {
                session_id: session_id.clone(),
                lease: published.authority.lease,
                published: publish,
                drained: drain,
                continuation: None,
            })
            .await
            .unwrap();
        assert!(matches!(
            complete.action,
            SessionRealizationAction::Complete
        ));
        assert!(
            wakeups.load(Ordering::SeqCst) > wakeups_before_ack,
            "{case}: acknowledgement must fire reconciliation wakeup for rollout convergence"
        );
        let after = session_repo.get(&session_id).await.unwrap();
        assert!(
            after.mcp.desired_attachments().iter().all(|a| {
                a.state == McpAttachmentState::Active
                    && a.publication_acknowledged
                    && a.credential.as_ref().unwrap().credential.revision == expected_rev
            }),
            "{case}: session-1 converged to active rev {expected_rev}"
        );

        // Run background reconciler triggered by the wakeup.
        vault.reconcile_rollouts().await.unwrap();
        if case == "shared_source_second_busy_session" {
            // Formal Safety: session-2 is still Running on rev 1, so rollout MUST stay undelivered!
            assert!(
                !cred_repo
                    .pending_managed_rollouts()
                    .await
                    .unwrap()
                    .is_empty(),
                "shared source must not ack while session-2 is still on rev 1"
            );
            // Settle session-2 to Idle, reconcile (commits Requested on session-2),
            // drive the Worker realization for session-2, and reconcile again -> delivered=1!
            let sid2 = SessionId::from("session-2");
            app.lifecycle()
                .settle_activity_observed(&sid2, 1, None, None)
                .await
                .unwrap();
            vault.reconcile_rollouts().await.unwrap();
            let begin2 = control
                .begin_session_realization(BeginSessionRealization {
                    session_id: sid2.clone(),
                    expected_resources: None,
                    target: awaken_session_execution_contract::SessionRealizationTarget {
                        owner: "worker".into(),
                        runtime_incarnation: "worker/boot".into(),
                        lease_expires_at_unix_ms: 100_000,
                        reassign_existing_lease: false,
                    },
                })
                .await
                .unwrap();
            if let SessionRealizationAction::Stage { mcp_stages, .. } = begin2.action {
                let receipts = mcp_stages
                    .iter()
                    .map(|stage| {
                        awaken_session_configuration_contract::mcp::McpRealizationReceipt {
                            generation: stage.generation.clone(),
                            realization_id: stage.realization_id.clone(),
                            selected_plaintext_holder: stage.selected_plaintext_holder.clone(),
                            actual_realization_kind: None,
                            receipt_fingerprint: stage.fingerprint(),
                        }
                    })
                    .collect();
                let published2 = control
                    .activate_session_realization(ActivateSessionRealization {
                        session_id: sid2.clone(),
                        lease: begin2.authority.lease,
                        prepared_resource_revision: None,
                        mcp_receipts: receipts,
                    })
                    .await
                    .unwrap();
                if let SessionRealizationAction::Publish { publish, drain } = published2.action {
                    control
                        .acknowledge_session_realization(AcknowledgeSessionRealization {
                            session_id: sid2.clone(),
                            lease: published2.authority.lease,
                            published: publish,
                            drained: drain,
                            continuation: None,
                        })
                        .await
                        .unwrap();
                }
            }
            vault.reconcile_rollouts().await.unwrap();
            assert!(
                cred_repo
                    .pending_managed_rollouts()
                    .await
                    .unwrap()
                    .is_empty(),
                "once session-2 settles & adopts, rollout converges"
            );
        } else {
            assert!(
                cred_repo
                    .pending_managed_rollouts()
                    .await
                    .unwrap()
                    .is_empty(),
                "{case}: pending rollouts must converge to delivered=1 after Ack + reconcile"
            );
            // Exact replay of latest generation now reports Converged immediately (no deadlock!).
            let replay = rotate(expected_rev).await;
            assert!(
                replay.adoption.is_converged(),
                "{case}: exact replay after convergence must report Converged"
            );
        }
        context.guard.into_inner().unwrap().release().await.unwrap();
    }
}

#[tokio::test]
async fn archived_session_with_unacknowledged_requested_attachment_converges_pending_rollout() {
    use awaken_credential_vault::repo::ManagedCredentialRepository as _;
    use awaken_credential_vault::{ApplicationMcpBearerEntry, McpCredentialTarget};
    use awaken_session_configuration_contract::mcp::McpAttachmentState;

    // Exact reproduction of `e26b62bb` rev 14 -> rev 15 -> rev 16:
    // Session settles to Idle, update commits `attachments[1] = Requested`
    // (realization=null, attempts=0), then `archive_session` terminates the
    // Session before any Worker realizes `attachments[1]`. Archival fires
    // reconciliation wakeup and `reconcile_rollouts()` converges `delivered=1`.
    let clock = Arc::new(awaken_lease_testkit::ManualClock::new(1_000));
    let (vault, cred_repo, session_repo, _managed, app, _queue, wakeups, _source_id, mcp_url) =
        seed_real_vault_and_running_session(clock.clone(), &["archived-race"], false).await;

    // Rotate while Running -> Pending.
    let rev2 = vault
        .enter_application_mcp_bearer(ApplicationMcpBearerEntry {
            workspace_id: "workspace-a".into(),
            application_authority_id: "hot-rotate".into(),
            mcp_server_url: mcp_url.clone(),
            target: McpCredentialTarget::parse_http(&mcp_url).unwrap(),
            idempotency_key: "gen-2".into(),
            credential_generation: 2,
            expires_at_unix_ms: None,
            bearer: awaken_agent_contract::RedactedString::new("bearer-gen-2"),
        })
        .await
        .unwrap();
    assert!(!rev2.adoption.is_converged());

    // Settle Run -> Idle (rev 14), then manually commit Requested attachment without
    // realizing it (simulating Worker-placed Session where rev 15 wrote Requested
    // right before rev 16 archived it).
    let sid = SessionId::from("archived-race");
    app.lifecycle()
        .settle_activity_observed(&sid, 1, None, None)
        .await
        .unwrap();
    let mut root =
        awaken_session_contract::SessionAggregate::try_from(session_repo.get(&sid).await.unwrap())
            .unwrap();
    let mut draft = root.mcp.desired_attachments()[0].clone();
    draft.credential.as_mut().unwrap().credential.revision = 2;
    let holder = root
        .frozen_baseline()
        .unwrap()
        .environment
        .credential_realization
        .mcp_holder
        .clone();
    root.mcp()
        .request_full_replacement(
            vec![
                awaken_session_configuration_contract::mcp::McpAttachmentDraft {
                    name: draft.name,
                    target: draft.target,
                    prompts_as_skills: draft.prompts_as_skills,
                    credential: draft.credential,
                    origin: draft.origin,
                },
            ],
            Some(holder),
        )
        .unwrap();
    let _ = app
        .mutations()
        .commit_session_snapshot_with_outcome("workspace-a", root, "requested-v2", Vec::new())
        .await
        .unwrap();
    let before_archive = session_repo.get(&sid).await.unwrap();
    assert!(
        before_archive
            .mcp
            .desired_attachments()
            .iter()
            .all(|a| a.state == McpAttachmentState::Requested && !a.publication_acknowledged)
    );
    assert!(
        !cred_repo
            .pending_managed_rollouts()
            .await
            .unwrap()
            .is_empty()
    );

    // Archive Session before any Worker realizes attachments[1] through the
    // real terminal archive application path (must fire reconciliation wakeup
    // automatically).
    let wakeups_before = wakeups.load(Ordering::SeqCst);
    let _ = app
        .termination_commands()
        .archive_session(sid.as_str())
        .await;
    assert!(
        session_repo.get(&sid).await.unwrap().is_terminal(),
        "archive_session must persist Archived terminal disposition"
    );
    assert!(
        wakeups.load(Ordering::SeqCst) > wakeups_before,
        "archival reconciliation wakeup fires automatically"
    );

    // Reconcile pending rollouts -> terminal Session excluded -> delivered=1!
    vault.reconcile_rollouts().await.unwrap();
    assert!(
        cred_repo
            .pending_managed_rollouts()
            .await
            .unwrap()
            .is_empty(),
        "archived Session must not strand pending rollout at delivered=0"
    );
}

#[test]
fn stateful_proptest_credential_rollout_preserves_safety_and_converges() {
    use awaken_credential_vault::repo::ManagedCredentialRepository as _;
    use awaken_credential_vault::{ApplicationMcpBearerEntry, McpCredentialTarget};
    use awaken_session_configuration_contract::mcp::McpAttachmentState;
    use awaken_session_execution_contract::{
        AcknowledgeSessionRealization, ActivateSessionRealization, BeginSessionRealization,
        SessionRealizationAction,
    };
    use proptest::prelude::*;

    // Stateful property-based test over 2 Sessions sharing one MCP credential
    // source. Every random sequence checks:
    //   Safety 1: Vault never acknowledges a rollout while ANY non-terminal
    //     Session referencing the source has `revision < latest_revision` or
    //     `!Active` or `!publication_acknowledged`.
    //   Safety 2: Pinned revisions on each Session are monotonically non-decreasing.
    //   Liveness: After driving remaining sessions through claimed realization
    //     (or settling/archiving) + `reconcile_rollouts()`, pending rollouts
    //     ALWAYS converge to empty (`delivered = 1`).
    #[derive(Clone, Debug)]
    enum Step {
        RotateVault,
        BackgroundReconcile,
        ClaimedRealize(usize),
        WorkerRealizeIdle(usize),
        SettleToIdle(usize),
        Archive(usize),
    }

    let strategy = prop_oneof![
        Just(Step::RotateVault),
        Just(Step::BackgroundReconcile),
        Just(Step::ClaimedRealize(0)),
        Just(Step::ClaimedRealize(1)),
        Just(Step::WorkerRealizeIdle(0)),
        Just(Step::WorkerRealizeIdle(1)),
        Just(Step::SettleToIdle(0)),
        Just(Step::SettleToIdle(1)),
        Just(Step::Archive(0)),
        Just(Step::Archive(1)),
    ];

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();

    proptest!(ProptestConfig::with_cases(32), |(steps in prop::collection::vec(strategy, 5..=15))| {
        rt.block_on(async {
            let clock = Arc::new(awaken_lease_testkit::ManualClock::new(1_000));
            let sids = ["pbt-s0", "pbt-s1"];
            let (vault, cred_repo, session_repo, _managed, app, queue, _wakeups, _source_id, mcp_url) =
                seed_real_vault_and_running_session(clock.clone(), &sids, false).await;

            // Claim both Runs up front so ClaimedRealize can target either Session.
            let mut claimed_map: std::collections::BTreeMap<String, awaken_dispatch_contract::Claimed> =
                std::collections::BTreeMap::new();
            for _ in 0..2 {
                let c = queue
                    .claim("worker/boot", 60_000, &Default::default())
                    .await
                    .unwrap()
                    .unwrap();
                claimed_map.insert(c.request.thread_id().0.clone(), c);
            }

            let mut latest_gen: u64 = 1;
            let mut max_seen_rev = [1u64, 1u64];
            let mut is_running = [true, true];
            let mut is_archived = [false, false];

            async fn drive_claimed(
                sid_str: &str,
                claimed: &awaken_dispatch_contract::Claimed,
                app: &Arc<awaken_session_application::SessionApplication>,
                queue: &awaken_dispatch::AnyCoordinatorDispatch,
            ) {
                let sid = SessionId::from(sid_str);
                let claim = awaken_worker_contract::RunClaim::from(&claimed.lease);
                let req = claimed.request.clone();
                let work = awaken_session_application_contract::acquire_session_work_receipt(
                    app.work_assignments().as_ref(),
                    &sid,
                    &claim.owner,
                    awaken_session_application_contract::SessionWorkAcquisition::RealizationRenewal,
                )
                .await
                .unwrap()
                .unwrap();
                let mutations = app.mutations();
                let guard = queue.lock_commit_epoch(&claim).await.unwrap().unwrap();
                let context = SqlitePreparation {
                    commit: mutations,
                    request: req,
                    guard: Mutex::new(guard),
                    claim,
                    work,
                };
                let control = app.realizations();
                let directive = control
                    .begin_claimed_session_realization(
                        &context,
                        BeginSessionRealization {
                            session_id: sid.clone(),
                            expected_resources: None,
                            target: awaken_session_execution_contract::SessionRealizationTarget {
                                owner: "worker".into(),
                                runtime_incarnation: "worker/boot".into(),
                                lease_expires_at_unix_ms: 100_000,
                                reassign_existing_lease: false,
                            },
                        },
                    )
                    .await
                    .unwrap();
                if let SessionRealizationAction::Stage { mcp_stages, .. } = directive.action {
                    let receipts = mcp_stages
                        .iter()
                        .map(|stage| {
                            awaken_session_configuration_contract::mcp::McpRealizationReceipt {
                                generation: stage.generation.clone(),
                                realization_id: stage.realization_id.clone(),
                                selected_plaintext_holder: stage
                                    .selected_plaintext_holder
                                    .clone(),
                                actual_realization_kind: None,
                                receipt_fingerprint: stage.fingerprint(),
                            }
                        })
                        .collect();
                    let published = control
                        .activate_session_realization(ActivateSessionRealization {
                            session_id: sid.clone(),
                            lease: directive.authority.lease,
                            prepared_resource_revision: None,
                            mcp_receipts: receipts,
                        })
                        .await
                        .unwrap();
                    if let SessionRealizationAction::Publish { publish, drain } = published.action {
                        control
                            .acknowledge_session_realization(AcknowledgeSessionRealization {
                                session_id: sid.clone(),
                                lease: published.authority.lease,
                                published: publish,
                                drained: drain,
                                continuation: None,
                            })
                            .await
                            .unwrap();
                    }
                }
                context.guard.into_inner().unwrap().release().await.unwrap();
            }

            async fn drive_idle_worker(
                sid_str: &str,
                app: &Arc<awaken_session_application::SessionApplication>,
            ) {
                let sid = SessionId::from(sid_str);
                let control = app.realizations();
                let directive = control
                    .begin_session_realization(BeginSessionRealization {
                        session_id: sid.clone(),
                        expected_resources: None,
                        target: awaken_session_execution_contract::SessionRealizationTarget {
                            owner: "worker".into(),
                            runtime_incarnation: "worker/boot".into(),
                            lease_expires_at_unix_ms: 100_000,
                            reassign_existing_lease: false,
                        },
                    })
                    .await
                    .unwrap();
                if let SessionRealizationAction::Stage { mcp_stages, .. } = directive.action {
                    let receipts = mcp_stages
                        .iter()
                        .map(|stage| {
                            awaken_session_configuration_contract::mcp::McpRealizationReceipt {
                                generation: stage.generation.clone(),
                                realization_id: stage.realization_id.clone(),
                                selected_plaintext_holder: stage.selected_plaintext_holder.clone(),
                                actual_realization_kind: None,
                                receipt_fingerprint: stage.fingerprint(),
                            }
                        })
                        .collect();
                    let published = control
                        .activate_session_realization(ActivateSessionRealization {
                            session_id: sid.clone(),
                            lease: directive.authority.lease,
                            prepared_resource_revision: None,
                            mcp_receipts: receipts,
                        })
                        .await
                        .unwrap();
                    if let SessionRealizationAction::Publish { publish, drain } = published.action {
                        control
                            .acknowledge_session_realization(AcknowledgeSessionRealization {
                                session_id: sid.clone(),
                                lease: published.authority.lease,
                                published: publish,
                                drained: drain,
                                continuation: None,
                            })
                            .await
                            .unwrap();
                    }
                }
            }

            for step in steps {
                match step {
                    Step::RotateVault => {
                        latest_gen += 1;
                        vault
                            .enter_application_mcp_bearer(ApplicationMcpBearerEntry {
                                workspace_id: "workspace-a".into(),
                                application_authority_id: "hot-rotate".into(),
                                mcp_server_url: mcp_url.clone(),
                                target: McpCredentialTarget::parse_http(&mcp_url).unwrap(),
                                idempotency_key: format!("gen-{latest_gen}"),
                                credential_generation: latest_gen,
                                expires_at_unix_ms: None,
                                bearer: awaken_agent_contract::RedactedString::new(format!(
                                    "bearer-gen-{latest_gen}"
                                )),
                            })
                            .await
                            .unwrap();
                    }
                    Step::BackgroundReconcile => {
                        vault.reconcile_rollouts().await.unwrap();
                    }
                    Step::ClaimedRealize(idx) => {
                        if !is_archived[idx] && is_running[idx] {
                            let c = claimed_map.get(sids[idx]).unwrap();
                            drive_claimed(sids[idx], c, &app, &queue).await;
                        }
                    }
                    Step::WorkerRealizeIdle(idx) => {
                        if !is_archived[idx] && !is_running[idx] {
                            drive_idle_worker(sids[idx], &app).await;
                        }
                    }
                    Step::SettleToIdle(idx) => {
                        if !is_archived[idx] && is_running[idx] {
                            app.lifecycle()
                                .settle_activity_observed(
                                    &SessionId::from(sids[idx]),
                                    1,
                                    None,
                                    None,
                                )
                                .await
                                .unwrap();
                            is_running[idx] = false;
                        }
                    }
                    Step::Archive(idx) => {
                        if !is_archived[idx] {
                            if is_running[idx] {
                                app.lifecycle()
                                    .settle_activity_observed(
                                        &SessionId::from(sids[idx]),
                                        1,
                                        None,
                                        None,
                                    )
                                    .await
                                    .unwrap();
                                is_running[idx] = false;
                            }
                            let _ = app.termination_commands().archive_session(sids[idx]).await;
                            assert!(
                                session_repo
                                    .get(&SessionId::from(sids[idx]))
                                    .await
                                    .unwrap()
                                    .is_terminal()
                            );
                            is_archived[idx] = true;
                        }
                    }
                }

                // Safety 1 & 2 checked after every step.
                let pending = cred_repo.pending_managed_rollouts().await.unwrap();
                for idx in 0..2 {
                    let s = session_repo.get(&SessionId::from(sids[idx])).await.unwrap();
                    let cur_rev = s.mcp.desired_attachments()[0]
                        .credential
                        .as_ref()
                        .unwrap()
                        .credential
                        .revision;
                    assert!(
                        cur_rev >= max_seen_rev[idx],
                        "Safety 2: revision must never regress"
                    );
                    max_seen_rev[idx] = cur_rev;
                    if pending.is_empty() && !s.is_terminal() {
                        let att = s.mcp.desired_attachments()[0];
                        assert_eq!(
                            cur_rev, latest_gen,
                            "Safety 1: converged rollout requires every non-terminal Session at latest revision"
                        );
                        assert_eq!(att.state, McpAttachmentState::Active);
                        assert!(att.publication_acknowledged);
                    }
                }
            }

            // Liveness: realize any remaining running sessions via claimed
            // preparation, reconcile idle sessions and drive their worker
            // realization, then run final reconciliation -> pending rollouts
            // MUST converge to 0 (delivered = 1).
            for idx in 0..2 {
                if !is_archived[idx] && is_running[idx] {
                    let c = claimed_map.get(sids[idx]).unwrap();
                    drive_claimed(sids[idx], c, &app, &queue).await;
                }
            }
            vault.reconcile_rollouts().await.unwrap();
            for idx in 0..2 {
                if !is_archived[idx] && !is_running[idx] {
                    drive_idle_worker(sids[idx], &app).await;
                }
            }
            vault.reconcile_rollouts().await.unwrap();
            assert!(
                cred_repo.pending_managed_rollouts().await.unwrap().is_empty(),
                "Liveness: all pending rollouts must converge to delivered=1"
            );

            // Steady-state quiescence: another reconcile tick after convergence
            // must not bump Session revisions.
            let steady_revisions = [
                session_repo.get(&SessionId::from(sids[0])).await.unwrap().revision,
                session_repo.get(&SessionId::from(sids[1])).await.unwrap().revision,
            ];
            vault.reconcile_rollouts().await.unwrap();
            assert_eq!(
                [
                    session_repo.get(&SessionId::from(sids[0])).await.unwrap().revision,
                    session_repo.get(&SessionId::from(sids[1])).await.unwrap().revision,
                ],
                steady_revisions,
                "Steady-state: post-convergence reconcile tick must not bump Session revisions"
            );
        });
    });
}
