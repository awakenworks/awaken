//! The coordinated Session Runtime fake the Managed adapter's protocol tests
//! drive.

use awaken_session_execution_contract::SessionRuns;
use awaken_session_execution_contract::{
    SessionCoordinationReads as _, StreamingRuns as _, ThreadReads as _,
};

use crate::committed_audit::lifecycle_audit_records;
use crate::projection_completion::{complete_session_projection_init, observe_realization_request};

use awaken_tool_contract::tool_batch::ToolBatch;

/// Shared integration-test Runtime for the canonical asynchronous coordination
/// path. It exposes one real child Thread and appends one ordinary child Run per
/// accepted primary Run; no `DelegatedRun` hint or child-named store participates.
#[derive(Clone)]
pub struct CoordinatedRuntimeFake {
    completed_user_dispatches: std::sync::Arc<
        awaken_sync::LeafLock<Vec<awaken_session_execution_contract::SessionAgentBoundaryCommand>>,
    >,
    runs: std::sync::Arc<std::sync::atomic::AtomicU64>,
    reserved_user_runs: std::sync::Arc<
        awaken_sync::LeafLock<
            std::collections::HashMap<String, awaken_session_execution_contract::AdmitSessionRun>,
        >,
    >,
    user_run_states: std::sync::Arc<
        awaken_sync::LeafLock<
            std::collections::HashMap<String, awaken_agent_contract::agent::run::RunState>,
        >,
    >,
    user_run_outcomes: std::sync::Arc<
        awaken_sync::LeafLock<
            std::collections::HashMap<String, awaken_runtime_contract::runs::StepOutcome>,
        >,
    >,
    root_messages:
        std::sync::Arc<awaken_sync::LeafLock<Vec<awaken_agent_contract::agent::message::Message>>>,
    root_message_cursors: std::sync::Arc<awaken_sync::LeafLock<Vec<u64>>>,
    child_messages:
        std::sync::Arc<awaken_sync::LeafLock<Vec<awaken_agent_contract::agent::message::Message>>>,
    child_message_cursors: std::sync::Arc<awaken_sync::LeafLock<Vec<u64>>>,
    coordination_operation_id: std::sync::Arc<awaken_sync::LeafLock<Option<String>>>,
    lifecycle: std::sync::Arc<awaken_sync::LeafLock<Vec<awaken_agent_contract::RunLifecycleEvent>>>,
    interrupts: std::sync::Arc<awaken_sync::LeafLock<Vec<String>>>,
    rejected_interrupt: std::sync::Arc<awaken_sync::LeafLock<Option<String>>>,
    disposition_by_thread: std::sync::Arc<
        awaken_sync::LeafLock<
            std::collections::HashMap<(String, String), awaken_agent_contract::ThreadDisposition>,
        >,
    >,
    disposition_commit_cursors:
        std::sync::Arc<awaken_sync::LeafLock<std::collections::HashMap<(String, String), u64>>>,
    archive_commits: std::sync::Arc<awaken_sync::LeafLock<Vec<(String, String)>>>,
    reject_archive: std::sync::Arc<std::sync::atomic::AtomicBool>,
    defer_child_completion: std::sync::Arc<std::sync::atomic::AtomicBool>,
    defer_next_child_opening: std::sync::Arc<std::sync::atomic::AtomicBool>,
    deferred_child_opening:
        std::sync::Arc<awaken_sync::LeafLock<Option<awaken_agent_contract::RunLifecycleEvent>>>,
    hold_next_user_run_activation: std::sync::Arc<std::sync::atomic::AtomicBool>,
    user_run_activation_entered: std::sync::Arc<tokio::sync::Notify>,
    user_run_activation_release: std::sync::Arc<tokio::sync::Notify>,
    live: std::sync::Arc<
        tokio::sync::broadcast::Sender<awaken_agent_contract::stream::event::Observation>,
    >,
    live_subscribed: std::sync::Arc<tokio::sync::Notify>,
    live_delivered: std::sync::Arc<tokio::sync::Semaphore>,
}

struct FakeLiveSubscription {
    receiver: tokio::sync::broadcast::Receiver<awaken_agent_contract::stream::event::Observation>,
    delivered: std::sync::Arc<tokio::sync::Semaphore>,
}

#[async_trait::async_trait]
impl awaken_session_execution_contract::SessionThreadLiveSubscription for FakeLiveSubscription {
    async fn recv(
        &mut self,
    ) -> Result<
        Option<awaken_session_execution_contract::ThreadLiveObservation>,
        awaken_runtime_contract::runs::RunError,
    > {
        loop {
            match self.receiver.recv().await {
                Ok(observation) => {
                    self.delivered.add_permits(1);
                    return Ok(Some(
                        awaken_session_execution_contract::ThreadLiveObservation {
                            observation,
                            epoch: None,
                        },
                    ));
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                Err(tokio::sync::broadcast::error::RecvError::Closed) => return Ok(None),
            }
        }
    }
}

impl Default for CoordinatedRuntimeFake {
    fn default() -> Self {
        Self {
            completed_user_dispatches: Default::default(),
            runs: Default::default(),
            reserved_user_runs: Default::default(),
            user_run_states: Default::default(),
            user_run_outcomes: Default::default(),
            root_messages: Default::default(),
            root_message_cursors: Default::default(),
            child_messages: Default::default(),
            child_message_cursors: Default::default(),
            coordination_operation_id: Default::default(),
            lifecycle: Default::default(),
            interrupts: Default::default(),
            rejected_interrupt: Default::default(),
            disposition_by_thread: Default::default(),
            disposition_commit_cursors: Default::default(),
            archive_commits: Default::default(),
            reject_archive: Default::default(),
            defer_child_completion: Default::default(),
            defer_next_child_opening: Default::default(),
            deferred_child_opening: Default::default(),
            hold_next_user_run_activation: Default::default(),
            user_run_activation_entered: Default::default(),
            user_run_activation_release: Default::default(),
            live: std::sync::Arc::new(tokio::sync::broadcast::channel(32).0),
            live_subscribed: Default::default(),
            live_delivered: std::sync::Arc::new(tokio::sync::Semaphore::new(0)),
        }
    }
}

impl CoordinatedRuntimeFake {
    fn committed_usage(thread_id: &str) -> awaken_agent_contract::thread::usage::ThreadUsage {
        let mut usage = awaken_agent_contract::thread::usage::ThreadUsage::default();
        usage.record(
            "test-model",
            awaken_agent_contract::audit::model_request::TokenUsage {
                prompt_tokens: if thread_id == Self::CHILD_THREAD_ID {
                    5
                } else {
                    10
                },
                ..Default::default()
            },
        );
        usage
    }
    pub const CHILD_THREAD_ID: &'static str = "sthr_projection_child";

    fn receipt() -> awaken_agent_contract::agent::content::ContentBlock {
        awaken_agent_contract::agent::content::ContentBlock::text(
            serde_json::json!({
                "accepted": true,
                "session_thread_id": Self::CHILD_THREAD_ID,
            })
            .to_string(),
        )
    }

    /// Drain the exact physical-partition interrupt calls observed by the fake.
    /// Child entries include both parent and logical child identities so tests
    /// cannot accidentally pass when an adapter opens a child-named partition.
    pub fn take_interrupts(&self) -> Vec<String> {
        std::mem::take(&mut *self.interrupts.lock())
    }

    /// Exact activation coordinates for explicit simulated post-Dispatch
    /// delivery. Terminal transcript projection cannot manufacture this fence.
    pub fn completed_user_dispatches(
        &self,
    ) -> std::sync::Arc<
        awaken_sync::LeafLock<Vec<awaken_session_execution_contract::SessionAgentBoundaryCommand>>,
    > {
        self.completed_user_dispatches.clone()
    }

    /// Reject one exact physical interrupt target while continuing to record
    /// every call. This models a partial fan-out failure without inventing a
    /// second interrupt implementation in protocol tests.
    pub fn reject_interrupt(&self, target: Option<String>) {
        *self.rejected_interrupt.lock() = target;
    }

    /// Return the durable archive transitions observed by the fake. Retries of
    /// an already-Archived child do not add a second transition.
    pub fn archive_commits(&self) -> Vec<(String, String)> {
        self.archive_commits.lock().clone()
    }

    pub fn reject_archive(&self, reject: bool) {
        self.reject_archive
            .store(reject, std::sync::atomic::Ordering::SeqCst);
    }

