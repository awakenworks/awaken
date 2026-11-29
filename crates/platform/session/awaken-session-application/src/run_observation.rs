// @formal surface requirement=protocol.ui_adapters.stream_projection
// @formal reason: A reconnecting observer of an already admitted Run reads the committed Thread prefix
// @formal reason: and the Runtime's existing live hub view; it admits, activates, cancels and commits
// @formal reason: nothing, so it adds no lifecycle authority. This is a product-requirement link,
// @formal reason: not a direct proof claim.
//! Reattach one best-effort observer to a Session Thread's in-flight Run.
//!
//! A protocol client that lost its stream reconnects with the id of the last
//! committed message it holds. The observer replays, in this order, everything
//! the client is missing and then follows the Run until it settles:
//!
//! 1. the committed messages after that id, as synthesized deltas (the gap);
//! 2. the hub's retained preview of the current Step, unless that Step was
//!    committed before the next Step produced any preview: the committed
//!    prefix holds one of its tool calls, or its whole text equals the latest
//!    committed assistant text (a text-only Step the Run continued after);
//! 3. the live tail.
//!
//! When no preview reaches this process (another Coordinator streams the Run
//! and no cross-Coordinator relay is configured), each Step committed while
//! the observer waits is synthesized instead, so progress still arrives per
//! Step. The two sources never mix: the first one used for the Run's new
//! output is kept until it settles.
//!
//! Decision table (causes → effect):
//!
//! | Rule | committed Thread at attach | effect |
//! |---|---|---|
//! | O1 | no Run running and none admitted, or the admitted Run already has committed Thread truth | `None`; nothing sent |
//! | O2 | the `after` cursor is not a committed message once the Run has committed | `bad_request` |
//! | O3 | the latest Run is running | `RunStarted`, gap, preview backlog, live or committed Steps; the settled state with every message after the cursor |
//! | O4 | the observer's channel closes | `unavailable`; the Run is unaffected |
//! | O5 | a Run is admitted but has not committed to the Thread yet | `RunStarted` at once; wait for its first commit, then O2/O3 |
//! | O6 | the admitted Run stops being admitted without ever committing | after `RunStarted`, `unavailable` (`observed_run_not_started`) |
//!
//! Committed Thread truth always wins over the Session root's admission
//! record: between a Run's settling commit and its activity settlement the
//! root may still list it, and that window must not reopen a settled Run.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use awaken_agent_contract::agent::content::ContentBlock;
use awaken_agent_contract::agent::message::{Message, Role};
use awaken_agent_contract::agent::run::{Id as RunId, RunState};
use awaken_agent_contract::event::{AgentEvent, Delta, Fact};
use awaken_agent_contract::thread::read::recovery::RunRecoverySnapshot;
use awaken_runtime_contract::runs::{EventForwardingSink, RunError};
use awaken_session_execution_contract::{SessionThreadLiveSubscription, ThreadLiveObservation};

/// How often the observer rereads committed truth while it follows a Run.
pub(crate) const IN_FLIGHT_RECONCILIATION_INTERVAL: Duration = Duration::from_millis(250);

