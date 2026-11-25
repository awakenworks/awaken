//! T10-C03: a rebuilt executor resubmits the same operation identity (the
//! same Run). Only a committed remote-task binding lets the A2A adapter
//! reconnect to the original operation; without that evidence it refuses with
//! zero remote requests instead of starting a new operation.

use super::*;

const COMPLETED: &str = r#"{"kind":"task","id":"remote-9","contextId":"ctx-9","status":{"state":"completed","message":{"kind":"message","messageId":"m","role":"agent","parts":[{"kind":"text","text":"recovered"}]}}}"#;

fn paths(transport: &ScriptedTransport) -> Vec<String> {
    transport
        .seen
        .lock()
        .unwrap()
        .iter()
        .map(|(_, path, _)| path.clone())
        .collect()
}

/// The recovery oracle: a rebuilt executor addressing the original operation
/// issues no initiating `message:send` and only reads the committed task.
fn recovery_oracle(requests: &[String], committed_task: &str) -> std::result::Result<(), String> {
    let sends = requests
        .iter()
        .filter(|path| path.ends_with("message:send"))
        .count();
    if sends != 0 {
        return Err(format!("{sends} new message:send during recovery"));
    }
    let expected = format!("/v1/a2a/tasks/{committed_task}");
    if requests.is_empty() || requests.iter().any(|path| path != &expected) {
        return Err(format!(
            "recovery did not reattach to {expected}: {requests:?}"
        ));
    }
    Ok(())
}

async fn accepted_context(task_id: &str) -> (Arc<Rec>, RunActivation) {
    let rec = Arc::new(Rec::default());
    let activation = activation("a2a:http://remote.invalid");
    let context = RuntimeRunContext::new()
        .with_commit(rec.clone())
        .with_reader(rec.clone());
    commit_boundary(
        &context,
        &activation,
        RunDisposition::running(activation.run_id.clone()),
        Vec::new(),
        vec![
            accepted_reference_state(&TaskReference {
                endpoint: "http://remote.invalid".into(),
                task_id: task_id.into(),
                context_id: "ctx-9".into(),
            })
            .unwrap(),
        ],
    )
    .await
    .unwrap();
    (rec, activation)
}

fn context_over(rec: &Arc<Rec>) -> RuntimeRunContext {
    RuntimeRunContext::new()
        .with_commit(rec.clone())
        .with_reader(rec.clone())
}

#[tokio::test]
async fn work_parking_evidence_uses_the_same_exact_accepted_remote_operation() {
    use awaken_agent_contract::thread::read::recovery::RunRecoverySnapshot;

    // P1: an exact committed task, Run, Thread and endpoint prove an Accepted
    // remote operation to the Work owner. P2–P5: respectively absent state,
    // different Run, different Thread and foreign endpoint prove nothing.
    // P6 missing Run record cannot prove this state is authoritative.
    // Local closure and exact Work tenure are independent prerequisites.
    let (rec, activation) = accepted_context("remote-9").await;
    let committed = RunRecoverySnapshot {
        thread_id: activation.thread_id.clone(),
        claimed_run_id: activation.run_id.clone(),
        runs: vec![rec.run(&activation.run_id).expect("committed Run")],
        latest_run_id: Some(activation.run_id.clone()),
        messages: Vec::new(),
        message_commit_cursors: Vec::new(),
        commit_timestamps: Default::default(),
        state: rec.committed_state(&activation.thread_id),
        state_commit_cursors: Vec::new(),
        events: Vec::new(),
        resume_tickets: Vec::new(),
        thread_version: 1,
        store_cursor: 1,
        next_commit_ordinal: 1,
    };
    assert!(has_accepted_remote_operation(&activation, &committed), "P1");
    for (rule, counterexample) in [
        (
            "P2",
            RunRecoverySnapshot {
                state: Vec::new(),
                ..committed.clone()
            },
        ),
        (
            "P3",
            RunRecoverySnapshot {
                claimed_run_id: RunId("foreign".into()),
                ..committed.clone()
            },
        ),
        (
            "P4",
            RunRecoverySnapshot {
                thread_id: ThreadId("foreign".into()),
                ..committed.clone()
            },
        ),
        (
            "P6",
            RunRecoverySnapshot {
                runs: Vec::new(),
                ..committed.clone()
            },
        ),
    ] {
        assert!(
            !has_accepted_remote_operation(&activation, &counterexample),
            "{rule}"
        );
    }
    let mut foreign_endpoint = activation;
    foreign_endpoint.snapshot.resolved_spec.model_binding =
        super::activation("a2a:http://another.invalid")
            .snapshot
            .resolved_spec
            .model_binding;
    assert!(
        !has_accepted_remote_operation(&foreign_endpoint, &committed),
        "P5"
    );
}

