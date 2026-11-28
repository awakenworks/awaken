// @formal surface requirement=dispatch.durable_ingress.claim_and_delivery
// @formal reason: Static owner: the shared closed operator intake target/equality policy. Dynamic
// @formal reason: exact primary Run/Thread and positive completion affinity prevent orphan replay;
// @formal reason: unavailable provenance retains Outbox, and queue completion never grants execution
// @formal reason: or Applied status. Original backend conformance owns executable evidence, not a
// @formal reason: universal proof of SQL isolation, asynchronous delivery or operator application.
//! Original Operator target/intake facts. Neither queue location proves Apply.
use awaken_dispatch_contract::{
    DispatchCompletion, DispatchError, PendingInput, SessionOperatorInputObservation,
    SessionRunAdmissionObservation,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OperatorAppend {
    Append,
    Completed,
}

pub(crate) fn operator_append(
    input: &PendingInput,
    source: &SessionRunAdmissionObservation,
) -> Result<OperatorAppend, DispatchError> {
    input.validate()?;
    if input.is_delivery() {
        return Ok(OperatorAppend::Append);
    }
    match source {
        SessionRunAdmissionObservation::Live(request) => {
            if request.run_id() != &input.run_id || request.thread_id() != &input.thread_id {
                return Err(DispatchError::Conflict(
                    "operator source has another Run/Thread/Session affinity".into(),
                ));
            }
            let Some(session) = request.session_thread_id.as_ref() else {
                return Err(DispatchError::Unavailable(
                    "operator original Session affinity is unknown; retain Outbox".into(),
                ));
            };
            if session != &input.thread_id {
                return Err(DispatchError::Rejected(
                    "operator requires its exact primary Session source".into(),
                ));
            }
            Ok(OperatorAppend::Append)
        }
        SessionRunAdmissionObservation::Completed { completion, .. } => {
            completed_operator(input, completion)
        }
        SessionRunAdmissionObservation::Missing => Err(DispatchError::Unavailable(
            "operator original Run source is unavailable; retain Outbox".into(),
        )),
    }
}

fn completed_operator(
    input: &PendingInput,
    completion: &DispatchCompletion,
) -> Result<OperatorAppend, DispatchError> {
    let (Some(thread), Some(session), Some(fingerprint)) = (
        completion.thread_id.as_ref(),
        completion.session_thread_id.as_ref(),
        completion.request_fingerprint.as_ref(),
    ) else {
        return Err(DispatchError::Unavailable(
            "operator completion affinity is unknown; retain Outbox".into(),
        ));
    };
    if completion.run_id != input.run_id
        || thread != &input.thread_id
        || session != &input.thread_id
        || fingerprint.trim().is_empty()
    {
        return Err(DispatchError::Conflict(
            "operator completion belongs to another frozen target".into(),
        ));
    }
    // This prevents a queue orphan; it does not prove committed application or
    // agent terminal truth. Those remain the original Thread read owner's facts.
    Ok(OperatorAppend::Completed)
}

pub(crate) fn observe_operator_input(
    run_id: &awaken_agent_contract::RunId,
    message_id: &str,
    source: SessionRunAdmissionObservation,
    staged: Vec<PendingInput>,
    materialized: Vec<PendingInput>,
) -> Result<SessionOperatorInputObservation, DispatchError> {
    if message_id.trim().is_empty() {
        return Err(DispatchError::Rejected(
            "operator read requires its exact operation".into(),
        ));
    }
    let mut original: Option<&PendingInput> = None;
    for input in staged.iter().chain(&materialized) {
        if input.run_id != *run_id || input.message_id != message_id || input.is_delivery() {
            return Err(DispatchError::Conflict(
                "operator read found foreign delivery evidence".into(),
            ));
        }
        operator_append(input, &source)?;
        if original.is_some_and(|original| original != input) {
            return Err(DispatchError::Conflict(
                "operator stage and Inbox payload differ".into(),
            ));
        }
        original = Some(input);
    }
    Ok(SessionOperatorInputObservation {
        source,
        staged,
        materialized,
    })
}
#[cfg(test)]
mod tests {
    use super::*;
    use awaken_agent_contract::agent::operator_input::{OperatorInput, OperatorInputPosition};
    use awaken_agent_contract::{RunId, ThreadId};
    use awaken_dispatch_contract::PendingInputPayload;

    #[test]
    fn operator_completion_requires_positive_affinity_and_read_keeps_source_locations() {
        // T1 positive exact completion => suppress orphan only; T2 missing
        // source/legacy affinity => Unavailable; T3 foreign identity => refusal;
        // T4 equal stage+Inbox => separate original locations, not Applied;
        // T5 same id changed full payload => conflict, no fake materialization.
        let input = PendingInput {
            message_id: "op".into(),
            run_id: RunId("r".into()),
            thread_id: ThreadId("s".into()),
            available_at_ms: None,
            payload: PendingInputPayload::Operator {
                position: OperatorInputPosition {
                    admitted_revision: 1,
                    event_ordinal: 0,
                },
                input: OperatorInput::Pause {},
            },
        };
        let complete = DispatchCompletion {
            sequence: 1,
            run_id: input.run_id.clone(),
            thread_id: Some(input.thread_id.clone()),
            session_thread_id: Some(input.thread_id.clone()),
            request_fingerprint: Some("original-fingerprint".into()),
            cancellation_requested: false,
        };
        let source = |completion| SessionRunAdmissionObservation::Completed {
            completion,
            retained_request: Ok(None),
        };
        assert_eq!(
            operator_append(&input, &source(complete.clone())).unwrap(),
            OperatorAppend::Completed,
            "T1 not Applied"
        );
        assert!(
            matches!(
                operator_append(&input, &SessionRunAdmissionObservation::Missing),
                Err(DispatchError::Unavailable(_))
            ),
            "T2"
        );
        for field in ["thread", "session", "fingerprint"] {
            let mut c = complete.clone();
            match field {
                "thread" => c.thread_id = None,
                "session" => c.session_thread_id = None,
                _ => c.request_fingerprint = None,
            };
            assert!(
                matches!(
                    operator_append(&input, &source(c)),
                    Err(DispatchError::Unavailable(_))
                ),
                "T2"
            );
        }
        let mut foreign = complete.clone();
        foreign.thread_id = Some(ThreadId("other".into()));
        assert!(operator_append(&input, &source(foreign)).is_err(), "T3");
        let observed = observe_operator_input(
            &input.run_id,
            &input.message_id,
            source(complete.clone()),
            vec![input.clone()],
            vec![input.clone()],
        )
        .unwrap();
        assert_eq!(
            observed.staged, observed.materialized,
            "T4 equal copies, no location collapse"
        );
        let mut changed = input.clone();
        changed.available_at_ms = Some(1);
        assert!(
            observe_operator_input(
                &input.run_id,
                &input.message_id,
                source(complete),
                vec![input.clone()],
                vec![changed]
            )
            .is_err(),
            "T5"
        );
    }
}
