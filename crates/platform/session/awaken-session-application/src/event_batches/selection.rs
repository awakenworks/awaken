//! Pure selection of the next committed Session event an Event batch handles.

use awaken_agent_contract::agent::operator_input::OperatorInputPrefix;
use awaken_session_contract::PersistedSession;
use awaken_session_contract::{SessionEventCommand, SessionUserRunSystemInput};

use super::{FailedToolReplyCoordinate, SelectedSessionEvent, SessionEventSelection};

pub(super) fn adjacent_system_input(
    session: &PersistedSession,
    batch_id: &str,
    operation_id: &str,
) -> Option<SessionUserRunSystemInput> {
    session
        .event_batches
        .iter()
        .find(|batch| batch.batch_id == batch_id)
        .and_then(|batch| {
            batch
                .events
                .iter()
                .position(|entry| entry.event.operation_id() == operation_id)
                .and_then(|ordinal| batch.events.get(ordinal + 1))
        })
        .and_then(|entry| match &entry.event {
            SessionEventCommand::SystemMessage {
                operation_id,
                content,
            } => Some(SessionUserRunSystemInput {
                operation_id: operation_id.clone(),
                content: content.clone(),
            }),
            _ => None,
        })
}

pub(super) fn preceding_event_runtime_target(
    session: &PersistedSession,
    batch_id: &str,
    operation_id: &str,
) -> Option<(
    awaken_agent_contract::agent::thread::Id,
    awaken_agent_contract::agent::run::Id,
)> {
    let batch = session
        .event_batches
        .iter()
        .find(|batch| batch.batch_id == batch_id)?;
    let ordinal = batch
        .events
        .iter()
        .position(|entry| entry.event.operation_id() == operation_id)?;
    batch.events[..ordinal]
        .iter()
        .rev()
        .find_map(|entry| match &entry.event {
            SessionEventCommand::UserMessage { run_id, .. } => Some((
                awaken_agent_contract::agent::thread::Id(session.session_id.to_string()),
                run_id.clone(),
            )),
            SessionEventCommand::ToolReply { reply, .. } => Some((
                reply.target.thread_id(&session.session_id),
                reply.expected_run_id.clone(),
            )),
            SessionEventCommand::SystemMessage { .. }
            | SessionEventCommand::DefineOutcome { .. }
            | SessionEventCommand::Interrupt { .. }
            | SessionEventCommand::RunOperator { .. } => None,
        })
}

/// Select the next command through the durable aggregate's ordinary priority
/// and FIFO rules. Request-local acceleration must compare against this exact
/// result rather than implementing another ordering rule.
fn select_matching_event(
    session: &PersistedSession,
    predicate: fn(&SessionEventCommand) -> bool,
) -> Option<SelectedSessionEvent> {
    session.event_batches.iter().find_map(|batch| {
        batch.events.iter().find_map(|entry| {
            (!entry.processed && predicate(&entry.event)).then(|| SelectedSessionEvent {
                batch_id: batch.batch_id.clone(),
                event: entry.event.clone(),
                traceparent: batch.traceparent.clone(),
                processed_anchor: None,
                superseded_tool_reply: None,
            })
        })
    })
}

// The original priority kernel stays single and precedes new source I/O.
fn select_normal_priority_event(session: &PersistedSession) -> Option<SelectedSessionEvent> {
    select_matching_event(session, |event| {
        matches!(
            event,
            SessionEventCommand::ToolReply { .. }
                | SessionEventCommand::DefineOutcome { .. }
                | SessionEventCommand::Interrupt { .. }
        )
    })
    .or_else(|| {
        session.event_batches.iter().find_map(|batch| {
            batch
                .events
                .windows(2)
                .find(|pair| {
                    pair[0].processed
                        && matches!(&pair[0].event, SessionEventCommand::ToolReply { .. })
                        && !pair[1].processed
                        && matches!(&pair[1].event, SessionEventCommand::SystemMessage { .. })
                })
                .map(|pair| SelectedSessionEvent {
                    batch_id: batch.batch_id.clone(),
                    event: pair[1].event.clone(),
                    traceparent: batch.traceparent.clone(),
                    processed_anchor: None,
                    superseded_tool_reply: None,
                })
        })
    })
}

