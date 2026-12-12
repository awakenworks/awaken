//! T12-C01 protocol rows: batch boundaries, invalid targets, the legal
//! budget-paused no-op and the admission error precedence of
//! `ManagedState::send_events(_attributed)`. Every payload is first parsed as
//! a valid `SendEventsRequest` (the JSON grammar accepts it), so each refusal
//! below is business admission, never wire grammar.

use super::*;
use awaken_protocol_managed_testkit::CoordinatedRuntimeFake;
use awaken_runtime_contract::runs::RunErrorKind;

/// Negative control: the payload is grammatically valid Managed wire JSON.
fn grammar_valid(payload: serde_json::Value) -> SendEventsRequest {
    serde_json::from_value(payload).expect("NC: the payload is a valid SendEventsRequest")
}

fn interrupt(thread: Option<&str>) -> SendEventsRequest {
    grammar_valid(serde_json::json!({
        "events": [{"type": "user.interrupt", "session_thread_id": thread}]
    }))
}

async fn root(state: &ManagedState, session_id: &str) -> awaken_session_contract::PersistedSession {
    state
        .roles
        .roots
        .session(&SessionId::from(session_id))
        .await
        .expect("root is readable")
}

async fn root_json(state: &ManagedState, session_id: &str) -> serde_json::Value {
    serde_json::to_value(root(state, session_id).await).unwrap()
}

fn assert_bad_request(error: &StateError, message: &str, row: &str) {
    match error {
        StateError::Run(error) => {
            assert_eq!(error.kind, RunErrorKind::BadRequest, "{row}: {error:?}");
            assert_eq!(error.code, "invalid_request", "{row}");
            assert_eq!(error.message, message, "{row}");
        }
        other => panic!("{row}: expected a bad request, got {other:?}"),
    }
}

async fn coordinated_root() -> (CoordinatedRuntimeFake, Arc<ManagedState>, String) {
    let runtime = CoordinatedRuntimeFake::default();
    runtime.defer_child_completion();
    let state = Arc::new(ManagedState::new(runtime.clone()).await);
    let session = state
        .create_session(
            serde_json::from_value(serde_json::json!({
                "agent": "coder", "environment_id": "env_default"
            }))
            .unwrap(),
            awaken_tenancy::DEFAULT_WORKSPACE_ID,
        )
        .await
        .unwrap();
    (runtime, state, session.id)
}

async fn coordinated_session() -> (CoordinatedRuntimeFake, Arc<ManagedState>, String) {
    let (runtime, state, session_id) = Box::pin(coordinated_root()).await;
    <CoordinatedRuntimeFake as SessionRuns>::run(
        &runtime,
        "coder",
        &session_id,
        vec![ContentBlock::text("coordinate")],
    )
    .await
    .expect("committed coordinated child");
    (runtime, state, session_id)
}