#[tokio::test]
async fn rebuilt_executor_reattaches_the_original_operation_only_with_committed_evidence() {
    // | Row | committed evidence      | adapter decision            | remote effect          |
    // | R1  | Accepted task remote-9  | continue durable operation  | GET remote-9 only      |
    // | R2  | Prepared, send unknown  | require predecessor fence   | refused, zero requests |
    // NC  | no evidence (fresh Rec)  | starts a new operation      | oracle reports the send |

    // R1
    let (rec, accepted) = accepted_context("remote-9").await;
    let rebuilt = scripted_executor(Arc::new(ScriptedTransport::new(Vec::new())));
    assert_eq!(
        rebuilt.physical_attempt_recovery(&accepted, &context_over(&rec)),
        AttemptRecoveryMode::ContinueDurableRemoteOperation,
        "R1 only the capable adapter offers continuation"
    );
    let transport = Arc::new(ScriptedTransport::new(vec![response(COMPLETED)]));
    let state = scripted_executor(transport.clone())
        .execute(accepted.clone(), context_over(&rec))
        .await
        .expect("R1 reattaches");
    assert_eq!(state, RunState::Ended(EndCause::NaturalEnd), "R1");
    recovery_oracle(&paths(&transport), "remote-9").expect("R1 recovery oracle");
    assert_eq!(rec.run_state(&accepted.run_id), Some(state), "R1 same Run");

    // R2: the send's outcome is unknown, so the adapter has no evidence.
    let rec = Arc::new(Rec::default());
    let activation = activation("a2a:http://remote.invalid");
    let prepared =
        prepare_remote_operation("http://remote.invalid", "ctx-9", None, "message-1", "go")
            .unwrap();
    commit_boundary(
        &context_over(&rec),
        &activation,
        RunDisposition::running(activation.run_id.clone()),
        Vec::new(),
        vec![prepared_operation_state(&prepared).unwrap()],
    )
    .await
    .unwrap();
    let transport = Arc::new(ScriptedTransport::new(Vec::new()));
    let executor = scripted_executor(transport.clone());
    assert_eq!(
        executor.physical_attempt_recovery(&activation, &context_over(&rec)),
        AttemptRecoveryMode::RequirePredecessorQuiescence,
        "R2"
    );
    let error = executor
        .execute(activation.clone(), context_over(&rec))
        .await
        .expect_err("R2 an unconfirmed operation is refused");
    assert!(
        error.to_string().contains("no committed remote task"),
        "R2 the refusal names the missing evidence: {error}"
    );
    assert!(paths(&transport).is_empty(), "R2 zero remote prompts");

    // R3: if an admitted continuation loses its committed reference, the
    // attempt still cannot enter Fresh. It makes no request or return ACK.
    let fresh = Arc::new(Rec::default());
    let mut reattachment = context_over(&fresh);
    reattachment.remote_reattachment_only = true;
    let transport = Arc::new(ScriptedTransport::new(Vec::new()));
    let refusal = scripted_executor(transport.clone())
        .execute(activation.clone(), reattachment.clone())
        .await
        .expect_err("R3 absent reference cannot become a send");
    assert!(refusal.to_string().contains("requires its committed task"));
    assert!(paths(&transport).is_empty(), "R3 zero remote requests");
    assert!(!reattachment.physical_quiescence.can_acknowledge_return());

    // NC: an adapter without evidence that just starts a new operation.
    let fresh = Arc::new(Rec::default());
    let transport = Arc::new(ScriptedTransport::new(vec![response(
        r#"{"task":{"kind":"task","id":"remote-new","contextId":"ctx-new","status":{"state":"completed","message":{"kind":"message","messageId":"n","role":"agent","parts":[{"kind":"text","text":"fresh"}]}}}}"#,
    )]));
    let _ = scripted_executor(transport.clone())
        .execute(activation, context_over(&fresh))
        .await;
    let violation = recovery_oracle(&paths(&transport), "remote-9")
        .expect_err("NC: starting a new operation is not recovery");
    assert!(
        violation.contains("message:send"),
        "NC detected: {violation}"
    );
}