/// Preserve old repair/cancel/receipt priority without requiring operator reads.
/// A preferred receipt still uses the original selector; a preferred User may
/// not acquire another control's identity or cross an operator frontier.
pub(super) fn select_reconciliation_priority(
    session: &PersistedSession,
    preferred_batch_id: Option<&str>,
) -> Option<SelectedSessionEvent> {
    if preferred_batch_id.is_some() {
        select_session_event(
            session,
            SessionEventSelection::Normal { preferred_batch_id },
            None,
        )
        .filter(|selected| {
            matches!(
                selected.event,
                SessionEventCommand::ToolReply { .. } | SessionEventCommand::Interrupt { .. }
            )
        })
    } else {
        select_normal_priority_event(session)
    }
}

fn select_normal_session_event(
    session: &PersistedSession,
    operators: Option<&OperatorInputPrefix>,
) -> Option<SelectedSessionEvent> {
    select_normal_priority_event(session)
        .or_else(|| select_operator_frontier(session, operators))
        .or_else(|| {
            select_matching_event(session, |event| {
                !matches!(
                    event,
                    SessionEventCommand::ToolReply { .. }
                        | SessionEventCommand::DefineOutcome { .. }
                        | SessionEventCommand::Interrupt { .. }
                        | SessionEventCommand::RunOperator { .. }
                )
            })
        })
}

/// Map the SAME validated prefix frontier back to its original Root member.
/// The complete accepted sequence must match, so a caller cannot omit earlier
/// A and present only B as a fabricated new head. No processed/anchor mutation
/// is needed to materialize B after exact Inbox A; Outbox alone stays at A.
fn select_operator_frontier(
    session: &PersistedSession,
    operators: Option<&OperatorInputPrefix>,
) -> Option<SelectedSessionEvent> {
    let prefix = operators?;
    let gap = prefix.first_gap()?;
    let actual = awaken_session_contract::accepted_session_operator_inputs(
        &session.session_id,
        &gap.input.run_id,
        &session.event_batches,
    )
    .ok()?;
    if !actual
        .iter()
        .map(|source| source.input())
        .eq(prefix.accepted())
    {
        return None;
    }
    session.event_batches.iter().find_map(|batch| {
        batch
            .events
            .iter()
            .find(|entry| !entry.processed && entry.event.operation_id() == gap.input.operation_id)
            .map(|entry| SelectedSessionEvent {
                batch_id: batch.batch_id.clone(),
                event: entry.event.clone(),
                traceparent: batch.traceparent.clone(),
                processed_anchor: None,
                superseded_tool_reply: None,
            })
    })
}