#[tokio::test]
async fn ghost_and_archived_child_interrupt_targets_have_zero_effect() {
    // | Row | interrupt selector             | effect                                     |
    // | T1  | unknown child ("ghost")        | BadRequest, root unchanged, 0 interrupts   |
    // | T2  | canonically archived child     | BadRequest, root unchanged, 0 interrupts   |
    // | T3  | live child (positive control)  | one batch, exactly one child interrupt     |
    let (runtime, state, session_id) = Box::pin(coordinated_session()).await;
    let child_id = CoordinatedRuntimeFake::CHILD_THREAD_ID;

    for (row, ghost) in [("T1", "sthr_ghost"), ("T1-legacy", "ghost")] {
        let before = root_json(&state, &session_id).await;
        let error = state
            .send_events(&session_id, interrupt(Some(ghost)))
            .await
            .expect_err("T1 ghost child target is refused");
        assert_bad_request(
            &error,
            "session_thread_id does not name a thread in this session",
            row,
        );
        assert_eq!(
            root_json(&state, &session_id).await,
            before,
            "{row}: root unchanged"
        );
        assert!(
            runtime.take_interrupts().is_empty(),
            "{row}: zero interrupt effects"
        );
    }

    let batches = root(&state, &session_id).await.event_batches.len();
    state
        .send_events(&session_id, interrupt(Some(child_id)))
        .await
        .expect("T3 live child interrupt is admitted");
    assert_eq!(
        runtime.take_interrupts(),
        vec![format!("child:{session_id}:{child_id}")],
        "T3 exactly the selected child"
    );
    assert_eq!(
        root(&state, &session_id).await.event_batches.len(),
        batches + 1,
        "T3"
    );

    <CoordinatedRuntimeFake as awaken_session_execution_contract::ChildRunCoordination>::archive_session_thread(
        &runtime,
        &SessionId::from(&session_id),
        child_id,
    )
    .await
    .expect("T2 canonical archive transition");
    let before = root_json(&state, &session_id).await;
    let error = state
        .send_events_attributed(
            &session_id,
            interrupt(Some(child_id)),
            None,
            Some("t2".into()),
        )
        .await
        .expect_err("T2 archived child target is refused");
    assert_bad_request(
        &error,
        "an archived or terminated session thread cannot be interrupted",
        "T2",
    );
    assert_eq!(
        root_json(&state, &session_id).await,
        before,
        "T2 root unchanged"
    );
    assert!(
        runtime.take_interrupts().is_empty(),
        "T2 zero interrupt effects"
    );
}

async fn plain_session() -> (RehydrateFake, Arc<ManagedState>, String) {
    let runtime = RehydrateFake::default();
    let state = Arc::new(ManagedState::new(runtime.clone()).await);
    let session = state
        .create_session(
            serde_json::from_value(serde_json::json!({
                "agent": "coder", "environment_id": "env_default"
            }))
            .unwrap(),
            awaken_tenancy::DEFAULT_WORKSPACE_ID,
        )
        .await
        .unwrap();
    (runtime, state, session.id)
}

fn user_messages(count: usize) -> SendEventsRequest {
    grammar_valid(serde_json::json!({
        "events": (0..count)
            .map(|index| serde_json::json!({
                "type": "user.message",
                "content": [{"type": "text", "text": format!("message {index}")}]
            }))
            .collect::<Vec<_>>()
    }))
}

fn file_documents(per_event: &[usize]) -> SendEventsRequest {
    let mut next = 0usize;
    grammar_valid(serde_json::json!({
        "events": per_event
            .iter()
            .map(|count| {
                let content = (0..*count)
                    .map(|_| {
                        next += 1;
                        serde_json::json!({
                            "type": "document",
                            "source": {"type": "file", "file_id": format!("file-{next}")}
                        })
                    })
                    .collect::<Vec<_>>();
                serde_json::json!({"type": "user.message", "content": content})
            })
            .collect::<Vec<_>>()
    }))
}

#[tokio::test]
async fn ordinary_batch_of_51_entries_is_one_batch_and_file_documents_cap_at_100() {
    // | Row | batch                                       | effect                       |
    // | B1  | 51 ordinary user.message entries            | accepted as exactly one batch |
    // | B2  | 101 file-sourced documents over two events  | BadRequest, zero facts        |
    // | B3  | exactly 100 file-sourced documents          | passes the cap                |
    let (_runtime, state, session_id) = Box::pin(plain_session()).await;
    let batches = root(&state, &session_id).await.event_batches.len();
    let receipt = state
        .send_events(&session_id, user_messages(51))
        .await
        .expect("B1 a 51-entry ordinary batch is admitted");
    assert_eq!(receipt.data.len(), 51, "B1 one receipt per entry");
    let persisted = root(&state, &session_id).await;
    assert_eq!(
        persisted.event_batches.len(),
        batches + 1,
        "B1 exactly one batch"
    );
    assert_eq!(
        persisted.event_batches.last().unwrap().events.len(),
        51,
        "B1 the batch retains every entry in one admission"
    );

    let before = root_json(&state, &session_id).await;
    let error = state
        .send_events_attributed(
            &session_id,
            file_documents(&[51, 50]),
            None,
            Some("b2".into()),
        )
        .await
        .expect_err("B2 101 file documents exceed the batch cap");
    assert_bad_request(
        &error,
        "event batch supports at most 100 file-sourced document blocks",
        "B2",
    );
    assert_eq!(
        root_json(&state, &session_id).await,
        before,
        "B2 zero facts"
    );

    if let Err(StateError::Run(error)) = state
        .send_events(&session_id, file_documents(&[50, 50]))
        .await
    {
        assert_ne!(
            error.message, "event batch supports at most 100 file-sourced document blocks",
            "B3 exactly 100 documents are within the cap"
        );
    }
}

