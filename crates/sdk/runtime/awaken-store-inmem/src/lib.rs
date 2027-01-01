// @formal entrypoint remote_worker.operation_identity_maps_to_one_hash_and_append
// @formal entrypoint run.commit_shape_atomicity
// @formal entrypoint store_history.commits_form_one_dense_stable_global_order
// @formal entrypoint store_history.concurrent_compare_and_swap_has_one_winner_per_thread_version
// @formal entrypoint store_history.exact_retry_and_every_rejection_are_atomic_stutters
// @formal entrypoint store_history.receipt_refines_one_exact_durable_record
// @formal entrypoint store_history.recovery_preserves_committed_time_and_receipt_identity
// @formal entrypoint store_history.terminal_run_is_final_for_every_backend_history
// @formal entrypoint thread_state.atomic_commit_and_replay
// @formal evidence outcome.stable_run_identity_and_exactly_once_ack
//! In-memory reference adapters for the durable and live ports.
//!
//! These are a small, dependency-free implementation of `CommitCoordinator`,
//! `StreamSink`, and the read stores for local runs and tests. They keep the
//! plane split honest: live stream events go to [`MemoryStreamSink`] and never
//! become truth, while durable facts/events/messages are written atomically by
//! [`MemoryCommitCoordinator`] and read back for replay (G1/G13).

use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use awaken_agent_contract::agent::awaiting::ResumeTicket;
use awaken_agent_contract::agent::message::Message;
use awaken_agent_contract::agent::run::{Id as RunId, Record as RunRecord, RunState};
use awaken_agent_contract::agent::state::Command as StateCommand;
use awaken_agent_contract::agent::thread::Id as ThreadId;
use awaken_agent_contract::audit::record::Record as EventRecord;
use awaken_agent_contract::observation::Observed;
use awaken_agent_contract::stream::checkpoint::{
    StreamCheckpoint, StreamCheckpointError, StreamCheckpointStore,
};
use awaken_agent_contract::stream::event::Event as StreamEvent;
use awaken_agent_contract::stream::event::Observation as StreamObservation;
use awaken_agent_contract::stream::sink::{Error as SinkError, Sink as StreamSink};
use awaken_agent_contract::thread::commit::RunFact;
use awaken_agent_contract::thread::commit::coordinator::{
    Coordinator as CommitCoordinator, Error, OperationCoordinator,
};
use awaken_agent_contract::thread::commit::operation::{
    CommitOperation, CommitOperationId, CommitReceipt, admit_commit_operation_append,
    applied_commit_receipt, replay_commit_operation_receipt, require_commit_operation_identity,
    require_commit_operation_payload_hash,
};
use awaken_agent_contract::thread::commit::staged::{CommitRecord, ThreadCommit};
use awaken_agent_contract::thread::read::checkpoint::{CheckpointReader, EventScope};
use awaken_agent_contract::thread::read::committed_thread_view::CommittedThreadView;
use awaken_agent_contract::thread::read::lifecycle::encode_run_lifecycle_cursor;
use awaken_agent_contract::thread::read::recovery::{
    RecoveryError, RunRecoverySnapshot, RunRecoverySource, RunResumeTicket,
};
use awaken_sync::{InvariantLock, LeafLock};

mod replay;
pub use replay::MemoryCommitReplay;

/// Everything one commit made durable, materialized as read models. This is the
/// after-commit truth that replay and projection consume.
#[derive(Debug, Default, Clone)]
pub struct CommittedThread {
    pub thread_id: Option<ThreadId>,
    pub messages: Vec<Message>,
    pub message_commit_cursors: Vec<u64>,
    pub commit_timestamps: std::collections::BTreeMap<u64, u64>,
    pub run_facts: Vec<RunFact>,
    pub state: Vec<StateCommand>,
    pub state_commit_cursors: Vec<u64>,
    pub events: Vec<EventRecord>,
    pub latest_run: Option<RunRecord>,
}

