// @formal surface obligation=run.lifecycle_absorption
// @formal surface obligation=checkpoint.crash_preserves_durable_truth
// @formal reason: Read projection over committed lifecycle truth.
//! Durable, backend-neutral Run lifecycle feed projected from committed facts.
//!
//! The feed is deliberately separate from dispatch delivery operations. It
//! classifies only committed `RunStateChanged` records and therefore cannot
//! mistake a claim, lease expiry, or settle operation for agent truth.

use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::agent::run::{EndCause, Id as RunId, RunState};
use crate::agent::thread::Id as ThreadId;
use crate::audit::kind::Kind as AuditKind;
use crate::thread::read::checkpoint::{CheckpointReader, EventScope};
use crate::thread::read::committed_thread_view::CommittedThreadView;

/// Exclusive cursor in one committed-truth feed partition.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(transparent)]
pub struct RunLifecycleCursor(pub u64);

/// Number of durable event slots reserved for one source commit.
///
/// This is the persisted cursor codec used by every commit-store backend. Keep
/// the value stable: changing it would reinterpret existing event sequences.
const RUN_LIFECYCLE_CURSOR_STRIDE: u64 = 1_000;

/// A source commit and event offset could not be represented by the persisted
/// lifecycle cursor domain.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum RunLifecycleCursorCodecError {
    #[error("lifecycle event offset {offset} exceeds the per-commit limit of {max_exclusive}")]
    OffsetOutOfRange { offset: usize, max_exclusive: u64 },
    #[error(
        "lifecycle cursor overflow for source commit {source_commit_cursor} at event offset {offset}"
    )]
    Overflow {
        source_commit_cursor: u64,
        offset: usize,
    },
}

/// Encode one source commit and its zero-based event offset without changing
/// the durable `commit * 1000 + offset` representation.
pub fn encode_run_lifecycle_cursor(
    source_commit_cursor: u64,
    offset: usize,
) -> Result<RunLifecycleCursor, RunLifecycleCursorCodecError> {
    if offset >= RUN_LIFECYCLE_CURSOR_STRIDE as usize {
        return Err(RunLifecycleCursorCodecError::OffsetOutOfRange {
            offset,
            max_exclusive: RUN_LIFECYCLE_CURSOR_STRIDE,
        });
    }
    let cursor = source_commit_cursor
        .checked_mul(RUN_LIFECYCLE_CURSOR_STRIDE)
        .and_then(|cursor| cursor.checked_add(offset as u64))
        .ok_or(RunLifecycleCursorCodecError::Overflow {
            source_commit_cursor,
            offset,
        })?;
    Ok(RunLifecycleCursor(cursor))
}

/// Decode a persisted lifecycle cursor into its source commit and zero-based
/// event offset. Every `u64` has one canonical quotient/remainder pair.
#[must_use]
pub fn decode_run_lifecycle_cursor(cursor: RunLifecycleCursor) -> (u64, usize) {
    (
        cursor.0 / RUN_LIFECYCLE_CURSOR_STRIDE,
        (cursor.0 % RUN_LIFECYCLE_CURSOR_STRIDE) as usize,
    )
}

/// Stable consumer-facing classification of a committed Run transition.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunLifecycleEventKind {
    Running,
    Awaiting,
    Resumed,
    /// An expired dispatch lease was durably reclaimed and the replacement
    /// claim crossed the Thread commit fence before retrying execution.
    Rescheduled,
    Completed,
    Failed,
    Cancelled,
}

/// One committed lifecycle transition. `state` preserves the complete neutral
/// authority while `kind` provides the common integration classification.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunLifecycleEvent {
    pub cursor: RunLifecycleCursor,
    /// Backend-wide commit sequence whose atomic write produced this event.
    /// Defaults to zero when decoding events serialized before this field was
    /// added; authoritative feeds always populate it.
    #[serde(default)]
    pub source_commit_cursor: u64,
    pub thread_id: ThreadId,
    pub run_id: RunId,
    pub kind: RunLifecycleEventKind,
    pub state: RunState,
    /// Awaiting cause captured on the same committed state-transition fact.
    /// Historical consumers can therefore classify a consumed no-input ticket
    /// without consulting a second ledger.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub await_reason: Option<crate::agent::awaiting::AwaitReason>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunLifecyclePage {
    pub events: Vec<RunLifecycleEvent>,
    /// The last returned event cursor, or the requested cursor for an empty page.
    pub next_cursor: RunLifecycleCursor,
}

#[derive(Debug, Clone, thiserror::Error, PartialEq, Eq)]
pub enum RunLifecycleFeedError {
    #[error("run lifecycle source rejected: {0}")]
    Rejected(String),
    #[error("committed lifecycle event {sequence} has an invalid RunState payload")]
    InvalidState { sequence: u64 },
    #[error("committed lifecycle event {sequence} references an unknown run")]
    UnknownRun { sequence: u64 },
}

#[async_trait]
pub trait RunLifecycleFeed: Send + Sync {
    async fn events_after(
        &self,
        cursor: RunLifecycleCursor,
        limit: usize,
    ) -> Result<RunLifecyclePage, RunLifecycleFeedError>;
}

/// Portable feed over the existing committed-event read model.
///
/// P1 favors correctness and backend parity: the adapter folds the partition's
/// lifecycle prefix to distinguish an initial `Running` transition from a
/// post-`Awaiting` resume. P2 may replace that fold with a durable lifecycle
/// index/changefeed without changing this port.
pub struct CheckpointRunLifecycleFeed<R: CheckpointReader + CommittedThreadView + ?Sized> {
    reader: Arc<R>,
}

impl<R: CheckpointReader + CommittedThreadView + ?Sized> CheckpointRunLifecycleFeed<R> {
    #[must_use]
    pub fn new(reader: Arc<R>) -> Self {
        Self { reader }
    }
}

/// Classify one committed Run transition using the preceding state for that Run.
///
/// Store-native lifecycle feeds use the same classifier as the portable
/// [`CheckpointRunLifecycleFeed`], so an authoritative database reader cannot
/// drift from the backend-neutral projection vocabulary.
#[must_use]
pub fn classify_run_lifecycle_event(
    state: &RunState,
    previous: Option<&RunState>,
) -> RunLifecycleEventKind {
    match state {
        RunState::Running if matches!(previous, Some(RunState::Awaiting)) => {
            RunLifecycleEventKind::Resumed
        }
        RunState::Running => RunLifecycleEventKind::Running,
        RunState::Awaiting => RunLifecycleEventKind::Awaiting,
        RunState::Ended(EndCause::NaturalEnd) => RunLifecycleEventKind::Completed,
        RunState::Ended(EndCause::Cancelled) => RunLifecycleEventKind::Cancelled,
        RunState::Ended(
            EndCause::MaxSteps
            | EndCause::Stopped(_)
            | EndCause::Error(_)
            | EndCause::Indeterminate,
        ) => RunLifecycleEventKind::Failed,
    }
}

/// Classify one audit record which belongs to the neutral Run lifecycle feed.
///
/// `RunStateChanged` retains the existing state-machine classifier;
/// `RunRescheduled` is an observation derived from the dispatch retry authority
/// and cannot alter the preceding Run state. Every feed backend calls this
/// helper so adding the new fact does not create backend-specific vocabulary.
#[must_use]
pub fn classify_run_lifecycle_record(
    kind: &AuditKind,
    state: &RunState,
    previous: Option<&RunState>,
) -> Option<RunLifecycleEventKind> {
    match kind {
        AuditKind::RunStateChanged => Some(classify_run_lifecycle_event(state, previous)),
        AuditKind::RunRescheduled => Some(RunLifecycleEventKind::Rescheduled),
        AuditKind::ModelRequestCompleted
        | AuditKind::StateChanged
        | AuditKind::RunAwaiting
        | AuditKind::RunResumed
        | AuditKind::PermissionDecided
        | AuditKind::PermissionConfirmed
        | AuditKind::ResumeApplied
        | AuditKind::OperatorInputApplied
        | AuditKind::Continuation => None,
    }
}

#[async_trait]
impl<R: CheckpointReader + CommittedThreadView + ?Sized> RunLifecycleFeed
    for CheckpointRunLifecycleFeed<R>
{
    async fn events_after(
        &self,
        cursor: RunLifecycleCursor,
        limit: usize,
    ) -> Result<RunLifecyclePage, RunLifecycleFeedError> {
        checkpoint_lifecycle_events_after(self.reader.as_ref(), cursor, limit).await
    }
}