fn budget_paused_root(session_id: &str) -> awaken_session_contract::PersistedSession {
    let mut persisted = crate::state::tests::sample_persisted(session_id);
    persisted.budget = awaken_session_contract::SessionBudgetState::Active {
        max_list_cost_minor: 1,
        consumed_numerator: awaken_session_contract::SessionBudgetState::MICROS_PER_MINOR_USD
            * awaken_session_contract::SessionBudgetState::COST_DENOMINATOR,
        usage_cursor: Default::default(),
        snapshot: awaken_session_contract::ManagedListPriceSnapshot {
            snapshot_id: "budget-snapshot".into(),
            version: 1,
            effective_at_unix_ms: 0,
            arithmetic_version: 1,
            model_rates: Default::default(),
            runtime_rates: Default::default(),
            fingerprint: "budget-snapshot".into(),
        },
        reach_transitions: Vec::new(),
    };
    persisted
}

#[tokio::test]
async fn budget_paused_interrupt_only_batch_is_a_legal_no_op() {
    // N1: a pure interrupt on an idle, budget-exhausted root is accepted with
    // no receipt, no appended batch, an unchanged revision and zero interrupt
    // calls. NC: the identical payload is grammatically valid and, on a root
    // that is not budget paused, is admitted (a batch is appended), so the
    // no-op is the business rule rather than a parse outcome.
    let session_id = "session-budget-paused-interrupt";
    let persisted = budget_paused_root(session_id);
    assert!(
        awaken_session_contract::session_is_budget_paused(&persisted),
        "N1 precondition: the root is budget paused"
    );
    let repository = Arc::new(ephemeral_session_repo().await);
    crate::state::test_support::create_session_fixture(
        repository.as_ref(),
        awaken_tenancy::DEFAULT_WORKSPACE_ID,
        persisted,
    )
    .await;
    let runtime = CoordinatedRuntimeFake::default();
    let clock = awaken_time::system_clock();
    let state = Arc::new(crate::state::test_support::managed_state_from_parts(
        Arc::new(runtime.clone()),
        None,
        repository.clone(),
        awaken_protocol_managed_testkit::environment_fixture(clock.clone()).execution,
        clock,
        Arc::new(awaken_ext_builtin_tools::WebToolConfigurationCompiler),
    ));
    let before = root(&state, session_id).await;
    let response = state
        .send_events_attributed(session_id, interrupt(None), None, Some("paused".into()))
        .await
        .expect("N1 budget-paused interrupt is a legal no-op");
    assert!(response.data.is_empty(), "N1 no receipt");
    let after = root(&state, session_id).await;
    assert_eq!(after.revision, before.revision, "N1 revision unchanged");
    assert_eq!(
        after.event_batches.len(),
        before.event_batches.len(),
        "N1 no batch appended"
    );
    assert!(
        runtime.take_interrupts().is_empty(),
        "N1 zero interrupt calls"
    );

    // NC: the same payload on a live (not budget-paused) Session is admitted.
    let (live_runtime, live, live_id) = Box::pin(coordinated_session()).await;
    let batches = root(&live, &live_id).await.event_batches.len();
    live.send_events(&live_id, interrupt(None))
        .await
        .expect("NC the same interrupt is admitted when not paused");
    assert_eq!(
        root(&live, &live_id).await.event_batches.len(),
        batches + 1,
        "NC"
    );
    assert!(
        !live_runtime.take_interrupts().is_empty(),
        "NC interrupts reach Runtime"
    );
}