#[derive(Debug, Default)]
struct CommitState {
    sequence: u64,
    /// Per-thread committed truth, keyed by thread id, so two threads committed to
    /// one store stay isolated on the read ports (a thread reads only its own
    /// transcript/state/runs, and never leaks into another's). A single-thread store
    /// holds exactly one entry, so its behavior is byte-for-byte what it was before
    /// thread-keying.
    threads: HashMap<ThreadId, CommittedThread>,
    /// Threads in first-commit order, so the flattened [`Self::flatten`] view
    /// (`committed()`) concatenates them deterministically.
    order: Vec<ThreadId>,
    /// Active awaiting tickets keyed by run; present only while a run is awaiting,
    /// so a resume against a terminal/resumed run finds nothing (fail closed).
    resume_tickets: HashMap<RunId, ResumeTicket>,
    /// Latest commit sequence applied to each thread (exact even when wall-clock
    /// timestamps are absent).
    last_commit_sequences: HashMap<ThreadId, u64>,
    /// Durable in the reference store's lifetime; filesystem persistence replays
    /// operation log entries through this same map. The original Thread is kept
    /// with its receipt; a declared hash alone cannot establish that association.
    receipts: HashMap<CommitOperationId, (ThreadId, CommitReceipt)>,
    /// Secondary O(1) index of the latest committed state of every run.
    runs: HashMap<RunId, RunRecord>,
}

impl CommitState {
    /// A single flattened view across every thread, in first-commit order — the
    /// backward-compatible shape [`MemoryCommitCoordinator::committed`] exposes. For
    /// a single-thread store this equals the one thread's truth; the flat
    /// `latest_run`/`thread_id` follow the last thread to receive a commit, matching
    /// the pre-thread-keyed reference. Multi-thread consumers read the isolated
    /// ports instead, never this union.
    fn flatten(&self) -> CommittedThread {
        let mut flat = CommittedThread::default();
        for thread_id in &self.order {
            if let Some(thread) = self.threads.get(thread_id) {
                flat.thread_id = Some(thread_id.clone());
                flat.messages.extend(thread.messages.iter().cloned());
                flat.message_commit_cursors
                    .extend(thread.message_commit_cursors.iter().copied());
                flat.run_facts.extend(thread.run_facts.iter().cloned());
                flat.state.extend(thread.state.iter().cloned());
                flat.state_commit_cursors
                    .extend(thread.state_commit_cursors.iter().copied());
                flat.events.extend(thread.events.iter().cloned());
                flat.commit_timestamps.extend(
                    thread
                        .commit_timestamps
                        .iter()
                        .map(|(cursor, at)| (*cursor, *at)),
                );
                if thread.latest_run.is_some() {
                    flat.latest_run = thread.latest_run.clone();
                }
            }
        }
        flat
    }
}

/// In-memory atomic commit boundary. Each `commit` appends messages, facts, and
/// committed event records under one lock, then bumps the sequence.
#[derive(Clone)]
pub struct MemoryCommitCoordinator {
    state: Arc<InvariantLock<CommitState>>,
    /// Stamps every commit's `committed_at_unix_ms`. Required: the composition
    /// that owns this store chooses the clock, so a test names commit times and
    /// production never falls back to the host clock silently.
    clock: Arc<dyn awaken_time::WallClock>,
}

impl std::fmt::Debug for MemoryCommitCoordinator {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("MemoryCommitCoordinator")
            .field("state", &self.state)
            .finish_non_exhaustive()
    }
}

impl MemoryCommitCoordinator {
    #[must_use]
    pub fn new(clock: Arc<dyn awaken_time::WallClock>) -> Self {
        Self {
            state: Arc::default(),
            clock,
        }
    }

    /// Snapshot of committed truth, for replay/projection assertions. A flattened
    /// view across every thread (in first-commit order); for a single-thread store
    /// — the common case for this reference and its fs consumer — it is exactly that
    /// thread's truth. Isolated per-thread reads go through the read ports.
    pub fn committed(&self) -> CommittedThread {
        self.state
            .lock()
            .map(|state| state.flatten())
            .unwrap_or_default()
    }

