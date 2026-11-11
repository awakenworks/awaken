// @formal entrypoint live_inbox.boundary_drain_retires_exactly_the_returned_best_effort_fold
// @formal entrypoint live_inbox.boundary_priority_is_pause_then_input_then_idle
//! The safe loop boundary as a shared kernel policy (ADR-0054).
//!
//! A *safe boundary* is the point in an execution loop where the current Step
//! produced no tool calls and the run may continue, await, or end without
//! breaking the commit-at-boundary invariant. Historically only the native
//! engine reached it (and only there did live-inbox steer take effect). This
//! module makes the boundary decision a policy every executor shares — the
//! native engine and the ACP/external-CLI executor both call [`evaluate_boundary`]
//! and act on its verdict, so steer and operator-pause reach every run.
//!
//! The decision is over neutral [`Message`]s and a neutral
//! [`LiveInbox`](crate::live_inbox::LiveInbox); it names
//! no protocol or backend. It *consumes* the inbox (a deterministic boundary
//! effect) but never commits or awaits — each executor owns its commit mechanism.

use awaken_agent_contract::agent::awaiting::PauseReason;
use awaken_agent_contract::agent::message::{Id as MessageId, Message};
use awaken_agent_contract::agent::run::Id as RunId;

use crate::runtime_context::RuntimeRunContext;
use awaken_agent_contract::ThreadId;
use awaken_agent_contract::agent::operator_input::{
    OperatorInput, OperatorInputError, OperatorInputPrefix, ordered_operator_inputs,
};
use awaken_agent_contract::audit::{draft::Draft, run_event::RunEvent};

/// Prepared effects from the original proven accepted prefix. This value is
/// staging data, not a new receipt or execution capability. The caller commits
/// messages and audit together through its existing coordinator.
#[derive(Debug)]
pub struct OperatorInputFold {
    fold: Vec<Message>,
    audit: Vec<Draft>,
    pause_requested: bool,
}

/// One lowering of every eligible input at this boundary. Pause is observed
/// without terminating the fold, so legal guidance before AND after it remains
/// in original Root order. Missing/Outbox-only predecessors were fenced by the
/// shared prefix owner; this function never infers a dense ordinal sequence.
pub fn prepare_operator_fold(
    run_id: &RunId,
    thread_id: &ThreadId,
    prefix: &OperatorInputPrefix,
) -> Result<OperatorInputFold, OperatorInputError> {
    let inputs = ordered_operator_inputs(run_id, thread_id, prefix.unapplied())?;
    let fold = inputs
        .iter()
        .filter_map(|input| input.guidance_message())
        .collect();
    let pause_requested = inputs
        .iter()
        .any(|input| matches!(input.input, OperatorInput::Pause {}));
    let audit = inputs
        .into_iter()
        .map(|input| RunEvent::OperatorInputApplied { input }.into())
        .collect();
    Ok(OperatorInputFold {
        fold,
        audit,
        pause_requested,
    })
}

/// What to do at a safe loop boundary. The caller executes it with its own commit
/// mechanism (in-process for the native engine, a fresh CLI launch for ACP).
#[derive(Debug)]
pub enum BoundaryOutcome {
    /// Fold these (already re-identified) messages into the next Step and continue.
    Continue {
        fold: Vec<Message>,
        audit: Vec<Draft>,
    },
    /// Commit these messages, then await durably for this reason (no next Step).
    Await {
        fold: Vec<Message>,
        audit: Vec<Draft>,
        reason: PauseReason,
    },
    /// No queued input, no pause — the caller consults its run-end guard.
    Idle,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BoundaryPriority {
    Pause,
    Input,
    Idle,
}

impl BoundaryPriority {
    /// Sole priority selector for the already-drained boundary observation.
    const fn select(paused: bool, has_input: bool) -> Self {
        match (paused, has_input) {
            (true, _) => Self::Pause,
            (false, true) => Self::Input,
            (false, false) => Self::Idle,
        }
    }
}

/// The id prefix shared by a run's live-inbox injections — same discipline the
/// native engine has always used.
fn inbox_id_prefix(run_id: &RunId) -> String {
    format!("{}-inbox-", run_id.0)
}

/// Drain the attempt's live inbox and re-identify each message for the committed
/// transcript. Content and role pass through untouched; only the id is replaced,
/// because caller-supplied ids carry no uniqueness promise inside the committed
/// thread. Empty (or absent) inbox means no messages.
fn drain_and_reidentify(
    ctx: &RuntimeRunContext,
    run_id: &RunId,
    transcript: &[Message],
) -> Vec<Message> {
    let Some(inbox) = ctx.live_inbox.as_ref() else {
        return Vec::new();
    };
    let drained = inbox.drain_at_boundary();
    if drained.is_empty() {
        return Vec::new();
    }
    let prefix = inbox_id_prefix(run_id);
    let base = transcript
        .iter()
        .filter(|message| message.id.0.starts_with(&prefix))
        .count();
    drained
        .into_iter()
        .enumerate()
        .map(|(nth, entry)| Message {
            id: MessageId(format!("{prefix}{}", base + nth)),
            role: entry.message.role,
            content: entry.message.content,
        })
        .collect()
}

/// The actual observation point controls which existing inputs are visible.
/// Durable input may enter before the next inference; best-effort live input
/// and PauseSignal keep their original no-tool completion timing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BoundaryObservationScope {
    ModelCompletion,
    DurableStepBoundary,
}