#[tokio::test]
async fn admission_error_precedence_follows_the_entry_table() {
    // Precedence table (first matching row wins), all over an archived root:
    // | Row | idempotency key       | payload               | effect             |
    // | P1  | none                  | invalid placement     | Archived           |
    // | P2  | retained, other body  | any                   | IdempotencyMismatch |
    // | P3  | retained, exact body  | the retained batch    | original receipt   |
    // The archived root is seeded with one settled batch retained under key
    // `kept`, exactly as admission stores it (key + request fingerprint).
    let session_id = "session-archived-precedence";
    let accepted = user_messages(1);
    let mut persisted = crate::state::tests::sample_persisted(session_id);
    let mut batch = awaken_session_contract::SessionEventBatch::compile(
        &SessionId::from(session_id),
        "kept-batch",
        vec![SessionEventInput::UserMessage {
            content: vec![ContentBlock::text("message 0")],
        }],
    )
    .expect("retained batch compiles");
    batch.admitted_revision = awaken_session_types::SessionRevision(1);
    batch.idempotency_key = Some("kept".into());
    batch.request_fingerprint = Some(awaken_agent_contract::stable_fingerprint(&(
        &accepted,
        &None::<String>,
    )));
    batch
        .anchor_admission_projection(awaken_session_contract::SessionEventProjectionAnchor {
            source_commit_cursor: 0,
        })
        .unwrap();
    batch.events[0].processed = true;
    let receipt = SendEventsResponse {
        data: accepted_inbound_receipts(session_id, &batch)
            .into_iter()
            .map(|projection| projection.event)
            .collect(),
    };
    persisted.event_batches.push(batch);
    persisted
        .archive("2026-10-24T00:00:00Z", 1_792_800_000_000)
        .expect("archive the seeded root");
    let repository = Arc::new(ephemeral_session_repo().await);
    crate::state::test_support::create_session_fixture(
        repository.as_ref(),
        awaken_tenancy::DEFAULT_WORKSPACE_ID,
        persisted,
    )
    .await;
    let clock = awaken_time::system_clock();
    let state = Arc::new(crate::state::test_support::managed_state_from_parts(
        Arc::new(RehydrateFake::default()),
        None,
        repository.clone(),
        awaken_protocol_managed_testkit::environment_fixture(clock.clone()).execution,
        clock,
        Arc::new(awaken_ext_builtin_tools::WebToolConfigurationCompiler),
    ));
    let session_id = session_id.to_owned();
    assert!(
        root(&state, &session_id).await.archived_at().is_some(),
        "archived root"
    );
    let before = root_json(&state, &session_id).await;

    // A system.message first is an invalid placement the validator rejects.
    let misplaced = grammar_valid(serde_json::json!({
        "events": [
            {"type": "system.message", "content": [{"type": "text", "text": "context"}]},
            {"type": "user.message", "content": [{"type": "text", "text": "after"}]}
        ]
    }));
    assert!(
        matches!(
            state.send_events(&session_id, misplaced.clone()).await,
            Err(StateError::Archived)
        ),
        "P1 archived precedes placement validation"
    );
    assert!(
        matches!(
            state
                .send_events_attributed(&session_id, misplaced, None, Some("kept".into()))
                .await,
            Err(StateError::IdempotencyMismatch)
        ),
        "P2 a reused key with another body is a mismatch before archived"
    );
    let replay = state
        .send_events_attributed(&session_id, accepted, None, Some("kept".into()))
        .await
        .expect("P3 exact replay on an archived root returns its receipt");
    assert_eq!(
        replay
            .data
            .iter()
            .map(|event| (event.id.clone(), event.type_str()))
            .collect::<Vec<_>>(),
        receipt
            .data
            .iter()
            .map(|event| (event.id.clone(), event.type_str()))
            .collect::<Vec<_>>(),
        "P3 the original receipt identity"
    );
    assert_eq!(
        root_json(&state, &session_id).await,
        before,
        "P1-P3 root unchanged"
    );
}