    /// Hold the child at Running so an HTTP Thread stream can attach before the
    /// fake publishes live deltas and the terminal commit.
    pub fn defer_child_completion(&self) {
        self.defer_child_completion
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }

    /// Hold only the next child's Running commit while the accepted parent
    /// send and root boundary remain committed. The later opening receives the
    /// next global source cursor, never a retroactive cursor in the prefix.
    pub fn defer_next_child_opening(&self) {
        self.defer_next_child_opening
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }

    pub fn commit_deferred_child_opening(&self) {
        let mut opening = self
            .deferred_child_opening
            .lock()
            .take()
            .expect("one deferred child Running commit");
        let root_cursor = self
            .root_message_cursors
            .lock()
            .iter()
            .copied()
            .max()
            .unwrap_or_default();
        let child_cursor = self
            .child_message_cursors
            .lock()
            .iter()
            .copied()
            .max()
            .unwrap_or_default();
        let mut lifecycle = self.lifecycle.lock();
        let source_cursor = lifecycle
            .iter()
            .map(|event| event.source_commit_cursor)
            .chain([root_cursor, child_cursor])
            .max()
            .unwrap_or_default()
            + 1;
        opening.source_commit_cursor = source_cursor;
        opening.cursor = awaken_agent_contract::encode_run_lifecycle_cursor(source_cursor, 0)
            .expect("deferred child cursor fits Runtime encoding");
        lifecycle.push(opening);
    }

    /// Pause the next canonical User Run activation after its Session activity
    /// receipt is durable, without replacing reservation, execution, or Run
    /// recovery. This one-shot gate exists only to observe that exact boundary.
    pub fn hold_next_user_run_activation(&self) {
        self.hold_next_user_run_activation
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }

    pub async fn wait_for_user_run_activation(&self) {
        self.user_run_activation_entered.notified().await;
    }

    pub fn release_user_run_activation(&self) {
        self.user_run_activation_release.notify_one();
    }

    pub async fn wait_for_live_subscription(&self) {
        self.live_subscribed.notified().await;
    }

    pub async fn wait_for_live_deliveries(&self, count: u32) {
        tokio::time::timeout(
            std::time::Duration::from_secs(30),
            self.live_delivered.acquire_many(count),
        )
        .await
        .expect("SSE consumed the queued observations")
        .unwrap()
        .forget();
    }

    fn current_child_response(&self) -> (awaken_agent_contract::agent::run::Id, usize) {
        let run_ordinal = self.runs.load(std::sync::atomic::Ordering::SeqCst);
        let run_id = awaken_agent_contract::agent::run::Id(format!("coord-run-{run_ordinal}"));
        let step = self
            .child_messages
            .lock()
            .iter()
            .filter_map(|message| message.id.assistant_step_of(&run_id))
            .max()
            .map_or(0, |step| step + 1);
        (run_id, step)
    }

    pub fn publish_child_live_text(&self, text: &str) {
        let (run_id, step) = self.current_child_response();
        let _ = self.live.send(
            awaken_agent_contract::stream::event::Observation::assistant_delta(
                run_id,
                awaken_agent_contract::agent::thread::Id(Self::CHILD_THREAD_ID.into()),
                step,
                0,
                awaken_agent_contract::event::AgentEvent::Delta(
                    awaken_agent_contract::event::Delta::TextDelta { delta: text.into() },
                ),
            ),
        );
    }

    pub fn publish_root_live_text(&self, session_id: &str, text: &str) {
        let _ = self.live.send(
            awaken_agent_contract::stream::event::Observation::assistant_delta(
                awaken_agent_contract::agent::run::Id("root-live-run".into()),
                awaken_agent_contract::agent::thread::Id(session_id.into()),
                0,
                0,
                awaken_agent_contract::event::AgentEvent::Delta(
                    awaken_agent_contract::event::Delta::TextDelta { delta: text.into() },
                ),
            ),
        );
    }

    /// Deliver an explicitly retained observation after a competing commit.
    pub fn publish_live_observation(
        &self,
        observation: awaken_agent_contract::stream::event::Observation,
    ) {
        let _ = self.live.send(observation);
    }

    pub fn publish_child_live_reasoning(&self, text: &str) {
        let (run_id, step) = self.current_child_response();
        let _ = self.live.send(
            awaken_agent_contract::stream::event::Observation::assistant_delta(
                run_id,
                awaken_agent_contract::agent::thread::Id(Self::CHILD_THREAD_ID.into()),
                step,
                0,
                awaken_agent_contract::event::AgentEvent::Delta(
                    awaken_agent_contract::event::Delta::ReasoningDelta { delta: text.into() },
                ),
            ),
        );
    }

    pub fn publish_child_live_tool(&self) {
        let (run_id, step) = self.current_child_response();
        let _ = self.live.send(
            awaken_agent_contract::stream::event::Observation::assistant_delta(
                run_id,
                awaken_agent_contract::agent::thread::Id(Self::CHILD_THREAD_ID.into()),
                step,
                0,
                awaken_agent_contract::event::AgentEvent::Delta(
                    awaken_agent_contract::event::Delta::ToolCallDelta {
                        id: "ordinary-proof".into(),
                        name: "read".into(),
                        args_delta: "{}".into(),
                    },
                ),
            ),
        );
    }

    pub fn commit_child_ordinary_message(&self, text: &str) {
        use awaken_agent_contract::agent::content::ContentBlock;
        use awaken_agent_contract::agent::message::{Id as MessageId, Message, Role};
        let (run_id, step) = self.current_child_response();
        let run_ordinal = self.runs.load(std::sync::atomic::Ordering::SeqCst);
        // The deferred parent Run already committed its terminal at base+3.
        // The shared ThreadCommit partition gives this later child Message the
        // next cursor; reusing base+3 would retroactively insert a fact before
        // a Session event that was already listable.
        let source_commit_cursor = run_ordinal.saturating_sub(1) * 4 + 4;
        let mut messages = self.child_messages.lock();
        let mut cursors = self.child_message_cursors.lock();
        messages.push(Message::new(
            MessageId::assistant(&run_id, step),
            Role::Assistant,
            vec![
                ContentBlock::text(text),
                ContentBlock::tool_use(
                    "ordinary-proof",
                    "read",
                    serde_json::json!({"path":"docs"}),
                ),
            ],
        ));
        cursors.push(source_commit_cursor);
    }