    /// Number of commits applied so far.
    pub fn commit_count(&self) -> u64 {
        self.state.lock().map(|state| state.sequence).unwrap_or(0)
    }

    /// The active awaiting ticket for a run, if it is currently awaiting.
    pub fn resume_ticket_for(&self, run_id: &RunId) -> Option<ResumeTicket> {
        self.state
            .lock()
            .ok()
            .and_then(|state| state.resume_tickets.get(run_id).cloned())
    }

    /// Inspect every ordinary-commit rejection before a durable adapter appends.
    /// The record is the next sequence in this snapshot, not a reservation:
    /// callers must serialize inspection, durable append, and application. The
    /// filesystem owner does so under its existing append/lifecycle locks.
    pub fn inspect_commit(&self, commit: &ThreadCommit) -> Result<CommitRecord, Error> {
        commit
            .validate()
            .map_err(|error| Error::Rejected(error.to_string()))?;
        let state = self
            .state
            .lock()
            .map_err(|_| Error::Rejected("commit store poisoned".to_string()))?;
        let append = prepare_append_locked(&state, commit)?;
        Ok(CommitRecord {
            sequence: append.sequence,
        })
    }

    /// Validate fresh append admission without applying it. Used by the
    /// filesystem adapter under its append lock so shape, existing receipt,
    /// canonical payload and append rejections all precede fsync.
    pub fn inspect_operation(
        &self,
        operation: &CommitOperation,
    ) -> Result<Option<CommitReceipt>, Error> {
        operation
            .commit
            .validate()
            .map_err(|error| Error::Rejected(error.to_string()))?;
        let state = self
            .state
            .lock()
            .map_err(|_| Error::Rejected("commit store poisoned".to_string()))?;
        match inspect_operation_locked(&state, operation, OperationOrigin::Fresh)? {
            OperationInspection::Replay(receipt) => Ok(Some(receipt)),
            OperationInspection::Append { .. } => Ok(None),
        }
    }
}

impl MemoryCommitCoordinator {
    pub async fn commit_at(
        &self,
        commit: ThreadCommit,
        committed_at_unix_ms: Option<u64>,
    ) -> Result<CommitRecord, Error> {
        commit
            .validate()
            .map_err(|e| Error::Rejected(e.to_string()))?;
        let mut state = self
            .state
            .lock()
            .map_err(|_| Error::Rejected("commit store poisoned".to_string()))?;
        let append = prepare_append_locked(&state, &commit)?;
        Ok(apply_commit_locked(
            &mut state,
            commit,
            committed_at_unix_ms,
            append,
        ))
    }
}

impl MemoryCommitCoordinator {
    /// Apply a newly supplied operation at its explicit time. Existing exact
    /// receipts retain their declaration semantics; a new append must match
    /// the original canonical payload hash before any state is applied.
    pub async fn commit_operation_at(
        &self,
        operation: CommitOperation,
        committed_at_unix_ms: Option<u64>,
    ) -> Result<CommitReceipt, Error> {
        self.apply_operation_at(operation, committed_at_unix_ms, OperationOrigin::Fresh)
            .await
    }

    async fn apply_operation_at(
        &self,
        operation: CommitOperation,
        committed_at_unix_ms: Option<u64>,
        origin: OperationOrigin,
    ) -> Result<CommitReceipt, Error> {
        operation
            .commit
            .validate()
            .map_err(|error| Error::Rejected(error.to_string()))?;
        let mut state = self
            .state
            .lock()
            .map_err(|_| Error::Rejected("commit store poisoned".to_string()))?;
        let (thread_version, append) = match inspect_operation_locked(&state, &operation, origin)? {
            OperationInspection::Replay(receipt) => return Ok(receipt),
            OperationInspection::Append {
                thread_version,
                append,
            } => (thread_version, append),
        };
        let operation_id = operation.operation_id;
        let payload_hash = operation.payload_hash;
        let commit = operation.commit;
        let thread_id = commit.thread_id.clone();
        let record = apply_commit_locked(&mut state, commit, committed_at_unix_ms, append);
        let receipt = applied_commit_receipt(
            operation_id.clone(),
            payload_hash.clone(),
            record.sequence,
            thread_version,
        );
        state
            .receipts
            .insert(operation_id, (thread_id, receipt.clone()));
        Ok(receipt)
    }
}

