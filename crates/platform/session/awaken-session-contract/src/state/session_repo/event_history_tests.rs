use super::*;
use crate::state::SessionEventHistory;

fn batch(id: &crate::state::SessionId, batch_id: &str) -> crate::state::SessionEventBatch {
    crate::state::SessionEventBatch::compile(
        id,
        batch_id,
        vec![crate::state::SessionEventInput::UserMessage {
            content: vec![awaken_agent_contract::agent::content::ContentBlock::text(
                "input",
            )],
        }],
    )
    .unwrap()
}

#[test]
fn history_cursor_covers_all_retained_batches_without_mutating_dto() {
    let mut session = mutation_tests::session("history", SessionRevision(1));
    assert_eq!(SessionEventHistory::from(&session).projection_cursor(), 0);
    for (name, cursor) in [("first", 9), ("second", 4), ("last", 17)] {
        let mut batch = batch(&session.session_id, name);
        batch.events[0].projection_anchor = Some(crate::state::SessionEventProjectionAnchor {
            source_commit_cursor: cursor,
        });
        session.event_batches.push(batch);
    }
    let before = serde_json::to_vec(&session).unwrap();
    assert_eq!(SessionEventHistory::from(&session).projection_cursor(), 17);
    assert_eq!(serde_json::to_vec(&session).unwrap(), before);
}

#[test]
fn matching_history_does_not_hide_malformed_later_provenance() {
    let mut session = mutation_tests::session("history-corruption", SessionRevision(1));
    let first = batch(&session.session_id, "first");
    let crate::state::SessionEventCommand::UserMessage { run_id, .. } = &first.events[0].event
    else {
        unreachable!();
    };
    let run_id = run_id.clone();
    session.event_batches.push(first.clone());
    assert!(
        SessionEventHistory::from(&session)
            .retains_user_run(&run_id)
            .unwrap()
    );
    assert!(
        !SessionEventHistory::from(&session)
            .retains_user_run(&awaken_agent_contract::agent::run::Id("absent".into()))
            .unwrap()
    );
    let mut malformed = first;
    malformed.events.push(malformed.events[0].clone());
    session.event_batches.push(malformed);
    assert_eq!(
        SessionEventHistory::from(&session).retains_user_run(&run_id),
        Err(crate::state::SessionEventBatchError::ProgressMismatch)
    );
}