    pub fn complete_deferred_child(
        &self,
        text: &str,
        admission: awaken_session_execution_contract::SessionRunActivityAdmission,
    ) -> awaken_session_contract::SessionRuntimeIntervalObservation {
        use awaken_agent_contract::agent::message::{Id as MessageId, Message, Role};
        use awaken_agent_contract::agent::run::{EndCause, RunState};
        let run_ordinal = self.runs.load(std::sync::atomic::Ordering::SeqCst);
        let base = run_ordinal.saturating_sub(1) * 4;
        let (run_id, step) = self.current_child_response();
        let awaken_session_execution_contract::SessionRunActivityAdmission::Admitted {
            session_activity_epoch,
        } = admission
        else {
            panic!("deferred child requires the committed activity receipt");
        };
        let source_commit_cursor = base + 5;
        let observation = awaken_session_contract::SessionRuntimeIntervalObservation {
            activity_epoch: session_activity_epoch,
            thread_id: awaken_agent_contract::agent::thread::Id(Self::CHILD_THREAD_ID.into()),
            run_id: run_id.clone(),
            lifecycle_cursor: awaken_agent_contract::encode_run_lifecycle_cursor(
                source_commit_cursor,
                0,
            )
            .unwrap(),
            source_commit_cursor,
        };
        {
            let mut messages = self.child_messages.lock();
            let mut cursors = self.child_message_cursors.lock();
            messages.push(Message::text(
                MessageId::assistant(&run_id, step),
                Role::Assistant,
                text,
            ));
            cursors.push(source_commit_cursor);
        }
        self.lifecycle
            .lock()
            .push(awaken_agent_contract::RunLifecycleEvent {
                cursor: observation.lifecycle_cursor,
                source_commit_cursor,
                thread_id: awaken_agent_contract::agent::thread::Id(Self::CHILD_THREAD_ID.into()),
                run_id,
                kind: awaken_agent_contract::RunLifecycleEventKind::Completed,
                state: RunState::Ended(EndCause::NaturalEnd),
                await_reason: None,
            });
        observation
    }
}

#[async_trait::async_trait]
impl awaken_session_execution_contract::SessionRuns for CoordinatedRuntimeFake {
    async fn run(
        &self,
        _agent: &str,
        thread: &str,
        _content: Vec<awaken_agent_contract::agent::content::ContentBlock>,
    ) -> Result<awaken_runtime_contract::runs::StepOutcome, awaken_runtime_contract::runs::RunError>
    {
        use awaken_agent_contract::agent::content::ContentBlock;
        use awaken_agent_contract::agent::message::{Id as MessageId, Message, Role};
        use awaken_agent_contract::agent::run::{EndCause, Id as RunId, RunState};

        let run_ordinal = self.runs.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
        let base = (run_ordinal - 1) * 4;
        let (root_run_id, synthetic_root_lifecycle) = {
            let mut lifecycle = self.lifecycle.lock();
            if let Some(root) = lifecycle
                .iter()
                .find(|event| event.thread_id.0 == thread && event.source_commit_cursor == base + 1)
            {
                (root.run_id.clone(), false)
            } else {
                let root_run_id = RunId(format!("coord-root-{run_ordinal}"));
                lifecycle.push(awaken_agent_contract::RunLifecycleEvent {
                    cursor: awaken_agent_contract::encode_run_lifecycle_cursor(base + 1, 0)
                        .unwrap(),
                    source_commit_cursor: base + 1,
                    thread_id: awaken_agent_contract::agent::thread::Id(thread.into()),
                    run_id: root_run_id.clone(),
                    kind: awaken_agent_contract::RunLifecycleEventKind::Running,
                    state: RunState::Running,
                    await_reason: None,
                });
                (root_run_id, true)
            }
        };
        let call_id = format!("send-{run_ordinal}");
        let target = if run_ordinal == 1 {
            serde_json::json!({"agent_id":"researcher","message":"find the docs"})
        } else {
            serde_json::json!({
                "session_thread_id": Self::CHILD_THREAD_ID,
                "message":"verify them",
            })
        };
        let delta = vec![
            Message::new(
                MessageId::assistant(&root_run_id, 0),
                Role::Assistant,
                vec![
                    ContentBlock::text(format!("coordinating {run_ordinal}")),
                    ContentBlock::ToolUse {
                        id: call_id.clone(),
                        name: awaken_managed_session_events::SEND_MESSAGE_TOOL_ID.into(),
                        input: target,
                    },
                ],
            ),
            Message::new(
                MessageId::tool_result(&call_id),
                Role::Tool,
                vec![ContentBlock::ToolResult {
                    tool_use_id: call_id.clone(),
                    content: vec![Self::receipt()],
                    is_error: false,
                }],
            ),
        ];
        {
            let mut messages = self.root_messages.lock();
            let mut cursors = self.root_message_cursors.lock();
            messages.extend(delta.clone());
            cursors.extend([base + 1, base + 1]);
        }
        self.coordination_operation_id
            .lock()
            .get_or_insert_with(|| ToolBatch::operation_id_for_step(&root_run_id, 0, &call_id));
        let run_id = RunId(format!("coord-run-{run_ordinal}"));
        let running = awaken_agent_contract::RunLifecycleEvent {
            cursor: awaken_agent_contract::encode_run_lifecycle_cursor(base + 2, 0).unwrap(),
            source_commit_cursor: base + 2,
            thread_id: awaken_agent_contract::agent::thread::Id(Self::CHILD_THREAD_ID.into()),
            run_id: run_id.clone(),
            kind: awaken_agent_contract::RunLifecycleEventKind::Running,
            state: RunState::Running,
            await_reason: None,
        };
        if self
            .defer_next_child_opening
            .swap(false, std::sync::atomic::Ordering::SeqCst)
        {
            let replaced = self.deferred_child_opening.lock().replace(running);
            assert!(replaced.is_none(), "only one deferred child opening");
        } else {
            self.lifecycle.lock().push(running);
        }
        if !self
            .defer_child_completion
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            {
                let mut messages = self.child_messages.lock();
                let mut cursors = self.child_message_cursors.lock();
                messages.push(Message::new(
                    MessageId::assistant(&run_id, 0),
                    Role::Assistant,
                    vec![
                        // DeepSeek and other reasoning providers commit this alongside
                        // the public answer. Managed message projection must retain it
                        // in Thread truth without leaking it into a cross-Thread wire.
                        ContentBlock::thinking("private child reasoning"),
                        ContentBlock::text(if run_ordinal == 1 {
                            "here are the docs"
                        } else {
                            "the docs are verified"
                        }),
                    ],
                ));
                cursors.push(base + 3);
            }
            self.lifecycle
                .lock()
                .push(awaken_agent_contract::RunLifecycleEvent {
                    cursor: awaken_agent_contract::encode_run_lifecycle_cursor(base + 3, 0)
                        .unwrap(),
                    source_commit_cursor: base + 3,
                    thread_id: awaken_agent_contract::agent::thread::Id(
                        Self::CHILD_THREAD_ID.into(),
                    ),
                    run_id,
                    kind: awaken_agent_contract::RunLifecycleEventKind::Completed,
                    state: RunState::Ended(EndCause::NaturalEnd),
                    await_reason: None,
                });
        }
        if synthetic_root_lifecycle {
            let root_terminal_cursor = if self
                .defer_child_completion
                .load(std::sync::atomic::Ordering::SeqCst)
            {
                base + 3
            } else {
                base + 4
            };
            self.lifecycle
                .lock()
                .push(awaken_agent_contract::RunLifecycleEvent {
                    cursor: awaken_agent_contract::encode_run_lifecycle_cursor(
                        root_terminal_cursor,
                        0,
                    )
                    .unwrap(),
                    source_commit_cursor: root_terminal_cursor,
                    thread_id: awaken_agent_contract::agent::thread::Id(thread.into()),
                    run_id: root_run_id,
                    kind: awaken_agent_contract::RunLifecycleEventKind::Completed,
                    state: RunState::Ended(EndCause::NaturalEnd),
                    await_reason: None,
                });
        }
        Ok(awaken_runtime_contract::runs::StepOutcome::ended(
            delta,
            EndCause::NaturalEnd,
        ))
    }

    async fn resume(
        &self,
        _thread: &str,
        _tool_use_id: &str,
        _decision: awaken_agent_contract::agent::awaiting::PermissionDecision,
    ) -> Result<awaken_runtime_contract::runs::StepOutcome, awaken_runtime_contract::runs::RunError>
    {
        unreachable!()
    }

    async fn resume_custom(
        &self,
        _thread: &str,
        _tool_use_id: &str,
        _content: Vec<awaken_agent_contract::agent::content::ContentBlock>,
        _is_error: bool,
    ) -> Result<awaken_runtime_contract::runs::StepOutcome, awaken_runtime_contract::runs::RunError>
    {
        unreachable!()
    }

    fn model(&self) -> String {
        "test-model".into()
    }
}

awaken_session_execution_contract::neutral_role!(EnvironmentRuntime for CoordinatedRuntimeFake);

awaken_session_execution_contract::neutral_role!(TerminalCleanup for CoordinatedRuntimeFake);

awaken_session_execution_contract::neutral_role!(LiveInboxAccess for CoordinatedRuntimeFake);

#[async_trait::async_trait]
impl awaken_session_execution_contract::RealizationRuntime for CoordinatedRuntimeFake {
    async fn bind_run_free_realization_driver(
        &self,
        permit: awaken_session_execution_contract::SessionRealizationPermit,
    ) -> Result<
        awaken_session_execution_contract::SessionRealizationPermit,
        awaken_runtime_contract::runs::RunError,
    > {
        Ok(permit)
    }

    fn observe_realization_request(
        &self,
    ) -> Result<
        awaken_lease_contract::authority::AuthorityProofStarted,
        awaken_runtime_contract::runs::RunError,
    > {
        observe_realization_request()
    }

    // Former `awaken_session_execution_contract::SessionRuntime` default, kept verbatim: this implementation never
    // answered this role method with anything but the refusal below.
    /// Reconcile the existing Runtime projections through the given Control
    /// owner. Local and Worker deployment use one slot-based selection and
    /// physical-cutoff refresh algorithm; no durable Session rescan is implied.
    async fn renew_session_realization_projections(
        &self,
        control: &dyn awaken_session_execution_contract::SessionRealizationControl,
        owner: &str,
        runtime_incarnation: &str,
        timing: awaken_lease_contract::authority::AuthorityLeaseTiming,
    ) -> Result<usize, awaken_runtime_contract::runs::RunError> {
        awaken_session_execution_contract::NeutralRuntime
            .renew_session_realization_projections(control, owner, runtime_incarnation, timing)
            .await
    }