#[tokio::test]
async fn budget_paused_mixed_batch_interrupt_follows_the_interrupt_only_target_law() {
    // Regression input: a budget-paused, idle root with no pending tool reply
    // receives [user.interrupt(session_thread_id = "sthr_ghost"),
    // user.message]. The parser used to drop that Interrupt before lowering
    // its target, so the batch was accepted while [user.interrupt("sthr_ghost")]
    // on the same root is refused. The parser now lowers every Interrupt and
    // the application decides the budget pause on the root it commits against.
    // | Row | batch | effect |
    // |---|---|---|
    // | G1 | [interrupt(ghost)] | BadRequest, root unchanged |
    // | G2 | [interrupt(ghost), message] | BadRequest, root unchanged |
    // | A1 | [interrupt, message], no live Run | message retained, interrupt absorbed |
    let session_id = "session-budget-paused-mixed";
    let repository = Arc::new(ephemeral_session_repo().await);
    crate::state::test_support::create_session_fixture(
        repository.as_ref(),
        awaken_tenancy::DEFAULT_WORKSPACE_ID,
        budget_paused_root(session_id),
    )
    .await;
    let runtime = CoordinatedRuntimeFake::default();
    let clock = awaken_time::system_clock();
    let state = Arc::new(crate::state::test_support::managed_state_from_parts(
        Arc::new(runtime.clone()),
        None,
        repository.clone(),
        awaken_protocol_managed_testkit::environment_fixture(clock.clone()).execution,
        clock,
        Arc::new(awaken_ext_builtin_tools::WebToolConfigurationCompiler),
    ));
    let ghost = serde_json::json!({"type": "user.interrupt", "session_thread_id": "sthr_ghost"});
    let message = serde_json::json!({
        "type": "user.message", "content": [{"type": "text", "text": "held"}]
    });
    for (row, events) in [
        ("G1", serde_json::json!([ghost.clone()])),
        ("G2", serde_json::json!([ghost, message.clone()])),
    ] {
        let before = root_json(&state, session_id).await;
        let error = state
            .send_events(
                session_id,
                grammar_valid(serde_json::json!({ "events": events })),
            )
            .await
            .expect_err("a ghost Interrupt target is refused while budget paused");
        assert_bad_request(
            &error,
            "session_thread_id does not name a thread in this session",
            row,
        );
        assert_eq!(root_json(&state, session_id).await, before, "{row}");
    }

    let batches = root(&state, session_id).await.event_batches.len();
    state
        .send_events(
            session_id,
            grammar_valid(serde_json::json!({
                "events": [{"type": "user.interrupt"}, message]
            })),
        )
        .await
        .expect("A1 the ordinary half of the batch is admitted");
    let after = root(&state, session_id).await;
    assert_eq!(after.event_batches.len(), batches + 1, "A1 one batch");
    assert!(
        after.event_batches[batches]
            .events
            .iter()
            .all(|entry| !matches!(
                entry.event,
                awaken_session_contract::SessionEventCommand::Interrupt { .. }
            )),
        "A1 the budget pause absorbed the Interrupt"
    );
    assert!(
        runtime.take_interrupts().is_empty(),
        "A1 zero interrupt calls"
    );
}

