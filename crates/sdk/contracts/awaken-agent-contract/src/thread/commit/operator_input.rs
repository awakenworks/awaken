// @formal surface requirement=dispatch.durable_ingress.claim_and_delivery
// @formal reason: Existing ThreadCommit validation binds new operator audit data to its same Run,
// @formal reason: Thread and exact guidance/manual-Await effects. It grants no claim or Root permission;
// @formal reason: adjacent tests cover shape/atomicity, not database or provider execution refinement.
//! Closed operator application belongs to the original atomic ThreadCommit.
use super::{ThreadCommit, ValidationError};
use crate::agent::awaiting::{AwaitTarget, PauseReason};
use crate::agent::operator_input::{OperatorInput, OperatorInputEnvelope};
use crate::audit::kind::Kind;
use std::collections::BTreeSet;

pub(super) fn validate_operator_input_applications(
    commit: &ThreadCommit,
) -> Result<(), ValidationError> {
    let mut operations = BTreeSet::new();
    let mut positions = BTreeSet::new();
    for event in commit
        .events
        .iter()
        .filter(|event| event.kind == Kind::OperatorInputApplied)
    {
        let input: OperatorInputEnvelope = serde_json::from_value(event.payload.clone())
            .map_err(|error| ValidationError(format!("invalid operator application: {error}")))?;
        input
            .validate()
            .map_err(|error| ValidationError(error.to_string()))?;
        if input.run_id != *commit.run_id()
            || input.thread_id != commit.thread_id
            || !operations.insert(input.operation_id.clone())
            || !positions.insert(input.position)
        {
            return Err(ValidationError(
                "operator application has a foreign or repeated identity".into(),
            ));
        }
        input
            .guidance_message_index(&commit.messages)
            .map_err(|_| {
                ValidationError(
                    "operator application does not share its exact guidance Message".into(),
                )
            })?;
        if matches!(input.input, OperatorInput::Pause {}) {
            if !commit.resume_ticket().is_some_and(|ticket| {
                matches!(ticket.target(), AwaitTarget::Pause(PauseReason::Manual))
            }) {
                return Err(ValidationError(
                    "operator pause application requires the same manual Await".into(),
                ));
            }
            let expected: crate::audit::draft::Draft =
                crate::audit::run_event::RunEvent::RunStateChanged {
                    state: crate::agent::run::RunState::Awaiting,
                    await_reason: Some(crate::agent::awaiting::AwaitReason::ManualPause),
                    await_target: Some(AwaitTarget::Pause(PauseReason::Manual)),
                }
                .into();
            let has_manual_transition = commit.events.iter().any(|event| event == &expected);
            if !has_manual_transition {
                return Err(ValidationError(
                    "operator pause application requires its committed manual transition".into(),
                ));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::awaiting::ResumeTicket;
    use crate::agent::operator_input::OperatorInputPosition;
    use crate::agent::run::Id as RunId;
    use crate::agent::thread::Id as ThreadId;
    use crate::audit::run_event::RunEvent;
    use crate::thread::commit::staged::RunDisposition;

    fn input(body: OperatorInput) -> OperatorInputEnvelope {
        OperatorInputEnvelope {
            operation_id: "operator".into(),
            run_id: RunId("run".into()),
            thread_id: ThreadId("session".into()),
            position: OperatorInputPosition {
                admitted_revision: 2,
                event_ordinal: 4,
            },
            input: body,
        }
    }
    fn commit(input: &OperatorInputEnvelope, manual: bool) -> ThreadCommit {
        let disposition = if manual {
            RunDisposition::awaiting(ResumeTicket::new(
                "pause",
                input.run_id.clone(),
                input.thread_id.clone(),
                "snapshot",
                "catalog",
                AwaitTarget::Pause(PauseReason::Manual),
            ))
        } else {
            RunDisposition::running(input.run_id.clone())
        };
        ThreadCommit::assemble(
            input.thread_id.clone(),
            disposition,
            true,
            input.guidance_message().into_iter().collect(),
            vec![],
            vec![
                RunEvent::OperatorInputApplied {
                    input: input.clone(),
                }
                .into(),
            ],
        )
    }
    #[test]
    fn operator_application_cannot_split_guidance_identity_body_or_commit() {
        // A1 complete guidance+same atomic audit -> valid. A2 missing/changed/
        // duplicate Message, foreign Run/Thread, duplicate application/position
        // or malformed/unknown application payload -> refuse before any write.
        let i = input(OperatorInput::Guidance {
            text: "keep exactly this".into(),
        });
        let valid = commit(&i, false);
        assert!(valid.validate().is_ok());
        for field in [
            "missing",
            "body",
            "role",
            "duplicate_message",
            "run",
            "thread",
            "duplicate_audit",
            "unknown",
        ] {
            let mut c = valid.clone();
            match field {
                "missing" => c.messages.clear(),
                "body" => {
                    c.messages[0] = crate::agent::message::Message::text(
                        c.messages[0].id.clone(),
                        crate::agent::message::Role::User,
                        "changed",
                    )
                }
                "role" => c.messages[0].role = crate::agent::message::Role::System,
                "duplicate_message" => c.messages.push(c.messages[0].clone()),
                "run" => c.run = RunDisposition::running(RunId("other".into())),
                "thread" => c.thread_id = ThreadId("other".into()),
                "duplicate_audit" => c.events.push(c.events.last().unwrap().clone()),
                _ => c.events.last_mut().unwrap().payload["unowned"] = serde_json::json!(true),
            }
            assert!(c.validate().is_err(), "A2 {field}");
        }
    }
    #[test]
    fn pause_application_requires_actual_manual_await_and_no_synthetic_input() {
        // A3 Pause+ManualAwait+same transition -> valid; A4 Running or missing
        // transition / fake empty User input -> refusal. Ordinary best-effort
        // pause without an operator audit keeps its existing constructor law.
        let i = input(OperatorInput::Pause {});
        let valid = commit(&i, true);
        assert!(valid.validate().is_ok());
        assert!(commit(&i, false).validate().is_err());
        let mut c = valid.clone();
        c.events.retain(|e| e.kind != Kind::RunStateChanged);
        assert!(c.validate().is_err());
        let mut c = valid;
        c.messages.push(crate::agent::message::Message::text(
            crate::agent::message::Id::session_event_input("session", "operator"),
            crate::agent::message::Role::User,
            "",
        ));
        assert!(c.validate().is_err());
    }
}