    async fn install_session_projection(
        &self,
        thread: &str,
        projection: awaken_session_execution_contract::FrozenSessionProjection,
        mode: awaken_session_execution_contract::SessionProjectionInstallMode,
    ) -> Result<(), awaken_session_execution_contract::SessionRealizationEffectFailure> {
        complete_session_projection_init(thread, &projection, &mode)?;
        Ok(())
    }

    // Former `awaken_session_execution_contract::SessionRuntime` default, kept verbatim: this implementation never
    // answered this role method with anything but the refusal below.
    /// Install a monotonic same-owner/same-incarnation/same-epoch successor of
    /// an already-installed realization fence. This is the only lease-only
    /// Runtime mutation; it deliberately carries no projection or phase action.
    async fn renew_session_realization_lease(
        &self,
        thread: &str,
        lease: awaken_session_execution_contract::ObservedSessionRealizationLease,
    ) -> Result<(), awaken_runtime_contract::runs::RunError> {
        awaken_session_execution_contract::NeutralRuntime
            .renew_session_realization_lease(thread, lease)
            .await
    }

    // Former `awaken_session_execution_contract::SessionRuntime` default, kept verbatim: this implementation never
    // answered this role method with anything but the refusal below.
    /// Forget one failed realization fence from disposable Runtime state. The
    /// aggregate remains the sole lease authority: this hook only prevents a
    /// later retry from authorizing effects with a lease that Control has
    /// already failed or may have failed before losing its response.
    async fn invalidate_session_realization_lease(
        &self,
        thread: &str,
        lease: &awaken_session_configuration_contract::resource::SessionRealizationLease,
    ) -> Result<(), awaken_runtime_contract::runs::RunError> {
        awaken_session_execution_contract::NeutralRuntime
            .invalidate_session_realization_lease(thread, lease)
            .await
    }
}

awaken_session_execution_contract::neutral_role!(RealizationEffects for CoordinatedRuntimeFake);

#[async_trait::async_trait]
impl awaken_session_execution_contract::ChildRunCoordination for CoordinatedRuntimeFake {
    // Fixture rule P1: scripted User and child Runs use ordinary reservation and activation.
    // A prepared command refuses before activity admission or fixture mutation.
    async fn run_prepared_session_run(
        &self,
        command: awaken_session_execution_contract::AdmitPreparedSessionRun,
        activity: &dyn awaken_session_execution_contract::SessionRunActivityAdmitter,
    ) -> Result<awaken_agent_contract::agent::run::RunState, awaken_runtime_contract::runs::RunError>
    {
        awaken_session_execution_contract::ChildRunCoordination::run_prepared_session_run(
            &awaken_session_execution_contract::NeutralRuntime,
            command,
            activity,
        )
        .await
    }

    async fn reserve_session_run(
        &self,
        command: awaken_session_execution_contract::AdmitSessionRun,
    ) -> Result<
        awaken_session_execution_contract::SessionRunReservation,
        awaken_runtime_contract::runs::RunError,
    > {
        if self.user_run_states.lock().contains_key(&command.run_id.0) {
            return Ok(awaken_session_execution_contract::SessionRunReservation::Completed);
        }
        let mut reservations = self.reserved_user_runs.lock();
        if let Some(existing) = reservations.get(&command.run_id.0) {
            if existing != &command {
                return Err(awaken_runtime_contract::runs::RunError::bad_request(
                    "test reservation replay changed its canonical User Run",
                ));
            }
            return Ok(awaken_session_execution_contract::SessionRunReservation::AlreadyReserved);
        }
        reservations.insert(command.run_id.0.clone(), command);
        Ok(awaken_session_execution_contract::SessionRunReservation::Reserved)
    }

    async fn activate_session_run(
        &self,
        delivery: awaken_session_execution_contract::SessionRunDelivery,
    ) -> Result<
        awaken_session_execution_contract::SessionRunActivation,
        awaken_runtime_contract::runs::RunError,
    > {
        if self.user_run_states.lock().contains_key(&delivery.run_id.0) {
            return Ok(awaken_session_execution_contract::SessionRunActivation::Completed);
        }
        let command = self
            .reserved_user_runs
            .lock()
            .get(&delivery.run_id.0)
            .cloned()
            .ok_or_else(|| {
                awaken_runtime_contract::runs::RunError::bad_request(
                    "test activation has no matching User Run reservation",
                )
            })?;
        if command.session_id != delivery.session_id {
            return Err(awaken_runtime_contract::runs::RunError::bad_request(
                "test activation changed its Session identity",
            ));
        }
        if self
            .hold_next_user_run_activation
            .swap(false, std::sync::atomic::Ordering::SeqCst)
        {
            self.user_run_activation_entered.notify_one();
            self.user_run_activation_release.notified().await;
        }

        let ordinal = self.runs.load(std::sync::atomic::Ordering::SeqCst) + 1;
        let base = (ordinal - 1) * 4;
        {
            let mut messages = self.root_messages.lock();
            let mut cursors = self.root_message_cursors.lock();
            messages.extend(command.messages.clone());
            cursors.extend(std::iter::repeat_n(base + 1, command.messages.len()));
        }

        self.lifecycle
            .lock()
            .push(awaken_agent_contract::RunLifecycleEvent {
                cursor: awaken_agent_contract::encode_run_lifecycle_cursor(base + 1, 0).unwrap(),
                source_commit_cursor: base + 1,
                thread_id: awaken_agent_contract::agent::thread::Id(command.session_id.to_string()),
                run_id: command.run_id.clone(),
                kind: awaken_agent_contract::RunLifecycleEventKind::Running,
                state: awaken_agent_contract::agent::run::RunState::Running,
                await_reason: None,
            });
        let deferred = self
            .defer_child_completion
            .load(std::sync::atomic::Ordering::SeqCst);
        // The production application already boxes each Event reconciliation.
        // Keep this integration fake's reused legacy Run body behind the same
        // heap boundary so the test does not require a non-default Tokio stack.
        let outcome = Box::pin(
            <Self as awaken_session_execution_contract::SessionRuns>::run(
                self,
                &command.agent_id,
                command.session_id.as_str(),
                command
                    .messages
                    .last()
                    .map(|message| message.content.clone())
                    .unwrap_or_default(),
            ),
        )
        .await?;
        let root_terminal_cursor = if deferred { base + 3 } else { base + 4 };
        let boundary = awaken_session_execution_contract::SessionAgentBoundaryCommand {
            session_id: delivery.session_id.clone(),
            source_thread_id: awaken_agent_contract::agent::thread::Id(String::from(
                delivery.session_id,
            )),
            source_run_id: delivery.run_id,
            source_agent_id: command.agent_id.clone(),
            session_activity_epoch: delivery.session_activity_epoch,
            cancellation_requested: false,
        };
        self.lifecycle
            .lock()
            .push(awaken_agent_contract::RunLifecycleEvent {
                cursor: awaken_agent_contract::encode_run_lifecycle_cursor(root_terminal_cursor, 0)
                    .unwrap(),
                source_commit_cursor: root_terminal_cursor,
                thread_id: awaken_agent_contract::agent::thread::Id(String::from(
                    command.session_id,
                )),
                run_id: command.run_id.clone(),
                kind: awaken_agent_contract::RunLifecycleEventKind::Completed,
                state: outcome.state().clone(),
                await_reason: outcome.await_reason().cloned(),
            });
        self.user_run_states
            .lock()
            .insert(command.run_id.0.clone(), outcome.state().clone());
        self.user_run_outcomes
            .lock()
            .insert(command.run_id.0, outcome);
        self.completed_user_dispatches.lock().push(boundary);
        Ok(awaken_session_execution_contract::SessionRunActivation::Activated)
    }

    async fn activate_and_observe_session_run(
        &self,
        admission: awaken_session_execution_contract::AdmittedSessionRun,
        _input_message_ids: Vec<String>,
        _sink: Option<std::sync::Arc<dyn awaken_agent_contract::stream::sink::Sink>>,
    ) -> Result<awaken_runtime_contract::runs::StepOutcome, awaken_runtime_contract::runs::RunError>
    {
        let run_id = admission.run_id().clone();
        match admission {
            awaken_session_execution_contract::AdmittedSessionRun::Reserved(delivery)
            | awaken_session_execution_contract::AdmittedSessionRun::AlreadyReserved(delivery) => {
                let _ = self.activate_session_run(delivery).await?;
            }
            awaken_session_execution_contract::AdmittedSessionRun::AlreadyActivated(_)
            | awaken_session_execution_contract::AdmittedSessionRun::Completed { .. } => {}
            awaken_session_execution_contract::AdmittedSessionRun::RecoveryClaimed { .. } => {
                return Err(awaken_runtime_contract::runs::RunError::unavailable(
                    "test reservation recovery has not completed",
                ));
            }
        }
        self.user_run_outcomes
            .lock()
            .get(&run_id.0)
            .cloned()
            .ok_or_else(|| {
                awaken_runtime_contract::runs::RunError::unavailable(
                    "test committed Session Run outcome is unavailable",
                )
            })
    }