/// Canonical lifecycle projection for a single-process checkpoint reader.
/// Store adapters with a native cross-process feed override this at their
/// application boundary; all other backends reuse this exact classifier and
/// cursor algorithm without growing another projection path.
pub async fn checkpoint_lifecycle_events_after<R>(
    reader: &R,
    cursor: RunLifecycleCursor,
    limit: usize,
) -> Result<RunLifecyclePage, RunLifecycleFeedError>
where
    R: CheckpointReader + CommittedThreadView + ?Sized,
{
    if limit == 0 {
        return Ok(RunLifecyclePage {
            events: Vec::new(),
            next_cursor: cursor,
        });
    }
    let records = reader
        .list_events(&EventScope::All, None, usize::MAX)
        .await
        .map_err(RunLifecycleFeedError::Rejected)?;
    project_lifecycle_records(records.iter(), cursor, limit, |run_id| {
        reader.run(run_id).map(|run| run.thread_id)
    })
}

use crate::agent::operator_input::AppliedOperatorInput;

impl crate::thread::read::recovery::RunRecoverySnapshot {
    /// Decode actual applications with their original message/manual-Await
    /// source commit. An absent audit remains absent, never inferred from a
    /// queue completion, transcript text or a later current Run state.
    pub fn applied_operator_inputs(
        &self,
        run_id: &RunId,
    ) -> Result<Vec<AppliedOperatorInput>, RunLifecycleFeedError> {
        Ok(self
            .operator_applications()?
            .into_iter()
            .filter(|row| &row.input().run_id == run_id)
            .collect())
    }

    // One application decoder for the complete Thread source. Resolution also
    // sees a conflicting same operation attached to another Run, rather than
    // silently treating the target's filtered absence as NotApplied.
    fn operator_applications(&self) -> Result<Vec<AppliedOperatorInput>, RunLifecycleFeedError> {
        use crate::agent::operator_input::{OperatorInput, OperatorInputEnvelope};
        let mut operations = std::collections::BTreeSet::new();
        let mut positions = std::collections::BTreeSet::new();
        let mut applied = Vec::new();
        for record in self
            .events
            .iter()
            .filter(|record| record.kind == AuditKind::OperatorInputApplied)
        {
            let input: OperatorInputEnvelope = serde_json::from_value(record.payload.clone())
                .map_err(|error| {
                    RunLifecycleFeedError::Rejected(format!(
                        "invalid committed operator input: {error}"
                    ))
                })?;
            input
                .validate()
                .map_err(|error| RunLifecycleFeedError::Rejected(error.to_string()))?;
            let (source_commit_cursor, _) =
                decode_run_lifecycle_cursor(RunLifecycleCursor(record.sequence));
            if input.run_id != record.run_id
                || input.thread_id != self.thread_id
                || source_commit_cursor == 0
                || source_commit_cursor > self.store_cursor
                || !operations.insert(input.operation_id.clone())
                || !positions.insert(input.position)
            {
                return Err(RunLifecycleFeedError::Rejected(
                    "operator application has foreign, repeated or future coordinates".into(),
                ));
            }
            self.run_record(&record.run_id)
                .map_err(|error| RunLifecycleFeedError::Rejected(error.to_string()))?
                .ok_or_else(|| {
                    RunLifecycleFeedError::Rejected(
                        "operator application has no exact Run record".into(),
                    )
                })?;
            if let Some(index) = input.guidance_message_index(&self.messages).map_err(|_| {
                RunLifecycleFeedError::Rejected(
                    "operator application lacks its exact committed Message".into(),
                )
            })? && (self.message_commit_cursors.len() != self.messages.len()
                || self.message_commit_cursors[index] != source_commit_cursor)
            {
                return Err(RunLifecycleFeedError::Rejected(
                    "operator application and Message are not one source commit".into(),
                ));
            }
            if matches!(input.input, OperatorInput::Pause {}) {
                let expected: crate::audit::draft::Draft =
                    crate::audit::run_event::RunEvent::RunStateChanged {
                        state: crate::agent::run::RunState::Awaiting,
                        await_reason: Some(crate::agent::awaiting::AwaitReason::ManualPause),
                        await_target: Some(crate::agent::awaiting::AwaitTarget::Pause(
                            crate::agent::awaiting::PauseReason::Manual,
                        )),
                    }
                    .into();
                let count = self
                    .events
                    .iter()
                    .filter(|event| {
                        event.run_id == input.run_id
                            && event.kind == expected.kind
                            && event.payload == expected.payload
                            && decode_run_lifecycle_cursor(RunLifecycleCursor(event.sequence)).0
                                == source_commit_cursor
                    })
                    .count();
                if count != 1 {
                    return Err(RunLifecycleFeedError::Rejected(
                        "operator pause has no unique same-commit manual Await".into(),
                    ));
                }
            }
            applied.push(AppliedOperatorInput::from_committed(
                input,
                record.sequence,
                source_commit_cursor,
            ));
        }
        Ok(applied)
    }

    /// Resolve against the ORIGINAL full recovery snapshot, never a paginated
    /// lifecycle feed or queue tombstone. Source completeness belongs to
    /// RunRecoverySource; a failed/truncated read must not be labeled a snapshot
    /// by its adapter. The exact terminal is absorbing, so a later Root admission
    /// can still be resolved without another watermark or speculative effect.
    pub fn operator_input_resolution(
        &self,
        input: &crate::agent::operator_input::OperatorInputEnvelope,
    ) -> Result<crate::agent::operator_input::OperatorInputResolution, RunLifecycleFeedError> {
        use crate::agent::operator_input::{OperatorInputOutcome, OperatorInputResolution};
        let rejected = |message: &str| RunLifecycleFeedError::Rejected(message.into());
        input
            .validate()
            .map_err(|error| rejected(&error.to_string()))?;
        if input.thread_id != self.thread_id || input.run_id != self.claimed_run_id {
            return Err(rejected(
                "operator resolution belongs to another exact Thread or Run",
            ));
        }
        let run = self
            .run_record(&input.run_id)
            .map_err(|error| rejected(&error.to_string()))?
            .ok_or_else(|| rejected("operator resolution has no exact committed Run"))?;
        let page = self.lifecycle_events_after(RunLifecycleCursor::default(), usize::MAX)?;
        if page
            .events
            .windows(2)
            .any(|pair| pair[0].cursor >= pair[1].cursor)
        {
            return Err(rejected(
                "operator resolution requires the original ordered complete prefix",
            ));
        }
        let transitions = page
            .events
            .iter()
            .filter(|event| {
                event.run_id == input.run_id && event.kind != RunLifecycleEventKind::Rescheduled
            })
            .collect::<Vec<_>>();
        if transitions
            .last()
            .is_some_and(|event| event.state != run.state)
        {
            return Err(rejected(
                "operator resolution Run record and lifecycle prefix disagree",
            ));
        }
        let terminal = if matches!(run.state, RunState::Ended(_)) {
            let mut terminal = transitions
                .iter()
                .filter(|event| matches!(event.state, RunState::Ended(_)));
            let selected = terminal
                .next()
                .ok_or_else(|| rejected("operator resolution has no committed terminal audit"))?;
            if terminal.next().is_some()
                || selected.state != run.state
                || selected.source_commit_cursor == 0
            {
                return Err(rejected(
                    "operator resolution has ambiguous or legacy terminal coordinates",
                ));
            }
            Some(*selected)
        } else {
            None
        };
        let applications = self.operator_applications()?;
        let application = applications
            .iter()
            .find(|row| row.input().operation_id == input.operation_id);
        let outcome = if let Some(application) = application {
            if application.input() != input
                || terminal.is_some_and(|end| {
                    application.source_commit_cursor() > end.source_commit_cursor
                })
            {
                return Err(rejected(
                    "operator application differs from the accepted input or follows terminal truth",
                ));
            }
            OperatorInputOutcome::Applied {
                event_cursor: application.event_cursor(),
                source_commit_cursor: application.source_commit_cursor(),
            }
        } else if self.messages.iter().any(|message| {
            message.id
                == crate::agent::message::Id::session_event_input(
                    &input.thread_id.0,
                    &input.operation_id,
                )
        }) {
            // A matching Thread Message without its atomic application fact is
            // inconsistent source, not permission to fold it again or to claim
            // the operator was definitely never applied at terminal.
            return Err(rejected(
                "operator Message exists without its atomic application audit",
            ));
        } else if let Some(end) = terminal {
            OperatorInputOutcome::NotApplied {
                terminal_cursor: end.cursor.0,
                source_commit_cursor: end.source_commit_cursor,
            }
        } else {
            OperatorInputOutcome::Pending
        };
        Ok(OperatorInputResolution::from_snapshot(
            input.clone(),
            outcome,
        ))
    }

