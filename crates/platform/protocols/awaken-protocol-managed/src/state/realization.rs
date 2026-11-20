// @formal surface obligation=session_realization.renewal_preserves_owner_incarnation_epoch_and_expiry_fence
// @formal surface obligation=session_realization.concurrent_phase_drivers_are_serialized_per_session
// @formal reason: Managed realization driver.
//! Managed wire-cache coordination around the Session application realization owner.

#[cfg_attr(not(test), expect(clippy::wildcard_imports))]
use super::*;
#[cfg(test)]
use awaken_runtime_contract::runs::RunError;
use awaken_session_execution_contract::SessionRealizationControlFailure;

impl ManagedState {
    fn map_realization_failure(error: SessionRealizationControlFailure) -> StateError {
        match error {
            SessionRealizationControlFailure::NotFound => StateError::NotFound,
            SessionRealizationControlFailure::Conflict
            | SessionRealizationControlFailure::Retired
            | SessionRealizationControlFailure::Terminal => StateError::Conflict,
            error => StateError::Run(error.into()),
        }
    }

    pub(super) fn map_realization_application_error(
        error: awaken_session_execution_contract::SessionRealizationDriveError,
    ) -> StateError {
        match error {
            awaken_session_execution_contract::SessionRealizationDriveError::Control(error) => {
                Self::map_realization_failure(error)
            }
            error => StateError::Run(error.into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use awaken_agent_contract::agent::awaiting::PermissionDecision;
    use awaken_agent_contract::agent::content::ContentBlock;
    use awaken_agent_contract::{credential::PlaintextBoundary, credential::PlaintextHolder};
    use awaken_credential_contract::CredentialRealizationProfile;
    use awaken_runtime_contract::runs::StepOutcome;
    use awaken_session_configuration_contract::{
        EnvironmentFingerprint, EnvironmentSnapshot, SessionBaseline, SessionBaselineInputs,
        SessionNetworkPolicy,
    };
    use awaken_session_contract::{IdempotencyRecord, SessionResourceState};
    use awaken_session_execution_contract::SessionRuns;
    use awaken_session_execution_contract::{
        AcknowledgeSessionRealization, ActivateSessionRealization, BeginSessionRealization,
        FailSessionRealization, RenewSessionRealization, SessionRealizationAction,
        SessionRealizationControl,
    };
    use {
        awaken_agent_contract::McpTarget,
        awaken_session_configuration_contract::mcp::{
            McpAttachmentDraft, McpAttachmentOrigin, McpAttachmentState, McpGenerationRef,
            McpRealizationReceipt, SessionMcpAttachmentSet, StageMcpAttachment,
        },
    };

    struct NoopRuntime;

    #[async_trait::async_trait]
    impl SessionRuns for NoopRuntime {
        async fn run(
            &self,
            _agent: &str,
            _thread: &str,
            _content: Vec<ContentBlock>,
        ) -> Result<StepOutcome, RunError> {
            unreachable!()
        }

        async fn resume(
            &self,
            _thread: &str,
            _tool_use_id: &str,
            _decision: PermissionDecision,
        ) -> Result<StepOutcome, RunError> {
            unreachable!()
        }

        async fn resume_custom(
            &self,
            _thread: &str,
            _tool_use_id: &str,
            _content: Vec<ContentBlock>,
            _is_error: bool,
        ) -> Result<StepOutcome, RunError> {
            unreachable!()
        }

        fn model(&self) -> String {
            "test-model".into()
        }
    }

    awaken_session_execution_contract::neutral_role!(ChildRunCoordination for NoopRuntime);

    awaken_session_execution_contract::neutral_role!(SessionCoordinationReads for NoopRuntime);

    awaken_session_execution_contract::neutral_role!(BudgetAccounting for NoopRuntime);

    awaken_session_execution_contract::neutral_role!(StreamingRuns for NoopRuntime);

    awaken_session_execution_contract::neutral_role!(EnvironmentRuntime for NoopRuntime);

    awaken_session_execution_contract::neutral_role!(ThreadReads for NoopRuntime);

    awaken_session_execution_contract::neutral_role!(TerminalCleanup for NoopRuntime);

    awaken_session_execution_contract::neutral_role!(LiveInboxAccess for NoopRuntime);

    awaken_session_execution_contract::neutral_role!(CapabilityRuntime for NoopRuntime);

    #[async_trait::async_trait]
    impl awaken_session_execution_contract::RealizationRuntime for NoopRuntime {
        async fn bind_run_free_realization_driver(
            &self,
            permit: awaken_session_execution_contract::SessionRealizationPermit,
        ) -> Result<
            awaken_session_execution_contract::SessionRealizationPermit,
            awaken_runtime_contract::runs::RunError,
        > {
            Ok(permit)
        }

        fn observe_realization_request(
            &self,
        ) -> Result<
            awaken_lease_contract::authority::AuthorityProofStarted,
            awaken_runtime_contract::runs::RunError,
        > {
            awaken_protocol_managed_testkit::observe_realization_request()
        }

        // Former `awaken_session_execution_contract::SessionRuntime` default, kept verbatim: this implementation never
        // answered this role method with anything but the refusal below.
        /// Reconcile the existing Runtime projections through the given Control
        /// owner. Local and Worker deployment use one slot-based selection and
        /// physical-cutoff refresh algorithm; no durable Session rescan is implied.
        async fn renew_session_realization_projections(
            &self,
            control: &dyn awaken_session_execution_contract::SessionRealizationControl,
            owner: &str,
            runtime_incarnation: &str,
            timing: awaken_lease_contract::authority::AuthorityLeaseTiming,
        ) -> Result<usize, awaken_runtime_contract::runs::RunError> {
            awaken_session_execution_contract::NeutralRuntime
                .renew_session_realization_projections(control, owner, runtime_incarnation, timing)
                .await
        }

        async fn install_session_projection(
            &self,
            thread: &str,
            projection: awaken_session_execution_contract::FrozenSessionProjection,
            mode: awaken_session_execution_contract::SessionProjectionInstallMode,
        ) -> Result<(), awaken_session_execution_contract::SessionRealizationEffectFailure>
        {
            awaken_protocol_managed_testkit::complete_session_projection_init(
                thread,
                &projection,
                &mode,
            )?;
            Ok(())
        }

        async fn renew_session_realization_lease(
            &self,
            _thread: &str,
            _lease: awaken_session_execution_contract::ObservedSessionRealizationLease,
        ) -> Result<(), RunError> {
            Ok(())
        }

        // Former `awaken_session_execution_contract::SessionRuntime` default, kept verbatim: this implementation never
        // answered this role method with anything but the refusal below.
        /// Forget one failed realization fence from disposable Runtime state. The
        /// aggregate remains the sole lease authority: this hook only prevents a
        /// later retry from authorizing effects with a lease that Control has
        /// already failed or may have failed before losing its response.
        async fn invalidate_session_realization_lease(
            &self,
            thread: &str,
            lease: &awaken_session_configuration_contract::resource::SessionRealizationLease,
        ) -> Result<(), awaken_runtime_contract::runs::RunError> {
            awaken_session_execution_contract::NeutralRuntime
                .invalidate_session_realization_lease(thread, lease)
                .await
        }
    }

    awaken_session_execution_contract::neutral_role!(RealizationEffects for NoopRuntime);

    #[async_trait::async_trait]
    impl awaken_session_execution_contract::Outcomes for NoopRuntime {
        // Former `awaken_session_execution_contract::SessionRuntime` default, kept verbatim: this implementation never
        // answered this role method with anything but the refusal below.
        /// Persist one Outcome aggregate without executing a Worker or Grader Run.
        /// The opaque id is supplied by the application command so crash replay and
        /// activity admission share one stable operation identity.
        async fn prepare_outcome(
            &self,
            thread: &str,
            outcome_id: &str,
            description: &str,
            rubric: &str,
            max_iterations: u32,
        ) -> Result<u64, awaken_runtime_contract::runs::RunError> {
            awaken_session_execution_contract::NeutralRuntime
                .prepare_outcome(thread, outcome_id, description, rubric, max_iterations)
                .await
        }

        async fn define_outcome(
            &self,
            _thread: &str,
            _description: &str,
            _rubric: &str,
            _max_iterations: u32,
            _executor: &dyn awaken_session_execution_contract::PreparedSessionRunAdmission,
        ) -> Result<OutcomeDrive, RunError> {
            unreachable!()
        }

        // Former `awaken_session_execution_contract::SessionRuntime` default, kept verbatim: this implementation never
        // answered this role method with anything but the refusal below.
        /// Continue the active Outcome after the ordinary Run resume has committed.
        /// `None` proves there is no active aggregate; implementations must rebuild
        /// continuation exclusively from the Thread-owned Outcome state.
        async fn continue_outcome(
            &self,
            thread: &str,
            executor: &dyn awaken_session_execution_contract::PreparedSessionRunAdmission,
        ) -> Result<
            Option<awaken_session_execution_contract::OutcomeDrive>,
            awaken_runtime_contract::runs::RunError,
        > {
            awaken_session_execution_contract::NeutralRuntime
                .continue_outcome(thread, executor)
                .await
        }
    }

    #[async_trait::async_trait]
    impl awaken_session_execution_contract::McpAttachmentRealizer for NoopRuntime {
        async fn stage_mcp_attachment(
            &self,
            request: StageMcpAttachment,
        ) -> Result<McpRealizationReceipt, RunError> {
            Ok(McpRealizationReceipt {
                generation: request.generation.clone(),
                realization_id: request.realization_id.clone(),
                selected_plaintext_holder: request.selected_plaintext_holder.clone(),
                actual_realization_kind: None,
                receipt_fingerprint: request.fingerprint(),
            })
        }

        async fn publish_mcp_generation(
            &self,
            _generation: McpGenerationRef,
        ) -> Result<(), RunError> {
            Ok(())
        }

        async fn drain_mcp_generation(
            &self,
            _generation: McpGenerationRef,
        ) -> Result<(), RunError> {
            Ok(())
        }
    }

    fn holder() -> PlaintextHolder {
        PlaintextHolder::new(PlaintextBoundary::Worker, "test.worker")
    }

    fn persisted_session(id: &str) -> PersistedSession {
        let baseline = SessionBaseline::compile(SessionBaselineInputs {
            environment: EnvironmentSnapshot {
                environment_id: "env".into(),
                revision: awaken_environment_contract::EnvironmentRevision(1),
                self_hosted: false,
                config_fingerprint: EnvironmentFingerprint("env-fingerprint".into()),
                sandbox: Default::default(),
                sandbox_provisioning: Default::default(),
                idle_retention: Default::default(),
                packages: Default::default(),
                prepared_image: None,
                network: SessionNetworkPolicy::Unrestricted,
                credential_realization: CredentialRealizationProfile {
                    inference_holder: holder(),
                    mcp_holder: holder(),
                    resource_holder: holder(),
                },
            },
            runtime_placement: awaken_session_types::SessionRuntimePlacement::Local,
            mcp_authoring: Default::default(),
            agent_id: "agent".into(),
            agent_revision: None,
            model_override: None,
            model: "model".into(),
            runtime: None,
            delegate_ids: Vec::new(),
            toolsets: Vec::new(),
            mounts: Vec::new(),
            env: Vec::new(),
            prompts: Vec::new(),
            transcript_prefix: None,
        });
        let mut resources = SessionResourceState::default();
        resources
            .prepare(
                &awaken_session_types::SessionId::from(id),
                Default::default(),
            )
            .expect("prepare generation 1 resources");
        let mcp = SessionMcpAttachmentSet::from_initial(
            vec![McpAttachmentDraft {
                name: "docs".into(),
                target: McpTarget::parse_http("https://mcp.example.test").unwrap(),
                credential: None,
                prompts_as_skills: false,
                origin: McpAttachmentOrigin::Session,
            }],
            Some(holder()),
        )
        .unwrap();
        let mut legacy = PersistedSession::frozen_with_budget(
            id,
            baseline,
            resources,
            mcp,
            None,
            Default::default(),
            Default::default(),
            Default::default(),
        );
        legacy.execution = SessionExecutionState::Preparing;
        // This fixture models the pre-cutover missing field, not a fresh creation.
        let mut wire = serde_json::to_value(legacy).unwrap();
        wire.as_object_mut()
            .unwrap()
            .remove("environment_materialization");
        serde_json::from_value(wire).unwrap()
    }

    async fn harness_for(
        session: PersistedSession,
    ) -> (
        ManagedState,
        Arc<dyn awaken_session_application::SessionStore>,
    ) {
        let repo: Arc<dyn awaken_session_application::SessionStore> = Arc::new(
            awaken_session_store::SqliteManagedSessionRepository::open_in_memory()
                .await
                .unwrap(),
        );
        let id = session.session_id.clone();
        let payload = awaken_session_contract::SessionMutationPayload::Replace(session.clone());
        let payload_hash = payload.stable_hash();
        repo.create(
            "workspace-a",
            session,
            IdempotencyRecord {
                key: format!("test:create:{id}"),
                payload_hash,
            },
            Vec::new(),
        )
        .await
        .unwrap();
        (
            {
                let session_fixture_runtime = std::sync::Arc::new(NoopRuntime);
                let session_fixture_clock = awaken_time::system_clock();
                crate::state::test_support::managed_state_from_parts(
                    session_fixture_runtime.clone(),
                    Some(session_fixture_runtime),
                    repo.clone(),
                    awaken_protocol_managed_testkit::environment_fixture(
                        session_fixture_clock.clone(),
                    )
                    .execution,
                    session_fixture_clock,
                    std::sync::Arc::new(awaken_ext_builtin_tools::WebToolConfigurationCompiler),
                )
            },
            repo,
        )
    }

    async fn harness(
        id: &str,
    ) -> (
        ManagedState,
        Arc<dyn awaken_session_application::SessionStore>,
    ) {
        harness_for(persisted_session(id)).await
    }

    #[tokio::test]
    async fn lifecycle_supervisor_is_single_owner_and_starts_recovery_off_path() {
        // Causes: C1 first process-owned task polls the supervisor future; C2 a
        // second task targets the same application; C3 process cancellation.
        // Effects: E1 C1 claims the sole recovery/timer owner; E2 C1+C2 rejects
        // the duplicate before it can reconcile; E3 C1+C3 exits cooperatively.
        // The protocol state never spawns or retains a parallel lifecycle path.
        let state = Arc::new(ManagedState::new_with_mcp(NoopRuntime).await);
        let cancellation = awaken_runtime_contract::CancellationToken::new();
        let supervisor = tokio::spawn(
            state
                .application
                .clone()
                .recovery()
                .run_lifecycle_supervisor(cancellation.clone()),
        );
        tokio::task::yield_now().await;
        let duplicate = state
            .application
            .clone()
            .recovery()
            .run_lifecycle_supervisor(awaken_runtime_contract::CancellationToken::new())
            .await;
        assert!(
            duplicate
                .expect_err("E2 rejects a parallel supervisor")
                .contains("already claimed"),
            "E2"
        );
        cancellation.cancel();
        supervisor.await.unwrap().expect("E3 cooperative stop");
    }

    fn exact_receipts(action: &SessionRealizationAction) -> Vec<McpRealizationReceipt> {
        let SessionRealizationAction::Stage { mcp_stages, .. } = action else {
            panic!("expected stage action")
        };
        mcp_stages
            .iter()
            .map(|request| McpRealizationReceipt {
                generation: request.generation.clone(),
                realization_id: request.realization_id.clone(),
                selected_plaintext_holder: request.selected_plaintext_holder.clone(),
                actual_realization_kind: None,
                receipt_fingerprint: request.fingerprint(),
            })
            .collect()
    }

    #[tokio::test]
    async fn realization_phase_cases_are_generated_from_the_decision_table() {
        // Cause graph:
        // Frozen Session + valid target -> durable lease/claims -> exact complete
        // receipts -> durable activation -> exact publish/drain acknowledgement ->
        // Complete. A stale owner, missing/mismatched receipt, or wrong ack set
        // terminates before the next root mutation. Exact retries replay.
        //
        // | Rule | Phase | lease | receipt set | ack set | Effect |
        // |---|---|---|---|---|---|
        // | Q1 | begin | new valid | - | - | Stage + durable claims |
        // | Q2 | begin replay | exact live | - | - | same Stage/no revision |
        // | Q3 | begin | other live owner | - | - | stale/no mutation |
        // | Q4 | activate | exact | missing | - | invalid/no mutation |
        // | Q5 | activate | exact | fingerprint mismatch | - | invalid/no mutation |
        // | Q6 | activate | exact | exact complete | - | Publish + durable Active |
        // | Q7 | activate replay | exact | exact complete | - | same Publish/no revision |
        // | Q8 | acknowledge | exact | - | missing | invalid/no mutation |
        // | Q9 | acknowledge | exact | - | duplicate | invalid/no mutation |
        // | Q10 | acknowledge | exact | - | exact | Complete + durable idle |
        // | Q11 | acknowledge replay | exact | - | exact | Complete/no revision |
        // | Q12 | renew + pending desired state | same exact fence | - | - | lease-only root CAS; pending survives untouched |
        // | Q13 | renew replay | exact current fence | - | - | same lease/no revision |
        // | Q14 | activate pending | exact | exact prepared revision | - | commit that Resource generation (covered by Q6) |
        // | Q15 | renew with stale asserted epoch | stale | - | - | fenced/no mutation (covered by the application contract table) |
        let (state, repo) = harness("session-phase").await;
        let target = awaken_session_execution_contract::SessionRealizationTarget {
            owner: "worker-a".into(),
            runtime_incarnation: "worker-a/incarnation-1".into(),
            lease_expires_at_unix_ms: u64::MAX - 2,
            reassign_existing_lease: false,
        };
        let begin = BeginSessionRealization {
            expected_resources: None,
            session_id: "session-phase".into(),
            target: target.clone(),
        };
        let staged = state
            .application
            .realizations()
            .begin_session_realization(begin.clone())
            .await
            .expect("Q1");
        assert!(matches!(
            staged.action,
            SessionRealizationAction::Stage { .. }
        ));
        let after_begin = repo
            .get(&awaken_session_types::SessionId::from("session-phase"))
            .await
            .unwrap();
        assert_eq!(
            after_begin.mcp.attachments[0].state,
            McpAttachmentState::Realizing,
            "Q1"
        );
        assert!(
            after_begin.resources.activations.is_empty(),
            "Q1 empty resources"
        );

        let replay = state
            .application
            .realizations()
            .begin_session_realization(begin)
            .await
            .expect("Q2");
        assert!(
            replay.same_progress_as(&staged),
            "Q2 response age is not phase progress"
        );
        assert_eq!(
            repo.get(&awaken_session_types::SessionId::from("session-phase"))
                .await
                .unwrap()
                .revision,
            after_begin.revision,
            "Q2"
        );

        let stale = state
            .application
            .realizations()
            .begin_session_realization(BeginSessionRealization {
                expected_resources: None,
                session_id: "session-phase".into(),
                target: awaken_session_execution_contract::SessionRealizationTarget {
                    owner: "worker-b".into(),
                    ..target
                },
            })
            .await;
        assert_eq!(
            stale.unwrap_err(),
            SessionRealizationControlFailure::StaleOwnership,
            "Q3"
        );
        assert_eq!(
            repo.get(&awaken_session_types::SessionId::from("session-phase"))
                .await
                .unwrap()
                .revision,
            after_begin.revision,
            "Q3"
        );

        let missing = state
            .application
            .realizations()
            .activate_session_realization(ActivateSessionRealization {
                session_id: "session-phase".into(),
                lease: staged.authority.lease.clone(),
                prepared_resource_revision: Some(staged.projection.resource_revision),
                mcp_receipts: Vec::new(),
            })
            .await;
        assert!(
            matches!(missing, Err(SessionRealizationControlFailure::Invalid(_))),
            "Q4"
        );
        assert_eq!(
            repo.get(&awaken_session_types::SessionId::from("session-phase"))
                .await
                .unwrap()
                .revision,
            after_begin.revision,
            "Q4"
        );

        let receipts = exact_receipts(&staged.action);
        let mut mismatched = receipts.clone();
        mismatched[0].receipt_fingerprint = "another-request".into();
        let mismatch = state
            .application
            .realizations()
            .activate_session_realization(ActivateSessionRealization {
                session_id: "session-phase".into(),
                lease: staged.authority.lease.clone(),
                prepared_resource_revision: Some(staged.projection.resource_revision),
                mcp_receipts: mismatched,
            })
            .await;
        assert!(
            matches!(mismatch, Err(SessionRealizationControlFailure::Invalid(_))),
            "Q5"
        );

        let activated = state
            .application
            .realizations()
            .activate_session_realization(ActivateSessionRealization {
                session_id: "session-phase".into(),
                lease: staged.authority.lease.clone(),
                prepared_resource_revision: Some(staged.projection.resource_revision),
                mcp_receipts: receipts.clone(),
            })
            .await
            .expect("Q6");
        let (publish, drain) = match &activated.action {
            SessionRealizationAction::Publish { publish, drain } => {
                (publish.clone(), drain.clone())
            }
            _ => panic!("Q6 expected publish"),
        };
        assert_eq!(publish.len(), 1, "Q6");
        assert!(drain.is_empty(), "Q6");
        let after_activate = repo
            .get(&awaken_session_types::SessionId::from("session-phase"))
            .await
            .unwrap();
        assert_eq!(
            after_activate.mcp.attachments[0].state,
            McpAttachmentState::Active,
            "Q6"
        );
        assert!(after_activate.resources.pending.is_none(), "Q6");

        let activate_replay = state
            .application
            .realizations()
            .activate_session_realization(ActivateSessionRealization {
                session_id: "session-phase".into(),
                lease: staged.authority.lease.clone(),
                prepared_resource_revision: Some(staged.projection.resource_revision),
                mcp_receipts: receipts,
            })
            .await
            .expect("Q7");
        // Q7 compares durable progress, not response-relative horizon age.
        assert!(activate_replay.same_progress_as(&activated), "Q7");
        assert_eq!(
            repo.get(&awaken_session_types::SessionId::from("session-phase"))
                .await
                .unwrap()
                .revision,
            after_activate.revision,
            "Q7"
        );

        let wrong_ack = state
            .application
            .realizations()
            .acknowledge_session_realization(AcknowledgeSessionRealization {
                continuation: None,
                session_id: "session-phase".into(),
                lease: staged.authority.lease.clone(),
                published: Vec::new(),
                drained: Vec::new(),
            })
            .await;
        assert!(
            matches!(wrong_ack, Err(SessionRealizationControlFailure::Invalid(_))),
            "Q8"
        );
        assert_eq!(
            repo.get(&awaken_session_types::SessionId::from("session-phase"))
                .await
                .unwrap()
                .revision,
            after_activate.revision,
            "Q8"
        );

        let duplicate_ack = state
            .application
            .realizations()
            .acknowledge_session_realization(AcknowledgeSessionRealization {
                continuation: None,
                session_id: "session-phase".into(),
                lease: staged.authority.lease.clone(),
                published: vec![publish[0].clone(), publish[0].clone()],
                drained: Vec::new(),
            })
            .await;
        assert!(
            matches!(
                duplicate_ack,
                Err(SessionRealizationControlFailure::Invalid(_))
            ),
            "Q9"
        );
        assert_eq!(
            repo.get(&awaken_session_types::SessionId::from("session-phase"))
                .await
                .unwrap()
                .revision,
            after_activate.revision,
            "Q9"
        );

        let acknowledgement = AcknowledgeSessionRealization {
            continuation: None,
            session_id: "session-phase".into(),
            lease: staged.authority.lease,
            published: publish,
            drained: drain,
        };
        let complete = state
            .application
            .realizations()
            .acknowledge_session_realization(acknowledgement.clone())
            .await
            .expect("Q10");
        assert_eq!(complete.action, SessionRealizationAction::Complete, "Q10");
        let after_ack = repo
            .get(&awaken_session_types::SessionId::from("session-phase"))
            .await
            .unwrap();
        assert_eq!(after_ack.execution, SessionExecutionState::Idle, "Q10");
        assert!(after_ack.mcp.attachments[0].publication_acknowledged, "Q10");

        let ack_replay = state
            .application
            .realizations()
            .acknowledge_session_realization(acknowledgement)
            .await
            .expect("Q11");
        assert_eq!(ack_replay.action, SessionRealizationAction::Complete, "Q11");
        assert_eq!(
            repo.get(&awaken_session_types::SessionId::from("session-phase"))
                .await
                .unwrap()
                .revision,
            after_ack.revision,
            "Q11"
        );

        // Simulate an attachment accepted while this Worker-owned Session is
        // idle. It is durable pending work, but only a claimed Run may read the
        // remote custom Skill bytes and acknowledge that Resource generation.
        let mut pending = repo
            .get(&awaken_session_types::SessionId::from("session-phase"))
            .await
            .unwrap();
        let active_resource_revision = pending.resources.active_revision();
        let desired = pending
            .resources
            .active
            .clone()
            .with_skills(vec![
                awaken_session_configuration_contract::resource::ResolvedSkillBinding {
                    kind: awaken_agent_contract::AgentSkillKind::Custom,
                    skill_id: "design".into(),
                    version: 36,
                    bundle_sha256: "sha256-design-v36".into(),
                },
            ])
            .unwrap();
        pending
            .resources
            .prepare(
                &awaken_session_types::SessionId::from("session-phase"),
                desired.clone(),
            )
            .expect("Q12 pending Resource generation");
        let expected_revision = pending.revision;
        let payload = awaken_session_contract::SessionMutationPayload::Replace(pending);
        let payload_hash = payload.stable_hash();
        let mutation = awaken_session_contract::SessionMutation {
            expected_revision,
            idempotency: IdempotencyRecord {
                key: "Q12:pending-resource".into(),
                payload_hash,
            },
            payload,
            lifecycle_facts: Vec::new(),
        };
        assert!(matches!(
            repo.commit("workspace-a", mutation).await.unwrap(),
            awaken_session_contract::SessionMutationResult::Applied { .. }
        ));

        let before_renewal = repo
            .get(&awaken_session_types::SessionId::from("session-phase"))
            .await
            .unwrap();
        let renewal = state
            .application
            .realizations()
            .renew_session_realization(RenewSessionRealization {
                session_id: "session-phase".into(),
                asserted_lease: before_renewal
                    .realization
                    .clone()
                    .expect("Q12 existing lease"),
                requested_expires_at_unix_ms: u64::MAX - 1,
            })
            .await
            .expect("Q12");
        let renewed = repo
            .get(&awaken_session_types::SessionId::from("session-phase"))
            .await
            .unwrap();
        assert_eq!(renewal.lease.expires_at_unix_ms, u64::MAX - 1, "Q12");
        assert_eq!(renewed.realization.as_ref(), Some(&renewal.lease), "Q12");
        assert_eq!(renewed.resources.pending, Some(desired.clone()), "Q12");
        assert_eq!(
            renewed.resources.active_revision(),
            active_resource_revision,
            "Q12"
        );
        assert!(
            renewed
                .resources
                .activations
                .iter()
                .filter(|activation| activation.revision == renewed.resources.revision)
                .all(|activation| activation.attempts == 0 && activation.last_error.is_none()),
            "Q12 lease renewal never attempts pending Resource work"
        );
        assert_eq!(
            renewed.mcp.attachments[0].state, before_renewal.mcp.attachments[0].state,
            "Q12"
        );
        assert_eq!(
            renewed.mcp.attachments[0].publication_acknowledged,
            before_renewal.mcp.attachments[0].publication_acknowledged,
            "Q12"
        );
        assert_eq!(
            renewed.mcp.attachments[0]
                .realization
                .as_ref()
                .expect("Q12 renewed MCP claim")
                .stage_idempotency_key,
            before_renewal.mcp.attachments[0]
                .realization
                .as_ref()
                .expect("Q12 prior MCP claim")
                .stage_idempotency_key,
            "Q12"
        );
        let renewed_revision = renewed.revision;
        let replay = state
            .application
            .realizations()
            .renew_session_realization(RenewSessionRealization {
                session_id: "session-phase".into(),
                asserted_lease: renewal.lease.clone(),
                requested_expires_at_unix_ms: u64::MAX - 1,
            })
            .await
            .expect("Q13 replay");
        assert_eq!(
            replay.lease, renewal.lease,
            "Q13 durable lease, not response age"
        );
        assert_eq!(
            repo.get(&awaken_session_types::SessionId::from("session-phase"))
                .await
                .unwrap()
                .revision,
            renewed_revision,
            "Q13"
        );
    }

    #[tokio::test]
    async fn local_lease_supervision_requires_runtime_projections_not_a_durable_rescan() {
        // L1 a durable active local MCP generation exists, but this protocol
        // fake owns no Runtime slot/renewal port. E1 explicit unsupported error;
        // E2 no durable mutation. This detects a hidden fallback to the removed
        // MCP-only repository scan. Due/owner/expiry scheduling is owned and
        // tested by Host's single realization scheduler, not copied into this
        // wire-cache fixture or driven with a synthetic Worker wall clock.
        let (state, repo) = harness("session-supervised").await;
        state
            .application
            .realizations()
            .realize_session(&awaken_session_types::SessionId::from("session-supervised"))
            .await
            .expect("L1 setup");
        let before = repo
            .get(&awaken_session_types::SessionId::from("session-supervised"))
            .await
            .unwrap();
        assert!(
            state
                .application
                .realizations()
                .renew_due_session_realizations()
                .await
                .is_err(),
            "L1/E1"
        );
        assert_eq!(
            repo.get(&awaken_session_types::SessionId::from("session-supervised"))
                .await
                .unwrap(),
            before,
            "L1/E2"
        );
    }

    #[tokio::test]
    async fn live_lease_takeover_follows_owner_and_incarnation_decision_table() {
        // Cause-effect graph:
        // live lease + exact owner + exact incarnation -> replay;
        // live lease + exact owner + new incarnation -> fence old process and
        // allocate epoch N+1; live lease + different owner -> stale.
        //
        // | Rule | lease | owner | incarnation | Effect |
        // | O1 | live | same | same | replay epoch N |
        // | O2 | live | same | new | claim epoch N+1 |
        // | O3 | live | other | any | StaleOwnership |
        let (state, repo) = harness("session-owner-restart").await;
        let target = awaken_session_execution_contract::SessionRealizationTarget {
            owner: "worker-a".into(),
            runtime_incarnation: "worker-a/incarnation-1".into(),
            lease_expires_at_unix_ms: u64::MAX,
            reassign_existing_lease: false,
        };
        let first = state
            .application
            .realizations()
            .begin_session_realization(BeginSessionRealization {
                expected_resources: None,
                session_id: "session-owner-restart".into(),
                target: target.clone(),
            })
            .await
            .expect("O1 initial claim");
        let replay = state
            .application
            .realizations()
            .begin_session_realization(BeginSessionRealization {
                expected_resources: None,
                session_id: "session-owner-restart".into(),
                target: target.clone(),
            })
            .await
            .expect("O1 replay");
        assert_eq!(replay.authority.lease, first.authority.lease, "O1");

        let restarted = state
            .application
            .realizations()
            .begin_session_realization(BeginSessionRealization {
                expected_resources: None,
                session_id: "session-owner-restart".into(),
                target: awaken_session_execution_contract::SessionRealizationTarget {
                    runtime_incarnation: "worker-a/incarnation-2".into(),
                    ..target.clone()
                },
            })
            .await
            .expect("O2");
        assert_eq!(
            restarted.authority.lease.epoch,
            first.authority.lease.epoch + 1,
            "O2"
        );
        assert_eq!(
            restarted.authority.lease.runtime_incarnation, "worker-a/incarnation-2",
            "O2"
        );
        let persisted = repo
            .get(&awaken_session_types::SessionId::from(
                "session-owner-restart",
            ))
            .await
            .unwrap();
        assert_eq!(
            persisted.mcp.attachments[0]
                .realization
                .as_ref()
                .unwrap()
                .runtime_incarnation,
            "worker-a/incarnation-2",
            "O2 exact generation was reclaimed"
        );

        let other = state
            .application
            .realizations()
            .begin_session_realization(BeginSessionRealization {
                expected_resources: None,
                session_id: "session-owner-restart".into(),
                target: awaken_session_execution_contract::SessionRealizationTarget {
                    owner: "worker-b".into(),
                    runtime_incarnation: "worker-b/incarnation-1".into(),
                    ..target
                },
            })
            .await;
        assert_eq!(
            other.unwrap_err(),
            SessionRealizationControlFailure::StaleOwnership,
            "O3"
        );
    }

    #[tokio::test]
    async fn empty_and_failure_cases_are_generated_from_the_decision_table() {
        // Cause graph: pending Resources without MCP still requires
        // Stage/activation/ack. An exact failure terminalizes Realizing MCP and
        // records retryable Resource evidence once; re-delivery is a no-op.
        //
        // | Rule | Pending resources | MCP | Command | Effect |
        // |---|---|---|---|---|
        // | F0 | F | empty | first assignment | Stage(prepare=true) |
        // | F1 | T | empty | begin | Stage(prepare=true) |
        // | F2 | T | empty | activate+ack | idle, one commit per phase |
        // | F3 | T | Realizing | fail | Failed + activation_failed |
        // | F4 | T | Failed | same fail | replay/no revision |
        // | F5 | any | Failed | later begin/retry | Terminal; never Complete |
        let mut baseline_only = persisted_session("session-baseline-only");
        baseline_only.resources = Default::default();
        baseline_only.mcp = SessionMcpAttachmentSet::default();
        let (baseline_state, _) = harness_for(baseline_only).await;
        let target = awaken_session_execution_contract::SessionRealizationTarget {
            owner: "worker-a".into(),
            runtime_incarnation: "worker-a/incarnation-1".into(),
            lease_expires_at_unix_ms: u64::MAX,
            reassign_existing_lease: false,
        };
        let baseline_stage = baseline_state
            .application
            .realizations()
            .begin_session_realization(BeginSessionRealization {
                expected_resources: None,
                session_id: "session-baseline-only".into(),
                target: target.clone(),
            })
            .await
            .expect("F0");
        assert!(matches!(
            baseline_stage.action,
            SessionRealizationAction::Stage {
                prepare_session: true,
                ref mcp_stages,
            } if mcp_stages.is_empty()
        ));

        let mut empty = persisted_session("session-empty");
        empty.mcp = SessionMcpAttachmentSet::default();
        let (empty_state, empty_repo) = harness_for(empty).await;
        let staged = empty_state
            .application
            .realizations()
            .begin_session_realization(BeginSessionRealization {
                expected_resources: None,
                session_id: "session-empty".into(),
                target: target.clone(),
            })
            .await
            .expect("F1");
        assert!(
            matches!(
                staged.action,
                SessionRealizationAction::Stage {
                    prepare_session: true,
                    ref mcp_stages,
                } if mcp_stages.is_empty()
            ),
            "F1"
        );
        let activated = empty_state
            .application
            .realizations()
            .activate_session_realization(ActivateSessionRealization {
                session_id: "session-empty".into(),
                lease: staged.authority.lease.clone(),
                prepared_resource_revision: Some(staged.projection.resource_revision),
                mcp_receipts: Vec::new(),
            })
            .await
            .expect("F2 activate");
        assert!(
            matches!(
                activated.action,
                SessionRealizationAction::Publish {
                    ref publish,
                    ref drain,
                } if publish.is_empty() && drain.is_empty()
            ),
            "F2"
        );
        empty_state
            .application
            .realizations()
            .acknowledge_session_realization(AcknowledgeSessionRealization {
                continuation: None,
                session_id: "session-empty".into(),
                lease: staged.authority.lease,
                published: Vec::new(),
                drained: Vec::new(),
            })
            .await
            .expect("F2 acknowledge");
        assert_eq!(
            empty_repo
                .get(&awaken_session_types::SessionId::from("session-empty"))
                .await
                .unwrap()
                .execution,
            SessionExecutionState::Idle,
            "F2"
        );

        let (failed_state, failed_repo) = harness("session-failed").await;
        let staged = failed_state
            .application
            .realizations()
            .begin_session_realization(BeginSessionRealization {
                expected_resources: None,
                session_id: "session-failed".into(),
                target,
            })
            .await
            .unwrap();
        let failure = FailSessionRealization {
            session_id: "session-failed".into(),
            lease: staged.authority.lease,
            prepared_resource_revision: Some(staged.projection.resource_revision),
            retryable: false,
            not_ready: false,
            source_run_id: None,
            reason: "stage failed".into(),
            code: None,
        };
        failed_state
            .application
            .realizations()
            .fail_session_realization(failure.clone())
            .await
            .expect("F3");
        let after_failure = failed_repo
            .get(&awaken_session_types::SessionId::from("session-failed"))
            .await
            .unwrap();
        assert_eq!(
            after_failure.execution,
            SessionExecutionState::ActivationFailed,
            "F3"
        );
        assert_eq!(
            after_failure.mcp.attachments[0].state,
            McpAttachmentState::Failed,
            "F3"
        );
        failed_state
            .application
            .realizations()
            .fail_session_realization(failure)
            .await
            .expect("F4");
        assert_eq!(
            failed_repo
                .get(&awaken_session_types::SessionId::from("session-failed"))
                .await
                .unwrap()
                .revision,
            after_failure.revision,
            "F4"
        );
        assert_eq!(
            failed_state
                .application
                .realizations()
                .begin_session_realization(BeginSessionRealization {
                    expected_resources: None,
                    session_id: "session-failed".into(),
                    target: awaken_session_execution_contract::SessionRealizationTarget {
                        owner: "worker-a".into(),
                        runtime_incarnation: "worker-a/incarnation-2".into(),
                        lease_expires_at_unix_ms: u64::MAX,
                        reassign_existing_lease: false,
                    },
                })
                .await,
            Err(SessionRealizationControlFailure::Terminal),
            "F5 an unclassified failure carries no cause"
        );
    }
}