    // Former `awaken_session_execution_contract::SessionRuntime` default, kept verbatim: this implementation never
    // answered this role method with anything but the refusal below.

    // Former `awaken_session_execution_contract::SessionRuntime` default, kept verbatim: this implementation never
    // answered this role method with anything but the refusal below.
    /// Admit one ordinary child Run after the Session application has validated
    /// the frozen roster and lifecycle. Implementations must use their canonical
    /// durable Run ingress; the default fails closed rather than spawning a
    /// process-local task.
    async fn admit_coordinated_run(
        &self,
        command: awaken_session_execution_contract::CoordinatedRunCommand,
    ) -> Result<
        awaken_session_execution_contract::SessionAgentMessageReceipt,
        awaken_runtime_contract::runs::RunError,
    > {
        awaken_session_execution_contract::NeutralRuntime
            .admit_coordinated_run(command)
            .await
    }

    async fn subscribe_session_thread_live(
        &self,
        session_id: &awaken_session_types::SessionId,
        thread_id: &str,
    ) -> Result<
        Option<Box<dyn awaken_session_execution_contract::SessionThreadLiveSubscription>>,
        awaken_runtime_contract::runs::RunError,
    > {
        if thread_id != session_id && thread_id != Self::CHILD_THREAD_ID {
            return Ok(None);
        }
        let subscription = FakeLiveSubscription {
            receiver: self.live.subscribe(),
            delivered: self.live_delivered.clone(),
        };
        self.live_subscribed.notify_one();
        Ok(Some(Box::new(subscription)))
    }

    // Former `awaken_session_execution_contract::SessionRuntime` default, kept verbatim: this implementation never
    // answered this role method with anything but the refusal below.
    /// Admit one Session-approved child report as immutable input of the
    /// deterministic primary Run. Implementations must not stage a parallel
    /// Outbox/Inbox message for this internal Agent-to-Agent transfer.
    async fn continue_session_agent_report(
        &self,
        command: awaken_session_execution_contract::SessionAgentReportContinuation,
    ) -> Result<(), awaken_runtime_contract::runs::RunError> {
        awaken_session_execution_contract::NeutralRuntime
            .continue_session_agent_report(command)
            .await
    }

    async fn interrupt_session_thread(
        &self,
        session_id: &awaken_session_types::SessionId,
        child_thread_id: &awaken_agent_contract::agent::thread::Id,
    ) -> Result<(), awaken_runtime_contract::runs::RunError> {
        let target = format!("child:{session_id}:{}", child_thread_id.0);
        self.interrupts.lock().push(target.clone());
        if self.rejected_interrupt.lock().as_ref() == Some(&target) {
            return Err(awaken_runtime_contract::runs::RunError::unavailable(
                "injected child interrupt failure",
            ));
        }
        Ok(())
    }

    // Former `awaken_session_execution_contract::SessionRuntime` default, kept verbatim: this implementation never
    // answered this role method with anything but the refusal below.

    // Former `awaken_session_execution_contract::SessionRuntime` default, kept verbatim: this implementation never
    // answered this role method with anything but the refusal below.
    /// Reply to the exact pending tool of a Primary or logical child Thread
    /// through the Session-affine claim-fenced resume/commit boundary.
    async fn reply_session_thread_tool(
        &self,
        delivery: awaken_session_contract::SessionThreadToolReplyDelivery,
    ) -> Result<(), awaken_runtime_contract::runs::RunError> {
        awaken_session_execution_contract::NeutralRuntime
            .reply_session_thread_tool(delivery)
            .await
    }

    // Former `awaken_session_execution_contract::SessionRuntime` default, kept verbatim: this implementation never
    // answered this role method with anything but the refusal below.
    /// Foreground form of [`Self::reply_session_thread_tool`]. The durable
    /// reply ingress remains identical; implementations additionally register
    /// before publication and project the next committed Step from Thread
    /// truth. No inline executor is authorized by this observation policy.
    async fn reply_and_observe_session_thread_tool(
        &self,
        delivery: awaken_session_contract::SessionThreadToolReplyDelivery,
        stream_sink: Option<std::sync::Arc<dyn awaken_agent_contract::stream::sink::Sink>>,
    ) -> Result<awaken_runtime_contract::runs::StepOutcome, awaken_runtime_contract::runs::RunError>
    {
        awaken_session_execution_contract::NeutralRuntime
            .reply_and_observe_session_thread_tool(delivery, stream_sink)
            .await
    }

    // Former `awaken_session_execution_contract::SessionRuntime` default, kept verbatim: this implementation never
    // answered this role method with anything but the refusal below.
    /// Stop the parent Run, wait until it can no longer commit a delegation, and
    /// then read the complete child set from durable runtime authority.
    async fn quiesce_terminal_delegations(
        &self,
        thread: &str,
    ) -> Result<
        awaken_session_application_contract::DelegatedRunSnapshot,
        awaken_runtime_contract::runs::RunError,
    > {
        self.interrupt(thread).await?;
        Ok(awaken_session_application_contract::DelegatedRunSnapshot {
            delegated_runs: self.delegated_runs(thread).await?,
            coordinated_thread_ids: Vec::new(),
            watermark: 0,
            runtime_commit_cursor: self
                .session_thread_recovery_snapshot(
                    &awaken_session_types::SessionId::from(thread),
                    thread,
                )
                .await?
                .map(|snapshot| snapshot.store_cursor)
                .unwrap_or_default(),
        })
    }

    // Former `awaken_session_execution_contract::SessionRuntime` default, kept verbatim: this implementation never
    // answered this role method with anything but the refusal below.
    async fn archive_session_thread(
        &self,
        session_id: &awaken_session_types::SessionId,
        thread_id: &str,
    ) -> Result<(), awaken_runtime_contract::runs::RunError> {
        if self
            .reject_archive
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            return Err(awaken_runtime_contract::runs::RunError::internal(
                "archive disposition commit failed",
            ));
        }
        let key = (session_id.to_string(), thread_id.to_string());
        let lifecycle_cursor = self
            .lifecycle
            .lock()
            .iter()
            .map(|event| event.source_commit_cursor)
            .max()
            .unwrap_or_default();
        let root_message_cursor = self
            .root_message_cursors
            .lock()
            .iter()
            .copied()
            .max()
            .unwrap_or_default();
        let child_message_cursor = self
            .child_message_cursors
            .lock()
            .iter()
            .copied()
            .max()
            .unwrap_or_default();
        let disposition_cursor = self
            .disposition_commit_cursors
            .lock()
            .values()
            .copied()
            .max()
            .unwrap_or_default();
        let source_commit_cursor = [
            lifecycle_cursor,
            root_message_cursor,
            child_message_cursor,
            disposition_cursor,
        ]
        .into_iter()
        .max()
        .unwrap_or_default()
        .checked_add(1)
        .ok_or_else(|| {
            awaken_runtime_contract::runs::RunError::internal(
                "test disposition commit cursor exhausted",
            )
        })?;
        let mut dispositions = self.disposition_by_thread.lock();
        let mut disposition_cursors = self.disposition_commit_cursors.lock();
        if dispositions.get(&key) != Some(&awaken_agent_contract::ThreadDisposition::Archived) {
            dispositions.insert(
                key.clone(),
                awaken_agent_contract::ThreadDisposition::Archived,
            );
            disposition_cursors.insert(key.clone(), source_commit_cursor);
            self.archive_commits.lock().push(key);
        }
        Ok(())
    }
}

#[async_trait::async_trait]
impl awaken_session_execution_contract::SessionCoordinationReads for CoordinatedRuntimeFake {
    async fn source_dispatch_observation(
        &self,
        _session: &awaken_session_contract::PersistedSession,
    ) -> awaken_session_execution_contract::SessionSourceDispatchObservation {
        Default::default()
    }

