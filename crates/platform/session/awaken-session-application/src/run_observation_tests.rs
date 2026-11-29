//! Cause/effect coverage of [`super::observe_in_flight`] (rules O1–O4).
//!
//! Causes: C1 the latest committed Run's state at attach; C2 the reconnect
//! cursor; C3 committed messages after the cursor (the gap); C4 the hub's
//! retained preview and whether its tool call is already committed; C5 live
//! previews vs. Steps committed while the observer waits; C6 the observer's
//! sink closing. Effects are the exact event sequence the sink receives and
//! the settled result.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use awaken_agent_contract::agent::content::ContentBlock;
use awaken_agent_contract::agent::message::{Id as MessageId, Message, Role};
use awaken_agent_contract::agent::run::{EndCause, Id as RunId, Record as RunRecord, RunState};
use awaken_agent_contract::agent::thread::Id as ThreadId;
use awaken_agent_contract::event::{AgentEvent, Delta, Fact};
use awaken_agent_contract::stream::event::Observation;
use awaken_agent_contract::stream::sink::Error as SinkError;
use awaken_agent_contract::thread::read::recovery::RunRecoverySnapshot;
use awaken_runtime_contract::runs::{EventForwardingSink, RunError, RunErrorKind};
use awaken_session_execution_contract::{SessionThreadLiveSubscription, ThreadLiveObservation};
use tokio::sync::mpsc;

use super::{ObservedRun, observe_in_flight};

const RUN: &str = "run-live";
const POLL: Duration = Duration::from_millis(5);

fn message(id: &str, role: Role, text: &str) -> Message {
    Message::text(MessageId(id.into()), role, text)
}

fn tool_call(id: &str, call: &str) -> Message {
    Message::new(
        MessageId(id.into()),
        Role::Assistant,
        vec![
            ContentBlock::text("looking"),
            ContentBlock::ToolUse {
                id: call.into(),
                name: "search".into(),
                input: serde_json::json!({"q": 1}),
            },
        ],
    )
}

fn snapshot(state: Option<RunState>, messages: Vec<Message>) -> RunRecoverySnapshot {
    let thread_id = ThreadId("session".into());
    let run_id = RunId(RUN.into());
    RunRecoverySnapshot {
        commit_timestamps: Default::default(),
        thread_id: thread_id.clone(),
        claimed_run_id: run_id.clone(),
        runs: state
            .iter()
            .map(|state| RunRecord {
                id: run_id.clone(),
                thread_id: thread_id.clone(),
                state: state.clone(),
            })
            .collect(),
        latest_run_id: state.map(|_| run_id),
        messages,
        message_commit_cursors: Vec::new(),
        state: Vec::new(),
        state_commit_cursors: Vec::new(),
        events: Vec::new(),
        resume_tickets: Vec::new(),
        thread_version: 1,
        store_cursor: 1,
        next_commit_ordinal: 1,
    }
}

/// Committed reads in order; the last one repeats.
#[derive(Clone)]
struct Reads(Arc<Mutex<VecDeque<RunRecoverySnapshot>>>);

impl Reads {
    fn new(snapshots: Vec<RunRecoverySnapshot>) -> Self {
        Self(Arc::new(Mutex::new(snapshots.into())))
    }

    fn read(
        &self,
    ) -> impl FnMut() -> std::future::Ready<Result<Option<RunRecoverySnapshot>, RunError>> + use<>
    {
        let reads = self.0.clone();
        move || {
            let mut reads = reads.lock().unwrap();
            let next = if reads.len() > 1 {
                reads.pop_front()
            } else {
                reads.front().cloned()
            };
            std::future::ready(Ok(next))
        }
    }
}

struct Live {
    backlog: Vec<ThreadLiveObservation>,
    receiver: mpsc::UnboundedReceiver<ThreadLiveObservation>,
}

#[async_trait::async_trait]
impl SessionThreadLiveSubscription for Live {
    async fn recv(&mut self) -> Result<Option<ThreadLiveObservation>, RunError> {
        Ok(self.receiver.recv().await)
    }