#[async_trait]
impl CommitCoordinator for MemoryCommitCoordinator {
    async fn commit(&self, commit: ThreadCommit) -> Result<CommitRecord, Error> {
        let committed_at = awaken_time::WallClockExt::now_ms(&*self.clock);
        self.commit_at(commit, Some(committed_at)).await
    }
}
#[async_trait]
impl OperationCoordinator for MemoryCommitCoordinator {
    async fn commit_operation(&self, operation: CommitOperation) -> Result<CommitReceipt, Error> {
        let committed_at = awaken_time::WallClockExt::now_ms(&*self.clock);
        self.commit_operation_at(operation, Some(committed_at))
            .await
    }
}

// Only the public fresh boundary and the empty construction role select this
// origin. It is never caller-controlled metadata or a mode on a live owner.
enum OperationOrigin {
    Fresh,
    StoredRecord,
}

enum OperationInspection {
    Replay(CommitReceipt),
    Append {
        thread_version: u64,
        append: AppendPlan,
    },
}

/// Values already checked before any append or in-memory mutation. This is
/// transient admission data, never another persisted sequence or receipt.
struct AppendPlan {
    sequence: u64,
    event_sequences: Vec<u64>,
}

fn inspect_operation_locked(
    state: &CommitState,
    operation: &CommitOperation,
    origin: OperationOrigin,
) -> Result<OperationInspection, Error> {
    require_commit_operation_identity(operation)
        .map_err(|error| Error::Rejected(error.to_string()))?;
    if let Some(receipt) = replay_commit_operation_receipt(
        operation,
        state
            .receipts
            .get(&operation.operation_id)
            .map(|(thread_id, receipt)| (thread_id, receipt)),
    )
    .map_err(|error| Error::Rejected(error.to_string()))?
    {
        return Ok(OperationInspection::Replay(receipt));
    }
    if matches!(origin, OperationOrigin::Fresh) {
        require_commit_operation_payload_hash(operation)
            .map_err(|error| Error::Rejected(error.to_string()))?;
    }
    let thread = state.threads.get(&operation.commit.thread_id);
    let current_thread_version = thread.map_or(0, |thread| thread.run_facts.len() as u64);
    let current_run_ordinal = thread.map_or(0, |thread| {
        thread
            .run_facts
            .iter()
            .filter(|fact| fact.run_id == operation.operation_id.run_id)
            .count() as u64
    });
    let thread_version =
        admit_commit_operation_append(operation, current_thread_version, current_run_ordinal)
            .map_err(|error| Error::Rejected(error.to_string()))?;
    let append = prepare_append_locked(state, &operation.commit)?;
    Ok(OperationInspection::Append {
        thread_version,
        append,
    })
}

fn validate_transition_locked(state: &CommitState, commit: &ThreadCommit) -> Result<(), Error> {
    let run_id = commit.run_id();
    if state
        .threads
        .get(&commit.thread_id)
        .and_then(|thread| {
            thread
                .run_facts
                .iter()
                .rev()
                .find(|fact| &fact.run_id == run_id)
        })
        .is_some_and(|fact| !fact.state.permits(&commit.run_state()))
    {
        return Err(Error::Rejected(format!(
            "run {} is already terminal; refusing post-terminal commit",
            run_id.0
        )));
    }
    Ok(())
}

