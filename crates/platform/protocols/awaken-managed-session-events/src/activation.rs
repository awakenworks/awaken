// @formal surface requirement=session.lifecycle.session_state
// @formal reason: The existing timeline projection joins immutable Session failure metadata to
// @formal reason: its exact source Run; it changes no state and opens no material. Prefix readiness,
// @formal reason: event identity/order, source partitions and warm/cold parity are unit-tested,
// @formal reason: not claimed as a solver proof of the transport or physical execution.
//! The terminal fact of a durable Session activation failure.

use awaken_agent_contract::RunLifecycleEvent;
use awaken_agent_contract::agent::run::{EndCause, RunState};
use awaken_session_contract::{PersistedSession, SessionEventCommand, SessionExecutionState};

use crate::{
    DerivedSessionEvent, EventIdentity, FactProvenance, ManagedEventType, ProjectionError,
    SessionEventKind,
};

/// One ownership decision for both the activation error and parent terminal.
/// A sourced failure cannot become a public prefix until that Run has a
/// committed terminal: the Session failure is recorded before the Worker can
/// commit its Run failure, and publishing either parent fact in that gap would
/// require retracting or inserting before an already-issued Event.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ActivationFailureProjection {
    NotFailed,
    /// A sourced Run has not committed terminal truth, or accepted User work
    /// still owns an unresolved batch/activity. Publishing the parent error
    /// now would put a later Run fact before an already-visible frontier.
    AwaitingSourceRun,
    Ready {
        error: Option<DerivedSessionEvent>,
    },
}

/// Derive the terminal projection from one durable Session root and accepted
/// lifecycle prefix. A root source Run's own error replaces the broader
/// Session error; a child or non-error source terminal leaves the Session
/// failure independently visible. An empty required cause fails closed.
///
/// Consumer: the protocol adapter's sole committed-prefix candidate builder.
pub fn activation_failure_projection(
    persisted: &PersistedSession,
    lifecycle: &[RunLifecycleEvent],
) -> Result<ActivationFailureProjection, ProjectionError> {
    if persisted.execution != SessionExecutionState::ActivationFailed {
        return Ok(ActivationFailureProjection::NotFailed);
    }
    let source = persisted.realization_progress().failure_source_run_id();
    // An unsourced preparation failure can race an already accepted User
    // batch. Keep the original parent error private until that exact work is
    // processed and its activity closes; otherwise its later Run lifecycle
    // would be inserted before the previously published parent terminal.
    if source.is_none()
        && (persisted.has_incomplete_event_batches() || persisted.has_active_activities())
    {
        return Ok(ActivationFailureProjection::AwaitingSourceRun);
    }
    let source_terminal = source.and_then(|run_id| {
        lifecycle
            .iter()
            .find(|event| &event.run_id == run_id && matches!(event.state, RunState::Ended(_)))
    });
    if source.is_some() && source_terminal.is_none() {
        return Ok(ActivationFailureProjection::AwaitingSourceRun);
    }
    if source.is_none() && has_unsettled_session_run(persisted, lifecycle) {
        return Ok(ActivationFailureProjection::AwaitingSourceRun);
    }
    if source_terminal.is_some_and(|event| {
        event.thread_id.0 == persisted.session_id
            && matches!(event.state, RunState::Ended(EndCause::Error(_)))
    }) {
        return Ok(ActivationFailureProjection::Ready { error: None });
    }
    let message = persisted
        .realization_progress()
        .last_error()
        .filter(|message| !message.trim().is_empty())
        .ok_or_else(|| {
            ProjectionError::corrupt(
                "activation_failed Session has no durable realization failure cause",
            )
        })?;
    Ok(ActivationFailureProjection::Ready {
        error: Some(DerivedSessionEvent::new(
            EventIdentity::new(
                persisted.session_id.as_str(),
                ManagedEventType::ActivationFailedError,
                FactProvenance::ParentTerminal,
            ),
            SessionEventKind::ActivationFailed {
                code: awaken_session_contract::session_classified_realization_failure(persisted)
                    .map(|(code, _)| code.to_owned()),
                message: message.to_string(),
            },
        )),
    })
}

/// A root Run's realization failure is recorded on its Session before the Run
/// terminal commits. Join only those exact coordinates; an unrelated historical
/// Run, a child, an unknown physical outcome, or an unclassified legacy root
/// retains the Run's own fault. No wire cause or text parsing decides ownership.
pub(crate) fn source_realization_fault(
    persisted: &PersistedSession,
    terminal: &RunLifecycleEvent,
) -> Option<crate::RunFault> {
    if persisted.execution != SessionExecutionState::ActivationFailed
        || terminal.thread_id.0 != persisted.session_id
        || persisted.realization_progress().failure_source_run_id() != Some(&terminal.run_id)
        || !matches!(terminal.state, RunState::Ended(EndCause::Error(_)))
    {
        return None;
    }
    let (code, message) =
        awaken_session_contract::session_classified_realization_failure(persisted)?;
    Some(crate::RunFault::Failed {
        code: code.to_owned(),
        message: message.to_owned(),
    })
}

/// Background Session preparation fails without a `failure_source_run_id`, yet
/// an ordinary User Message batch may already have been admitted before the
/// root transitioned to `ActivationFailed`. Publishing `ParentTerminal`
/// `ActivationFailedError` before that Run settles (or before terminal cleanup
/// fences Runtime writers) would place the terminal error ahead of the racing
/// Run's `session.status_running`, violating monotonic delivery
/// (`InsertedBeforeFrontier`).
fn has_unsettled_session_run(
    persisted: &PersistedSession,
    lifecycle: &[RunLifecycleEvent],
) -> bool {
    let run_ended = |run_id: &awaken_agent_contract::agent::run::Id| {
        lifecycle
            .iter()
            .any(|event| &event.run_id == run_id && matches!(event.state, RunState::Ended(_)))
    };
    if lifecycle.iter().any(|event| !run_ended(&event.run_id)) {
        return true;
    }
    if persisted.terminal_cleanup.runtime_commit_cursor().is_some() {
        return false;
    }
    persisted
        .event_batches
        .iter()
        .filter(|batch| !batch.admission_closed)
        .flat_map(|batch| batch.events.iter())
        .any(|entry| {
            entry.dispatch_settlement.is_none()
                && matches!(
                    &entry.event,
                    SessionEventCommand::UserMessage { run_id, .. } if !run_ended(run_id)
                )
        })
}
