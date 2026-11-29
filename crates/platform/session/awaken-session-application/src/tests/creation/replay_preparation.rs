use super::*;

#[tokio::test]
async fn public_create_replay_recovers_only_the_original_empty_worker_root() {
    // C1 exact/mismatched durable receipt; C2 public ClientRequest/product/private;
    // C3 external cloud/self-hosted/Coordinator; C4 empty/initial Events/terminal;
    // C5 awaiting/accepted preflight or direct-create replay; C6 concurrent and later exact retries.
    // R0 !C1 -> mismatch, no write. R1 exact+public+external+empty+Preparing ->
    // one durable preparation request on the original root. R2 product/private,
    // self-hosted/Coordinator, initial Events or terminal -> original behavior,
    // no preparation request. R3 concurrent/later R1 -> that same revision.
    // Initial Events own an active wake, so those two causes are constrained
    // together. Runtime preparation, dispatch and lifecycle facts remain absent:
    // this command records demand; the ordinary Worker remains its effect owner.
    let repository: Arc<dyn crate::SessionStore> = Arc::new(
        awaken_session_store::SqliteManagedSessionRepository::open_in_memory()
            .await
            .unwrap(),
    );
    let runtime = Arc::new(RecordingCreateRuntime::default());
    let environments = Arc::new(RecordingEnvironmentSource::default());
    let application = SessionApplicationBuilder::fixture(
        runtime.clone(),
        Arc::new(NoopMcpRealizer),
        crate::SessionPersistence::new(repository.clone(), awaken_time::system_clock()),
        environments.clone(),
        {
            let probe = Arc::new(crate::ExecutionObservationProbe::default());
            crate::SessionExecutionAdmission::new(probe.clone(), probe.clone(), probe)
        },
        Arc::new(awaken_ext_builtin_tools::WebToolConfigurationCompiler),
    )
    .configuration(SessionApplicationConfiguration {
        execution_placement: SessionExecutionPlacement::RegisteredWorker,
        ..Default::default()
    })
    .build()
    .unwrap();
    for path in ["awaiting", "accepted", "create"] {
        let direct = path == "create";
        let accept = path == "accepted";
        for case in [
            "legacy",
            "product",
            "private",
            "self-hosted",
            "coordinator",
            "initial",
            "terminal",
        ] {
            let id = format!("legacy-replay-{path}-{case}");
            let receipt = if case == "product" {
                crate::SessionCreateReceipt::Profiled
            } else {
                crate::SessionCreateReceipt::ClientRequest
            }
            .record(&id, "original-request".into());
            let binding = (case == "private").then(|| {
                awaken_session_contract::SessionPrivateBinding::new(
                    "org-a".into(),
                    "desk".into(),
                    "alice".into(),
                    "workspace".into(),
                    1,
                )
                .unwrap()
            });
            let make_command = || {
                let mut command = creation_command(&id);
                command.intent.control.environment.self_hosted = case == "self-hosted";
                command.intent.control.runtime_placement = if case == "coordinator" {
                    awaken_session_types::SessionRuntimePlacement::Local
                } else {
                    awaken_session_types::SessionRuntimePlacement::Worker
                };
                command.idempotency = Some(receipt.clone());
                if case == "initial" {
                    command.initial_events = Some(
                        awaken_session_contract::SessionInitialEventPlan::compile(
                            &awaken_session_types::SessionId::from(id.as_str()),
                            "original-initial",
                            vec![awaken_session_contract::SessionEventInput::UserMessage {
                                content: vec![
                                    awaken_agent_contract::agent::content::ContentBlock::text(
                                        "original input",
                                    ),
                                ],
                            }],
                        )
                        .unwrap(),
                    );
                }
                command
            };
            // The protocol-neutral accepting entry models the old complete
            // durable root, before public create started requesting preparation.
            let mut original = if let Some(binding) = &binding {
                application
                    .creation_commands
                    .accept_private_session(binding.clone(), make_command())
                    .await
            } else {
                application
                    .creation_commands
                    .accept_session(make_command())
                    .await
            }
            .unwrap();
            assert!(
                !original
                    .realization_progress()
                    .run_free_initial_preparation()
            );
            if case == "terminal" {
                original.execution = awaken_session_contract::SessionExecutionState::Terminated;
                let payload =
                    awaken_session_contract::SessionMutationPayload::Replace(original.clone());
                repository
                    .commit(
                        "workspace",
                        awaken_session_contract::SessionMutation {
                            expected_revision: original.revision,
                            idempotency: awaken_session_contract::IdempotencyRecord {
                                key: "seed-terminal".into(),
                                payload_hash: payload.stable_hash(),
                            },
                            payload,
                            lifecycle_facts: vec![],
                        },
                    )
                    .await
                    .unwrap();
                original = repository.get(&original.session_id).await.unwrap();
            }
            let replay = |changed: bool| {
                let mut command = make_command();
                if changed {
                    command.idempotency.as_mut().unwrap().payload_hash = "different-request".into();
                }
                let binding = binding.clone();
                let application = &application;
                let session_id = original.session_id.clone();
                async move {
                    if direct {
                        if let Some(binding) = binding {
                            application
                                .creation_commands
                                .accept_private_session(binding, command)
                                .await
                        } else {
                            application.creation_commands.accept_session(command).await
                        }
                    } else {
                        let record = command.idempotency.unwrap();
                        if accept {
                            if let Some(binding) = binding {
                                crate::SessionCreation::replay_accepted_private_session_create(
                                    application.creation_commands.as_ref(),
                                    &binding,
                                    &session_id,
                                    &record,
                                )
                                .await
                            } else {
                                crate::SessionCreation::replay_accepted_session_create(
                                    application.creation_commands.as_ref(),
                                    "workspace",
                                    &session_id,
                                    &record,
                                )
                                .await
                            }
                        } else if let Some(binding) = binding {
                            crate::SessionCreation::replay_private_session_create(
                                application.creation_commands.as_ref(),
                                &binding,
                                &session_id,
                                &record,
                            )
                            .await
                        } else {
                            crate::SessionCreation::replay_session_create(
                                application.creation_commands.as_ref(),
                                "workspace",
                                &session_id,
                                &record,
                            )
                            .await
                        }
                        .map(|root| root.expect("original durable root"))
                    }
                }
            };
            assert!(
                matches!(
                    replay(true).await,
                    Err(SessionCreationError::IdempotencyMismatch)
                ),
                "R0 {case}"
            );
            assert_eq!(
                repository.get(&original.session_id).await.unwrap(),
                original,
                "R0 unchanged"
            );
            let (left, right) = tokio::join!(replay(false), replay(false));
            let left = left.unwrap();
            let right = right.unwrap();
            let latest = repository.get(&original.session_id).await.unwrap();
            assert_eq!(left.session_id, original.session_id);
            assert_eq!(right.session_id, original.session_id);
            if case == "legacy" {
                assert!(
                    latest.needs_run_free_preparation_worker(),
                    "R1 original root must be offered before its first message, direct={direct}"
                );
                assert_eq!(
                    latest.revision.0,
                    original.revision.0 + 1,
                    "R3 one request CAS"
                );
                assert!(latest.event_batches.is_empty());
                assert!(latest.realization.is_none());
            } else {
                assert_eq!(latest, original, "R2 {case} retains its original path");
            }
            replay(false).await.unwrap();
            assert_eq!(
                repository.get(&original.session_id).await.unwrap(),
                latest,
                "R3 later retry"
            );
        }
    }
    assert_eq!(runtime.baseline_installs.load(Ordering::SeqCst), 0);
    assert_eq!(runtime.preparations.load(Ordering::SeqCst), 0);
    assert_eq!(environments.dispatch_calls.load(Ordering::SeqCst), 0);
    assert!(repository.pending_lifecycle().await.unwrap().is_empty());
}