    /// Select one exact applied resume operation from this same committed
    /// prefix. This is read evidence, not execution or settlement authority.
    /// Correlation reuse by a later Await does not make the old input fresh.
    pub fn applied_resume_operation(
        &self,
        run_id: &RunId,
        correlation_id: &str,
        operation_id: &str,
    ) -> Result<Option<&crate::audit::record::Record>, RunLifecycleFeedError> {
        if correlation_id.trim().is_empty() || operation_id.trim().is_empty() {
            return Err(RunLifecycleFeedError::Rejected(
                "applied resume selection requires nonblank correlation and operation".into(),
            ));
        }
        let mut selected = None;
        for record in self
            .events
            .iter()
            .filter(|record| &record.run_id == run_id && record.kind == AuditKind::ResumeApplied)
        {
            let text = |key| {
                record
                    .payload
                    .get(key)
                    .and_then(serde_json::Value::as_str)
                    .filter(|value| !value.trim().is_empty())
            };
            let (Some(correlation), Some(operation)) =
                (text("correlation_id"), text("operation_id"))
            else {
                return Err(RunLifecycleFeedError::Rejected(
                    "committed ResumeApplied has invalid operation coordinates".into(),
                ));
            };
            if correlation == correlation_id
                && operation == operation_id
                && selected.replace(record).is_some()
            {
                return Err(RunLifecycleFeedError::Rejected(
                    "committed prefix has multiple exact ResumeApplied facts".into(),
                ));
            }
        }
        // A genuinely fresh Run may have neither an audit nor a Run record.
        let Some(applied) = selected else {
            return Ok(None);
        };
        self.run_record(run_id)
            .map_err(|error| RunLifecycleFeedError::Rejected(error.to_string()))?
            .ok_or_else(|| {
                RunLifecycleFeedError::Rejected(
                    "committed ResumeApplied has no exact Run record".into(),
                )
            })?;
        if self
            .answerable_ticket(run_id)
            .map_err(|error| RunLifecycleFeedError::Rejected(error.to_string()))?
            .is_some_and(|ticket| ticket.correlation_id == correlation_id)
        {
            let current = self.current_awaiting_occurrence(run_id)?.ok_or_else(|| {
                RunLifecycleFeedError::Rejected(
                    "current Await occurrence is unknown during resume recovery".into(),
                )
            })?;
            if current.cursor.0 <= applied.sequence {
                return Err(RunLifecycleFeedError::Rejected(
                    "applied resume still exposes its original Await occurrence".into(),
                ));
            }
        }
        Ok(Some(applied))
    }

    /// The current exact Run's Awaiting occurrence from this same prefix.
    /// Rescheduling or a later prefix version does not create another await.
    /// The full original event cursor retains its intra-commit offset; missing
    /// historical facts remain unknown rather than a generated occurrence id.
    pub fn current_awaiting_occurrence(
        &self,
        run_id: &RunId,
    ) -> Result<Option<RunLifecycleEvent>, RunLifecycleFeedError> {
        let current = self
            .current_run()
            .map_err(|error| RunLifecycleFeedError::Rejected(error.to_string()))?;
        if !current.is_some_and(|run| &run.id == run_id && run.state == RunState::Awaiting) {
            return Ok(None);
        }
        let ticket = self
            .answerable_ticket(run_id)
            .map_err(|error| RunLifecycleFeedError::Rejected(error.to_string()))?
            .ok_or_else(|| {
                RunLifecycleFeedError::Rejected("Awaiting Run has no answerable ticket".into())
            })?;
        let page = self.lifecycle_events_after(RunLifecycleCursor::default(), usize::MAX)?;
        let Some(event) = page.events.into_iter().rev().find(|event| {
            &event.run_id == run_id && event.kind != RunLifecycleEventKind::Rescheduled
        }) else {
            return Ok(None);
        };
        if event.kind != RunLifecycleEventKind::Awaiting
            || event
                .await_reason
                .is_some_and(|reason| reason != ticket.reason())
        {
            return Err(RunLifecycleFeedError::Rejected(
                "current Awaiting ticket differs from its committed lifecycle occurrence".into(),
            ));
        }
        Ok((event.source_commit_cursor != 0).then_some(event))
    }

    /// Derive lifecycle from this same atomic Thread prefix. Consumers already
    /// holding recovery evidence must not reopen the global lifecycle feed and
    /// combine another observation with its messages, state, and tickets.
    pub fn lifecycle_events_after(
        &self,
        cursor: RunLifecycleCursor,
        limit: usize,
    ) -> Result<RunLifecyclePage, RunLifecycleFeedError> {
        if limit == 0 {
            return Ok(RunLifecyclePage {
                events: Vec::new(),
                next_cursor: cursor,
            });
        }
        let mut runs = HashMap::new();
        for run in &self.runs {
            runs.entry(&run.id)
                .and_modify(|(_, repeated)| *repeated = true)
                .or_insert((run, false));
        }
        let page = project_lifecycle_records(self.events.iter(), cursor, limit, |run_id| {
            let indexed = runs.get(run_id);
            self.select_run_record(
                run_id,
                indexed.map(|(run, _)| *run),
                indexed.is_some_and(|(_, repeated)| *repeated),
            )
            .ok()
            .flatten()
            .map(|run| run.thread_id.clone())
        })?;
        if page
            .events
            .iter()
            .any(|event| event.source_commit_cursor > self.store_cursor)
        {
            return Err(RunLifecycleFeedError::Rejected(
                "lifecycle event exceeds its atomic recovery prefix".into(),
            ));
        }
        Ok(page)
    }
}