    fn take_preview_backlog(&mut self) -> Vec<ThreadLiveObservation> {
        std::mem::take(&mut self.backlog)
    }
}

fn live(
    backlog: Vec<ThreadLiveObservation>,
) -> (
    Box<dyn SessionThreadLiveSubscription>,
    mpsc::UnboundedSender<ThreadLiveObservation>,
) {
    let (sender, receiver) = mpsc::unbounded_channel();
    (Box::new(Live { backlog, receiver }), sender)
}

fn preview(run: &str, delta: Delta) -> ThreadLiveObservation {
    ThreadLiveObservation {
        observation: Observation::assistant_delta(
            RunId(run.into()),
            ThreadId("session".into()),
            1,
            0,
            AgentEvent::Delta(delta),
        ),
        epoch: None,
    }
}

fn text(delta: &str) -> Delta {
    Delta::TextDelta {
        delta: delta.into(),
    }
}

fn tool_delta(id: &str) -> Delta {
    Delta::ToolCallDelta {
        id: id.into(),
        name: "search".into(),
        args_delta: "{\"q\":1}".into(),
    }
}

#[derive(Default)]
struct Recorder {
    events: Mutex<Vec<AgentEvent>>,
    closed: bool,
}

impl Recorder {
    fn events(&self) -> Vec<AgentEvent> {
        self.events.lock().unwrap().clone()
    }

    /// The client's channel as the AI SDK router builds it.
    fn channel(self: &Arc<Self>) -> Arc<EventForwardingSink> {
        let recorder = self.clone();
        Arc::new(EventForwardingSink::new(move |event| {
            if recorder.closed {
                return Err(SinkError::Closed);
            }
            recorder.events.lock().unwrap().push(event);
            Ok(())
        }))
    }
}

fn started() -> AgentEvent {
    AgentEvent::Fact(Fact::RunStarted)
}

fn delta(delta: Delta) -> AgentEvent {
    AgentEvent::Delta(delta)
}