#[test]
fn operator_resolution_reuses_root_markers_only_with_exact_atomic_thread_evidence() {
    // Pending-candidate rule: test !processed first, then the RunOperator
    // pattern, then seen.insert. Thus processed/non-operator entries never
    // change seen; a first pending target is pushed in retained appearance
    // order, while repeats are not pushed. Moving only the nested insert guard
    // into that same let-chain preserves this short-circuit sequence. O1 below
    // observes empty/one pending target; O3 observes its resolved removal. The
    // later canonical accepted-source validation remains complete and unchanged.
    // O1 final input read has no accepted operator; a later Root admits one,
    // then its exact Run ends -> resolve NotApplied at the terminal source.
    // O2 missing full source/foreign target/truncated terminal -> atomic Root
    // stutter; a still-Running target remains Pending. Root cleanup alone never
    // completes it. O3 resolved replay preserves every original header/body,
    // first anchor/time and completion bit. This is a pure aggregate/source
    // contract case; SQLite CAS/concurrent admission has a separate App owner.
    use awaken_agent_contract::agent::operator_input::{OperatorInput, OperatorInputOutcome};
    use awaken_agent_contract::agent::run::{EndCause, Record as RunRecord, RunState};
    use awaken_agent_contract::thread::read::recovery::RunRecoverySnapshot;
    use awaken_agent_contract::{RunId, ThreadId};
    let mut session = mutation_tests::session("operator-history", SessionRevision(2));
    let run = RunId("run".into());
    assert!(
        SessionEventHistory::from(&session)
            .pending_operator_runs()
            .unwrap()
            .is_empty()
    );
    let mut batch = crate::SessionEventBatch::compile(
        &session.session_id,
        crate::session_event_batch_id(&session.session_id, SessionRevision(2)).unwrap(),
        vec![crate::SessionEventInput::RunOperator {
            run_id: run.clone(),
            input: OperatorInput::Guidance {
                text: "late guidance".into(),
            },
        }],
    )
    .unwrap();
    batch.admitted_revision = SessionRevision(2);
    batch.admission_projection_anchor = Some(crate::SessionEventProjectionAnchor {
        source_commit_cursor: 1,
    });
    batch.idempotency_key = Some("caller-key".into());
    batch.request_fingerprint = Some("original-request-fingerprint".into());
    session.event_batches.push(batch);
    assert_eq!(
        SessionEventHistory::from(&session)
            .pending_operator_runs()
            .unwrap(),
        vec![run.clone()]
    );
    let thread = ThreadId(session.session_id.to_string());
    let terminal = RunState::Ended(EndCause::NaturalEnd);
    let draft: awaken_agent_contract::audit::draft::Draft =
        awaken_agent_contract::audit::run_event::RunEvent::RunStateChanged {
            state: terminal.clone(),
            await_reason: None,
            await_target: None,
        }
        .into();
    let snapshot = RunRecoverySnapshot {
        thread_id: thread.clone(),
        claimed_run_id: run.clone(),
        runs: vec![RunRecord {
            id: run.clone(),
            thread_id: thread.clone(),
            state: terminal,
        }],
        latest_run_id: Some(run.clone()),
        messages: vec![],
        message_commit_cursors: vec![],
        commit_timestamps: Default::default(),
        state: vec![],
        state_commit_cursors: vec![],
        events: vec![awaken_agent_contract::audit::record::Record {
            sequence: awaken_agent_contract::encode_run_lifecycle_cursor(3, 0)
                .unwrap()
                .0,
            run_id: run.clone(),
            kind: draft.kind,
            payload: draft.payload,
        }],
        resume_tickets: vec![],
        thread_version: 3,
        store_cursor: 3,
        next_commit_ordinal: 1,
    };
    let mut root = crate::SessionAggregate::try_from(session).unwrap();
    let before = serde_json::to_vec(root.snapshot()).unwrap();
    assert!(
        root.events()
            .resolve_operator_inputs(&run, None, 100)
            .is_err(),
        "O2 source required for new operator"
    );
    assert_eq!(serde_json::to_vec(root.snapshot()).unwrap(), before);
    for fault in ["run", "thread", "truncated"] {
        let mut changed = snapshot.clone();
        match fault {
            "run" => changed.claimed_run_id = RunId("other".into()),
            "thread" => changed.thread_id = ThreadId("child".into()),
            _ => changed.store_cursor = 2,
        }
        assert!(
            root.events()
                .resolve_operator_inputs(&run, Some(&changed), 100)
                .is_err(),
            "O2 {fault}"
        );
        assert_eq!(serde_json::to_vec(root.snapshot()).unwrap(), before);
    }
    let mut running = snapshot.clone();
    running.runs[0].state = RunState::Running;
    running.events.clear();
    assert_eq!(
        root.events()
            .resolve_operator_inputs(&run, Some(&running), 100)
            .unwrap(),
        0,
        "O2 Root closure cannot make a Running target terminal"
    );
    let mut cleanup_only = root.snapshot().event_batches[0].clone();
    assert_eq!(
        cleanup_only.resolve_terminally(
            Some(crate::SessionEventProjectionAnchor {
                source_commit_cursor: 99
            }),
            100
        ),
        0
    );
    assert!(
        !cleanup_only.is_complete(),
        "O2 no fake completed batch from Root cleanup"
    );
    assert_eq!(
        root.events()
            .resolve_operator_inputs(&run, Some(&snapshot), 100)
            .unwrap(),
        1,
        "O1"
    );
    let input =
        crate::accepted_session_operator_inputs(&root.session_id, &run, &root.event_batches)
            .unwrap()
            .remove(0)
            .into_input();
    assert!(matches!(
        snapshot
            .operator_input_resolution(&input)
            .unwrap()
            .outcome(),
        OperatorInputOutcome::NotApplied {
            source_commit_cursor: 3,
            ..
        }
    ));
    assert!(root.event_batches[0].is_complete());
    assert_eq!(
        root.event_batches[0].events[0]
            .projection_anchor
            .unwrap()
            .source_commit_cursor,
        3
    );
    let resolved = serde_json::to_vec(root.snapshot()).unwrap();
    assert_eq!(
        root.events()
            .resolve_operator_inputs(&run, Some(&snapshot), 999)
            .unwrap(),
        0,
        "O3 stable receipt/progress replay"
    );
    assert_eq!(serde_json::to_vec(root.snapshot()).unwrap(), resolved);
    assert!(
        SessionEventHistory::from(root.snapshot())
            .pending_operator_runs()
            .unwrap()
            .is_empty()
    );
}