#[tokio::test]
async fn incapable_recovery_is_a_typed_actionable_rejection() {
    use awaken_runtime_contract::diagnostic::RuntimeErrorKind;

    // R1 execute and R2 cancel over the same valid Running/Prepared shape.
    // Neither may resolve credentials, send/observe a remote task, mutate the
    // original commit, or let the refusal become an ACK/continuation proof.
    // Resume requires an Awaiting ticket; do not fabricate an impossible
    // Awaiting+Prepared fixture merely to reach a shared helper branch.
    let mut diagnostic_gaps = Vec::new();
    for operation in ["execute", "cancel"] {
        let rec = Arc::new(Rec::default());
        let activation = activation("a2a:http://remote.invalid");
        let prepared =
            prepare_remote_operation("http://remote.invalid", "ctx-9", None, "message-1", "go")
                .unwrap();
        commit_boundary(
            &context_over(&rec),
            &activation,
            RunDisposition::running(activation.run_id.clone()),
            Vec::new(),
            vec![prepared_operation_state(&prepared).unwrap()],
        )
        .await
        .unwrap();
        let before = rec.0.lock().unwrap().clone();
        let transport = Arc::new(ScriptedTransport::new(Vec::new()));
        let resolver = Arc::new(FixedTransportResolver::new(transport.clone()));
        let executor = A2aRunExecutor::new(resolver.clone());
        let context = context_over(&rec);
        assert!(context.physical_quiescence.can_acknowledge_return());
        let error = if operation == "execute" {
            executor
                .execute(activation, context.clone())
                .await
                .expect_err("unconfirmed recovery refused")
        } else {
            executor
                .cancel(activation, context.clone())
                .await
                .expect_err("unconfirmed cancellation refused")
        };
        match &error {
            Error::Diagnostic(diagnostic)
                if diagnostic.kind() == RuntimeErrorKind::Conflict
                    && diagnostic.code() == "a2a_operation_recovery_unconfirmed" =>
            {
                let cause = std::error::Error::source(diagnostic)
                    .and_then(|source| source.downcast_ref::<Error>());
                assert!(
                    matches!(cause, Some(Error::Execution(_))),
                    "{operation}: original cause preserved"
                );
            }
            other => diagnostic_gaps.push(format!("{operation}: {other:?}")),
        }
        let message = error.to_string();
        if !message.contains(&prepared.operation_id)
            || !message.contains(&prepared.message_id)
            || !message.contains(&prepared.context_id)
            || !message.contains("peer")
        {
            diagnostic_gaps.push(format!(
                "{operation}: missing actionable original-operation identity"
            ));
        }
        assert!(
            !message.contains("remote.invalid"),
            "{operation}: peer address is not diagnostic identity"
        );
        assert_eq!(
            resolver.resolutions.load(Ordering::SeqCst),
            0,
            "{operation}: no credential/transport resolution"
        );
        assert!(
            paths(&transport).is_empty(),
            "{operation}: no remote request"
        );
        assert_eq!(
            *rec.0.lock().unwrap(),
            before,
            "{operation}: no new fact or terminal receipt"
        );
        assert!(
            !context.physical_quiescence.can_acknowledge_return(),
            "{operation}: no forged stop proof"
        );
        assert!(
            !context.physical_quiescence.permits_execution(),
            "{operation}: no automatic retry admission"
        );
    }
    assert!(diagnostic_gaps.is_empty(), "{diagnostic_gaps:?}");
}