fn prepare_append_locked(state: &CommitState, commit: &ThreadCommit) -> Result<AppendPlan, Error> {
    validate_transition_locked(state, commit)?;
    let next = state
        .sequence
        .checked_add(1)
        .ok_or_else(|| Error::Rejected("commit sequence overflow".to_string()))?;
    // Ordinary commits, new operations, and filesystem pre-fsync inspection all
    // use this same law. Exact operation replay returns its old receipt before
    // reaching append admission and consumes no future sequence/event capacity.
    let event_sequences = (0..commit.events.len())
        .map(|offset| {
            encode_run_lifecycle_cursor(next, offset)
                .map(|cursor| cursor.0)
                .map_err(|error| Error::Rejected(error.to_string()))
        })
        .collect::<Result<Vec<_>, _>>()?;
    Ok(AppendPlan {
        sequence: next,
        event_sequences,
    })
}

fn apply_commit_locked(
    state: &mut CommitState,
    commit: ThreadCommit,
    committed_at_unix_ms: Option<u64>,
    append: AppendPlan,
) -> CommitRecord {
    let AppendPlan {
        sequence: next,
        event_sequences,
    } = append;
    let run_id = commit.run_id().clone();
    let run_state = commit.run_state();
    let run_fact = commit.run_fact();
    let resume_ticket = commit.resume_ticket().cloned();

    match (&resume_ticket, &run_state) {
        (Some(ticket), RunState::Awaiting) => {
            state.resume_tickets.insert(run_id.clone(), ticket.clone());
        }
        _ => {
            state.resume_tickets.remove(&run_id);
        }
    }

    let thread_id = commit.thread_id.clone();
    if !state.threads.contains_key(&thread_id) {
        state.order.push(thread_id.clone());
    }
    state.last_commit_sequences.insert(thread_id.clone(), next);
    let thread = state.threads.entry(thread_id.clone()).or_default();
    thread.thread_id = Some(thread_id.clone());
    if let Some(at) = committed_at_unix_ms {
        thread.commit_timestamps.insert(next, at);
    }
    thread
        .message_commit_cursors
        .extend(std::iter::repeat_n(next, commit.messages.len()));
    thread.messages.extend(commit.messages);
    thread
        .state_commit_cursors
        .extend(std::iter::repeat_n(next, commit.state.len()));
    thread.state.extend(commit.state);
    for (draft, sequence) in commit.events.into_iter().zip(event_sequences) {
        thread.events.push(EventRecord {
            sequence,
            run_id: run_id.clone(),
            kind: draft.kind,
            payload: draft.payload,
        });
    }
    thread.run_facts.push(run_fact);
    let run_record = RunRecord {
        id: run_id.clone(),
        thread_id,
        state: run_state,
    };
    state.runs.insert(run_id, run_record.clone());
    thread.latest_run = Some(run_record);

    state.sequence = next;
    CommitRecord { sequence: next }
}

#[cfg(test)]
mod commit_admission_tests;

/// Committed thread truth is readable for resume through the contract read port:
/// the transcript and the active awaiting ticket, never the live sink (G1/G13).
impl CommittedThreadView for MemoryCommitCoordinator {
    fn committed_messages(&self, thread_id: &ThreadId) -> Vec<Message> {
        self.state
            .lock()
            .ok()
            .and_then(|state| state.threads.get(thread_id).map(|t| t.messages.clone()))
            .unwrap_or_default()
    }

    fn resume_ticket(&self, run_id: &RunId) -> Option<ResumeTicket> {
        self.resume_ticket_for(run_id)
    }

    fn open_wait_for_thread(&self, thread_id: &ThreadId) -> Option<(RunId, ResumeTicket)> {
        self.state.lock().ok().and_then(|state| {
            let latest = state.threads.get(thread_id)?.latest_run.as_ref()?;
            awaken_agent_contract::thread::read::committed_thread_view::select_open_wait(
                thread_id,
                Some(latest),
                state.resume_tickets.get(&latest.id),
            )
        })
    }

    fn run(&self, id: &RunId) -> Option<RunRecord> {
        let state = self.state.lock().ok()?;
        state.runs.get(id).cloned()
    }

    fn latest_run(&self, thread_id: &ThreadId) -> Option<RunRecord> {
        self.state.lock().ok().and_then(|state| {
            state
                .threads
                .get(thread_id)
                .and_then(|thread| thread.latest_run.clone())
        })
    }