    async fn coordinated_admission_receipt(
        &self,
        command: awaken_session_execution_contract::CoordinatedAdmissionRef<'_>,
    ) -> Result<
        Option<awaken_session_execution_contract::SessionAgentMessageReceipt>,
        awaken_runtime_contract::runs::RunError,
    > {
        awaken_session_execution_contract::NeutralRuntime
            .coordinated_admission_receipt(command)
            .await
    }

    async fn session_run_state(
        &self,
        _session_id: &awaken_session_types::SessionId,
        run_id: &awaken_agent_contract::agent::run::Id,
    ) -> Result<
        Option<awaken_agent_contract::agent::run::RunState>,
        awaken_runtime_contract::runs::RunError,
    > {
        Ok(self.user_run_states.lock().get(&run_id.0).cloned())
    }

    /// Read the runtime-owned, durable child-Run relationships for `thread`.
    /// Protocol adapters use this only to rebuild disposable projections after a
    /// restart; the runtime relationship registry remains the sole authority.
    async fn delegated_runs(
        &self,
        thread: &str,
    ) -> Result<
        Vec<awaken_runtime_contract::runs::DelegatedRun>,
        awaken_runtime_contract::runs::RunError,
    > {
        awaken_session_execution_contract::NeutralRuntime
            .delegated_runs(thread)
            .await
    }

    async fn coordinated_threads(
        &self,
        session_id: &awaken_session_types::SessionId,
        _observed_root: Option<&awaken_agent_contract::thread::read::recovery::RunRecoverySnapshot>,
    ) -> Result<
        Vec<awaken_session_execution_contract::CoordinatedThreadLink>,
        awaken_runtime_contract::runs::RunError,
    > {
        let run_count = self.runs.load(std::sync::atomic::Ordering::SeqCst);
        let operation_id = self.coordination_operation_id.lock().clone();
        Ok(operation_id
            .map(|created_by_operation_id| {
                awaken_session_execution_contract::CoordinatedThreadLink {
                    session_id: session_id.clone(),
                    thread_id: awaken_agent_contract::agent::thread::Id(
                        Self::CHILD_THREAD_ID.into(),
                    ),
                    target: awaken_session_execution_contract::CoordinatedThreadTarget::Agent {
                        agent_id: "researcher".into(),
                    },
                    created_by_operation_id,
                    latest_run_id: Some(awaken_agent_contract::agent::run::Id(format!(
                        "coord-run-{run_count}"
                    ))),
                }
            })
            .into_iter()
            .collect())
    }

    /// Read and validate the exact committed Awaiting coordinate that a Primary
    /// or child Thread tool reply intends to answer. The command already carries
    /// its admission-time Run/correlation identity; this returns only the current
    /// dispatch activity coordinate. Implementations revalidate the command when
    /// applying the reply so a concurrent resume or later Run fails closed.
    async fn session_thread_tool_reply_fence(
        &self,
        command: &awaken_session_contract::SessionThreadToolReplyCommand,
    ) -> Result<
        awaken_session_contract::SessionThreadToolReplyFence,
        awaken_runtime_contract::runs::RunError,
    > {
        awaken_session_execution_contract::NeutralRuntime
            .session_thread_tool_reply_fence(command)
            .await
    }

    /// Validate one model-facing Agent command against the source Run's exact
    /// committed `ActiveToolBatch`. Implementations must use the same atomic
    /// Thread recovery prefix as ordinary crash recovery; a process-local tool
    /// context or authenticated Worker claim alone is not sufficient proof of
    /// call identity or payload. Success returns the command reconstructed from
    /// that committed prefix; Session policy consumes that value instead of
    /// trusting a second copy supplied by the caller. The fail-closed default
    /// keeps lightweight runtimes from silently becoming a second trusted
    /// command source.
    async fn validate_session_agent_message_source(
        &self,
        command: &awaken_session_execution_contract::SessionAgentMessageCommand,
    ) -> Result<
        awaken_session_execution_contract::SessionAgentMessageCommand,
        awaken_runtime_contract::runs::RunError,
    > {
        awaken_session_execution_contract::NeutralRuntime
            .validate_session_agent_message_source(command)
            .await
    }

    async fn session_run_command_receipt(
        &self,
        command: &awaken_session_execution_contract::AdmitSessionRun,
    ) -> Result<
        Option<awaken_session_execution_contract::SessionRunReservation>,
        awaken_runtime_contract::runs::RunError,
    > {
        awaken_session_execution_contract::SessionCoordinationReads::session_run_command_receipt(
            &awaken_session_execution_contract::NeutralRuntime,
            command,
        )
        .await
    }

    async fn task_callback_source(
        &self,
        session_id: &awaken_session_types::SessionId,
        thread_id: &awaken_agent_contract::ThreadId,
        root_agent_id: &str,
    ) -> Result<
        Option<(
            String,
            awaken_agent_contract::agent::delegation::DelegationOrigin,
        )>,
        awaken_runtime_contract::runs::RunError,
    > {
        awaken_session_execution_contract::SessionCoordinationReads::task_callback_source(
            &awaken_session_execution_contract::NeutralRuntime,
            session_id,
            thread_id,
            root_agent_id,
        )
        .await
    }

    async fn task_origin_execution(
        &self,
        session_id: &awaken_session_types::SessionId,
        thread_id: &awaken_agent_contract::ThreadId,
        origin_run_id: &awaken_agent_contract::RunId,
    ) -> Result<
        Box<(
            awaken_runtime_contract::RunActivation,
            Vec<awaken_runtime_contract::ExecutableAgentSnapshot>,
        )>,
        awaken_runtime_contract::runs::RunError,
    > {
        awaken_session_execution_contract::SessionCoordinationReads::task_origin_execution(
            &awaken_session_execution_contract::NeutralRuntime,
            session_id,
            thread_id,
            origin_run_id,
        )
        .await
    }
}

#[async_trait::async_trait]
impl awaken_session_execution_contract::BudgetAccounting for CoordinatedRuntimeFake {
    // Former `awaken_session_execution_contract::SessionRuntime` default, kept verbatim: this implementation never
    // answered this role method with anything but the refusal below.
    /// Resume an exact `BudgetReached` ticket without injecting transcript
    /// content. Implementations reuse the foreground Run driver or the existing
    /// durable dispatch row; they must not enqueue a replacement Run.
    async fn resume_budget_reached(
        &self,
        delivery: awaken_session_application_contract::SessionBudgetResumeDelivery,
    ) -> Result<
        awaken_session_application_contract::SessionBudgetResumeDisposition,
        awaken_runtime_contract::runs::RunError,
    > {
        awaken_session_execution_contract::NeutralRuntime
            .resume_budget_reached(delivery)
            .await
    }

    // Former `awaken_session_execution_contract::SessionRuntime` default, kept verbatim: this implementation never
    // answered this role method with anything but the refusal below.
    /// Discover current budget-paused continuations from committed Run tickets
    /// and existing Session-affine dispatch rows. This is a recovery query over
    /// those authorities, never a pause registry.
    async fn session_budget_resume_tickets(
        &self,
        session_id: &awaken_session_types::SessionId,
    ) -> Result<
        Vec<awaken_session_application_contract::SessionBudgetResumeTicket>,
        awaken_runtime_contract::runs::RunError,
    > {
        awaken_session_execution_contract::NeutralRuntime
            .session_budget_resume_tickets(session_id)
            .await
    }

    async fn session_usage(
        &self,
        thread: &str,
    ) -> Result<awaken_session_contract::SessionUsage, awaken_runtime_contract::runs::RunError>
    {
        Ok(awaken_session_contract::SessionUsage::from_thread_usage(
            Self::committed_usage(thread),
        ))
    }

    async fn session_thread_usage(
        &self,
        _session_id: &awaken_session_types::SessionId,
        thread_id: &str,
    ) -> Result<awaken_session_contract::SessionUsage, awaken_runtime_contract::runs::RunError>
    {
        Ok(awaken_session_contract::SessionUsage::from_thread_usage(
            Self::committed_usage(thread_id),
        ))
    }
}

#[async_trait::async_trait]
impl awaken_session_execution_contract::StreamingRuns for CoordinatedRuntimeFake {
    async fn cancel_session_run(
        &self,
        _session_id: &awaken_session_types::SessionId,
        _run_id: &awaken_agent_contract::RunId,
    ) -> Result<(), awaken_runtime_contract::runs::RunError> {
        Err(awaken_runtime_contract::runs::RunError::unavailable(
            "exact Session Run cancellation is unavailable",
        ))
    }

