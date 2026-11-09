// @formal surface requirement=session.multiagent.thread_authority
// @formal reason: Read-only lowering of original accepted Root Events into their immutable exact-Run
// @formal reason: input identity/order. This projects admission data, never authorization/application;
// @formal reason: tests retain first-CAS/ordinal/body/gap distinctions, not storage-refinement claims.
//! Accepted Root provenance for the existing operator input delivery.

use super::{
    SessionEventBatch, SessionEventBatchError, SessionEventCommand,
    decode_session_event_batch_operation, session_event_batch_id,
};
use awaken_agent_contract::agent::operator_input::{OperatorInputEnvelope, OperatorInputPosition};
use awaken_agent_contract::{RunId, ThreadId};
use awaken_session_types::SessionId;

/// One accepted Root member and its original optional caller retry key.
/// The key is read provenance only; operation identity and order belong to
/// the same validated envelope, never a body match or an external receipt.
/// Callers cannot rewrite its accepted membership:
///
/// ```compile_fail,E0616
/// use awaken_session_contract::AcceptedSessionOperatorInput;
/// fn cannot_retarget(mut source: AcceptedSessionOperatorInput) {
///     source.input.operation_id = "other-operation".into();
/// }
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AcceptedSessionOperatorInput {
    input: OperatorInputEnvelope,
    message_id: Option<String>,
}
impl AcceptedSessionOperatorInput {
    #[must_use]
    pub fn input(&self) -> &OperatorInputEnvelope {
        &self.input
    }
    #[must_use]
    pub fn message_id(&self) -> Option<&str> {
        self.message_id.as_deref()
    }
    #[must_use]
    pub fn into_input(self) -> OperatorInputEnvelope {
        self.input
    }
}