fn project_lifecycle_records<'a>(
    records: impl Iterator<Item = &'a crate::audit::record::Record>,
    cursor: RunLifecycleCursor,
    limit: usize,
    mut thread_for_run: impl FnMut(&RunId) -> Option<ThreadId>,
) -> Result<RunLifecyclePage, RunLifecycleFeedError> {
    let mut previous = HashMap::<RunId, RunState>::new();
    let mut events = Vec::with_capacity(limit.min(records.size_hint().0));
    for record in records {
        if !matches!(
            record.kind,
            AuditKind::RunStateChanged | AuditKind::RunRescheduled
        ) {
            continue;
        }
        let state = serde_json::from_value::<RunState>(
            record.payload.get("state").cloned().unwrap_or_default(),
        )
        .map_err(|_| RunLifecycleFeedError::InvalidState {
            sequence: record.sequence,
        })?;
        let await_reason = record
            .payload
            .get("await_reason")
            .cloned()
            .map(serde_json::from_value)
            .transpose()
            .map_err(|_| RunLifecycleFeedError::InvalidState {
                sequence: record.sequence,
            })?;
        let Some(kind) =
            classify_run_lifecycle_record(&record.kind, &state, previous.get(&record.run_id))
        else {
            continue;
        };
        if record.kind == AuditKind::RunStateChanged {
            previous.insert(record.run_id.clone(), state.clone());
        }
        if record.sequence <= cursor.0 {
            continue;
        }
        let thread_id =
            thread_for_run(&record.run_id).ok_or(RunLifecycleFeedError::UnknownRun {
                sequence: record.sequence,
            })?;
        events.push(RunLifecycleEvent {
            cursor: RunLifecycleCursor(record.sequence),
            source_commit_cursor: decode_run_lifecycle_cursor(RunLifecycleCursor(record.sequence))
                .0,
            thread_id,
            run_id: record.run_id.clone(),
            kind,
            state,
            await_reason,
        });
        if events.len() == limit {
            break;
        }
    }
    let next_cursor = events.last().map_or(cursor, |event| event.cursor);
    Ok(RunLifecyclePage {
        events,
        next_cursor,
    })
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;
    use crate::agent::awaiting::ResumeTicket;
    use crate::agent::message::Message;
    use crate::agent::run::{Failure, Record as RunRecord};
    use crate::agent::state::Command as StateCommand;
    use crate::audit::record::Record as EventRecord;
    use crate::thread::read::committed_thread_view::CommittedThreadView;

    struct Reader {
        events: Vec<EventRecord>,
        runs: HashMap<RunId, RunRecord>,
        _sync: Mutex<()>,
    }

    impl CommittedThreadView for Reader {
        fn committed_messages(&self, _thread_id: &ThreadId) -> Vec<Message> {
            Vec::new()
        }

        fn resume_ticket(&self, _run_id: &RunId) -> Option<ResumeTicket> {
            None
        }

        fn open_wait_for_thread(&self, _thread_id: &ThreadId) -> Option<(RunId, ResumeTicket)> {
            None
        }

        fn run(&self, run_id: &RunId) -> Option<RunRecord> {
            self.runs.get(run_id).cloned()
        }

        fn latest_run(&self, _thread_id: &ThreadId) -> Option<RunRecord> {
            None
        }

        fn run_state(&self, run_id: &RunId) -> Option<RunState> {
            self.runs.get(run_id).map(|run| run.state.clone())
        }

        fn committed_state(&self, _thread_id: &ThreadId) -> Vec<StateCommand> {
            Vec::new()
        }
    }

    #[async_trait]
    impl CheckpointReader for Reader {
        async fn list_events(
            &self,
            scope: &EventScope,
            from: Option<u64>,
            limit: usize,
        ) -> Result<Vec<EventRecord>, String> {
            assert_eq!(scope, &EventScope::All);
            let after = from.unwrap_or_default();
            Ok(self
                .events
                .iter()
                .filter(|event| event.sequence > after)
                .take(limit)
                .cloned()
                .collect())
        }
    }

    fn state_event(sequence: u64, run_id: &RunId, state: RunState) -> EventRecord {
        EventRecord {
            sequence,
            run_id: run_id.clone(),
            kind: AuditKind::RunStateChanged,
            payload: serde_json::json!({ "state": state }),
        }
    }

    fn rescheduled_event(
        sequence: u64,
        run_id: &RunId,
        state: RunState,
        claim_epoch: u64,
    ) -> EventRecord {
        EventRecord {
            sequence,
            run_id: run_id.clone(),
            kind: AuditKind::RunRescheduled,
            payload: serde_json::json!({
                "state": state,
                "claim_epoch": claim_epoch,
            }),
        }
    }

    fn recovery_fixture(
        events: Vec<EventRecord>,
        runs: Vec<RunRecord>,
        fence: u64,
    ) -> crate::thread::read::recovery::RunRecoverySnapshot {
        crate::thread::read::recovery::RunRecoverySnapshot {
            thread_id: ThreadId("lifecycle-thread".into()),
            claimed_run_id: RunId("r0".into()),
            latest_run_id: events.last().map(|event| event.run_id.clone()),
            runs,
            messages: Vec::new(),
            message_commit_cursors: Vec::new(),
            commit_timestamps: Default::default(),
            state: Vec::new(),
            state_commit_cursors: Vec::new(),
            events,
            resume_tickets: Vec::new(),
            thread_version: fence,
            store_cursor: fence,
            next_commit_ordinal: 0,
        }
    }

    #[test]
    fn applied_resume_operation_requires_unique_exact_same_prefix_evidence() {
        // AR1 fresh prefix/no audit -> None even without a historical Run row.
        // AR2 exact run+corr+operation -> original full event coordinate; wrong
        // coordinates -> None. AR3 same Await still active -> error; AR4 later
        // Await at another offset in the SAME commit -> exact old applied fact.
        // AR5 duplicates, malformed/blank audit, missing/foreign Run record or
        // unknown legacy Await order -> error, never consumption proof. A later
        // Thread version and Rescheduled event do not create a new occurrence.
        use crate::agent::awaiting::{AwaitTarget, PauseReason};
        use crate::thread::read::recovery::RunResumeTicket;
        let run = RunId("r0".into());
        let thread = ThreadId("lifecycle-thread".into());
        let mut snapshot = recovery_fixture(Vec::new(), Vec::new(), 20);
        assert!(
            snapshot
                .applied_resume_operation(&run, "corr", "operation")
                .unwrap()
                .is_none(),
            "AR1"
        );
        let applied = EventRecord {
            sequence: encode_run_lifecycle_cursor(10, 3).unwrap().0,
            run_id: run.clone(),
            kind: AuditKind::ResumeApplied,
            payload: serde_json::json!({"correlation_id":"corr","operation_id":"operation"}),
        };
        snapshot.events.push(applied.clone());
        snapshot.runs.push(RunRecord {
            id: run.clone(),
            thread_id: thread.clone(),
            state: RunState::Running,
        });
        snapshot.latest_run_id = Some(run.clone());
        assert_eq!(
            snapshot
                .applied_resume_operation(&run, "corr", "operation")
                .unwrap(),
            Some(&applied),
            "AR2"
        );
        for (other_run, corr, operation) in [
            (run.clone(), "other", "operation"),
            (run.clone(), "corr", "other"),
            (RunId("other".into()), "corr", "operation"),
        ] {
            assert!(
                snapshot
                    .applied_resume_operation(&other_run, corr, operation)
                    .unwrap()
                    .is_none(),
                "AR2 foreign tuple"
            );
        }
        snapshot.runs[0].state = RunState::Awaiting;
        snapshot.resume_tickets.push(RunResumeTicket {
            run_id: run.clone(),
            ticket: crate::agent::awaiting::ResumeTicket::new(
                "corr",
                run.clone(),
                thread,
                "snapshot",
                "catalog",
                AwaitTarget::Pause(PauseReason::Manual),
            ),
        });
        snapshot.events.insert(
            0,
            state_event(
                encode_run_lifecycle_cursor(10, 2).unwrap().0,
                &run,
                RunState::Awaiting,
            ),
        );
        assert!(
            snapshot
                .applied_resume_operation(&run, "corr", "operation")
                .is_err(),
            "AR3"
        );
        snapshot.events.push(state_event(
            encode_run_lifecycle_cursor(10, 9).unwrap().0,
            &run,
            RunState::Awaiting,
        ));
        snapshot.events.push(rescheduled_event(
            encode_run_lifecycle_cursor(12, 1).unwrap().0,
            &run,
            RunState::Awaiting,
            2,
        ));
        snapshot.thread_version = 27;
        assert_eq!(
            snapshot
                .applied_resume_operation(&run, "corr", "operation")
                .unwrap(),
            Some(&applied),
            "AR4 full offset, not version/global cursor comparison"
        );
        let valid = snapshot.clone();
        snapshot.events.push(applied.clone());
        assert!(
            snapshot
                .applied_resume_operation(&run, "corr", "operation")
                .is_err(),
            "AR5 duplicate exact"
        );
        for payload in [
            serde_json::json!({"correlation_id":"corr"}),
            serde_json::json!({"correlation_id":"corr","operation_id":" "}),
        ] {
            snapshot = valid.clone();
            snapshot.events[1].payload = payload;
            assert!(
                snapshot
                    .applied_resume_operation(&run, "corr", "operation")
                    .is_err(),
                "AR5 malformed/blank"
            );
        }
        snapshot = valid.clone();
        snapshot.runs.clear();
        assert!(
            snapshot
                .applied_resume_operation(&run, "corr", "operation")
                .is_err(),
            "AR5 missing Run"
        );
        snapshot = valid.clone();
        snapshot.runs[0].thread_id = ThreadId("foreign".into());
        assert!(
            snapshot
                .applied_resume_operation(&run, "corr", "operation")
                .is_err(),
            "AR5 foreign Run"
        );
        snapshot = valid;
        snapshot.events = vec![applied];
        assert!(
            snapshot
                .applied_resume_operation(&run, "corr", "operation")
                .is_err(),
            "AR5 unknown Await order"
        );
    }

    #[test]
    fn current_await_occurrence_is_exact_stable_and_preserves_event_offsets() {
        // O1 exact current Awaiting+one owned ticket+original event -> its full
        // cursor. O2 prefix/reschedule changes -> same cursor. O3 a later await
        // with the same correlation/call -> new cursor, even in the same source
        // commit at another offset. O4 legacy facts absent -> unknown. O5 wrong
        // current Run -> none; invalid ticket/lifecycle -> typed error, not none.
        use crate::agent::awaiting::{AwaitTarget, PauseReason};
        use crate::thread::read::recovery::RunResumeTicket;
        let run = RunId("r0".into());
        let thread = ThreadId("lifecycle-thread".into());
        let awaiting = |offset| {
            state_event(
                encode_run_lifecycle_cursor(7, offset).unwrap().0,
                &run,
                RunState::Awaiting,
            )
        };
        let mut snapshot = recovery_fixture(
            vec![awaiting(2)],
            vec![RunRecord {
                id: run.clone(),
                thread_id: thread.clone(),
                state: RunState::Awaiting,
            }],
            17,
        );
        snapshot.resume_tickets.push(RunResumeTicket {
            run_id: run.clone(),
            ticket: ResumeTicket::new(
                "same-correlation",
                run.clone(),
                thread,
                "snapshot",
                "catalog",
                AwaitTarget::Pause(PauseReason::Manual),
            ),
        });
        let original = snapshot.current_awaiting_occurrence(&run).unwrap().unwrap();
        assert_eq!(original.cursor, RunLifecycleCursor(7002), "O1 full offset");
        snapshot.thread_version = 22;
        snapshot
            .events
            .push(rescheduled_event(8000, &run, RunState::Awaiting, 2));
        assert_eq!(
            snapshot.current_awaiting_occurrence(&run).unwrap().unwrap(),
            original,
            "O2"
        );
        snapshot.events.pop();
        snapshot.events.push(awaiting(9));
        let later = snapshot.current_awaiting_occurrence(&run).unwrap().unwrap();
        assert_eq!(later.source_commit_cursor, original.source_commit_cursor);
        assert_eq!(
            later.cursor,
            RunLifecycleCursor(7009),
            "O3 new exact occurrence"
        );
        assert_ne!(later.cursor, original.cursor);
        snapshot.events.clear();
        assert!(
            snapshot
                .current_awaiting_occurrence(&run)
                .unwrap()
                .is_none(),
            "O4"
        );
        assert!(
            snapshot
                .current_awaiting_occurrence(&RunId("foreign".into()))
                .unwrap()
                .is_none(),
            "O5 wrong Run"
        );
        snapshot
            .events
            .push(state_event(9000, &run, RunState::Running));
        assert!(
            snapshot.current_awaiting_occurrence(&run).is_err(),
            "O5 inconsistent lifecycle"
        );
        snapshot.events = vec![awaiting(2)];
        snapshot.resume_tickets[0].ticket.thread_id = ThreadId("foreign".into());
        assert!(
            snapshot.current_awaiting_occurrence(&run).is_err(),
            "O5 foreign ticket"
        );
        snapshot.resume_tickets.clear();
        assert!(
            snapshot.current_awaiting_occurrence(&run).is_err(),
            "O5 missing ticket"
        );
    }

    #[test]
    fn recovery_lifecycle_exhaustively_preserves_run_local_history_and_page_boundaries() {
        // Causes: two interleaved Run identities; Running/Awaiting/Completed;
        // lengths 0..=4; every exclusive cursor position; limits 0..=3.
        // E1 Running is Resumed iff that Run's preceding state was Awaiting;
        // E2 other Runs cannot supply its predecessor; E3 cursor/limit preserve
        // order and exact next_cursor, including empty pages. Decision rules
        // cover the Cartesian product above. The independent oracle searches
        // backwards per position rather than sharing the production forward fold.
        let states = [
            RunState::Running,
            RunState::Awaiting,
            RunState::Ended(EndCause::NaturalEnd),
        ];
        for length in 0..=4_u32 {
            for mut code in 0..6_usize.pow(length) {
                let symbols = (0..length)
                    .map(|_| {
                        let value = code % 6;
                        code /= 6;
                        value
                    })
                    .collect::<Vec<_>>();
                let events = symbols
                    .iter()
                    .enumerate()
                    .map(|(index, symbol)| {
                        state_event(
                            encode_run_lifecycle_cursor(index as u64 + 1, 0).unwrap().0,
                            &RunId(format!("r{}", symbol / 3)),
                            states[symbol % 3].clone(),
                        )
                    })
                    .collect::<Vec<_>>();
                let runs = (0..2)
                    .filter_map(|run| {
                        let symbol = symbols.iter().rev().find(|symbol| **symbol / 3 == run)?;
                        Some(RunRecord {
                            id: RunId(format!("r{run}")),
                            thread_id: ThreadId("lifecycle-thread".into()),
                            state: states[symbol % 3].clone(),
                        })
                    })
                    .collect();
                let snapshot = recovery_fixture(events, runs, u64::from(length));
                for after in 0..=length {
                    let cursor = encode_run_lifecycle_cursor(u64::from(after), 0).unwrap();
                    for limit in 0..=3 {
                        let expected = symbols
                            .iter()
                            .enumerate()
                            .skip(after as usize)
                            .take(limit)
                            .map(|(index, symbol)| {
                                let previous = symbols[..index]
                                    .iter()
                                    .rev()
                                    .find(|prior| **prior / 3 == symbol / 3);
                                let kind = match symbol % 3 {
                                    0 if previous.is_some_and(|prior| prior % 3 == 1) => {
                                        RunLifecycleEventKind::Resumed
                                    }
                                    0 => RunLifecycleEventKind::Running,
                                    1 => RunLifecycleEventKind::Awaiting,
                                    _ => RunLifecycleEventKind::Completed,
                                };
                                (
                                    encode_run_lifecycle_cursor(index as u64 + 1, 0).unwrap(),
                                    RunId(format!("r{}", symbol / 3)),
                                    kind,
                                )
                            })
                            .collect::<Vec<_>>();
                        let page = snapshot.lifecycle_events_after(cursor, limit).unwrap();
                        assert_eq!(
                            page.events
                                .iter()
                                .map(|event| (event.cursor, event.run_id.clone(), event.kind))
                                .collect::<Vec<_>>(),
                            expected
                        );
                        assert_eq!(
                            page.next_cursor,
                            expected.last().map_or(cursor, |event| event.0)
                        );
                        assert!(
                            page.events
                                .iter()
                                .all(|event| event.thread_id == snapshot.thread_id
                                    && decode_run_lifecycle_cursor(event.cursor).0
                                        == event.source_commit_cursor)
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn recovery_lifecycle_preserves_reschedule_and_rejects_corrupt_or_foreign_facts() {
        // R1 Awaiting -> Rescheduled -> Running after a cursor still means
        // Resumed: rescheduling is not the preceding RunStateChanged fact.
        // R2 missing/foreign Run owner, malformed state/reason, or a fact beyond
        // the snapshot fence -> error, never a partial page. Equal/conflicting
        // duplicate or blank selected owners share the exact SDK selection
        // kernel and map to this feed's original UnknownRun failure.
        // R3 limit zero ->
        // no materialization, even for each corrupt input. No global feed exists
        // in this value-level adapter, so unrelated Session history cannot enter.
        let id = RunId("r0".into());
        let events = vec![
            state_event(1000, &id, RunState::Awaiting),
            rescheduled_event(2000, &id, RunState::Running, 2),
            state_event(3000, &id, RunState::Running),
        ];
        let snapshot = recovery_fixture(
            events,
            vec![RunRecord {
                id,
                thread_id: ThreadId("lifecycle-thread".into()),
                state: RunState::Running,
            }],
            3,
        );
        let page = snapshot
            .lifecycle_events_after(RunLifecycleCursor(1000), 2)
            .unwrap();
        assert_eq!(
            page.events
                .iter()
                .map(|event| event.kind)
                .collect::<Vec<_>>(),
            vec![
                RunLifecycleEventKind::Rescheduled,
                RunLifecycleEventKind::Resumed
            ]
        );
        for cause in 0..8 {
            let mut corrupt = snapshot.clone();
            match cause {
                0 => corrupt.runs.clear(),
                1 => corrupt.runs[0].thread_id = ThreadId("foreign".into()),
                2 => corrupt.events[0].payload["state"] = serde_json::json!("invalid"),
                3 => corrupt.events[0].payload["await_reason"] = serde_json::json!("invalid"),
                4 => corrupt.store_cursor = 0,
                5 => corrupt.runs[0].thread_id = ThreadId(" ".into()),
                _ => {
                    let mut duplicate = corrupt.runs[0].clone();
                    if cause == 7 {
                        duplicate.state = RunState::Awaiting;
                    }
                    corrupt.runs.push(duplicate);
                }
            }
            assert!(
                corrupt
                    .lifecycle_events_after(RunLifecycleCursor(0), usize::MAX)
                    .is_err(),
                "R2 cause={cause}"
            );
            let empty = corrupt
                .lifecycle_events_after(RunLifecycleCursor(9), 0)
                .unwrap();
            assert!(empty.events.is_empty(), "R3 cause={cause}");
            assert_eq!(empty.next_cursor, RunLifecycleCursor(9));
        }
        // R4 index construction remains O(R), lookup O(1); unassociated bad
        // rows do not eagerly reorder the original audit/page errors. R5 the
        // later event becomes selected only after the earlier page's limit.
        let mut later = snapshot.clone();
        let invalid = RunRecord {
            id: RunId("later-invalid".into()),
            thread_id: ThreadId("foreign".into()),
            state: RunState::Running,
        };
        later.runs.extend([invalid.clone(), invalid.clone()]);
        assert!(
            later
                .lifecycle_events_after(RunLifecycleCursor(0), 1)
                .is_ok(),
            "R4 unassociated invalid index entry is not this page's error"
        );
        later
            .events
            .push(state_event(4000, &invalid.id, RunState::Running));
        later.store_cursor = 4;
        assert_eq!(
            later
                .lifecycle_events_after(RunLifecycleCursor(0), 3)
                .unwrap()
                .events
                .len(),
            3,
            "R5 logical limit precedes later lookup failure"
        );
        assert!(
            matches!(
                later.lifecycle_events_after(RunLifecycleCursor(3000), 1),
                Err(RunLifecycleFeedError::UnknownRun { sequence: 4000 })
            ),
            "R5 duplicate/foreign selected entry is rejected at its original event"
        );
    }

    #[test]
    fn persisted_cursor_codec_is_bijective_within_bounds_and_fails_closed() {
        // Cause/effect graph: C1 source commit is representable; C2 event offset
        // is below/at the 1000-slot boundary; C3 multiplication/addition fits
        // u64. Effects: E1 encode preserves the historical cursor; E2 decode
        // recovers commit+offset; E3 invalid offset/overflow is rejected.
        //
        // | Rule | C1 | C2 offset | C3 | Effect |
        // |---|---|---|---|---|
        // | D1 | T | 0 | T | E1 cursor=1000, E2 commit=1 |
        // | D2 | T | 999 | T | E1/E2 upper valid slot |
        // | D3 | T | 1000 | - | E3 offset rejection |
        // | D4 | T | <1000 | F | E3 overflow rejection |
        // Constraints/invariants: one source commit owns exactly 1000 event
        // slots and encoding never wraps the persisted u64 cursor.
        let first = encode_run_lifecycle_cursor(1, 0).expect("D1 first event");
        assert_eq!(first, RunLifecycleCursor(1_000), "D1/E1");
        assert_eq!(decode_run_lifecycle_cursor(first), (1, 0), "D1/E2");

        let upper = encode_run_lifecycle_cursor(1, 999).expect("D2 upper event slot");
        assert_eq!(upper, RunLifecycleCursor(1_999), "D2/E1");
        assert_eq!(decode_run_lifecycle_cursor(upper), (1, 999), "D2/E2");

        assert_eq!(
            encode_run_lifecycle_cursor(1, 1_000),
            Err(RunLifecycleCursorCodecError::OffsetOutOfRange {
                offset: 1_000,
                max_exclusive: RUN_LIFECYCLE_CURSOR_STRIDE,
            }),
            "D3/E3"
        );

        let largest_commit = u64::MAX / RUN_LIFECYCLE_CURSOR_STRIDE;
        let largest_offset = (u64::MAX % RUN_LIFECYCLE_CURSOR_STRIDE) as usize;
        assert_eq!(
            encode_run_lifecycle_cursor(largest_commit, largest_offset),
            Ok(RunLifecycleCursor(u64::MAX)),
            "D4 boundary setup"
        );
        assert_eq!(
            encode_run_lifecycle_cursor(largest_commit, largest_offset + 1),
            Err(RunLifecycleCursorCodecError::Overflow {
                source_commit_cursor: largest_commit,
                offset: largest_offset + 1,
            }),
            "D4/E3 addition overflow"
        );
        assert_eq!(
            encode_run_lifecycle_cursor(largest_commit + 1, 0),
            Err(RunLifecycleCursorCodecError::Overflow {
                source_commit_cursor: largest_commit + 1,
                offset: 0,
            }),
            "D4/E3 multiplication overflow"
        );
    }

    #[test]
    fn lifecycle_event_source_commit_cursor_is_backward_deserialization_compatible() {
        // Cause/effect graph: C1 old serialized event omits the new field;
        // C2 new serialized event includes it. Effects: E1 old payload decodes
        // with the documented zero sentinel; E2 new payload round-trips the
        // authoritative source commit. Decision table: S1=C1=>E1; S2=C2=>E2.
        // Constraints/invariants: the zero sentinel denotes legacy absence only;
        // it cannot replace a source cursor emitted by a current writer.
        let event = RunLifecycleEvent {
            cursor: RunLifecycleCursor(1_000),
            source_commit_cursor: 1,
            thread_id: ThreadId("thread".into()),
            run_id: RunId("run".into()),
            kind: RunLifecycleEventKind::Running,
            state: RunState::Running,
            await_reason: None,
        };
        let mut legacy = serde_json::to_value(&event).expect("serialize event");
        legacy
            .as_object_mut()
            .expect("event object")
            .remove("source_commit_cursor");
        let decoded: RunLifecycleEvent = serde_json::from_value(legacy).expect("S1 legacy decode");
        assert_eq!(decoded.source_commit_cursor, 0, "S1/E1");

        let round_trip: RunLifecycleEvent =
            serde_json::from_value(serde_json::to_value(&event).expect("serialize current event"))
                .expect("S2 current decode");
        assert_eq!(round_trip.source_commit_cursor, 1, "S2/E2");
    }

    #[tokio::test]
    async fn feed_classifies_resume_terminal_causes_and_pages_exclusively() {
        // Cause/effect graph: C1 four encoded checkpoint events span commits
        // 1..=4; C2 pages use an exclusive event cursor; C3 Running follows
        // Awaiting. Effects: E1 page kinds are stable; E2 source commit cursors
        // are decoded from persisted event IDs; E3 page two starts after page
        // one's exact cursor. Decision table: F1=C1=>E1,E2;
        // F2=C1+C2=>E1,E2,E3; F3=C1+C2+C3=>Resumed classification.
        // Constraints/invariants: cursors are exclusive and commit ordered;
        // classification reads committed state without creating lifecycle facts.
        let run_id = RunId("lifecycle-run".into());
        let thread_id = ThreadId("lifecycle-thread".into());
        let states = [
            RunState::Running,
            RunState::Awaiting,
            RunState::Running,
            RunState::Ended(EndCause::Error(Failure::StateConflict)),
        ];
        let events = states
            .iter()
            .cloned()
            .enumerate()
            .map(|(index, state)| {
                let cursor = encode_run_lifecycle_cursor((index + 1) as u64, 0)
                    .expect("encoded checkpoint event");
                state_event(cursor.0, &run_id, state)
            })
            .collect();
        let reader = Reader {
            events,
            runs: HashMap::from([(
                run_id.clone(),
                RunRecord {
                    id: run_id,
                    thread_id,
                    state: states.last().unwrap().clone(),
                },
            )]),
            _sync: Mutex::new(()),
        };
        let feed = CheckpointRunLifecycleFeed::new(Arc::new(reader));

        let first = feed.events_after(RunLifecycleCursor(0), 2).await.unwrap();
        assert_eq!(
            first
                .events
                .iter()
                .map(|event| event.kind)
                .collect::<Vec<_>>(),
            vec![
                RunLifecycleEventKind::Running,
                RunLifecycleEventKind::Awaiting
            ]
        );
        assert_eq!(
            first
                .events
                .iter()
                .map(|event| event.source_commit_cursor)
                .collect::<Vec<_>>(),
            vec![1, 2],
            "F1/E2"
        );
        let second = feed.events_after(first.next_cursor, 10).await.unwrap();
        assert_eq!(
            second
                .events
                .iter()
                .map(|event| event.kind)
                .collect::<Vec<_>>(),
            vec![
                RunLifecycleEventKind::Resumed,
                RunLifecycleEventKind::Failed
            ]
        );
        assert_eq!(
            second
                .events
                .iter()
                .map(|event| event.source_commit_cursor)
                .collect::<Vec<_>>(),
            vec![3, 4],
            "F2/E2/E3"
        );
        assert_eq!(second.next_cursor, RunLifecycleCursor(4_000));
    }

    #[tokio::test]
    async fn reschedule_fact_is_ordered_without_mutating_resume_classification() {
        // Causes: C1 a Run changes Running→Awaiting; C2 dispatch recovery
        // commits RunRescheduled while preserving Awaiting; C3 execution resumes
        // and completes; C4 the consumer retries the same exclusive cursor.
        // Effects: E1 the feed reports one Rescheduled in commit order; E2 the
        // later Running remains Resumed (the observation did not become state);
        // E3 replay after the last cursor is empty and stable.
        //
        // | Rule | C1 | C2 | C3 | Cursor | Effects |
        // |---|---|---|---|---|---|
        // | R1 | T | T | T | 0 | E1,E2 |
        // | R2 | T | T | T | last | E3 |
        // Constraints/invariants: RunRescheduled is an ordered observation, not
        // a state transition, and replay after a cursor is side-effect free.
        let run_id = RunId("rescheduled-run".into());
        let thread_id = ThreadId("rescheduled-thread".into());
        let events = vec![
            state_event(1_000, &run_id, RunState::Running),
            state_event(2_000, &run_id, RunState::Awaiting),
            rescheduled_event(3_000, &run_id, RunState::Awaiting, 2),
            state_event(4_000, &run_id, RunState::Running),
            state_event(5_000, &run_id, RunState::Ended(EndCause::NaturalEnd)),
        ];
        let reader = Reader {
            events,
            runs: HashMap::from([(
                run_id.clone(),
                RunRecord {
                    id: run_id,
                    thread_id,
                    state: RunState::Ended(EndCause::NaturalEnd),
                },
            )]),
            _sync: Mutex::new(()),
        };
        let feed = CheckpointRunLifecycleFeed::new(Arc::new(reader));

        let page = feed.events_after(RunLifecycleCursor(0), 10).await.unwrap();
        assert_eq!(
            page.events
                .iter()
                .map(|event| event.kind)
                .collect::<Vec<_>>(),
            vec![
                RunLifecycleEventKind::Running,
                RunLifecycleEventKind::Awaiting,
                RunLifecycleEventKind::Rescheduled,
                RunLifecycleEventKind::Resumed,
                RunLifecycleEventKind::Completed,
            ],
            "R1/E1-E2"
        );
        let replay = feed.events_after(page.next_cursor, 10).await.unwrap();
        assert!(replay.events.is_empty(), "R2/E3");
        assert_eq!(replay.next_cursor, page.next_cursor, "R2/E3");
    }

    #[tokio::test]
    async fn zero_limit_keeps_the_requested_cursor_without_reading() {
        let feed = CheckpointRunLifecycleFeed::new(Arc::new(Reader {
            events: Vec::new(),
            runs: HashMap::new(),
            _sync: Mutex::new(()),
        }));

        let page = feed.events_after(RunLifecycleCursor(7), 0).await.unwrap();

        assert!(page.events.is_empty());
        assert_eq!(page.next_cursor, RunLifecycleCursor(7));
    }

    #[tokio::test]
    async fn malformed_state_and_unknown_run_are_not_silently_skipped() {
        let run_id = RunId("missing-run".into());
        let malformed = EventRecord {
            sequence: 1,
            run_id: run_id.clone(),
            kind: AuditKind::RunStateChanged,
            payload: serde_json::json!({ "state": "not-a-run-state" }),
        };
        let malformed_feed = CheckpointRunLifecycleFeed::new(Arc::new(Reader {
            events: vec![malformed],
            runs: HashMap::new(),
            _sync: Mutex::new(()),
        }));
        assert_eq!(
            malformed_feed
                .events_after(RunLifecycleCursor(0), 1)
                .await
                .unwrap_err(),
            RunLifecycleFeedError::InvalidState { sequence: 1 }
        );

        let unknown_feed = CheckpointRunLifecycleFeed::new(Arc::new(Reader {
            events: vec![state_event(2, &run_id, RunState::Running)],
            runs: HashMap::new(),
            _sync: Mutex::new(()),
        }));
        assert_eq!(
            unknown_feed
                .events_after(RunLifecycleCursor(0), 1)
                .await
                .unwrap_err(),
            RunLifecycleFeedError::UnknownRun { sequence: 2 }
        );
    }

    #[test]
    fn terminal_classification_is_total() {
        assert_eq!(
            classify_run_lifecycle_event(&RunState::Ended(EndCause::NaturalEnd), None),
            RunLifecycleEventKind::Completed
        );
        assert_eq!(
            classify_run_lifecycle_event(&RunState::Ended(EndCause::Cancelled), None),
            RunLifecycleEventKind::Cancelled
        );
        assert_eq!(
            classify_run_lifecycle_event(&RunState::Ended(EndCause::Indeterminate), None),
            RunLifecycleEventKind::Failed
        );
    }
    #[test]
    fn actual_operator_application_requires_its_same_prefix_message_and_scope() {
        // O1 message without audit => no application; O2 exact audit+Message
        // with equal original source commit => one application. O3 changed body,
        // Run/Thread, missing/duplicate Message, old/missing cursor, future audit,
        // malformed/duplicate audit or missing Run => unknown/refusal, not Applied.
        use crate::agent::operator_input::{
            OperatorInput, OperatorInputEnvelope, OperatorInputPosition,
        };
        let run = RunId("r0".into());
        let thread = ThreadId("lifecycle-thread".into());
        let input = OperatorInputEnvelope {
            operation_id: "operator".into(),
            run_id: run.clone(),
            thread_id: thread.clone(),
            position: OperatorInputPosition {
                admitted_revision: 2,
                event_ordinal: 4,
            },
            input: OperatorInput::Guidance {
                text: "exact".into(),
            },
        };
        let mut snapshot = recovery_fixture(
            vec![],
            vec![RunRecord {
                id: run.clone(),
                thread_id: thread.clone(),
                state: RunState::Running,
            }],
            20,
        );
        snapshot.messages.push(input.guidance_message().unwrap());
        snapshot.message_commit_cursors.push(10);
        assert!(
            snapshot.applied_operator_inputs(&run).unwrap().is_empty(),
            "O1 missing audit"
        );
        snapshot.events.push(EventRecord {
            sequence: encode_run_lifecycle_cursor(10, 3).unwrap().0,
            run_id: run.clone(),
            kind: AuditKind::OperatorInputApplied,
            payload: serde_json::to_value(&input).unwrap(),
        });
        let result = snapshot.applied_operator_inputs(&run).unwrap();
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].input(), &input);
        assert_eq!(result[0].source_commit_cursor(), 10);
        for field in [
            "body",
            "run",
            "thread",
            "missing_message",
            "duplicate_message",
            "cursor",
            "missing_cursor",
            "future",
            "malformed",
            "duplicate_audit",
            "missing_run",
        ] {
            let mut s = snapshot.clone();
            match field {
                "body" => s.events[0].payload["input"]["text"] = serde_json::json!("changed"),
                "run" => s.events[0].payload["run_id"] = serde_json::json!("other"),
                "thread" => s.events[0].payload["thread_id"] = serde_json::json!("other"),
                "missing_message" => s.messages.clear(),
                "duplicate_message" => s.messages.push(s.messages[0].clone()),
                "cursor" => s.message_commit_cursors[0] = 9,
                "missing_cursor" => s.message_commit_cursors.clear(),
                "future" => s.store_cursor = 9,
                "malformed" => s.events[0].payload["unexpected"] = serde_json::json!(true),
                "duplicate_audit" => s.events.push(s.events[0].clone()),
                _ => s.runs.clear(),
            }
            assert!(s.applied_operator_inputs(&run).is_err(), "O3 {field}");
        }
    }

    #[test]
    fn pause_application_keeps_historical_manual_transition_after_resume() {
        // O4 Pause audit alone/with ordinary Running => not Applied. O5 same
        // source commit has the original ManualPause transition => valid even
        // after a later current Running state, without reading another ticket.
        use crate::agent::operator_input::{
            OperatorInput, OperatorInputEnvelope, OperatorInputPosition,
        };
        let run = RunId("r0".into());
        let thread = ThreadId("lifecycle-thread".into());
        let input = OperatorInputEnvelope {
            operation_id: "pause".into(),
            run_id: run.clone(),
            thread_id: thread.clone(),
            position: OperatorInputPosition {
                admitted_revision: 3,
                event_ordinal: 0,
            },
            input: OperatorInput::Pause {},
        };
        let application = EventRecord {
            sequence: encode_run_lifecycle_cursor(10, 2).unwrap().0,
            run_id: run.clone(),
            kind: AuditKind::OperatorInputApplied,
            payload: serde_json::to_value(&input).unwrap(),
        };
        let mut s = recovery_fixture(
            vec![application.clone()],
            vec![RunRecord {
                id: run.clone(),
                thread_id: thread.clone(),
                state: RunState::Running,
            }],
            20,
        );
        assert!(
            s.applied_operator_inputs(&run).is_err(),
            "O4 missing manual boundary"
        );
        let draft: crate::audit::draft::Draft =
            crate::audit::run_event::RunEvent::RunStateChanged {
                state: RunState::Awaiting,
                await_reason: Some(crate::agent::awaiting::AwaitReason::ManualPause),
                await_target: Some(crate::agent::awaiting::AwaitTarget::Pause(
                    crate::agent::awaiting::PauseReason::Manual,
                )),
            }
            .into();
        let manual = EventRecord {
            sequence: encode_run_lifecycle_cursor(10, 0).unwrap().0,
            run_id: run.clone(),
            kind: draft.kind,
            payload: draft.payload,
        };
        s.events = vec![
            manual,
            application,
            state_event(
                encode_run_lifecycle_cursor(11, 0).unwrap().0,
                &run,
                RunState::Running,
            ),
        ];
        assert_eq!(
            s.applied_operator_inputs(&run).unwrap().len(),
            1,
            "O5 committed historical pause"
        );
        s.events[0].payload["await_reason"] =
            serde_json::json!(crate::agent::awaiting::AwaitReason::BudgetReached);
        assert!(
            s.applied_operator_inputs(&run).is_err(),
            "O4 other wait is not manual pause"
        );
    }

    #[test]
    fn exact_terminal_prefix_resolves_late_operator_without_inventing_application() {
        // R1 original final read saw no operator; Root accepts a new input,
        // then the exact Run commits terminal -> NotApplied with that terminal
        // coordinate, never Applied. R2 real application before or in that
        // terminal commit -> Applied wins, retaining its actual atomic cursor.
        // R3 a still-Running target remains Pending regardless of another Run's
        // terminal; a closed Root/tombstone is not even an input to this owner.
        use crate::agent::operator_input::{
            OperatorInput, OperatorInputEnvelope, OperatorInputOutcome, OperatorInputPosition,
        };
        let run = RunId("r0".into());
        let thread = ThreadId("lifecycle-thread".into());
        let input = OperatorInputEnvelope {
            operation_id: "late".into(),
            run_id: run.clone(),
            thread_id: thread.clone(),
            position: OperatorInputPosition {
                admitted_revision: 9,
                event_ordinal: 3,
            },
            input: OperatorInput::Guidance {
                text: "late guidance".into(),
            },
        };
        let mut snapshot = recovery_fixture(
            vec![state_event(
                encode_run_lifecycle_cursor(1, 0).unwrap().0,
                &run,
                RunState::Running,
            )],
            vec![RunRecord {
                id: run.clone(),
                thread_id: thread.clone(),
                state: RunState::Running,
            }],
            10,
        );
        assert_eq!(
            snapshot
                .operator_input_resolution(&input)
                .unwrap()
                .outcome(),
            OperatorInputOutcome::Pending,
            "R3"
        );
        snapshot.runs[0].state = RunState::Ended(EndCause::NaturalEnd);
        snapshot.events.push(state_event(
            encode_run_lifecycle_cursor(3, 0).unwrap().0,
            &run,
            snapshot.runs[0].state.clone(),
        ));
        assert_eq!(
            snapshot
                .operator_input_resolution(&input)
                .unwrap()
                .outcome(),
            OperatorInputOutcome::NotApplied {
                terminal_cursor: encode_run_lifecycle_cursor(3, 0).unwrap().0,
                source_commit_cursor: 3
            },
            "R1"
        );
        for source in [2, 3] {
            let mut applied = snapshot.clone();
            applied.messages.push(input.guidance_message().unwrap());
            applied.message_commit_cursors.push(source);
            applied.events.push(EventRecord {
                sequence: encode_run_lifecycle_cursor(source, 1).unwrap().0,
                run_id: run.clone(),
                kind: AuditKind::OperatorInputApplied,
                payload: serde_json::to_value(&input).unwrap(),
            });
            applied.events.sort_by_key(|event| event.sequence);
            assert_eq!(
                applied.operator_input_resolution(&input).unwrap().outcome(),
                OperatorInputOutcome::Applied {
                    event_cursor: encode_run_lifecycle_cursor(source, 1).unwrap().0,
                    source_commit_cursor: source
                },
                "R2 before/same commit"
            );
        }
    }

    #[test]
    fn operator_terminal_absence_rejects_missing_truncated_malformed_or_foreign_evidence() {
        // R4 no exact Run/terminal audit, source cut before terminal, malformed
        // state/application, duplicate terminal, record mismatch, another
        // Thread/claimed Run or same op on another Run -> unknown/error, never
        // NotApplied. R5 an alleged application AFTER terminal also refuses.
        use crate::agent::operator_input::{
            OperatorInput, OperatorInputEnvelope, OperatorInputPosition,
        };
        let run = RunId("r0".into());
        let thread = ThreadId("lifecycle-thread".into());
        let input = OperatorInputEnvelope {
            operation_id: "late".into(),
            run_id: run.clone(),
            thread_id: thread.clone(),
            position: OperatorInputPosition {
                admitted_revision: 9,
                event_ordinal: 3,
            },
            input: OperatorInput::Guidance {
                text: "exact".into(),
            },
        };
        let terminal = RunState::Ended(EndCause::NaturalEnd);
        let base = recovery_fixture(
            vec![state_event(
                encode_run_lifecycle_cursor(3, 0).unwrap().0,
                &run,
                terminal.clone(),
            )],
            vec![RunRecord {
                id: run.clone(),
                thread_id: thread.clone(),
                state: terminal,
            }],
            10,
        );
        for fault in [
            "run",
            "audit",
            "truncated",
            "malformed",
            "duplicate",
            "state",
            "thread",
            "claimed",
            "foreign_application",
            "bad_application",
            "after_terminal",
            "message_without_audit",
        ] {
            let mut candidate = base.clone();
            match fault {
                "run" => candidate.runs.clear(),
                "audit" => candidate.events.clear(),
                "truncated" => candidate.store_cursor = 2,
                "malformed" => {
                    candidate.events[0].payload["state"] = serde_json::json!({"unknown":true})
                }
                "duplicate" => {
                    let mut duplicate = candidate.events[0].clone();
                    duplicate.sequence += 1;
                    candidate.events.push(duplicate);
                }
                "state" => candidate.runs[0].state = RunState::Running,
                "thread" => candidate.thread_id = ThreadId("other".into()),
                "claimed" => candidate.claimed_run_id = RunId("other".into()),
                "message_without_audit" => {
                    candidate.messages.push(input.guidance_message().unwrap());
                    candidate.message_commit_cursors.push(2);
                }
                other => {
                    let mut changed = input.clone();
                    let source = if other == "after_terminal" { 4 } else { 2 };
                    if other == "foreign_application" {
                        changed.run_id = RunId("foreign".into());
                        candidate.runs.push(RunRecord {
                            id: changed.run_id.clone(),
                            thread_id: thread.clone(),
                            state: RunState::Running,
                        });
                    }
                    candidate.messages.push(changed.guidance_message().unwrap());
                    candidate.message_commit_cursors.push(source);
                    let mut payload = serde_json::to_value(&changed).unwrap();
                    if other == "bad_application" {
                        payload["unknown"] = serde_json::json!(true);
                    }
                    candidate.events.push(EventRecord {
                        sequence: encode_run_lifecycle_cursor(source, 1).unwrap().0,
                        run_id: changed.run_id,
                        kind: AuditKind::OperatorInputApplied,
                        payload,
                    });
                    candidate.events.sort_by_key(|event| event.sequence);
                }
            }
            assert!(
                candidate.operator_input_resolution(&input).is_err(),
                "R4/R5 {fault}"
            );
        }
    }
}