    // Former `awaken_session_execution_contract::SessionRuntime` default, kept verbatim: this implementation never
    // answered this role method with anything but the refusal below.
    /// Run one request with its protocol-projected, backend-neutral content
    /// owner. Adapters that do not support attributed capture may use the
    /// compatibility default; runtime hosts override it and persist attribution
    /// on the durable activation.
    async fn run_attributed(
        &self,
        agent: &str,
        thread: &str,
        content: Vec<awaken_agent_contract::agent::content::ContentBlock>,
        _data_subject_id: Option<String>,
    ) -> Result<awaken_runtime_contract::runs::StepOutcome, awaken_runtime_contract::runs::RunError>
    {
        self.run(agent, thread, content).await
    }

    // Former `awaken_session_execution_contract::SessionRuntime` default, kept verbatim: this implementation never
    // answered this role method with anything but the refusal below.
    /// Run one user request, installing `sink` as the Run's best-effort live-progress
    /// channel so the adapter can project in-flight `stream::Kind` into
    /// `event_start`/`event_delta` previews. The committed [`awaken_runtime_contract::runs::StepOutcome`] is
    /// identical to [`run`](Self::run) — the sink only mirrors in-flight events. The
    /// default ignores the sink and delegates to `run`, so a host without a
    /// streaming path (or a test double) is unaffected.
    async fn run_streaming(
        &self,
        agent: &str,
        thread: &str,
        content: Vec<awaken_agent_contract::agent::content::ContentBlock>,
        _sink: std::sync::Arc<dyn awaken_agent_contract::stream::sink::Sink>,
    ) -> Result<awaken_runtime_contract::runs::StepOutcome, awaken_runtime_contract::runs::RunError>
    {
        self.run(agent, thread, content).await
    }

    // Former `awaken_session_execution_contract::SessionRuntime` default, kept verbatim: this implementation never
    // answered this role method with anything but the refusal below.
    /// Streaming counterpart of [`run_attributed`](Self::run_attributed).
    async fn run_streaming_attributed(
        &self,
        agent: &str,
        thread: &str,
        content: Vec<awaken_agent_contract::agent::content::ContentBlock>,
        _data_subject_id: Option<String>,
        sink: std::sync::Arc<dyn awaken_agent_contract::stream::sink::Sink>,
    ) -> Result<awaken_runtime_contract::runs::StepOutcome, awaken_runtime_contract::runs::RunError>
    {
        self.run_streaming(agent, thread, content, sink).await
    }

    async fn interrupt(&self, thread: &str) -> Result<(), awaken_runtime_contract::runs::RunError> {
        let target = format!("primary:{thread}");
        self.interrupts.lock().push(target.clone());
        if self.rejected_interrupt.lock().as_ref() == Some(&target) {
            return Err(awaken_runtime_contract::runs::RunError::unavailable(
                "injected primary interrupt failure",
            ));
        }
        Ok(())
    }

    // Former `awaken_session_execution_contract::SessionRuntime` default, kept verbatim: this implementation never
    // answered this role method with anything but the refusal below.
    /// Rebind `thread` to `model` for its subsequent Runs (R5, per-Run override).
    /// The default is a no-op, so a host without per-thread model routing is
    /// unaffected; the server impl re-stages the thread's model and evicts the
    /// cached context so the next Run resolves the new executor.
    async fn rebind_model(
        &self,
        thread: &str,
        model: &str,
    ) -> Result<(), awaken_runtime_contract::runs::RunError> {
        awaken_session_execution_contract::NeutralRuntime
            .rebind_model(thread, model)
            .await
    }

    // Former `awaken_session_execution_contract::SessionRuntime` default, kept verbatim: this implementation never
    // answered this role method with anything but the refusal below.
    /// Whether the thread's selected model accepts a system message after the
    /// conversation has started. Runtimes whose models do not support this can
    /// fail admission before the Managed adapter persists the inbound event.
    async fn supports_mid_conversation_system(
        &self,
        thread: &str,
    ) -> Result<bool, awaken_runtime_contract::runs::RunError> {
        awaken_session_execution_contract::NeutralRuntime
            .supports_mid_conversation_system(thread)
            .await
    }

    // Former `awaken_session_execution_contract::SessionRuntime` default, kept verbatim: this implementation never
    // answered this role method with anything but the refusal below.
    /// The tool currently blocking `thread`, if any. Admission uses this
    /// read-only projection to reject events that cannot legally precede the
    /// matching result; resume remains the sole mutating authority.
    async fn pending_tool(
        &self,
        thread: &str,
    ) -> Result<
        Option<awaken_runtime_contract::runs::Pending>,
        awaken_runtime_contract::runs::RunError,
    > {
        awaken_session_execution_contract::NeutralRuntime
            .pending_tool(thread)
            .await
    }
}

#[async_trait::async_trait]
impl awaken_session_execution_contract::ThreadReads for CoordinatedRuntimeFake {
    async fn transcript_page(
        &self,
        _session: &::awaken_session_types::SessionId,
        _request: &::awaken_agent_contract::thread::read::transcript::TranscriptPageRequest,
    ) -> Result<
        ::awaken_agent_contract::thread::read::transcript::TranscriptPage,
        ::awaken_runtime_contract::runs::RunError,
    > {
        Err(::awaken_runtime_contract::runs::RunError::unavailable(
            "transcript pagination is unsupported",
        ))
    }

    // Former `awaken_session_execution_contract::SessionRuntime` default, kept verbatim: this implementation never
    // answered this role method with anything but the refusal below.
    /// True when durable truth already exists for `thread`. Session-id minting
    /// consults this to skip ids a previous process persisted; implementations
    /// MUST answer without materializing any per-thread state (no context
    /// build, no cache entry) — probing must be free of side effects. The
    /// default reports nothing, so an ephemeral host mints densely from 0.
    async fn owns_thread(
        &self,
        thread: &str,
    ) -> Result<bool, awaken_runtime_contract::runs::RunError> {
        awaken_session_execution_contract::NeutralRuntime
            .owns_thread(thread)
            .await
    }

    async fn committed_messages(
        &self,
        _thread: &str,
    ) -> Result<
        Vec<awaken_agent_contract::agent::message::Message>,
        awaken_runtime_contract::runs::RunError,
    > {
        Ok(self.root_messages.lock().clone())
    }