/// Project the COMPLETE original Root operator sequence for this exact Run.
/// Public callers supply no order; each position comes from the first accepted
/// batch revision and actual immutable index. Non-operator Events and unrelated
/// Root CAS updates legitimately leave numeric gaps. Neither processed markers
/// nor current queue/Run state rewrite this accepted source.
pub fn accepted_session_operator_inputs(
    session_id: &SessionId,
    run_id: &RunId,
    batches: &[SessionEventBatch],
) -> Result<Vec<AcceptedSessionOperatorInput>, SessionEventBatchError> {
    if session_id.as_str().trim().is_empty() || run_id.0.trim().is_empty() {
        return Err(SessionEventBatchError::InvalidOperatorInput);
    }
    let mut inputs = Vec::new();
    for batch in batches {
        for (ordinal, entry) in batch.events.iter().enumerate() {
            let SessionEventCommand::RunOperator {
                operation_id,
                run_id: target,
                input,
            } = &entry.event
            else {
                continue;
            };
            // A new operator has no legacy unaccepted/fingerprint-free order.
            // Use its actual accepted Root, not an operation-id/cursor guess.
            batch.verify_admission()?;
            batch.require_accepted()?;
            match (&batch.idempotency_key, &batch.request_fingerprint) {
                (None, None) => {}
                (Some(key), Some(fingerprint))
                    if !key.trim().is_empty() && !fingerprint.trim().is_empty() => {}
                _ => return Err(SessionEventBatchError::InvalidIdempotencyCoordinate),
            }
            if session_event_batch_id(session_id, batch.admitted_revision)? != batch.batch_id {
                return Err(SessionEventBatchError::ProgressMismatch);
            }
            let coordinate = decode_session_event_batch_operation(operation_id)
                .ok_or(SessionEventBatchError::ProgressMismatch)?;
            if coordinate.batch_id != batch.batch_id || coordinate.ordinal != ordinal {
                return Err(SessionEventBatchError::ProgressMismatch);
            }
            if target != run_id {
                continue;
            }
            let envelope = OperatorInputEnvelope {
                operation_id: operation_id.clone(),
                run_id: target.clone(),
                thread_id: ThreadId(session_id.to_string()),
                position: OperatorInputPosition {
                    admitted_revision: batch.admitted_revision.0,
                    event_ordinal: u64::try_from(ordinal)
                        .map_err(|_| SessionEventBatchError::ProgressMismatch)?,
                },
                input: input.clone(),
            };
            envelope
                .validate()
                .map_err(|_| SessionEventBatchError::ProgressMismatch)?;
            inputs.push(AcceptedSessionOperatorInput {
                input: envelope,
                message_id: batch.idempotency_key.clone(),
            });
        }
    }
    // Reuse the shared fact-free accepted-source validator/order owner. Root
    // membership must never be passed as fabricated materialization evidence.
    let envelopes = inputs
        .iter()
        .map(|source| source.input.clone())
        .collect::<Vec<_>>();
    let ordered = awaken_agent_contract::agent::operator_input::ordered_operator_inputs(
        run_id,
        &ThreadId(session_id.to_string()),
        &envelopes,
    )
    .map_err(|_| SessionEventBatchError::ProgressMismatch)?;
    // The shared kernel alone validates and orders the envelope identities.
    // Carry the adjacent original key along that order; do not run a second
    // membership scanner or interpret key/body equality as an operation id.
    ordered
        .into_iter()
        .map(|input| {
            let index = inputs
                .iter()
                .position(|source| source.input == input)
                .ok_or(SessionEventBatchError::ProgressMismatch)?;
            Ok(inputs.remove(index))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event::{SessionEventInput, SessionEventProjectionAnchor};
    use awaken_agent_contract::agent::content::ContentBlock;
    use awaken_agent_contract::agent::operator_input::OperatorInput;
    use awaken_session_types::SessionRevision;

    fn accepted(revision: u64, inputs: Vec<SessionEventInput>) -> SessionEventBatch {
        let id = SessionId::from("session");
        let mut batch = SessionEventBatch::compile(
            &id,
            session_event_batch_id(&id, SessionRevision(revision)).unwrap(),
            inputs,
        )
        .unwrap();
        batch.admitted_revision = SessionRevision(revision);
        batch.admission_projection_anchor = Some(SessionEventProjectionAnchor {
            source_commit_cursor: 1,
        });
        batch
    }
    fn operator(text: &str) -> SessionEventInput {
        SessionEventInput::RunOperator {
            run_id: RunId("run".into()),
            input: OperatorInput::Guidance { text: text.into() },
        }
    }

    #[test]
    fn original_root_revision_and_actual_ordinal_are_the_only_producer_order() {
        // P1 accepted batch2 includes Operator/User/Operator -> ordinals0/2;
        // accepted batch9 -> ordinal0. No +1 density rule, random/time/id order
        // or current Root revision replaces these frozen admission positions.
        // P2 processing/anchoring later does not relocate accepted identity.
        let mut batches = vec![
            accepted(
                2,
                vec![
                    operator("a"),
                    SessionEventInput::UserMessage {
                        content: vec![ContentBlock::text("queued user")],
                    },
                    operator("b"),
                ],
            ),
            accepted(9, vec![operator("c")]),
        ];
        let id = SessionId::from("session");
        let run = RunId("run".into());
        let original = accepted_session_operator_inputs(&id, &run, &batches).unwrap();
        assert_eq!(
            original
                .iter()
                .map(|i| (
                    i.input().position.admitted_revision,
                    i.input().position.event_ordinal
                ))
                .collect::<Vec<_>>(),
            vec![(2, 0), (2, 2), (9, 0)]
        );
        batches[0].events[0].processed = true;
        batches[0].events[0].projection_anchor = Some(SessionEventProjectionAnchor {
            source_commit_cursor: 8,
        });
        assert_eq!(
            accepted_session_operator_inputs(&id, &run, &batches).unwrap(),
            original
        );
        assert!(
            accepted_session_operator_inputs(&id, &RunId("other".into()), &batches)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn unaccepted_or_relocated_root_provenance_never_becomes_an_input() {
        // P3 zero first revision, missing original fence, changed batch id,
        // changed operation ordinal or payload corruption => typed refusal.
        // P4 compile-time Operator has no caller-supplied producer position;
        // create-time Operator is rejected rather than creating another Run.
        let id = SessionId::from("session");
        let run = RunId("run".into());
        let original = accepted(2, vec![operator("a")]);
        for field in ["revision", "anchor", "batch", "operation", "body"] {
            let mut b = original.clone();
            match field {
                "revision" => b.admitted_revision = SessionRevision(0),
                "anchor" => b.admission_projection_anchor = None,
                "batch" => b.batch_id = "other".into(),
                "operation" => {
                    if let SessionEventCommand::RunOperator { operation_id, .. } =
                        &mut b.events[0].event
                    {
                        operation_id.push('x');
                    }
                }
                _ => {
                    if let SessionEventCommand::RunOperator { input, .. } = &mut b.events[0].event {
                        *input = OperatorInput::Guidance { text: " ".into() };
                    }
                }
            }
            assert!(
                accepted_session_operator_inputs(&id, &run, &[b]).is_err(),
                "P3 {field}"
            );
        }
        let unaccepted =
            SessionEventBatch::compile(&id, "before-cas", vec![operator("a")]).unwrap();
        assert!(accepted_session_operator_inputs(&id, &run, &[unaccepted]).is_err());
        assert_eq!(
            super::super::SessionInitialEventPlan::compile(&id, "create", vec![operator("a")])
                .unwrap_err(),
            SessionEventBatchError::UnsupportedInitialEvent
        );
    }

    #[test]
    fn original_batch_retry_key_survives_projection_without_becoming_operation_identity() {
        // K1 two operations in one original batch share its caller key but
        // retain distinct actual operation refs. K2 another batch owns another
        // key. K3 an internal batch has explicitly no caller key. K4 broken
        // Root provenance still refuses before a key can look like a receipt.
        let id = SessionId::from("session");
        let run = RunId("run".into());
        let mut a = accepted(2, vec![operator("a"), operator("b")]);
        a.bind_idempotency("caller-a", "fingerprint-a").unwrap();
        let mut b = accepted(9, vec![operator("c")]);
        b.bind_idempotency("caller-b", "fingerprint-b").unwrap();
        let internal = accepted(12, vec![operator("internal")]);
        let sources =
            accepted_session_operator_inputs(&id, &run, &[b.clone(), internal, a.clone()]).unwrap();
        assert_eq!(
            sources.iter().map(|s| s.message_id()).collect::<Vec<_>>(),
            vec![Some("caller-a"), Some("caller-a"), Some("caller-b"), None]
        );
        assert_ne!(
            sources[0].input().operation_id,
            sources[1].input().operation_id
        );
        assert_ne!(sources[0].input().operation_id, "caller-a");
        a.batch_id = "corrupt".into();
        assert!(accepted_session_operator_inputs(&id, &run, &[a]).is_err());
    }
}