#[tokio::test]
async fn guidance_receipt_reuses_the_original_input_identity_without_claiming_application() {
    // G1 unanchored intake -> one Guide receipt, no history; G2 admission anchor
    // -> same User identity, unprocessed; exact committed Message -> original
    // deduper suppresses a second input but is NOT Applied. G3 actual same-prefix
    // audit+Message -> positive application; only the Root owner's subsequent
    // marker changes processed_at, never id/body/order. G4 Pause -> no fake
    // Interrupt or empty input, before/after the Guide is processed. This is a
    // controlled projection/read-decoder case; it does not claim the still-
    // unsupported production operator admission/physical reader is installed.
    use awaken_agent_contract::agent::operator_input::OperatorInput;
    use awaken_agent_contract::audit::{record::Record, run_event::RunEvent};
    use awaken_session_contract::{SessionEventBatch, SessionEventProjectionAnchor};
    use awaken_session_types::SessionRevision;
    let session = SessionId::from("operator-projection");
    let run = RunId("exact-run".into());
    let mut batch = SessionEventBatch::compile(
        &session,
        awaken_session_contract::session_event_batch_id(&session, SessionRevision(2)).unwrap(),
        vec![
            SessionEventInput::RunOperator {
                run_id: run.clone(),
                input: OperatorInput::Guidance {
                    text: "  retain exact guidance  ".into(),
                },
            },
            SessionEventInput::RunOperator {
                run_id: run.clone(),
                input: OperatorInput::Pause {},
            },
        ],
    )
    .unwrap();
    batch.admitted_revision = SessionRevision(2);
    let issued = accepted_inbound_receipts(session.as_str(), &batch);
    assert_eq!(issued.len(), 1, "G1/G4 Pause has no inbound echo");
    assert!(issued[0].event.processed_at.is_none());
    assert!(durable_inbound_projections(session.as_str(), &[batch.clone()]).is_empty());
    batch
        .anchor_admission_projection(SessionEventProjectionAnchor {
            source_commit_cursor: 1,
        })
        .unwrap();
    let before = serde_json::to_value(&batch).unwrap();
    let input = awaken_session_contract::accepted_session_operator_inputs(
        &session,
        &run,
        std::slice::from_ref(&batch),
    )
    .unwrap()
    .remove(0)
    .into_input();
    let message = input.guidance_message().unwrap();
    assert_eq!(
        message.id,
        MessageId::session_event_input(session.as_str(), &input.operation_id)
    );
    assert!(
        !awaken_managed_session_events::is_public_user_input(
            &message,
            session.as_str(),
            &[batch.clone()],
            &[],
        ),
        "G2 original transcript owner suppresses the same retained input"
    );
    let runtime = LifecycleRuntime::default();
    runtime.lifecycle.lock().unwrap().push(lifecycle(
        1,
        session.as_str(),
        &run,
        RunLifecycleEventKind::Running,
        RunState::Running,
    ));
    runtime.replace_committed_messages(vec![(2, message)]);
    let snapshot = runtime
        .session_thread_recovery_snapshot(&session, session.as_str())
        .await
        .unwrap()
        .unwrap();
    assert!(
        snapshot.applied_operator_inputs(&run).unwrap().is_empty(),
        "G2 Message is not Applied"
    );
    let pending = durable_inbound_projections(session.as_str(), &[batch.clone()]);
    assert_eq!(
        serde_json::to_vec(&pending[0].event).unwrap(),
        serde_json::to_vec(&issued[0].event).unwrap()
    );
    assert_eq!(
        serde_json::to_value(&batch).unwrap(),
        before,
        "G2 no projection/read mutates Root"
    );
    let draft: awaken_agent_contract::audit::draft::Draft =
        RunEvent::OperatorInputApplied { input }.into();
    runtime.audit_events.lock().unwrap().push(Record {
        sequence: encode_run_lifecycle_cursor(2, 1).unwrap().0,
        run_id: run.clone(),
        kind: draft.kind,
        payload: draft.payload,
    });
    let snapshot = runtime
        .session_thread_recovery_snapshot(&session, session.as_str())
        .await
        .unwrap()
        .unwrap();
    let applied = snapshot.applied_operator_inputs(&run).unwrap();
    assert_eq!(
        applied.len(),
        1,
        "G3 actual atomic application, not a queue fact"
    );
    assert_eq!(
        serde_json::to_value(&batch).unwrap(),
        before,
        "G3 audit read is not a Root write"
    );
    // Exercise only the existing Root-owned marker/projection rule after a
    // positive decoder result; production materialization still must not mark it.
    batch
        .mark_processed(
            &applied[0].input().operation_id,
            SessionEventProjectionAnchor {
                source_commit_cursor: applied[0].source_commit_cursor(),
            },
            1_700_000_000_000,
        )
        .unwrap();
    let processed = durable_inbound_projections(session.as_str(), &[batch.clone()]);
    assert_eq!(
        processed.len(),
        1,
        "G4 no Pause echo even after later progress"
    );
    assert_eq!(processed[0].event.id, issued[0].event.id);
    assert_eq!(
        serde_json::to_vec(&processed[0].event.kind).unwrap(),
        serde_json::to_vec(&issued[0].event.kind).unwrap()
    );
    assert!(processed[0].event.processed_at.is_some());
    assert!(
        accepted_inbound_receipts(session.as_str(), &batch)[0]
            .event
            .processed_at
            .is_none(),
        "G3 immutable admission receipt hides later progress"
    );
}

