// @formal surface requirement=session.multiagent.thread_authority
// @formal reason: Exact profiled operator intake reuses the original Root admission, full-body
// @formal reason: retry identity and source-bound roles; it creates no second receipt or Run state.
//! One exact profiled Run's input, over the original Event-batch command owner.
use super::{
    SessionEventBatch, SessionEventBatchCommands, SessionEventBatchIdempotency,
    SessionEventCommand, SessionEventInput,
};
#[cfg(test)]
use super::{SessionEventProjectionAnchor, SessionRevision};
use crate::SessionProjectionRecoveryError;
use awaken_agent_contract::RunId;
use awaken_agent_contract::agent::operator_input::OperatorInput;
use awaken_runtime_contract::runs::RunError;
use std::sync::Arc;

fn projection(error: RunError) -> SessionProjectionRecoveryError {
    SessionProjectionRecoveryError::Rejected(error)
}

fn fingerprint(
    session: &awaken_session_types::SessionId,
    run: &RunId,
    message: &str,
    input: &OperatorInput,
) -> String {
    awaken_agent_contract::stable_fingerprint(&(
        "profiled-run-operator-input-v1",
        session,
        run,
        message,
        input,
    ))
}

fn checked_admission(
    session: &awaken_session_types::SessionId,
    batch: &SessionEventBatch,
    run: &RunId,
    message: &str,
    input: &OperatorInput,
    expected_fingerprint: &str,
) -> Result<awaken_session_contract::SessionEventAdmission, RunError> {
    batch
        .require_accepted()
        .map_err(|_| awaken_session_contract::event_admission_closed())?;
    let accepted = awaken_session_contract::accepted_session_operator_inputs(
        session,
        run,
        std::slice::from_ref(batch),
    )
    .map_err(|error| RunError::internal(error.to_string()))?;
    if accepted.len() != 1 {
        return Err(awaken_session_contract::event_admission_conflict());
    }
    let complete = batch.idempotency_key.as_deref() == Some(message)
        && batch.request_fingerprint.as_deref() == Some(expected_fingerprint)
        && batch.events.len() == 1
        && matches!(&batch.events[0].event, SessionEventCommand::RunOperator {run_id,input:original,..} if run_id==run && original==input);
    if !complete {
        return Err(awaken_session_contract::event_admission_conflict());
    }
    Ok(awaken_session_contract::SessionEventAdmission::from(batch))
}

impl SessionEventBatchCommands {
    /// Fresh capability gate at the same original Root admission boundary.
    /// Exact receipt recovery has already returned before this method runs.
    pub(super) async fn admit_operator_inputs(
        &self,
        session: &awaken_session_types::SessionId,
        inputs: &[SessionEventInput],
    ) -> Result<(), RunError> {
        use awaken_agent_contract::agent::operator_input::DurableInput;
        for input in inputs {
            let SessionEventInput::RunOperator { run_id, input } = input else {
                continue;
            };
            input.validate().map_err(RunError::bad_request)?;
            match self
                .run_admissions
                .execution_admission
                .durable_input(session, run_id)
                .await?
            {
                Some(DurableInput::BeforeInferenceV1 | DurableInput::OpaqueStepV1) => {}
                Some(DurableInput::Unsupported) => {
                    return Err(RunError::bad_request_classified(
                        "durable_operator_input_unsupported",
                        "original Run has no frozen durable executor/reader requirement",
                    ));
                }
                None => {
                    return Err(RunError::unavailable(
                        "operator target's frozen execution contract is unavailable",
                    ));
                }
            }
            if self
                .run_admissions
                .require_primary_run_membership(session, run_id)
                .await
                .map_err(|error| match error {
                    SessionProjectionRecoveryError::Rejected(error) => error,
                    other => RunError::unavailable(other.to_string()),
                })?
                .is_some_and(|(_, run)| run.state.is_terminal())
            {
                return Err(RunError::bad_request_classified(
                    "operator_input_run_ended",
                    "Run already ended; no new operator input was accepted",
                ));
            }
        }
        Ok(())
    }

