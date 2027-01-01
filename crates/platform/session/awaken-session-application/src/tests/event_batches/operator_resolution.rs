//! Operator terminal race over the original SQLite Root CAS and pause fixture.
use super::*;
use awaken_agent_contract::agent::operator_input::{OperatorInput, OperatorInputOutcome};
use awaken_agent_contract::thread::read::recovery::RunRecoverySnapshot;
use awaken_session_contract::{SessionEventBatch, SessionEventProjectionAnchor};

#[tokio::test]
async fn unknown_retained_operator_source_cannot_block_the_original_interrupt_owner() {
    // C1 original Root retained an operator before source loss; C2 a later
    // original Interrupt is present; C3 the operator's exact Thread is unknown.
    // The old control completes/marks its OWN receipt first; operator then
    // remains unresolved and source failure is returned. No fabricated Apply,
    // skipped gap or new cancel mechanism. Real SQLite Root CAS and original
    // controlled interruption/runtime fixture are reused.
    let id = SessionId::from("operator-source-down-control");
    let repo = Arc::new(
        awaken_session_store::SqliteManagedSessionRepository::open_in_memory()
            .await
            .unwrap(),
    );
    create(repo.as_ref(), persisted(id.as_str(), false, "idle")).await;
    let runtime = Arc::new(EventBatchRuntime::default());
    let app = application_with_runtime(
        runtime.clone(),
        repo.clone(),
        Arc::new(RecordingEnvironmentSource::default()),
    );
    let mut root = app.mutations.session_aggregate(&id).await.unwrap();
    let revision = awaken_session_types::SessionRevision(root.revision.0 + 1);
    let mut batch = SessionEventBatch::compile(
        &id,
        awaken_session_contract::session_event_batch_id(&id, revision).unwrap(),
        vec![
            SessionEventInput::RunOperator {
                run_id: RunId("unknown-run".into()),
                input: OperatorInput::Guidance {
                    text: "retained original input".into(),
                },
            },
            SessionEventInput::Interrupt(awaken_session_contract::SessionEventInterrupt {
                requested_target: None,
                targets: vec![awaken_session_contract::SessionThreadTarget::Primary],
            }),
        ],
    )
    .unwrap();
    batch.admitted_revision = revision;
    batch.admission_projection_anchor = Some(SessionEventProjectionAnchor {
        source_commit_cursor: 1,
    });
    root.events().append_batch(batch).unwrap();
    let committed = app
        .mutations
        .commit_session_snapshot_with_outcome(
            "workspace",
            root,
            "test-original-retained-source",
            vec![],
        )
        .await
        .unwrap();
    // C1 requires a fresh retained source, not an absorbing setup replay.
    assert!(
        committed.transitioned(),
        "C1 retained source won the Root CAS"
    );
    assert_eq!(
        committed.committed_revision(),
        revision,
        "C1 original receipt"
    );
    assert!(
        app.event_batches
            .drive_session_event_batches(&id, None)
            .await
            .is_err()
    );
    assert_eq!(
        runtime.primary_interrupt_calls.load(Ordering::SeqCst),
        1,
        "old control ran before unknown operator source"
    );
    let root = repo.get(&id).await.unwrap();
    assert!(!root.event_batches[0].events[0].processed);
    assert!(root.event_batches[0].events[1].processed);
}