/// The settled Run an observer followed.
#[derive(Debug)]
pub(crate) struct ObservedRun {
    pub(crate) run_id: RunId,
    pub(crate) state: RunState,
    /// Every committed message after the reconnect cursor.
    pub(crate) new_messages: Vec<Message>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Source {
    Undecided,
    Live,
    Committed,
}

/// Follow the in-flight Run of the Thread `read` addresses (rules O1–O6).
/// `admitted` names the Session's admitted, unsettled Run on that Thread, if
/// any; it is consulted only while no committed Run is running.
pub(crate) async fn observe_in_flight<Read, ReadFuture, Admitted, AdmittedFuture>(
    mut read: Read,
    mut admitted: Admitted,
    mut live: Option<Box<dyn SessionThreadLiveSubscription>>,
    after_message_id: Option<&str>,
    observer: Arc<EventForwardingSink>,
    reconciliation_interval: Duration,
) -> Result<Option<ObservedRun>, RunError>
where
    Read: FnMut() -> ReadFuture,
    ReadFuture: std::future::Future<Output = Result<Option<RunRecoverySnapshot>, RunError>>,
    Admitted: FnMut() -> AdmittedFuture,
    AdmittedFuture: std::future::Future<Output = Result<Option<RunId>, RunError>>,
{
    let observer = Observer(observer);
    let attached = read().await?;
    let (run_id, snapshot, announced) = match running_run(attached.as_ref())? {
        Some(run_id) => (
            run_id,
            attached.expect("a running Run has a committed snapshot"),
            false,
        ),
        None => {
            let Some(run_id) = admitted().await? else {
                return Ok(None);
            };
            if attached
                .as_ref()
                .is_some_and(|snapshot| snapshot.runs.iter().any(|record| record.id == run_id))
            {
                return Ok(None);
            }
            // O5: announce the Run now, then wait for its first commit.
            observer.send(AgentEvent::Fact(Fact::RunStarted))?;
            let snapshot = loop {
                tokio::time::sleep(reconciliation_interval).await;
                if let Some(snapshot) = read().await?
                    && snapshot.runs.iter().any(|record| record.id == run_id)
                {
                    break snapshot;
                }
                if admitted().await?.as_ref() != Some(&run_id) {
                    // Settlement may race its own commit; reread once.
                    if let Some(snapshot) = read().await?
                        && snapshot.runs.iter().any(|record| record.id == run_id)
                    {
                        break snapshot;
                    }
                    return Err(RunError::unavailable_classified(
                        "observed_run_not_started",
                        "the admitted Run settled without committing to the Thread",
                    ));
                }
            };
            (run_id, snapshot, true)
        }
    };
    let boundary = match after_message_id {
        Some(cursor) => {
            snapshot
                .messages
                .iter()
                .position(|message| message.id.0 == cursor)
                .ok_or_else(|| {
                    RunError::bad_request(format!(
                        "message `{cursor}` is not committed on this thread"
                    ))
                })?
                + 1
        }
        None => snapshot.messages.len(),
    };
    if !announced {
        observer.send(AgentEvent::Fact(Fact::RunStarted))?;
    }
    for message in &snapshot.messages[boundary..] {
        observer.synthesize(message)?;
    }
    let mut committed_tools = tool_call_ids(&snapshot.messages);
    let mut sent = snapshot.messages.len();
    let mut source = Source::Undecided;

    if let Some(subscription) = live.as_mut() {
        let backlog = subscription
            .take_preview_backlog()
            .into_iter()
            .filter(|live| live.observation.event.run_id == run_id)
            .collect::<Vec<_>>();
        if !backlog.is_empty()
            && !backlog
                .iter()
                .any(|live| previews_committed_tool(live, &committed_tools))
            && !backlog_repeats_committed_text(&backlog, &snapshot.messages)
        {
            source = Source::Live;
            for preview in backlog {
                observer.forward(preview)?;
            }
        }
    }

    let mut reconcile = tokio::time::interval(reconciliation_interval);
    reconcile.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    reconcile.tick().await;
    loop {
        tokio::select! {
            observed = next_live(&mut live) => match observed {
                Ok(Some(preview)) => {
                    if source != Source::Committed
                        && preview.observation.event.run_id == run_id
                        && !previews_committed_tool(&preview, &committed_tools)
                    {
                        source = Source::Live;
                        observer.forward(preview)?;
                    }
                }
                // Lag or a closed producer: committed truth finishes the Run.
                Ok(None) | Err(_) => live = None,
            },
            _ = reconcile.tick() => {
                let Some(snapshot) = read().await? else {
                    return Err(RunError::internal(
                        "the observed Thread lost its committed Run",
                    ));
                };
                let record = snapshot.runs.iter().find(|record| record.id == run_id).ok_or_else(|| {
                    RunError::internal(format!(
                        "the observed Run `{}` is missing from its committed Thread",
                        run_id.0
                    ))
                })?;
                if snapshot.messages.len() > sent {
                    let committed = &snapshot.messages[sent..];
                    if source != Source::Live {
                        source = Source::Committed;
                        for message in committed {
                            observer.synthesize(message)?;
                        }
                    }
                    committed_tools.extend(tool_call_ids(committed));
                    sent = snapshot.messages.len();
                }
                if record.state != RunState::Running {
                    return Ok(Some(ObservedRun {
                        run_id,
                        state: record.state.clone(),
                        new_messages: snapshot.messages[boundary.min(snapshot.messages.len())..]
                            .to_vec(),
                    }));
                }
            }
        }
    }
}

/// The Session root's admitted, unsettled plain Session Run on its primary
/// Thread (the newest, if several). Coordinated children, tool-reply
/// continuations and anonymous activities are excluded: a continuation keeps
/// its Run's committed `Awaiting` state until the resumed Step commits, which
/// is indistinguishable here from the settlement window of a fresh await.
pub(crate) fn admitted_session_run(
    session: &awaken_session_contract::PersistedSession,
    session_id: &awaken_session_types::SessionId,
) -> Option<RunId> {
    let (records, _unrecorded) = session.run_activities()?;
    records
        .iter()
        .filter(|record| {
            session
                .active_activity_epochs
                .contains(&record.activity_epoch().get())
                && record.thread_id().0 == session_id.as_str()
                && record.operation_id()
                    == awaken_session_execution_contract::session_run_activity_operation_id(
                        session_id,
                        record.run_id(),
                    )
        })
        .max_by_key(|record| record.activity_epoch())
        .map(|record| record.run_id().clone())
}

fn running_run(snapshot: Option<&RunRecoverySnapshot>) -> Result<Option<RunId>, RunError> {
    let Some(snapshot) = snapshot else {
        return Ok(None);
    };
    Ok(snapshot
        .current_run()
        .map_err(|error| RunError::internal(error.to_string()))?
        .filter(|current| current.state == RunState::Running)
        .map(|current| current.id.clone()))
}

async fn next_live(
    live: &mut Option<Box<dyn SessionThreadLiveSubscription>>,
) -> Result<Option<ThreadLiveObservation>, RunError> {
    match live.as_mut() {
        Some(subscription) => subscription.recv().await,
        None => std::future::pending().await,
    }
}

/// The reconnecting client's published-language channel. The Run is fixed by
/// the attach, so only the neutral event crosses it.
struct Observer(Arc<EventForwardingSink>);

impl Observer {
    fn send(&self, kind: AgentEvent) -> Result<(), RunError> {
        if self.0.emit(kind) {
            Ok(())
        } else {
            Err(observer_closed())
        }
    }