    /// Read complete original accepted membership, exact Thread application
    /// and the original queue locations. No queue body supplies Root position;
    /// stage/absence cannot advance earlier A or make later B eligible.
    pub(super) async fn operator_frontier(
        &self,
        root: &awaken_session_contract::PersistedSession,
    ) -> Result<Option<awaken_agent_contract::agent::operator_input::OperatorInputPrefix>, RunError>
    {
        let queue = &self.run_admissions.execution_admission.dispatch;
        for run in awaken_session_contract::SessionEventHistory::from(root)
            .pending_operator_runs()
            .map_err(|error| RunError::unavailable(error.to_string()))?
        {
            let accepted = awaken_session_contract::accepted_session_operator_inputs(
                &root.session_id,
                &run,
                &root.event_batches,
            )
            .map_err(|error| RunError::unavailable(error.to_string()))?;
            let snapshot = self
                .thread_reads
                .session_thread_run_recovery_snapshot(
                    &root.session_id,
                    root.session_id.as_str(),
                    &run,
                    None,
                )
                .await?
                .ok_or_else(|| {
                    RunError::unavailable("accepted operator has no complete exact Thread prefix")
                })?;
            let mut pending = false;
            let mut staged = Vec::new();
            let mut materialized = Vec::new();
            let mut envelopes = Vec::new();
            for source in accepted {
                let input = source.into_input();
                let resolution = snapshot
                    .operator_input_resolution(&input)
                    .map_err(|error| RunError::unavailable(error.to_string()))?;
                if resolution.resolved_source_commit_cursor().is_some() {
                    let batch = root
                        .event_batches
                        .iter()
                        .find(|batch| {
                            batch
                                .events
                                .iter()
                                .any(|entry| entry.event.operation_id() == input.operation_id)
                        })
                        .ok_or_else(|| {
                            RunError::unavailable(
                                "operator resolution lost original Root membership",
                            )
                        })?;
                    if batch.events.iter().any(|entry| {
                        entry.event.operation_id() == input.operation_id && !entry.processed
                    }) {
                        self.observe_session_event(
                            &root.session_id,
                            &batch.batch_id,
                            &input.operation_id,
                            super::EventObservation::OperatorResolved(resolution),
                            None,
                        )
                        .await?;
                    }
                    envelopes.push(input);
                    continue;
                } else {
                    pending = true;
                }
                let observed = queue
                    .observe_session_operator_input(&run, &input.operation_id)
                    .await
                    .map_err(|error| RunError::unavailable(error.to_string()))?;
                staged.extend(observed.staged);
                materialized.extend(observed.materialized);
                envelopes.push(input);
            }
            // The same wire/SDK projection validates complete input bodies and
            // actual Applied facts. Resolved-only targets cannot become gaps.
            if pending {
                let evidence = awaken_dispatch_contract::OperatorInputRecovery {
                    snapshot,
                    accepted: envelopes,
                    staged,
                    materialized,
                };
                return evidence
                    .prefix(
                        &run,
                        &awaken_agent_contract::ThreadId(root.session_id.to_string()),
                    )
                    .map(Some)
                    .map_err(|error| RunError::unavailable(error.to_string()));
            }
        }
        Ok(None)
    }

    pub(super) async fn materialize_operator_input(
        &self,
        root: &awaken_session_contract::PersistedSession,
        operation: &str,
        run: &RunId,
    ) -> Result<super::EventBatchProgress, RunError> {
        let accepted = awaken_session_contract::accepted_session_operator_inputs(
            &root.session_id,
            run,
            &root.event_batches,
        )
        .map_err(|error| RunError::unavailable(error.to_string()))?;
        let source = accepted
            .into_iter()
            .find(|source| source.input().operation_id == operation)
            .ok_or_else(|| {
                RunError::unavailable("operator materialization lost its accepted Root member")
            })?;
        let envelope = source.into_input();
        let input = awaken_dispatch_contract::PendingInput {
            message_id: envelope.operation_id,
            run_id: envelope.run_id,
            thread_id: envelope.thread_id,
            available_at_ms: None,
            payload: awaken_dispatch_contract::PendingInputPayload::Operator {
                position: envelope.position,
                input: envelope.input,
            },
        };
        let queue = &self.run_admissions.execution_admission.dispatch;
        queue
            .stage(input.clone())
            .await
            .map_err(|error| RunError::unavailable(error.to_string()))?;
        queue
            .relay()
            .await
            .map_err(|error| RunError::unavailable(error.to_string()))?;
        let observed = queue
            .observe_session_operator_input(run, operation)
            .await
            .map_err(|error| RunError::unavailable(error.to_string()))?;
        // Only actual exact Inbox allows the next accepted materialization.
        // Neither this return nor Outbox stage marks this command Applied.
        Ok(if observed.materialized.as_slice() == [input] {
            super::EventBatchProgress::Advanced
        } else {
            super::EventBatchProgress::Pending
        })
    }