/// One observed policy outcome. `None` means legacy/non-opted-in wiring;
/// positive NoPending and BlockedGap remain distinct original source results.
#[derive(Debug)]
pub struct BoundaryObservation {
    pub outcome: BoundaryOutcome,
    pub operator_status: Option<awaken_agent_contract::agent::operator_input::OperatorInputStatus>,
}

/// Read and prepare the original prefix once, then use the SAME pure selector
/// at either real boundary. Read/shape errors never become an empty fold.
pub async fn observe_boundary(
    context: &RuntimeRunContext,
    run_id: &RunId,
    thread_id: &ThreadId,
    transcript: &[Message],
    scope: BoundaryObservationScope,
) -> crate::execution::Result<BoundaryObservation> {
    use crate::operator_input::{
        OperatorInputReadError, operator_input_failure, read_operator_prefix,
    };
    if context.operator_input.is_some() && context.commit.is_none() {
        return Err(operator_input_failure(context, OperatorInputReadError::Unsupported).await);
    }
    let prefix = read_operator_prefix(context, run_id, thread_id).await?;
    let status = prefix.as_ref().map(OperatorInputPrefix::status);
    let operator = match &prefix {
        Some(prefix) => match prepare_operator_fold(run_id, thread_id, prefix) {
            Ok(prepared) => Some(prepared),
            Err(error) => {
                return Err(operator_input_failure(
                    context,
                    OperatorInputReadError::InvalidPrefix(error),
                )
                .await);
            }
        },
        None => None,
    };
    Ok(BoundaryObservation {
        outcome: evaluate_boundary(context, run_id, transcript, operator, scope),
        operator_status: status,
    })
}