    fn forward(&self, preview: ThreadLiveObservation) -> Result<(), RunError> {
        self.send(preview.observation.event.kind)
    }

    /// Project one committed assistant message onto the live vocabulary the
    /// observer would have received had it stayed connected.
    fn synthesize(&self, message: &Message) -> Result<(), RunError> {
        if message.role != Role::Assistant {
            return Ok(());
        }
        for block in &message.content {
            let delta = match block {
                ContentBlock::Text { text } if !text.is_empty() => Delta::TextDelta {
                    delta: text.clone(),
                },
                ContentBlock::Thinking { text, .. } if !text.is_empty() => Delta::ReasoningDelta {
                    delta: text.clone(),
                },
                ContentBlock::ToolUse { id, name, input } => Delta::ToolCallDelta {
                    id: id.clone(),
                    name: name.clone(),
                    args_delta: input.to_string(),
                },
                _ => continue,
            };
            self.send(AgentEvent::Delta(delta))?;
        }
        Ok(())
    }
}

fn observer_closed() -> RunError {
    RunError::unavailable_classified(
        "observer_disconnected",
        "the reconnecting observer closed its stream",
    )
}

fn tool_call_ids(messages: &[Message]) -> HashSet<String> {
    messages
        .iter()
        .flat_map(|message| message.content.iter())
        .filter_map(|block| match block {
            ContentBlock::ToolUse { id, .. } => Some(id.clone()),
            _ => None,
        })
        .collect()
}

/// A preview of a tool call the committed prefix already holds belongs to a
/// Step that was committed before the next Step produced any preview.
/// A text-only Step committed before the next Step streamed leaves its whole
/// answer in the backlog. An uncommitted Step's preview is never equal to the
/// latest committed assistant text unless the model repeats that text exactly,
/// in which case dropping the preview only defers it to the committed tail.
fn backlog_repeats_committed_text(backlog: &[ThreadLiveObservation], messages: &[Message]) -> bool {
    let text = backlog
        .iter()
        .filter_map(|live| match &live.observation.event.kind {
            AgentEvent::Delta(Delta::TextDelta { delta }) => Some(delta.as_str()),
            _ => None,
        })
        .collect::<String>();
    !text.is_empty()
        && messages
            .iter()
            .rev()
            .find(|message| message.role == Role::Assistant)
            .is_some_and(|message| message.text_content() == text)
}

fn previews_committed_tool(preview: &ThreadLiveObservation, committed: &HashSet<String>) -> bool {
    matches!(
        &preview.observation.event.kind,
        AgentEvent::Delta(Delta::ToolCallDelta { id, .. }) if committed.contains(id)
    )
}

#[cfg(test)]
#[path = "run_observation_tests.rs"]
mod tests;