    /// Compare the actual narrowed roles, not a neighboring application object.
    /// Used only when constructing the already state-bound native input route.
    pub fn verify_profiled_operator_source(
        &self,
        selected: &Arc<dyn crate::ProfiledSessionCommands>,
    ) -> Result<(), &'static str> {
        let actual: Arc<dyn crate::ProfiledSessionCommands> = self.run_admissions.clone();
        if Arc::ptr_eq(&actual, selected) {
            Ok(())
        } else {
            Err("Event batch and Profiled Run commands differ from the selected application")
        }
    }

    /// Receipt-first complete intent replay, followed by the same original
    /// append path. Capability/Run liveness gates never replace a known ACK.
    pub fn submit_profiled_run_operator<'a>(
        &'a self,
        access: &'a crate::SessionAccess,
        run: &'a RunId,
        message: &'a str,
        input: OperatorInput,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<
                    Output = Result<
                        awaken_session_contract::SessionEventAdmission,
                        SessionProjectionRecoveryError,
                    >,
                > + Send
                + 'a,
        >,
    > {
        Box::pin(async move {
            if run.0.trim().is_empty() || message.trim().is_empty() {
                return Err(projection(RunError::bad_request(
                    "operator input requires exact Run and stable message identity",
                )));
            }
            input
                .validate()
                .map_err(|error| projection(RunError::bad_request(error)))?;
            // Ownership/profile policy is an authority gate, not mutable
            // execution state. The actual trusted role was fixed at construction.
            self.run_admissions
                .require_profiled_run_owner(access)
                .await?;
            let expected = fingerprint(access.session_id(), run, message, &input);
            match self
                .session_event_batch_idempotency(access.session_id(), message, &expected)
                .await
                .map_err(projection)?
            {
                SessionEventBatchIdempotency::Exact(batch) => {
                    let admission = checked_admission(
                        access.session_id(),
                        &batch,
                        run,
                        message,
                        &input,
                        &expected,
                    )
                    .map_err(projection)?;
                    // A crash may follow original CAS but precede its hint.
                    // Replay reuses that same idempotent signal, not a new
                    // activity, operation, CAS or materialization authority.
                    self.lifecycle.request_reconciliation();
                    return Ok(admission);
                }
                SessionEventBatchIdempotency::Conflict | SessionEventBatchIdempotency::NoOp => {
                    return Err(projection(
                        awaken_session_contract::event_admission_conflict(),
                    ));
                }
                SessionEventBatchIdempotency::Absent => {}
            }
            // None is the original positive precommit activity membership;
            // it is never manufactured Running or permission to retarget a child.
            if self
                .run_admissions
                .require_primary_run_membership(access.session_id(), run)
                .await?
                .is_some_and(|(_, record)| record.state.is_terminal())
            {
                return Err(projection(RunError::bad_request_classified(
                    "operator_input_run_ended",
                    "Run already ended; no new operator input was accepted",
                )));
            }
            let result = self
                .append_owned_session_event_batch(
                    access,
                    vec![SessionEventInput::RunOperator {
                        run_id: run.clone(),
                        input: input.clone(),
                    }],
                    None,
                    None,
                    Some((message.to_owned(), expected.clone())),
                )
                .await
                .map_err(projection)?;
            let batch = result.as_batch().ok_or_else(|| {
                projection(RunError::internal(
                    "operator intake returned no original Root operation",
                ))
            })?;
            let admission =
                checked_admission(access.session_id(), batch, run, message, &input, &expected)
                    .map_err(projection)?;
            // The original append owner already emits its post-CAS signal.
            Ok(admission)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn root_operator_ack_checks_complete_intent_and_never_promotes_progress_to_application() {
        // A1 exact single Root body/key/target -> original operation ref;
        // A2 same header hash with changed body/Run/key/cardinality -> conflict;
        // A3 processed/anchor/time changes are not ACK identity or Applied proof.
        let session = awaken_session_types::SessionId::from("session");
        let run = RunId("run".into());
        let input = OperatorInput::Guidance {
            text: "exact".into(),
        };
        let fp = fingerprint(&session, &run, "key", &input);
        let mut batch = SessionEventBatch::compile(
            &session,
            awaken_session_contract::session_event_batch_id(&session, SessionRevision(2)).unwrap(),
            vec![SessionEventInput::RunOperator {
                run_id: run.clone(),
                input: input.clone(),
            }],
        )
        .unwrap();
        batch.admitted_revision = SessionRevision(2);
        batch.idempotency_key = Some("key".into());
        batch.request_fingerprint = Some(fp.clone());
        batch.admission_projection_anchor = Some(SessionEventProjectionAnchor {
            source_commit_cursor: 1,
        });
        let original = checked_admission(&session, &batch, &run, "key", &input, &fp).unwrap();
        for field in ["body", "run", "key", "duplicate"] {
            let mut changed = batch.clone();
            match field {
                "body" => {
                    let SessionEventCommand::RunOperator { input, .. } =
                        &mut changed.events[0].event
                    else {
                        unreachable!()
                    };
                    *input = OperatorInput::Pause {};
                }
                "run" => {
                    let SessionEventCommand::RunOperator { run_id, .. } =
                        &mut changed.events[0].event
                    else {
                        unreachable!()
                    };
                    *run_id = RunId("foreign".into());
                }
                "key" => changed.idempotency_key = Some("other".into()),
                _ => changed.events.push(changed.events[0].clone()),
            }
            assert!(
                checked_admission(&session, &changed, &run, "key", &input, &fp).is_err(),
                "A2 {field}"
            );
        }
        let operation = batch.events[0].event.operation_id().to_owned();
        batch
            .mark_processed(
                &operation,
                SessionEventProjectionAnchor {
                    source_commit_cursor: 9,
                },
                100,
            )
            .unwrap();
        assert_eq!(
            checked_admission(&session, &batch, &run, "key", &input, &fp).unwrap(),
            original,
            "A3 immutable Root operation ref"
        );
    }
}