/// One eligibility selector over retained provenance. Normal selection keeps
/// ToolReply, DefineOutcome, and Interrupt receipt commands in their original
/// relative order while letting them cross queued User entries. A request-local
/// preferred batch narrows that same authority to its ToolReply/Interrupt
/// receipt, or starts its User command only when the ordinary selector confirms
/// it is already the global FIFO head. Only after an exact ToolReply delivery has failed may recovery select
/// a later retained Interrupt that includes the failed reply's exact Thread
/// target; it must rediscover the same unprocessed failed operation in a fresh
/// root before crossing it. An already-processed Interrupt supplies its root
/// anchor without repeating the Runtime effect, closing the crash window between
/// Interrupt anchoring and reply supersession. A System
/// immediately following an already-processed ToolReply is otherwise eligible
/// only as a side-effect-free observation of its exact committed Message.
/// User-associated System and every other command remain FIFO.
pub(super) fn select_session_event(
    session: &PersistedSession,
    selection: SessionEventSelection<'_>,
    operators: Option<&OperatorInputPrefix>,
) -> Option<SelectedSessionEvent> {
    if let SessionEventSelection::InterruptAfterFailedToolReply {
        batch_id,
        operation_id,
    } = selection
    {
        let mut failed_tool_reply = None;
        for batch in &session.event_batches {
            for entry in &batch.events {
                if failed_tool_reply.is_none() {
                    if batch.batch_id == batch_id
                        && entry.event.operation_id() == operation_id
                        && !entry.processed
                        && let SessionEventCommand::ToolReply { reply, .. } = &entry.event
                    {
                        let activity_operation_id = reply
                            .delivery_command(
                                &session.session_id,
                                adjacent_system_input(session, batch_id, operation_id),
                            )
                            .activity_operation_id();
                        failed_tool_reply = Some((
                            reply.target.clone(),
                            FailedToolReplyCoordinate {
                                batch_id: batch_id.to_string(),
                                operation_id: operation_id.to_string(),
                                activity_operation_id,
                            },
                        ));
                    }
                    continue;
                }
                let Some((failed_target, failed)) = failed_tool_reply.as_ref() else {
                    continue;
                };
                if let SessionEventCommand::Interrupt { interrupt, .. } = &entry.event
                    && interrupt.targets.contains(failed_target)
                {
                    let processed_anchor = if entry.processed {
                        let Some(anchor) = entry.projection_anchor else {
                            // Legacy processed rows can lack projection
                            // provenance. They cannot own supersession, but
                            // neither may they starve a later exact Interrupt.
                            continue;
                        };
                        Some(anchor)
                    } else {
                        None
                    };
                    return Some(SelectedSessionEvent {
                        batch_id: batch.batch_id.clone(),
                        event: entry.event.clone(),
                        traceparent: batch.traceparent.clone(),
                        processed_anchor,
                        superseded_tool_reply: Some(failed.clone()),
                    });
                }
            }
        }
        return None;
    }

    let SessionEventSelection::Normal { preferred_batch_id } = selection else {
        unreachable!("failed-reply selection returned above")
    };
    if let Some(batch_id) = preferred_batch_id {
        let batch = session
            .event_batches
            .iter()
            .find(|batch| batch.batch_id == batch_id)?;
        if let Some(receipt) = batch.events.iter().find_map(|entry| {
            (!entry.processed
                && matches!(
                    &entry.event,
                    SessionEventCommand::ToolReply { .. } | SessionEventCommand::Interrupt { .. }
                ))
            .then(|| SelectedSessionEvent {
                batch_id: batch.batch_id.clone(),
                event: entry.event.clone(),
                traceparent: batch.traceparent.clone(),
                processed_anchor: None,
                superseded_tool_reply: None,
            })
        }) {
            return Some(receipt);
        }
        return select_normal_session_event(session, operators).filter(|selected| {
            selected.batch_id == batch_id
                && matches!(
                    &selected.event,
                    SessionEventCommand::UserMessage { .. }
                        | SessionEventCommand::RunOperator { .. }
                )
        });
    }
    select_normal_session_event(session, operators)
}

#[cfg(test)]
mod operator_tests {
    #[test]
    fn original_interrupt_priority_needs_no_operator_frontier_or_preferred_identity_borrow() {
        // P1 earlier retained Operator with absent/unknown source + later
        // Interrupt -> original repair/cancel priority remains selectable
        // without new source I/O. P2 preferred Operator batch cannot borrow
        // that identity; preferred actual receipt keeps its original target.
        use awaken_session_contract::{
            SessionEventInput, SessionEventInterrupt, SessionThreadTarget,
        };
        let mut session = root();
        let mut batch = awaken_session_contract::SessionEventBatch::compile(
            &session.session_id,
            "control-batch",
            vec![SessionEventInput::Interrupt(SessionEventInterrupt {
                requested_target: None,
                targets: vec![SessionThreadTarget::Primary],
            })],
        )
        .unwrap();
        batch.admitted_revision = awaken_session_types::SessionRevision(11);
        session.event_batches.push(batch);
        let selected = select_reconciliation_priority(&session, None).unwrap();
        assert!(matches!(
            selected.event,
            SessionEventCommand::Interrupt { .. }
        ));
        assert!(
            select_reconciliation_priority(&session, Some(&session.event_batches[0].batch_id))
                .is_none()
        );
        assert_eq!(
            select_reconciliation_priority(&session, Some("control-batch"))
                .unwrap()
                .event
                .operation_id(),
            selected.event.operation_id()
        );
    }
    use super::*;
    use awaken_agent_contract::agent::operator_input::{OperatorInput, operator_input_prefix};
    use awaken_agent_contract::{RunId, ThreadId};
    use awaken_session_contract::{
        SessionEventBatch, SessionEventInput, SessionEventProjectionAnchor, session_event_batch_id,
    };
    use awaken_session_types::SessionRevision;