#[tokio::test]
async fn late_operator_root_cas_is_resolved_on_settlement_retry_from_the_same_terminal_prefix() {
    // T1 executor's last Root-prefix read contains no operator, then its exact
    // Run terminal prefix is captured. T2 pause the ORIGINAL settlement CAS;
    // a late admitted Root operator wins another real SQLite CAS. T3 the stale
    // settlement conflicts, reloads Root and resolves NotApplied from the SAME
    // immutable terminal prefix before activity closure. T4 missing/bad prefix
    // is zero-write; T5 original key/body replay retains the operation ref and
    // creates no new revision/effect despite current Unsupported/Ended state.
    // The late admission is seeded through the original Root mutation (producer
    // capability is still uninstalled), and Thread truth is the existing fake's
    // controlled typed prefix. This proves Root/CAS composition, NOT real
    // provider/Worker/operator HTTP authority or physical execution.
    let id = SessionId::from("operator-terminal-root-race");
    let durable = Arc::new(
        awaken_session_store::SqliteManagedSessionRepository::open_in_memory()
            .await
            .unwrap(),
    );
    create(durable.as_ref(), persisted(id.as_str(), false, "idle")).await;
    let faulting = Arc::new(FaultingSessionRepository::new(durable.clone()));
    let runtime = Arc::new(EventBatchRuntime::default());
    let app = Arc::new(application_with_runtime(
        runtime.clone(),
        faulting.clone(),
        Arc::new(RecordingEnvironmentSource::default()),
    ));
    let (accepted, error) = app
        .event_batches
        .append_and_drive_session_event_batch_idempotent(
            &id,
            vec![SessionEventInput::UserMessage {
                content: vec![ContentBlock::text("initial task")],
            }],
            None,
            None,
            Some(("initial".into(), "initial-fingerprint".into())),
        )
        .await
        .unwrap();
    assert!(error.is_none());
    let batch = accepted.into_batch().unwrap();
    let SessionEventCommand::UserMessage { run_id: run, .. } = &batch.events[0].event else {
        panic!("original User owner");
    };
    let run = run.clone();
    let before = durable.get(&id).await.unwrap();
    assert!(
        awaken_session_contract::accepted_session_operator_inputs(&id, &run, &before.event_batches)
            .unwrap()
            .is_empty(),
        "T1 last read has no operator"
    );
    let epoch = runtime.activity_epoch(&run);
    runtime.end(&run);
    let mut snapshot: RunRecoverySnapshot = runtime
        .session_thread_run_recovery_snapshot(&id, id.as_str(), &run, None)
        .await
        .unwrap()
        .unwrap();
    let source = snapshot.store_cursor.max(
        before
            .running_interval
            .as_ref()
            .and_then(|interval| interval.admitted_after_commit_cursor)
            .unwrap_or_default(),
    ) + 1;
    let draft: awaken_agent_contract::audit::draft::Draft =
        awaken_agent_contract::audit::run_event::RunEvent::RunStateChanged {
            state: RunState::Ended(EndCause::NaturalEnd),
            await_reason: None,
            await_target: None,
        }
        .into();
    // Replace any pre-synthesized terminal RunStateChanged event for `run` so
    // the snapshot carries exactly one terminal lifecycle coordinate at `source`.
    snapshot
        .events
        .retain(|event| !(event.run_id == run && event.kind == draft.kind));
    snapshot
        .events
        .push(awaken_agent_contract::audit::record::Record {
            sequence: awaken_agent_contract::encode_run_lifecycle_cursor(source, 0)
                .unwrap()
                .0,
            run_id: run.clone(),
            kind: draft.kind,
            payload: draft.payload,
        });
    snapshot.store_cursor = source;
    let observation =
        awaken_session_contract::SessionRuntimeIntervalObservation::from_committed_boundary(
            epoch,
            &ThreadId(id.to_string()),
            &run,
            &RunState::Ended(EndCause::NaturalEnd),
            &snapshot,
        )
        .unwrap()
        .unwrap();
    // A fresh Thread read after capture would be a different source, not a repair
    // for the CAS retry. Reuse the fixture's original read fault as the oracle.
    *runtime.recovery_read_error.lock().unwrap() =
        Some(RunError::unavailable("must reuse captured exact prefix"));
    let pause = faulting.pause_next_mutation("settle-event-dispatch");
    let settler = {
        let app = app.clone();
        let id = id.clone();
        let run = run.clone();
        let snapshot = snapshot.clone();
        let observation = observation.clone();
        tokio::spawn(async move {
            app.lifecycle()
                .settle_user_event_dispatch_observed(
                    &id,
                    epoch,
                    observation,
                    &run,
                    awaken_session_contract::SessionAgentRunBoundary::Completed,
                    Some(&snapshot),
                )
                .await
        })
    };
    tokio::time::timeout(std::time::Duration::from_secs(5), pause.entered.notified())
        .await
        .unwrap();
    let mut candidate = app.mutations.session_aggregate(&id).await.unwrap();
    let revision = awaken_session_types::SessionRevision(candidate.revision.0 + 1);
    let input = SessionEventInput::RunOperator {
        run_id: run.clone(),
        input: OperatorInput::Guidance {
            text: "accepted after the final read".into(),
        },
    };
    let mut late = SessionEventBatch::compile(
        &id,
        awaken_session_contract::session_event_batch_id(&id, revision).unwrap(),
        vec![input.clone()],
    )
    .unwrap();
    late.admitted_revision = revision;
    late.admission_projection_anchor = Some(SessionEventProjectionAnchor {
        source_commit_cursor: source - 1,
    });
    late.idempotency_key = Some("late-key".into());
    late.request_fingerprint = Some("late-body-fingerprint".into());
    let original_ref = (
        late.batch_id.clone(),
        late.admitted_revision,
        late.events[0].event.operation_id().to_string(),
    );
    candidate.events().append_batch(late).unwrap();
    let owner = app.mutations.owner(&id).await.unwrap();
    let late_commit = app
        .mutations
        .commit_session_snapshot_with_record(
            &owner,
            candidate,
            // A keyed Event append uses the same canonical receipt as public
            // admission. A generic Root snapshot receipt cannot stand in for it.
            awaken_session_contract::IdempotencyRecord::event_admission(
                "late-key",
                "late-body-fingerprint",
            ),
            Vec::new(),
        )
        .await
        .unwrap();
    // T2 must win the intervening CAS; a replay is not a new late admission.
    assert!(
        late_commit.transitioned(),
        "T2 late admission won the Root CAS"
    );
    assert_eq!(
        late_commit.committed_revision(),
        revision,
        "T2 original receipt"
    );
    let late_root = durable.get(&id).await.unwrap();
    let bytes = serde_json::to_vec(&late_root).unwrap();
    assert!(
        app.lifecycle()
            .settle_user_event_dispatch_observed(
                &id,
                epoch,
                observation.clone(),
                &run,
                awaken_session_contract::SessionAgentRunBoundary::Completed,
                None
            )
            .await
            .is_err(),
        "T4 source required, no placeholder"
    );
    assert_eq!(
        serde_json::to_vec(&durable.get(&id).await.unwrap()).unwrap(),
        bytes
    );
    let mut truncated = snapshot.clone();
    truncated.store_cursor = source - 1;
    assert!(
        app.lifecycle()
            .settle_user_event_dispatch_observed(
                &id,
                epoch,
                observation.clone(),
                &run,
                awaken_session_contract::SessionAgentRunBoundary::Completed,
                Some(&truncated)
            )
            .await
            .is_err(),
        "T4 truncated source unknown"
    );
    assert_eq!(
        serde_json::to_vec(&durable.get(&id).await.unwrap()).unwrap(),
        bytes
    );
    pause.release.notify_one();
    let settled = tokio::time::timeout(std::time::Duration::from_secs(10), settler)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(
        matches!(
            pause.result.lock().unwrap().as_ref(),
            Some(awaken_session_contract::SessionMutationResult::Conflict { .. })
        ),
        "T2 real stale SQLite CAS"
    );
    assert_eq!(
        settled.execution,
        SessionExecutionState::Idle,
        "T3 resolved, not forever Running"
    );
    assert!(settled.active_activity_epochs.is_empty());
    let input = awaken_session_contract::accepted_session_operator_inputs(
        &id,
        &run,
        &settled.event_batches,
    )
    .unwrap()
    .remove(0)
    .into_input();
    assert!(
        matches!(snapshot.operator_input_resolution(&input).unwrap().outcome(), OperatorInputOutcome::NotApplied{source_commit_cursor,..} if source_commit_cursor==source)
    );
    let entry = settled
        .event_batches
        .iter()
        .flat_map(|batch| &batch.events)
        .find(|entry| entry.event.operation_id() == original_ref.2)
        .unwrap();
    assert!(entry.processed, "T3 processed means resolved, not Applied");
    assert_eq!(
        entry.projection_anchor.unwrap().source_commit_cursor,
        source
    );
    assert!(
        runtime.recovery_read_error.lock().unwrap().is_some(),
        "T3 no second Thread read"
    );
    let prior = serde_json::to_vec(&durable.get(&id).await.unwrap()).unwrap();
    let replay = app
        .event_batches
        .admit_session_event_batch_idempotent(
            &id,
            vec![SessionEventInput::RunOperator {
                run_id: run.clone(),
                input: OperatorInput::Guidance {
                    text: "accepted after the final read".into(),
                },
            }],
            None,
            None,
            Some(("late-key".into(), "late-body-fingerprint".into())),
        )
        .await
        .unwrap()
        .into_batch()
        .unwrap();
    assert_eq!(
        (
            replay.batch_id,
            replay.admitted_revision,
            replay.events[0].event.operation_id().to_string()
        ),
        original_ref,
        "T5 original operation ref"
    );
    assert_eq!(
        serde_json::to_vec(&durable.get(&id).await.unwrap()).unwrap(),
        prior,
        "T5 receipt-first zero write"
    );
}
