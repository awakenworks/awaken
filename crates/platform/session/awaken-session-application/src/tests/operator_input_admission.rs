//! The original application admission boundary refuses an uninstalled operator.
use super::event_batches::EventBatchRuntime;
use super::*;
use awaken_agent_contract::RunId;
use awaken_agent_contract::agent::operator_input::OperatorInput;
use awaken_session_contract::SessionEventInput;

#[tokio::test]
async fn uninstalled_operator_source_is_unsupported_before_any_root_write() {
    // U1/U2 Guidance or Pause, no actual executor+physical-reader capability ->
    // classified Unsupported before Root CAS: complete original Root/revision,
    // event batches and activity state remain byte-equivalent. Syntax, codec6
    // and a hidden UI do not authorize acceptance. This calls the same public
    // application method as the production protocol/controller, not a duplicate
    // guard or a new repository. Positive installation belongs to its later
    // per-attempt/Native/ACP integration cases.
    for (name, input) in [
        (
            "guidance",
            OperatorInput::Guidance {
                text: "keep the current task".into(),
            },
        ),
        ("pause", OperatorInput::Pause {}),
    ] {
        let id = awaken_session_types::SessionId::from(format!("unsupported-operator-{name}"));
        let repository: Arc<dyn crate::SessionStore> = Arc::new(
            awaken_session_store::SqliteManagedSessionRepository::open_in_memory()
                .await
                .unwrap(),
        );
        create(repository.as_ref(), persisted(id.as_str(), false, "idle")).await;
        let before = serde_json::to_value(repository.get(&id).await.unwrap()).unwrap();
        // Positive original dispatch evidence for an old, unclaimable Run:
        // absence of its reader/leaf demand is known Unsupported, not a fake
        // empty queue or a test Probe's unknown read failure.
        use awaken_dispatch_contract::SessionRunReservations as _;
        let queue = Arc::new(awaken_dispatch::MemoryDispatchStore::new(system_clock()));
        let messages = vec![awaken_agent_contract::agent::message::Message::text(
            awaken_agent_contract::agent::message::Id("initial-task".into()),
            awaken_agent_contract::agent::message::Role::User,
            "initial task",
        )];
        let activation = awaken_runtime_contract::RunActivation::new(
            RunId("exact-run".into()),
            awaken_agent_contract::ThreadId(id.to_string()),
            awaken_runtime_contract::ExecutableAgentSnapshot::builder("test-agent")
                .model(
                    awaken_runtime_contract::ModelBinding::parse("test", "model", "native")
                        .expect("valid native fixture binding"),
                )
                .build(),
            messages.clone(),
        );
        let command = awaken_session_execution_contract::AdmitSessionRun {
            session_id: id.clone(),
            agent_id: "test-agent".into(),
            operation_id: "old-start".into(),
            run_id: activation.run_id.clone(),
            messages,
            data_subject_id: None,
            traceparent: None,
            execution_requirements: Default::default(),
            replacement: Default::default(),
            private_task_input: None,
        };
        queue
            .reserve_session_run(
                awaken_dispatch_contract::RunDispatch::new(activation)
                    .for_session(awaken_agent_contract::ThreadId(id.to_string()))
                    .with_session_command_fingerprint(command.command_fingerprint()),
                30_000,
            )
            .await
            .unwrap();
        let probe = Arc::new(crate::ExecutionObservationProbe::default());
        let app = configured_application(
            Arc::new(EventBatchRuntime::default()),
            SessionPersistence::new(repository.clone(), system_clock()),
            Arc::new(RecordingEnvironmentSource::default()),
            Default::default(),
            None,
            crate::SessionExecutionAdmission::new(queue, probe.clone(), probe),
        );
        let error = app
            .event_batches
            .append_and_drive_session_event_batch_idempotent(
                &id,
                vec![SessionEventInput::RunOperator {
                    run_id: RunId("exact-run".into()),
                    input,
                }],
                None,
                None,
                Some((format!("operator-{name}"), format!("body-{name}"))),
            )
            .await
            .unwrap_err();
        assert_eq!(error.code, "durable_operator_input_unsupported");
        assert_eq!(
            serde_json::to_value(repository.get(&id).await.unwrap()).unwrap(),
            before,
            "U1/U2 no Root write or new activity"
        );
    }
}