/// Decide the boundary action. Priority: **pause preempts queued input preempts
/// idle.** The inbox is always drained first; on a pause the complete drained
/// batch rides out with `Await { fold, .. }`, so a successful caller commit
/// includes every steer observed at this boundary. `LiveInbox` is explicitly
/// best-effort: durable delivery across a caller commit failure belongs to the
/// existing Session event ingress, not to a second queue here.
pub fn evaluate_boundary(
    ctx: &RuntimeRunContext,
    run_id: &RunId,
    transcript: &[Message],
    operator: Option<OperatorInputFold>,
    scope: BoundaryObservationScope,
) -> BoundaryOutcome {
    let OperatorInputFold {
        mut fold,
        audit,
        pause_requested,
    } = operator.unwrap_or(OperatorInputFold {
        fold: Vec::new(),
        audit: Vec::new(),
        pause_requested: false,
    });
    let completion = scope == BoundaryObservationScope::ModelCompletion;
    if completion {
        fold.extend(drain_and_reidentify(ctx, run_id, transcript));
    }
    match BoundaryPriority::select(
        (completion && ctx.is_pause_requested()) || pause_requested,
        !fold.is_empty(),
    ) {
        BoundaryPriority::Pause => BoundaryOutcome::Await {
            fold,
            audit,
            reason: PauseReason::Manual,
        },
        BoundaryPriority::Input => BoundaryOutcome::Continue { fold, audit },
        BoundaryPriority::Idle => BoundaryOutcome::Idle,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::live_inbox::{LiveInbox, MessageOrigin};
    use crate::pause::PauseSignal;
    use awaken_agent_contract::agent::message::Role;

    fn msg(text: &str) -> Message {
        Message::text(MessageId("wire-id".into()), Role::User, text)
    }
    fn run() -> RunId {
        RunId("r1".into())
    }

    #[test]
    fn boundary_priority_decision_table_is_total() {
        // Causes: C1 pause requested; C2 drained fold has input. Effects:
        // B1 pause always selects Await; B2 input without pause selects
        // Continue; B3 neither selects Idle. All four Boolean combinations are
        // the complete selector domain used by evaluate_boundary.
        //
        // | Rule | Pause | Input | Selection |
        // |---|---|---|---|
        // | B1 | true | false | Pause/Await |
        // | B2 | true | true | Pause/Await |
        // | B3 | false | true | Input/Continue |
        // | B4 | false | false | Idle |
        for (paused, has_input, expected) in [
            (true, false, BoundaryPriority::Pause),
            (true, true, BoundaryPriority::Pause),
            (false, true, BoundaryPriority::Input),
            (false, false, BoundaryPriority::Idle),
        ] {
            assert_eq!(BoundaryPriority::select(paused, has_input), expected);
        }
    }

    #[test]
    fn no_inbox_no_pause_is_idle() {
        let ctx = RuntimeRunContext::new();
        assert!(matches!(
            evaluate_boundary(
                &ctx,
                &run(),
                &[],
                None,
                BoundaryObservationScope::ModelCompletion
            ),
            BoundaryOutcome::Idle
        ));
    }

    #[test]
    fn queued_input_continues_and_is_reidentified() {
        let inbox = LiveInbox::new();
        let _ = inbox.offer_as(MessageOrigin::External, msg("steer"));
        let ctx = RuntimeRunContext::new().with_live_inbox(inbox);
        match evaluate_boundary(
            &ctx,
            &run(),
            &[],
            None,
            BoundaryObservationScope::ModelCompletion,
        ) {
            BoundaryOutcome::Continue { fold, .. } => {
                assert_eq!(fold.len(), 1);
                // Caller-supplied id replaced by the run-scoped prefix.
                assert_eq!(fold[0].id.0, "r1-inbox-0");
                assert_eq!(fold[0].text_content(), "steer");
            }
            other => panic!("expected Continue, got {other:?}"),
        }
    }

    #[test]
    fn reidentify_counts_existing_inbox_messages_in_the_transcript() {
        let inbox = LiveInbox::new();
        let _ = inbox.offer(msg("next"));
        let ctx = RuntimeRunContext::new().with_live_inbox(inbox);
        // Two prior inbox messages already committed on the thread.
        let transcript = vec![
            Message::text(MessageId("r1-inbox-0".into()), Role::User, "a"),
            Message::text(MessageId("r1-inbox-1".into()), Role::User, "b"),
        ];
        match evaluate_boundary(
            &ctx,
            &run(),
            &transcript,
            None,
            BoundaryObservationScope::ModelCompletion,
        ) {
            BoundaryOutcome::Continue { fold, .. } => assert_eq!(fold[0].id.0, "r1-inbox-2"),
            other => panic!("expected Continue, got {other:?}"),
        }
    }

    #[test]
    fn pause_preempts_and_still_drains_the_inbox() {
        // Cause/effect decision rule B1: pause=true and queued-input=true ->
        // Await wins, the complete queue is returned once in `fold`, and the
        // editable best-effort inbox is empty. The caller's later commit, not
        // this process-local drain, owns durability.
        let inbox = LiveInbox::new();
        let _ = inbox.offer_as(MessageOrigin::External, msg("steer"));
        let pause = PauseSignal::new();
        pause.request();
        let ctx = RuntimeRunContext::new()
            .with_live_inbox(inbox.clone())
            .with_pause(pause);
        match evaluate_boundary(
            &ctx,
            &run(),
            &[],
            None,
            BoundaryObservationScope::ModelCompletion,
        ) {
            BoundaryOutcome::Await { fold, reason, .. } => {
                assert_eq!(reason, PauseReason::Manual);
                // The complete in-flight steer rides out in the returned fold.
                assert_eq!(fold.len(), 1);
                assert_eq!(fold[0].id.0, "r1-inbox-0");
                assert!(inbox.list().is_empty());
            }
            other => panic!("expected Await, got {other:?}"),
        }
    }

    #[test]
    fn pause_with_empty_inbox_awaits_with_no_fold() {
        let pause = PauseSignal::new();
        pause.request();
        let ctx = RuntimeRunContext::new().with_pause(pause);
        match evaluate_boundary(
            &ctx,
            &run(),
            &[],
            None,
            BoundaryObservationScope::ModelCompletion,
        ) {
            BoundaryOutcome::Await { fold, reason, .. } => {
                assert!(fold.is_empty());
                assert_eq!(reason, PauseReason::Manual);
            }
            other => panic!("expected Await, got {other:?}"),
        }
    }
    #[test]
    fn durable_pre_inference_scope_does_not_advance_best_effort_observation() {
        // S1 pending legacy input+PauseSignal at the new durable observation
        // point -> Idle and queue unchanged; S2 original completion -> Manual
        // Await with the exact existing drain. The shared priority kernel is
        // unchanged; selecting a new safe point must not change old timing.
        let inbox = LiveInbox::new();
        let _ = inbox.offer(msg("original live input"));
        let pause = PauseSignal::new();
        pause.request();
        let ctx = RuntimeRunContext::new()
            .with_live_inbox(inbox.clone())
            .with_pause(pause);
        assert!(matches!(
            evaluate_boundary(
                &ctx,
                &run(),
                &[],
                None,
                BoundaryObservationScope::DurableStepBoundary
            ),
            BoundaryOutcome::Idle
        ));
        assert_eq!(inbox.list().len(), 1, "S1 does not drain");
        let BoundaryOutcome::Await { fold, reason, .. } = evaluate_boundary(
            &ctx,
            &run(),
            &[],
            None,
            BoundaryObservationScope::ModelCompletion,
        ) else {
            panic!("S2 original pause");
        };
        assert_eq!(reason, PauseReason::Manual);
        assert_eq!(fold[0].text_content(), "original live input");
        assert!(inbox.list().is_empty());
    }

    #[test]
    fn original_root_prefix_folds_all_guidance_around_pause_in_one_atomic_boundary() {
        // F1 non-dense accepted A/ordinary-gap/Pause/B + exact Inbox all ->
        // original A,B User messages and three audits in ONE ManualAwait commit.
        // F2 already Applied A on a later boundary -> only Pause/B; no duplicate
        // A. Original best-effort input still drains once with replacement ids.
        use awaken_agent_contract::agent::awaiting::{AwaitTarget, ResumeTicket};
        use awaken_agent_contract::agent::operator_input::{
            OperatorInputEnvelope, OperatorInputPosition, operator_input_prefix,
        };
        use awaken_agent_contract::thread::commit::staged::{RunDisposition, ThreadCommit};
        let run = run();
        let thread = ThreadId("session".into());
        let inputs = vec![
            OperatorInputEnvelope {
                operation_id: "a".into(),
                run_id: run.clone(),
                thread_id: thread.clone(),
                position: OperatorInputPosition {
                    admitted_revision: 2,
                    event_ordinal: 0,
                },
                input: OperatorInput::Guidance {
                    text: "first".into(),
                },
            },
            OperatorInputEnvelope {
                operation_id: "pause".into(),
                run_id: run.clone(),
                thread_id: thread.clone(),
                position: OperatorInputPosition {
                    admitted_revision: 2,
                    event_ordinal: 3,
                },
                input: OperatorInput::Pause {},
            },
            OperatorInputEnvelope {
                operation_id: "b".into(),
                run_id: run.clone(),
                thread_id: thread.clone(),
                position: OperatorInputPosition {
                    admitted_revision: 9,
                    event_ordinal: 0,
                },
                input: OperatorInput::Guidance {
                    text: "last".into(),
                },
            },
        ];
        // Applied is produced by the original same-prefix read decoder, not
        // interchangeable with an Inbox envelope or a caller Boolean.
        let applied_a = {
            let input = inputs[0].clone();
            let snapshot = awaken_agent_contract::thread::read::recovery::RunRecoverySnapshot {
                thread_id: thread.clone(),
                claimed_run_id: run.clone(),
                runs: vec![awaken_agent_contract::agent::run::Record {
                    id: run.clone(),
                    thread_id: thread.clone(),
                    state: awaken_agent_contract::agent::run::RunState::Running,
                }],
                latest_run_id: Some(run.clone()),
                messages: vec![input.guidance_message().unwrap()],
                message_commit_cursors: vec![10],
                commit_timestamps: Default::default(),
                state: vec![],
                state_commit_cursors: vec![],
                events: vec![awaken_agent_contract::audit::record::Record {
                    sequence:
                        awaken_agent_contract::thread::read::lifecycle::encode_run_lifecycle_cursor(
                            10, 0,
                        )
                        .unwrap()
                        .0,
                    run_id: run.clone(),
                    kind: awaken_agent_contract::audit::kind::Kind::OperatorInputApplied,
                    payload: serde_json::to_value(input).unwrap(),
                }],
                resume_tickets: vec![],
                thread_version: 20,
                store_cursor: 20,
                next_commit_ordinal: 1,
            };
            snapshot.applied_operator_inputs(&run).unwrap()
        };
        for applied in [vec![], applied_a] {
            let prefix =
                operator_input_prefix(&run, &thread, &inputs, &[], &inputs, &applied).unwrap();
            let prepared = prepare_operator_fold(&run, &thread, &prefix).unwrap();
            let inbox = LiveInbox::new();
            let _ = inbox.offer(msg("best effort"));
            let ctx = RuntimeRunContext::new().with_live_inbox(inbox.clone());
            let BoundaryOutcome::Await {
                fold,
                audit,
                reason,
            } = evaluate_boundary(
                &ctx,
                &run,
                &[],
                Some(prepared),
                BoundaryObservationScope::ModelCompletion,
            )
            else {
                panic!("F1 Pause wins")
            };
            assert_eq!(reason, PauseReason::Manual);
            assert!(inbox.list().is_empty());
            assert_eq!(
                fold.iter().map(|m| m.text_content()).collect::<Vec<_>>(),
                if applied.is_empty() {
                    vec!["first", "last", "best effort"]
                } else {
                    vec!["last", "best effort"]
                }
            );
            assert_eq!(audit.len(), inputs.len() - applied.len());
            let ticket = ResumeTicket::new(
                "manual",
                run.clone(),
                thread.clone(),
                "snapshot",
                "catalog",
                AwaitTarget::Pause(PauseReason::Manual),
            );
            let commit = ThreadCommit::assemble(
                thread.clone(),
                RunDisposition::awaiting(ticket),
                true,
                fold,
                vec![],
                audit,
            );
            commit.validate().unwrap();
        }
        // F3 earlier Outbox-only/missing A + later Inbox Pause/B -> no fold,
        // no audit, no fake pause. Gap is actual Root membership, not +1 math.
        let prefix =
            operator_input_prefix(&run, &thread, &inputs, &inputs[..1], &inputs[1..], &[]).unwrap();
        let prepared = prepare_operator_fold(&run, &thread, &prefix).unwrap();
        assert!(matches!(
            evaluate_boundary(
                &RuntimeRunContext::new(),
                &run,
                &[],
                Some(prepared),
                BoundaryObservationScope::ModelCompletion
            ),
            BoundaryOutcome::Idle
        ));
    }
}

#[cfg(test)]
mod exhaustive {
    use super::BoundaryPriority;

    /// @exhaustive bool(2) x bool(2) = 4
    /// @obligation live_inbox.boundary_priority_is_pause_then_input_then_idle
    #[test]
    fn boundary_priority_is_pause_then_input_then_idle() {
        for paused in [false, true] {
            for has_input in [false, true] {
                let selected = BoundaryPriority::select(paused, has_input);

                assert_eq!(selected == BoundaryPriority::Pause, paused);
                assert_eq!(selected == BoundaryPriority::Input, !paused && has_input);
                assert_eq!(selected == BoundaryPriority::Idle, !paused && !has_input);
            }
        }
    }
}