    async fn session_thread_recovery_snapshot(
        &self,
        session_id: &awaken_session_types::SessionId,
        thread_id: &str,
    ) -> Result<
        Option<awaken_agent_contract::thread::read::recovery::RunRecoverySnapshot>,
        awaken_runtime_contract::runs::RunError,
    > {
        let run_count = self.runs.load(std::sync::atomic::Ordering::SeqCst);
        if run_count == 0 {
            return Ok(None);
        }
        // Recovery-fixture decision table: C1 a Thread has committed Messages,
        // C2 it has an Archived state command. E1 every Message has its exact
        // same-index commit coordinate; E2 the state command has its recorded
        // archive coordinate; E3 the snapshot high-water covers both. Empty
        // vectors remain aligned by construction. These are projections of this
        // fake's one commit path, never fallback coordinates minted at read time.
        let (messages, message_commit_cursors) = if thread_id == session_id {
            let messages = self.root_messages.lock();
            let cursors = self.root_message_cursors.lock();
            (messages.clone(), cursors.clone())
        } else if thread_id == Self::CHILD_THREAD_ID {
            let messages = self.child_messages.lock();
            let cursors = self.child_message_cursors.lock();
            (messages.clone(), cursors.clone())
        } else {
            return Ok(None);
        };
        debug_assert_eq!(messages.len(), message_commit_cursors.len());
        let lifecycle = self.lifecycle.lock();
        let thread_lifecycle = lifecycle
            .iter()
            .filter(|event| event.thread_id.0 == thread_id)
            .cloned()
            .collect::<Vec<_>>();
        let Some(run_id) = thread_lifecycle.last().map(|event| event.run_id.clone()) else {
            return Ok(None);
        };
        let mut runs = Vec::<awaken_agent_contract::agent::run::Record>::new();
        for event in &thread_lifecycle {
            if let Some(run) = runs.iter_mut().find(|run| run.id == event.run_id) {
                run.state = event.state.clone();
            } else {
                runs.push(awaken_agent_contract::agent::run::Record {
                    id: event.run_id.clone(),
                    thread_id: event.thread_id.clone(),
                    state: event.state.clone(),
                });
            }
        }
        let disposition_key = (session_id.to_string(), thread_id.to_string());
        let (mut state, mut state_commit_cursors) = {
            let dispositions = self.disposition_by_thread.lock();
            let cursors = self.disposition_commit_cursors.lock();
            if dispositions.get(&disposition_key)
                == Some(&awaken_agent_contract::ThreadDisposition::Archived)
            {
                (
                    vec![awaken_agent_contract::archive_thread_command()],
                    cursors
                        .get(&disposition_key)
                        .copied()
                        .into_iter()
                        .collect::<Vec<_>>(),
                )
            } else {
                (Vec::new(), Vec::new())
            }
        };
        debug_assert_eq!(state.len(), state_commit_cursors.len());
        let store_cursor = lifecycle
            .iter()
            .map(|event| event.source_commit_cursor)
            .chain(message_commit_cursors.iter().copied())
            .chain(state_commit_cursors.iter().copied())
            .max()
            .unwrap_or_default();
        // M1-M2/E5: the root (10) and child (5) counters are committed Thread
        // state, matching the Budget projection above. One shared fixture fact
        // must survive either read path and repeated Session aggregation. It
        // is committed with the Thread's own work, so a later disposition
        // commit does not move it.
        use awaken_agent_contract::agent::state::StateKey as _;
        state.push(awaken_agent_contract::thread::usage::ThreadUsageKey::write(
            &Self::committed_usage(thread_id),
        ));
        state_commit_cursors.push(
            thread_lifecycle
                .iter()
                .map(|event| event.source_commit_cursor)
                .chain(message_commit_cursors.iter().copied())
                .max()
                .unwrap_or(store_cursor),
        );
        Ok(Some(
            awaken_agent_contract::thread::read::recovery::RunRecoverySnapshot {
                commit_timestamps: Default::default(),
                thread_id: awaken_agent_contract::agent::thread::Id(thread_id.to_string()),
                claimed_run_id: run_id.clone(),
                runs,
                latest_run_id: Some(run_id),
                messages,
                message_commit_cursors,
                state,
                state_commit_cursors,
                events: lifecycle_audit_records(lifecycle.iter().filter(|event| {
                    event.thread_id.0 == thread_id && event.source_commit_cursor <= store_cursor
                })),
                resume_tickets: Vec::new(),
                thread_version: lifecycle.len() as u64,
                store_cursor,
                next_commit_ordinal: 0,
            },
        ))
    }

    // R0 None preserves the original fixture behavior. R1 Some refuses
    // before any recorded-prefix read; this fake owns no transaction resource.
    async fn session_thread_run_recovery_snapshot(
        &self,
        session_id: &awaken_session_types::SessionId,
        thread_id: &str,
        run_id: &awaken_agent_contract::agent::run::Id,
        resource: Option<::std::sync::Arc<dyn ::std::any::Any + Send + Sync>>,
    ) -> Result<
        Option<awaken_agent_contract::thread::read::recovery::RunRecoverySnapshot>,
        awaken_runtime_contract::runs::RunError,
    > {
        if resource.is_some() {
            return Err(::awaken_runtime_contract::runs::RunError::unavailable(
                "this fixture does not support retained recovery resources",
            ));
        }
        awaken_session_execution_contract::select_recovery_snapshot_run(
            self.session_thread_recovery_snapshot(session_id, thread_id)
                .await?,
            run_id,
        )
    }

    async fn session_model_request_usage(
        &self,
        session_id: &::awaken_session_types::SessionId,
        current: &::awaken_agent_contract::thread::read::recovery::RunRecoverySnapshot,
        resource: Option<::std::sync::Arc<dyn ::std::any::Any + Send + Sync>>,
    ) -> Result<
        Vec<::awaken_session_contract::SessionUsage>,
        ::awaken_runtime_contract::runs::RunError,
    > {
        ::awaken_session_execution_contract::ThreadReads::session_model_request_usage(
            &::awaken_session_execution_contract::NeutralRuntime,
            session_id,
            current,
            resource,
        )
        .await
    }

    async fn session_thread_disposition(
        &self,
        session_id: &awaken_session_types::SessionId,
        thread_id: &str,
    ) -> Result<awaken_agent_contract::ThreadDisposition, awaken_runtime_contract::runs::RunError>
    {
        Ok(self
            .disposition_by_thread
            .lock()
            .get(&(session_id.to_string(), thread_id.to_string()))
            .copied()
            .unwrap_or_default())
    }

    // Former `awaken_session_execution_contract::SessionRuntime` default, kept verbatim: this implementation never
    // answered this role method with anything but the refusal below.
    /// Read one exact terminal Outcome projection from committed Thread truth.
    /// `None` means the id is absent or still active. Implementations must not
    /// resume the Outcome or reconstruct a terminal from an in-process
    /// [`awaken_runtime_contract::runs::StepOutcome`].
    async fn committed_outcome_projection(
        &self,
        thread: &str,
        outcome_id: &str,
    ) -> Result<
        Option<awaken_session_execution_contract::CommittedOutcomeProjection>,
        awaken_runtime_contract::runs::RunError,
    > {
        awaken_session_execution_contract::NeutralRuntime
            .committed_outcome_projection(thread, outcome_id)
            .await
    }
}

#[async_trait::async_trait]
impl awaken_session_execution_contract::Outcomes for CoordinatedRuntimeFake {
    // Former `awaken_session_execution_contract::SessionRuntime` default, kept verbatim: this implementation never
    // answered this role method with anything but the refusal below.
    /// Persist one Outcome aggregate without executing a Worker or Grader Run.
    /// The opaque id is supplied by the application command so crash replay and
    /// activity admission share one stable operation identity.
    async fn prepare_outcome(
        &self,
        thread: &str,
        outcome_id: &str,
        description: &str,
        rubric: &str,
        max_iterations: u32,
    ) -> Result<u64, awaken_runtime_contract::runs::RunError> {
        awaken_session_execution_contract::NeutralRuntime
            .prepare_outcome(thread, outcome_id, description, rubric, max_iterations)
            .await
    }

    async fn define_outcome(
        &self,
        _thread: &str,
        _description: &str,
        _rubric: &str,
        _max_iterations: u32,
        _executor: &dyn awaken_session_execution_contract::PreparedSessionRunAdmission,
    ) -> Result<
        awaken_session_execution_contract::OutcomeDrive,
        awaken_runtime_contract::runs::RunError,
    > {
        unreachable!()
    }

    // Former `awaken_session_execution_contract::SessionRuntime` default, kept verbatim: this implementation never
    // answered this role method with anything but the refusal below.
    /// Continue the active Outcome after the ordinary Run resume has committed.
    /// `None` proves there is no active aggregate; implementations must rebuild
    /// continuation exclusively from the Thread-owned Outcome state.
    async fn continue_outcome(
        &self,
        thread: &str,
        executor: &dyn awaken_session_execution_contract::PreparedSessionRunAdmission,
    ) -> Result<
        Option<awaken_session_execution_contract::OutcomeDrive>,
        awaken_runtime_contract::runs::RunError,
    > {
        awaken_session_execution_contract::NeutralRuntime
            .continue_outcome(thread, executor)
            .await
    }
}

#[async_trait::async_trait]
impl awaken_session_execution_contract::CapabilityRuntime for CoordinatedRuntimeFake {
    fn unpublished_agent_publication(
        &self,
        agent_id: &str,
        model_ref: &str,
        delegate_ids: &[String],
    ) -> Result<
        awaken_runtime_contract::ExecutableAgentSnapshot,
        awaken_runtime_contract::runs::RunError,
    > {
        awaken_session_execution_contract::unpublished_agent_publication(
            agent_id,
            model_ref,
            Vec::new(),
            delegate_ids,
        )
    }

    fn capabilities(
        &self,
    ) -> Result<
        awaken_session_configuration_contract::AgentCapabilities,
        awaken_runtime_contract::runs::RunError,
    > {
        Ok(awaken_session_configuration_contract::AgentCapabilities {
            delegates: vec!["researcher".into()],
            ..Default::default()
        })
    }

    // Former `awaken_session_execution_contract::SessionRuntime` default, kept verbatim: this implementation never
    // answered this role method with anything but the refusal below.
    /// The capability surface visible to one prepared session. Runtimes whose
    /// catalogs are workspace-scoped override this; simple runtimes inherit the
    /// process-wide view for backwards compatibility.
    fn capabilities_for(
        &self,
        _thread: &str,
    ) -> Result<
        awaken_session_configuration_contract::AgentCapabilities,
        awaken_runtime_contract::runs::RunError,
    > {
        self.capabilities()
    }
}