#[test]
fn older_inbound_families_keep_their_wire_identity_content_and_progress_rules() {
    // O1 each old User/System/Outcome/Confirmation/Custom/Tool/Interrupt family
    // -> exact existing JSON payload and stable original receipt identity.
    // O2 omitted vs empty content, allow vs deny, primary vs child and text vs
    // file rubric stay distinct. O3 unanchored history stays invisible; an exact
    // Root processed marker enriches history only, never its admission receipt.
    use awaken_session_contract::{SessionEventBatch, SessionEventProjectionAnchor};
    let session = SessionId::from("old-projection");
    let child = SessionThreadTarget::Child(ThreadId("child".into()));
    let public_child = public_thread_id(session.as_str(), "child");
    let mut cases = vec![
        (
            SessionEventInput::UserMessage {
                content: vec![ContentBlock::text("user")],
            },
            serde_json::json!({"type":"user.message","content":[{"type":"text","text":"user"}]}),
        ),
        (
            SessionEventInput::SystemMessage {
                content: vec![ContentBlock::text("system")],
            },
            serde_json::json!({"type":"system.message","content":[{"type":"text","text":"system"}]}),
        ),
        (
            SessionEventInput::DefineOutcome {
                description: "outcome".into(),
                rubric: SessionOutcomeRubric::Text {
                    content: "rubric".into(),
                },
                max_iterations: None,
            },
            serde_json::json!({"type":"user.define_outcome","description":"outcome","rubric":{"type":"text","content":"rubric"},"max_iterations":null}),
        ),
        (
            SessionEventInput::DefineOutcome {
                description: "outcome".into(),
                rubric: SessionOutcomeRubric::File {
                    file_id: "file".into(),
                },
                max_iterations: Some(3),
            },
            serde_json::json!({"type":"user.define_outcome","description":"outcome","rubric":{"type":"file","file_id":"file"},"max_iterations":3}),
        ),
        (
            SessionEventInput::Interrupt(SessionEventInterrupt {
                requested_target: None,
                targets: vec![SessionThreadTarget::Primary],
            }),
            serde_json::json!({"type":"user.interrupt"}),
        ),
        (
            SessionEventInput::Interrupt(SessionEventInterrupt {
                requested_target: Some(child.clone()),
                targets: vec![child.clone()],
            }),
            serde_json::json!({"type":"user.interrupt","session_thread_id":public_child}),
        ),
    ];
    for (target, session_thread_id) in [
        (SessionThreadTarget::Primary, None),
        (child, Some(public_child)),
    ] {
        for (reply, mut expected) in [
            (
                SessionEventToolReplyKind::Confirmation {
                    allow: true,
                    deny_message: None,
                },
                serde_json::json!({"type":"user.tool_confirmation","tool_use_id":"public-tool","result":"allow"}),
            ),
            (
                SessionEventToolReplyKind::Confirmation {
                    allow: false,
                    deny_message: Some("reason".into()),
                },
                serde_json::json!({"type":"user.tool_confirmation","tool_use_id":"public-tool","result":"deny","deny_message":"reason"}),
            ),
            (
                SessionEventToolReplyKind::CustomToolResult {
                    content: None,
                    is_error: false,
                },
                serde_json::json!({"type":"user.custom_tool_result","custom_tool_use_id":"public-tool","is_error":false}),
            ),
            (
                SessionEventToolReplyKind::CustomToolResult {
                    content: Some(vec![]),
                    is_error: true,
                },
                serde_json::json!({"type":"user.custom_tool_result","custom_tool_use_id":"public-tool","content":[],"is_error":true}),
            ),
            (
                SessionEventToolReplyKind::ToolResult {
                    content: None,
                    is_error: false,
                },
                serde_json::json!({"type":"user.tool_result","tool_use_id":"public-tool","is_error":false}),
            ),
            (
                SessionEventToolReplyKind::ToolResult {
                    content: Some(vec![]),
                    is_error: true,
                },
                serde_json::json!({"type":"user.tool_result","tool_use_id":"public-tool","content":[],"is_error":true}),
            ),
        ] {
            if let Some(id) = &session_thread_id {
                expected["session_thread_id"] = serde_json::json!(id);
            }
            cases.push((
                SessionEventInput::ToolReply(SessionEventToolReply {
                    tool_request_event_id: "public-tool".into(),
                    target: target.clone(),
                    expected_run_id: RunId("run".into()),
                    expected_correlation_id: "correlation".into(),
                    expected_thread_version: Some(2),
                    answered_pending_commit_cursor: Some(1),
                    runtime_tool_use_id: "call".into(),
                    reply,
                }),
                expected,
            ));
        }
    }
    for (ordinal, (input, mut expected)) in cases.into_iter().enumerate() {
        // Preserve the original legal System placement: it follows a User
        // within the same batch, rather than invent a singleton System plan.
        let system = matches!(input, SessionEventInput::SystemMessage { .. });
        let mut inputs = vec![input];
        if system {
            inputs.insert(
                0,
                SessionEventInput::UserMessage {
                    content: vec![ContentBlock::text("preceding user")],
                },
            );
        }
        let mut batch =
            SessionEventBatch::compile(&session, format!("old-{ordinal}"), inputs).unwrap();
        let target = batch.events.len() - 1;
        let operation = batch.events[target].event.operation_id().to_string();
        let id = durable_inbound_event_id(session.as_str(), &operation);
        if expected["type"] == "user.define_outcome" {
            let SessionEventCommand::DefineOutcome { outcome_id, .. } = &batch.events[target].event
            else {
                unreachable!()
            };
            expected["outcome_id"] = serde_json::json!(outcome_id);
        }
        let receipt = accepted_inbound_receipts(session.as_str(), &batch);
        assert_eq!(
            receipt.len(),
            if system { 2 } else { 1 },
            "O1 row {ordinal}"
        );
        assert_eq!(receipt[target].event.id, id);
        assert_eq!(
            serde_json::to_value(&receipt[target].event.kind).unwrap(),
            expected,
            "O1/O2 row {ordinal}"
        );
        assert!(durable_inbound_projections(session.as_str(), &[batch.clone()]).is_empty());
        batch
            .anchor_admission_projection(SessionEventProjectionAnchor {
                source_commit_cursor: 1,
            })
            .unwrap();
        let pending = durable_inbound_projections(session.as_str(), &[batch.clone()]);
        assert_eq!(
            serde_json::to_vec(&pending[target].event).unwrap(),
            serde_json::to_vec(&receipt[target].event).unwrap(),
            "O3 row {ordinal}"
        );
        batch
            .mark_processed(
                &operation,
                SessionEventProjectionAnchor {
                    source_commit_cursor: 2,
                },
                1_700_000_000_000,
            )
            .unwrap();
        let processed = durable_inbound_projections(session.as_str(), &[batch.clone()]);
        assert_eq!(processed[target].event.id, id);
        assert_eq!(
            serde_json::to_value(&processed[target].event.kind).unwrap(),
            expected
        );
        assert!(processed[target].event.processed_at.is_some());
        assert_eq!(
            serde_json::to_vec(&accepted_inbound_receipts(session.as_str(), &batch)[target].event)
                .unwrap(),
            serde_json::to_vec(&receipt[target].event).unwrap()
        );
    }
}