    fn committed_state(
        &self,
        thread_id: &ThreadId,
    ) -> Vec<awaken_agent_contract::agent::state::Command> {
        self.state
            .lock()
            .ok()
            .and_then(|state| state.threads.get(thread_id).map(|t| t.state.clone()))
            .unwrap_or_default()
    }
}

/// The merged after-commit read repository (ADR-0039 D1): the run record and
/// committed-event reads, on top of [`CommittedThreadView`]. Reads derive from committed
/// facts, so a fresh reader over the same state resumes correctly (ADR-0039 D4).
#[async_trait]
impl CheckpointReader for MemoryCommitCoordinator {
    async fn list_events(
        &self,
        scope: &EventScope,
        from: Option<u64>,
        limit: usize,
    ) -> Result<Vec<EventRecord>, String> {
        let after = from.unwrap_or(0);
        if limit == 0 {
            return Ok(Vec::new());
        }
        let state = match self.state.lock() {
            Ok(state) => state,
            Err(_) => return Err("commit store poisoned".to_owned()),
        };
        match scope {
            EventScope::Thread(tid) => {
                // Within one thread, events are appended in strictly increasing sequence order.
                let Some(thread) = state.threads.get(tid) else {
                    return Ok(Vec::new());
                };
                let start = thread.events.partition_point(|e| e.sequence <= after);
                let end = (start.saturating_add(limit)).min(thread.events.len());
                Ok(thread.events[start..end].to_vec())
            }
            EventScope::Run(run_id) => {
                if let Some(record) = state.runs.get(run_id)
                    && let Some(thread) = state.threads.get(&record.thread_id)
                {
                    let start = thread.events.partition_point(|e| e.sequence <= after);
                    return Ok(thread.events[start..]
                        .iter()
                        .filter(|event| &event.run_id == run_id)
                        .take(limit)
                        .cloned()
                        .collect());
                }
                let mut events: Vec<EventRecord> = state
                    .order
                    .iter()
                    .filter_map(|tid| state.threads.get(tid))
                    .flat_map(|thread| {
                        let start = thread.events.partition_point(|e| e.sequence <= after);
                        thread.events[start..]
                            .iter()
                            .filter(|event| &event.run_id == run_id)
                            .cloned()
                    })
                    .collect();
                events.sort_by_key(|event| event.sequence);
                events.truncate(limit);
                Ok(events)
            }
            EventScope::All => {
                let mut events: Vec<EventRecord> = state
                    .order
                    .iter()
                    .filter_map(|tid| state.threads.get(tid))
                    .flat_map(|thread| {
                        let start = thread.events.partition_point(|e| e.sequence <= after);
                        let end = (start.saturating_add(limit)).min(thread.events.len());
                        thread.events[start..end].iter().cloned()
                    })
                    .collect();
                events.sort_by_key(|event| event.sequence);
                events.truncate(limit);
                Ok(events)
            }
        }
    }
}