/// The Session root's admitted Run on each read; the last one repeats.
#[derive(Clone)]
struct Admissions(Arc<Mutex<VecDeque<Option<&'static str>>>>);

impl Admissions {
    fn new(admitted: Vec<Option<&'static str>>) -> Self {
        Self(Arc::new(Mutex::new(admitted.into())))
    }

    fn none() -> Self {
        Self::new(vec![None])
    }

    fn read(&self) -> impl FnMut() -> std::future::Ready<Result<Option<RunId>, RunError>> + use<> {
        let admissions = self.0.clone();
        move || {
            let mut admissions = admissions.lock().unwrap();
            let next = if admissions.len() > 1 {
                admissions.pop_front().flatten()
            } else {
                admissions.front().copied().flatten()
            };
            std::future::ready(Ok(next.map(|run| RunId(run.into()))))
        }
    }
}

async fn observe(
    reads: &Reads,
    live: Option<Box<dyn SessionThreadLiveSubscription>>,
    after: Option<&str>,
    sink: Arc<Recorder>,
) -> Result<Option<ObservedRun>, RunError> {
    observe_admitted(reads, &Admissions::none(), live, after, sink).await
}

async fn observe_admitted(
    reads: &Reads,
    admissions: &Admissions,
    live: Option<Box<dyn SessionThreadLiveSubscription>>,
    after: Option<&str>,
    sink: Arc<Recorder>,
) -> Result<Option<ObservedRun>, RunError> {
    tokio::time::timeout(
        Duration::from_secs(30),
        observe_in_flight(
            reads.read(),
            admissions.read(),
            live,
            after,
            sink.channel(),
            POLL,
        ),
    )
    .await
    .expect("the observer settles")
}

#[tokio::test]
async fn o1_nothing_in_flight_attaches_nothing() {
    for state in [
        None,
        Some(RunState::Awaiting),
        Some(RunState::Ended(EndCause::NaturalEnd)),
    ] {
        let reads = Reads::new(vec![snapshot(
            state.clone(),
            vec![message("u1", Role::User, "hi")],
        )]);
        let sink = Arc::new(Recorder::default());
        let observed = observe(&reads, None, Some("u1"), sink.clone())
            .await
            .unwrap();
        assert!(observed.is_none(), "{state:?}");
        assert!(sink.events().is_empty(), "{state:?}");
    }
    let sink = Arc::new(Recorder::default());
    let empty = Reads(Arc::new(Mutex::new(VecDeque::new())));
    assert!(
        observe(&empty, None, None, sink.clone())
            .await
            .unwrap()
            .is_none()
    );
    assert!(sink.events().is_empty(), "a Thread without commits");
}

#[tokio::test]
async fn o2_an_uncommitted_cursor_is_rejected_before_anything_is_sent() {
    let reads = Reads::new(vec![snapshot(
        Some(RunState::Running),
        vec![message("u1", Role::User, "hi")],
    )]);
    let sink = Arc::new(Recorder::default());
    let error = observe(&reads, None, Some("missing"), sink.clone())
        .await
        .unwrap_err();
    assert_eq!(error.kind, RunErrorKind::BadRequest);
    assert!(sink.events().is_empty());
}

#[tokio::test]
async fn o3_gap_then_backlog_then_live_then_the_settled_suffix() {
    // The client holds u1. Step 1 (a1 + tool result) committed before attach;
    // step 2 is streaming: its preview is retained, then continues live.
    let attach = vec![
        message("u1", Role::User, "hi"),
        tool_call("a1", "call-1"),
        message("r1", Role::Tool, "result"),
    ];
    let mut settled = attach.clone();
    settled.push(message("a2", Role::Assistant, "Hello world"));
    let reads = Reads::new(vec![
        snapshot(Some(RunState::Running), attach),
        snapshot(Some(RunState::Running), settled.clone()[..3].to_vec()),
        snapshot(Some(RunState::Ended(EndCause::NaturalEnd)), settled.clone()),
    ]);
    let (subscription, sender) = live(vec![
        preview("other-run", text("ignored")),
        preview(RUN, text("Hello")),
    ]);
    sender.send(preview(RUN, text(" world"))).unwrap();
    let sink = Arc::new(Recorder::default());
    let observed = observe(&reads, Some(subscription), Some("u1"), sink.clone())
        .await
        .unwrap()
        .expect("a Run was in flight");
    assert_eq!(
        sink.events(),
        vec![
            started(),
            delta(text("looking")),
            delta(Delta::ToolCallDelta {
                id: "call-1".into(),
                name: "search".into(),
                args_delta: "{\"q\":1}".into(),
            }),
            delta(text("Hello")),
            delta(text(" world")),
        ],
        "the step committed while streaming live is not synthesized again"
    );
    assert_eq!(observed.run_id.0, RUN);
    assert_eq!(observed.state, RunState::Ended(EndCause::NaturalEnd));
    assert_eq!(
        observed
            .new_messages
            .iter()
            .map(|message| message.id.0.as_str())
            .collect::<Vec<_>>(),
        vec!["a1", "r1", "a2"],
        "every committed message after the cursor"
    );
}

#[tokio::test]
async fn o3_a_backlog_of_an_already_committed_step_is_discarded() {
    // Step 1's tool call committed while its tool still runs; the hub still
    // retains step 1's preview because step 2 has not streamed yet.
    let committed = vec![message("u1", Role::User, "hi"), tool_call("a1", "call-1")];
    let reads = Reads::new(vec![
        snapshot(Some(RunState::Running), committed.clone()),
        snapshot(Some(RunState::Ended(EndCause::NaturalEnd)), committed),
    ]);
    let (subscription, _sender) = live(vec![
        preview(RUN, text("looking")),
        preview(RUN, tool_delta("call-1")),
    ]);
    let sink = Arc::new(Recorder::default());
    observe(&reads, Some(subscription), Some("a1"), sink.clone())
        .await
        .unwrap()
        .expect("a Run was in flight");
    assert_eq!(sink.events(), vec![started()]);
}

#[tokio::test]
async fn o3_without_previews_each_committed_step_is_synthesized_once() {
    // Another Coordinator streams the Run: no backlog and no live frame here.
    let first = vec![message("u1", Role::User, "hi")];
    let second = vec![
        message("u1", Role::User, "hi"),
        tool_call("a1", "call-1"),
        message("r1", Role::Tool, "result"),
    ];
    let mut third = second.clone();
    third.push(message("a2", Role::Assistant, "done"));
    let reads = Reads::new(vec![
        snapshot(Some(RunState::Running), first),
        snapshot(Some(RunState::Running), second.clone()),
        snapshot(Some(RunState::Running), second),
        snapshot(Some(RunState::Ended(EndCause::NaturalEnd)), third),
    ]);
    let (subscription, sender) = live(Vec::new());
    let sink = Arc::new(Recorder::default());
    let observed = observe(&reads, Some(subscription), Some("u1"), sink.clone())
        .await
        .unwrap()
        .expect("a Run was in flight");
    // A late preview after committed Steps were used is not mixed in.
    drop(sender);
    assert_eq!(
        sink.events(),
        vec![
            started(),
            delta(text("looking")),
            delta(Delta::ToolCallDelta {
                id: "call-1".into(),
                name: "search".into(),
                args_delta: "{\"q\":1}".into(),
            }),
            delta(text("done")),
        ]
    );
    assert_eq!(observed.new_messages.len(), 3);
}

#[tokio::test]
async fn o3_without_a_cursor_the_attach_prefix_is_the_boundary() {
    let attach = vec![message("u1", Role::User, "hi"), tool_call("a1", "call-1")];
    let mut settled = attach.clone();
    settled.push(message("a2", Role::Assistant, "done"));
    let reads = Reads::new(vec![
        snapshot(Some(RunState::Running), attach),
        snapshot(Some(RunState::Awaiting), settled),
    ]);
    let sink = Arc::new(Recorder::default());
    let observed = observe(&reads, None, None, sink.clone())
        .await
        .unwrap()
        .expect("a Run was in flight");
    assert_eq!(sink.events(), vec![started(), delta(text("done"))]);
    assert_eq!(observed.state, RunState::Awaiting);
    assert_eq!(
        observed
            .new_messages
            .iter()
            .map(|message| message.id.0.as_str())
            .collect::<Vec<_>>(),
        vec!["a2"]
    );
}

#[tokio::test]
async fn o4_a_closed_observer_stops_with_unavailable() {
    let reads = Reads::new(vec![snapshot(
        Some(RunState::Running),
        vec![message("u1", Role::User, "hi")],
    )]);
    let sink = Arc::new(Recorder {
        closed: true,
        ..Recorder::default()
    });
    let error = observe(&reads, None, None, sink).await.unwrap_err();
    assert_eq!(error.kind, RunErrorKind::Unavailable);
    assert_eq!(error.code, "observer_disconnected");
}

fn snapshot_without_run(messages: Vec<Message>) -> RunRecoverySnapshot {
    snapshot(None, messages)
}

#[tokio::test]
async fn o5_an_admitted_run_is_announced_before_its_first_commit_and_then_followed() {
    // The reconnect lands between admission and the Worker's first commit:
    // the Thread holds only the previous turn and no record of the new Run.
    let before = vec![
        message("u0", Role::User, "earlier"),
        message("a0", Role::Assistant, "earlier answer"),
    ];
    let mut first_commit = before.clone();
    first_commit.push(message("u1", Role::User, "hi"));
    let mut settled = first_commit.clone();
    settled.push(message("a1", Role::Assistant, "done"));
    let reads = Reads::new(vec![
        snapshot_without_run(before.clone()),
        snapshot_without_run(before),
        snapshot(Some(RunState::Running), first_commit),
        snapshot(Some(RunState::Ended(EndCause::NaturalEnd)), settled),
    ]);
    let admissions = Admissions::new(vec![Some(RUN)]);
    let sink = Arc::new(Recorder::default());
    let observed = observe_admitted(&reads, &admissions, None, Some("a0"), sink.clone())
        .await
        .unwrap()
        .expect("the admitted Run is followed");
    assert_eq!(
        sink.events(),
        vec![started(), delta(text("done"))],
        "RunStarted once, then the Run's committed answer"
    );
    assert_eq!(observed.state, RunState::Ended(EndCause::NaturalEnd));
    assert_eq!(
        observed
            .new_messages
            .iter()
            .map(|message| message.id.0.as_str())
            .collect::<Vec<_>>(),
        vec!["u1", "a1"],
        "the cursor resolves against the first commit"
    );
}

#[tokio::test]
async fn o5_a_cursor_only_the_first_commit_holds_is_accepted() {
    // The client already shows its own input `u1`; it is committed only by the
    // Worker's first commit, so the cursor is resolved after that commit.
    let before = vec![message("u0", Role::User, "earlier")];
    let mut first_commit = before.clone();
    first_commit.push(message("u1", Role::User, "hi"));
    let mut settled = first_commit.clone();
    settled.push(message("a1", Role::Assistant, "done"));
    let reads = Reads::new(vec![
        snapshot_without_run(before),
        snapshot(Some(RunState::Running), first_commit),
        snapshot(Some(RunState::Ended(EndCause::NaturalEnd)), settled),
    ]);
    let sink = Arc::new(Recorder::default());
    let observed = observe_admitted(
        &reads,
        &Admissions::new(vec![Some(RUN)]),
        None,
        Some("u1"),
        sink.clone(),
    )
    .await
    .unwrap()
    .expect("the admitted Run is followed");
    assert_eq!(observed.new_messages.len(), 1);
    assert_eq!(sink.events(), vec![started(), delta(text("done"))]);
}

#[tokio::test]
async fn o1_committed_truth_wins_over_a_lingering_admission() {
    // The Run committed its settled state while its activity epoch is still
    // open: nothing is in flight.
    for state in [RunState::Awaiting, RunState::Ended(EndCause::NaturalEnd)] {
        let reads = Reads::new(vec![snapshot(
            Some(state.clone()),
            vec![message("u1", Role::User, "hi")],
        )]);
        let sink = Arc::new(Recorder::default());
        let observed = observe_admitted(
            &reads,
            &Admissions::new(vec![Some(RUN)]),
            None,
            None,
            sink.clone(),
        )
        .await
        .unwrap();
        assert!(observed.is_none(), "{state:?}");
        assert!(sink.events().is_empty(), "{state:?}");
    }
}

#[tokio::test]
async fn o6_an_admission_that_settles_without_committing_is_unavailable() {
    let reads = Reads::new(vec![snapshot_without_run(vec![message(
        "u0",
        Role::User,
        "earlier",
    )])]);
    let admissions = Admissions::new(vec![Some(RUN), Some(RUN), None]);
    let sink = Arc::new(Recorder::default());
    let error = observe_admitted(&reads, &admissions, None, None, sink.clone())
        .await
        .unwrap_err();
    assert_eq!(error.kind, RunErrorKind::Unavailable);
    assert_eq!(error.code, "observed_run_not_started");
    assert_eq!(sink.events(), vec![started()], "the attach was announced");
}

#[test]
fn only_an_active_plain_session_run_on_the_primary_thread_is_admitted() {
    // Causes: C1 the record's epoch is active / settled; C2 the record is on
    // the primary Thread / a child; C3 the operation is the plain Session Run
    // admission / a continuation. Effect: only C1 active + C2 primary + C3
    // plain names a Run; the newest such epoch wins.
    use awaken_agent_contract::ThreadId as AgentThreadId;
    use awaken_session_execution_contract::session_run_activity_operation_id;
    let session_id = awaken_session_types::SessionId::from("sesn_observed");
    let primary = AgentThreadId("sesn_observed".into());
    let child = AgentThreadId("child-thread".into());
    let plain = |run: &str| session_run_activity_operation_id(&session_id, &RunId(run.into()));
    // A root with the explicit (empty) activity history new Sessions carry;
    // a legacy root retains no admission records at all.
    let legacy = crate::tests::persisted("sesn_observed", false, "idle");
    let mut session = awaken_session_contract::PersistedSession::frozen_with_budget(
        "sesn_observed",
        legacy.frozen_baseline().unwrap().clone(),
        legacy.resources,
        legacy.mcp,
        legacy.title,
        legacy.metadata,
        legacy.tools,
        legacy.budget,
    );
    assert_eq!(session.run_activities(), Some((&[][..], false)));
    {
        // `begin_activity_epoch_at` opens the activity at an exact root revision.
        let mut admit = |revision: u64, operation: String, thread: &AgentThreadId, run: &str| {
            assert!(session.begin_activity_epoch_at(
                revision,
                Some((operation.as_str(), thread, &RunId(run.into()))),
            ));
        };
        admit(1, plain("run-settled"), &primary, "run-settled");
        admit(2, plain("run-old"), &primary, "run-old");
        admit(3, plain("run-child"), &child, "run-child");
        admit(4, "reply-continuation".into(), &primary, "run-old");
    }
    assert!(session.settle_activity_epoch(1).is_some());
    assert_eq!(
        super::admitted_session_run(&session, &session_id),
        Some(RunId("run-old".into())),
        "settled, child and continuation records are excluded"
    );
    assert!(session.begin_activity_epoch_at(
        5,
        Some((
            plain("run-new").as_str(),
            &primary,
            &RunId("run-new".into())
        )),
    ));
    assert_eq!(
        super::admitted_session_run(&session, &session_id),
        Some(RunId("run-new".into())),
        "the newest admitted Run wins"
    );
    assert!(session.settle_activity_epoch(5).is_some());
    assert!(session.settle_activity_epoch(2).is_some());
    assert_eq!(super::admitted_session_run(&session, &session_id), None);
}

#[tokio::test]
async fn o3_a_text_only_backlog_of_an_already_committed_step_is_discarded() {
    // A text-only step committed while the Run continues (its next step has
    // not streamed yet): the hub still retains that step's whole text.
    let committed = vec![
        message("u1", Role::User, "hi"),
        message("a1", Role::Assistant, "first step"),
    ];
    let mut settled = committed.clone();
    settled.push(message("a2", Role::Assistant, "second step"));
    let reads = Reads::new(vec![
        snapshot(Some(RunState::Running), committed),
        snapshot(Some(RunState::Ended(EndCause::NaturalEnd)), settled),
    ]);
    let (subscription, _sender) = live(vec![
        preview(RUN, text("first ")),
        preview(RUN, text("step")),
    ]);
    let sink = Arc::new(Recorder::default());
    observe(&reads, Some(subscription), Some("u1"), sink.clone())
        .await
        .unwrap()
        .expect("a Run was in flight");
    assert_eq!(
        sink.events(),
        vec![
            started(),
            delta(text("first step")),
            delta(text("second step"))
        ],
        "the committed step arrives once, from the gap, never again from the backlog"
    );
}

#[tokio::test]
async fn o3_a_partial_backlog_of_the_streaming_step_is_replayed() {
    // Negative control for the rule above: the current step is still
    // streaming, so its partial text differs from every committed message.
    let committed = vec![
        message("u1", Role::User, "hi"),
        message("a1", Role::Assistant, "first step"),
    ];
    let mut settled = committed.clone();
    settled.push(message("a2", Role::Assistant, "second step"));
    let reads = Reads::new(vec![
        snapshot(Some(RunState::Running), committed),
        snapshot(Some(RunState::Ended(EndCause::NaturalEnd)), settled),
    ]);
    let (subscription, sender) = live(vec![preview(RUN, text("second "))]);
    sender.send(preview(RUN, text("step"))).unwrap();
    let sink = Arc::new(Recorder::default());
    observe(&reads, Some(subscription), Some("a1"), sink.clone())
        .await
        .unwrap()
        .expect("a Run was in flight");
    assert_eq!(
        sink.events(),
        vec![started(), delta(text("second ")), delta(text("step"))],
        "the retained prefix, then the live tail; the committed answer is not repeated"
    );
}