    fn root() -> PersistedSession {
        let mut session = crate::tests::persisted("session", false, "idle");
        session.event_batches = vec![];
        for (revision, text) in [(2, "a"), (9, "b")] {
            let mut b = SessionEventBatch::compile(
                &session.session_id,
                session_event_batch_id(&session.session_id, SessionRevision(revision)).unwrap(),
                vec![SessionEventInput::RunOperator {
                    run_id: RunId("run".into()),
                    input: OperatorInput::Guidance { text: text.into() },
                }],
            )
            .unwrap();
            b.admitted_revision = SessionRevision(revision);
            b.admission_projection_anchor = Some(SessionEventProjectionAnchor {
                source_commit_cursor: 1,
            });
            session.event_batches.push(b);
        }
        session
    }
    #[test]
    fn operator_frontier_requires_actual_root_and_never_preferred_bypass_or_fake_processing() {
        // S1 A only Outbox/missing + B Inbox => choose A, preferred B cannot
        // cross the gap. S2 exact A Inbox => choose B while A remains unprocessed
        // and unanchored. S3 a fabricated B-only accepted prefix must not stand
        // in for the full original Root. S4 no installed source => no operator.
        let session = root();
        let before = session.event_batches.clone();
        let run = RunId("run".into());
        let thread = ThreadId("session".into());
        let accepted = awaken_session_contract::accepted_session_operator_inputs(
            &session.session_id,
            &run,
            &session.event_batches,
        )
        .unwrap()
        .into_iter()
        .map(|source| source.into_input())
        .collect::<Vec<_>>();
        let p = operator_input_prefix(
            &run,
            &thread,
            &accepted,
            &accepted[..1],
            &accepted[1..],
            &[],
        )
        .unwrap();
        let first = select_session_event(
            &session,
            SessionEventSelection::Normal {
                preferred_batch_id: None,
            },
            Some(&p),
        )
        .unwrap();
        assert_eq!(first.event.operation_id(), accepted[0].operation_id);
        assert!(
            select_session_event(
                &session,
                SessionEventSelection::Normal {
                    preferred_batch_id: Some(&session.event_batches[1].batch_id)
                },
                Some(&p)
            )
            .is_none()
        );
        let p = operator_input_prefix(&run, &thread, &accepted, &[], &accepted[..1], &[]).unwrap();
        assert_eq!(
            select_session_event(
                &session,
                SessionEventSelection::Normal {
                    preferred_batch_id: None
                },
                Some(&p)
            )
            .unwrap()
            .event
            .operation_id(),
            accepted[1].operation_id
        );
        assert_eq!(
            session.event_batches, before,
            "S2 no fake processed marker/anchor"
        );
        let fake = operator_input_prefix(&run, &thread, &accepted[1..], &[], &[], &[]).unwrap();
        assert!(
            select_session_event(
                &session,
                SessionEventSelection::Normal {
                    preferred_batch_id: None
                },
                Some(&fake)
            )
            .is_none(),
            "S3 actual complete Root membership"
        );
        assert!(
            select_session_event(
                &session,
                SessionEventSelection::Normal {
                    preferred_batch_id: None
                },
                None
            )
            .is_none(),
            "S4 unsupported source"
        );
    }
}