impl MemoryCommitCoordinator {
    fn snapshot_locked(
        state: &CommitState,
        thread_id: &ThreadId,
        claimed_run_id: &RunId,
    ) -> (RunRecoverySnapshot, u64) {
        let thread = state.threads.get(thread_id);
        let mut runs: Vec<RunRecord> = Vec::new();
        if let Some(thread) = thread {
            let mut run_index: HashMap<&RunId, usize> = HashMap::new();
            for fact in &thread.run_facts {
                if let Some(&idx) = run_index.get(&fact.run_id) {
                    runs[idx].state = fact.state.clone();
                } else {
                    run_index.insert(&fact.run_id, runs.len());
                    runs.push(RunRecord {
                        id: fact.run_id.clone(),
                        thread_id: thread_id.clone(),
                        state: fact.state.clone(),
                    });
                }
            }
        }
        let messages = thread
            .map(|thread| thread.messages.clone())
            .unwrap_or_default();
        let message_commit_cursors = thread
            .map(|thread| thread.message_commit_cursors.clone())
            .unwrap_or_default();
        let committed_state = thread
            .map(|thread| thread.state.clone())
            .unwrap_or_default();
        let state_commit_cursors = thread
            .map(|thread| thread.state_commit_cursors.clone())
            .unwrap_or_default();
        let events = thread
            .map(|thread| thread.events.clone())
            .unwrap_or_default();
        let thread_version = thread
            .map(|thread| thread.run_facts.len() as u64)
            .unwrap_or(0);
        let next_commit_ordinal = thread
            .map(|thread| {
                thread
                    .run_facts
                    .iter()
                    .filter(|fact| &fact.run_id == claimed_run_id)
                    .count() as u64
            })
            .unwrap_or(0);
        let mut resume_tickets: Vec<RunResumeTicket> = state
            .resume_tickets
            .iter()
            .filter(|(_, ticket)| &ticket.thread_id == thread_id)
            .map(|(run_id, ticket)| RunResumeTicket {
                run_id: run_id.clone(),
                ticket: ticket.clone(),
            })
            .collect();
        resume_tickets.sort_by(|left, right| left.run_id.0.cmp(&right.run_id.0));
        let last_commit = state
            .last_commit_sequences
            .get(thread_id)
            .copied()
            .unwrap_or(0);
        (
            RunRecoverySnapshot {
                commit_timestamps: thread
                    .map(|thread| thread.commit_timestamps.clone())
                    .unwrap_or_default(),
                thread_id: thread_id.clone(),
                claimed_run_id: claimed_run_id.clone(),
                runs,
                latest_run_id: thread
                    .and_then(|thread| thread.latest_run.as_ref().map(|run| run.id.clone())),
                messages,
                message_commit_cursors,
                state: committed_state,
                state_commit_cursors,
                events,
                resume_tickets,
                thread_version,
                store_cursor: state.sequence,
                next_commit_ordinal,
            },
            last_commit,
        )
    }
}

#[async_trait]
impl RunRecoverySource for MemoryCommitCoordinator {
    async fn recovery_snapshot(
        &self,
        thread_id: &ThreadId,
        claimed_run_id: &RunId,
    ) -> Result<RunRecoverySnapshot, RecoveryError> {
        let state = self
            .state
            .lock()
            .map_err(|_| RecoveryError::Rejected("commit store poisoned".to_string()))?;
        Ok(Self::snapshot_locked(&state, thread_id, claimed_run_id).0)
    }

    async fn load_recovery(
        &self,
        _session_thread_id: &ThreadId,
        thread_id: &ThreadId,
        claimed_run_id: &RunId,
        cached: Option<awaken_agent_contract::thread::read::recovery::ThreadPrefixRef>,
    ) -> Result<awaken_agent_contract::thread::read::recovery::LoadedRunRecovery, RecoveryError>
    {
        use awaken_agent_contract::thread::read::recovery::{
            LoadedRunRecovery, ReusedRunRecovery, ThreadPrefixRef,
        };
        let state = self
            .state
            .lock()
            .map_err(|_| RecoveryError::Rejected("commit store poisoned".to_string()))?;
        if let Some(cached_prefix) = cached {
            let thread = state.threads.get(thread_id);
            let observed = ThreadPrefixRef {
                last_commit: state
                    .last_commit_sequences
                    .get(thread_id)
                    .copied()
                    .unwrap_or(0),
                thread_version: thread
                    .map(|thread| thread.run_facts.len() as u64)
                    .unwrap_or(0),
            };
            if observed == cached_prefix {
                let next_commit_ordinal = thread
                    .map(|thread| {
                        thread
                            .run_facts
                            .iter()
                            .filter(|fact| &fact.run_id == claimed_run_id)
                            .count() as u64
                    })
                    .unwrap_or(0);
                let mut resume_tickets: Vec<RunResumeTicket> = state
                    .resume_tickets
                    .iter()
                    .filter(|(_, ticket)| &ticket.thread_id == thread_id)
                    .map(|(run_id, ticket)| RunResumeTicket {
                        run_id: run_id.clone(),
                        ticket: ticket.clone(),
                    })
                    .collect();
                resume_tickets.sort_by(|left, right| left.run_id.0.cmp(&right.run_id.0));
                return Ok(LoadedRunRecovery::Reuse {
                    reused: ReusedRunRecovery {
                        prefix: observed,
                        thread_id: thread_id.clone(),
                        run_id: claimed_run_id.clone(),
                        store_cursor: state.sequence,
                        next_commit_ordinal,
                        resume_tickets,
                    },
                });
            }
        }
        let (snapshot, last_commit) = Self::snapshot_locked(&state, thread_id, claimed_run_id);
        let prefix = ThreadPrefixRef {
            last_commit,
            thread_version: snapshot.thread_version,
        };
        Ok(LoadedRunRecovery::Full {
            prefix: Some(prefix),
            snapshot: Box::new(snapshot),
        })
    }
}

/// In-memory live stream sink. Records emitted events in order so tests can
/// assert live ordering independently of committed truth.
#[derive(Debug, Default, Clone)]
pub struct MemoryStreamSink {
    observations: Arc<LeafLock<Vec<StreamObservation>>>,
}

impl MemoryStreamSink {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn events(&self) -> Vec<StreamEvent> {
        self.observations
            .lock()
            .iter()
            .map(|observation| observation.event.clone())
            .collect()
    }

    /// Recorded live deliveries, including optional Runtime coordinates.
    pub fn observations(&self) -> Vec<StreamObservation> {
        self.observations.lock().clone()
    }
}

#[async_trait]
impl StreamSink for MemoryStreamSink {
    async fn send(&self, event: StreamEvent) -> Result<(), SinkError> {
        self.send_observation(event.into()).await
    }

    async fn send_observation(&self, observation: StreamObservation) -> Result<(), SinkError> {
        self.observations.lock().push(observation);
        Ok(())
    }
}

/// Rebuild the materialized [`StateStore`] from committed state commands, proving
/// state replay derives from durable truth and not the live store (G1/G13).
pub fn replay_state(committed: &CommittedThread) -> awaken_agent_contract::agent::state::Store {
    awaken_agent_contract::agent::state::Store::rebuild(&committed.state)
}

/// Reconstruct the latest run [`RunState`] from committed facts (not live events),
/// proving replay reads durable truth (G1).
pub fn replay_latest_state(committed: &CommittedThread, run_id: &RunId) -> Option<RunState> {
    committed
        .run_facts
        .iter()
        .rev()
        .find(|fact| &fact.run_id == run_id)
        .map(|fact| fact.state.clone())
}

/// In-memory [`StreamCheckpointStore`]: a `run_id`-keyed map of interrupted-stream
/// partials. Durable only within one process, so it recovers an interrupted step
/// across an in-process worker restart but not a process crash — a durable
/// backend (e.g. `awaken-store-fs`) is required for cross-process resume. Useful
/// as the default for a single long-lived process and as a test double.
#[derive(Debug, Default)]
pub struct MemoryStreamCheckpointStore {
    checkpoints: LeafLock<HashMap<String, StreamCheckpoint>>,
}

impl MemoryStreamCheckpointStore {
    pub fn new() -> Self {
        Self::default()
    }
}

#[async_trait]
impl StreamCheckpointStore for MemoryStreamCheckpointStore {
    async fn get(&self, run_id: &str) -> Observed<StreamCheckpoint> {
        match self.checkpoints.lock().get(run_id) {
            Some(checkpoint) => Observed::Present(checkpoint.clone()),
            None => Observed::Absent,
        }
    }

    async fn put(&self, checkpoint: StreamCheckpoint) -> Result<(), StreamCheckpointError> {
        self.checkpoints
            .lock()
            .insert(checkpoint.run_id.clone(), checkpoint);
        Ok(())
    }

    async fn delete(&self, run_id: &str) -> Result<(), StreamCheckpointError> {
        self.checkpoints.lock().remove(run_id);
        Ok(())
    }
}
