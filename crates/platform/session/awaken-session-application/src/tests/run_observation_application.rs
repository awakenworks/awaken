//! `OwnedRuns::observe_in_flight_for_owner` through the real Session
//! application: owner authorization, the Session root's admitted Run, the
//! committed Thread reads and the settled outcome it returns.
//!
//! Cause/effect decision table. Causes: C1 the Thread is unknown / owned by
//! another Workspace / owned by the caller; C2 the committed latest Run is
//! running and then ends or awaits; C3 the Session root names an admitted Run
//! the Thread has not committed yet. Effects:
//! | Rule | C1 | C2 | C3 | effect |
//! |---|---|---|---|---|
//! | A1 | unknown or foreign | – | – | `None`, nothing sent (one answer for both) |
//! | A2 | owned | running → ended | – | `RunStarted`, the answer once; `ended` with the Run id and every message after the cursor |
//! | A3 | owned | running → awaiting | – | `awaiting` carrying the projection's pending tool |
//! | A4 | owned | no Run yet | admitted | `RunStarted` before the first commit, then A2 |

use std::sync::Arc;
use std::time::Duration;

use awaken_agent_contract::agent::message::{Id as MessageId, Message, Role};
use awaken_agent_contract::agent::run::{EndCause, Id as RunId, Record as RunRecord, RunState};
use awaken_agent_contract::agent::thread::Id as ThreadId;
use awaken_agent_contract::event::{AgentEvent, Delta, Fact};
use awaken_agent_contract::thread::read::recovery::RunRecoverySnapshot;
use awaken_runtime_contract::runs::{
    EventForwardingSink, OwnedRuns, Pending, RunError, RunResume, Runs, StepOutcome,
};
use tokio::sync::mpsc;

use super::*;
use awaken_session_contract::PersistedSession;
use awaken_session_types::SessionId;

const OWNER: &str = "workspace";
const RUN: &str = "observed-run";

/// The protocol projection: only `pending` is consulted by the observer.
struct PendingProjection(Option<Pending>);

#[async_trait::async_trait]
impl Runs for PendingProjection {
    async fn run(
        &self,
        _: &str,
        _: &str,
        _: Option<String>,
        _: Vec<Message>,
    ) -> Result<StepOutcome, RunError> {
        unreachable!("observation never submits")
    }

    async fn resume(
        &self,
        _: &str,
        _: &str,
        _: &str,
        _: RunResume,
    ) -> Result<StepOutcome, RunError> {
        unreachable!("observation never resumes")
    }

    async fn pending(&self, _: &str) -> Result<Option<Pending>, RunError> {
        Ok(self.0.clone())
    }

    async fn history(&self, _: &str) -> Result<Vec<Message>, RunError> {
        Ok(Vec::new())
    }

    fn model(&self) -> String {
        "observation-projection".into()
    }
}

fn thread_snapshot(session: &str, state: RunState, messages: Vec<Message>) -> RunRecoverySnapshot {
    let thread_id = ThreadId(session.into());
    let run_id = RunId(RUN.into());
    RunRecoverySnapshot {
        commit_timestamps: Default::default(),
        thread_id: thread_id.clone(),
        claimed_run_id: run_id.clone(),
        runs: vec![RunRecord {
            id: run_id.clone(),
            thread_id,
            state,
        }],
        latest_run_id: Some(run_id),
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

fn text(id: &str, role: Role, body: &str) -> Message {
    Message::text(MessageId(id.into()), role, body)
}

/// The client channel plus a feed of what it received.
fn channel() -> (
    Arc<EventForwardingSink>,
    mpsc::UnboundedReceiver<AgentEvent>,
) {
    let (sender, receiver) = mpsc::unbounded_channel();
    let sink = Arc::new(EventForwardingSink::new(move |event| {
        sender
            .send(event)
            .map_err(|_| awaken_agent_contract::stream::sink::Error::Closed)
    }));
    (sink, receiver)
}

async fn next(receiver: &mut mpsc::UnboundedReceiver<AgentEvent>, what: &str) -> AgentEvent {
    tokio::time::timeout(Duration::from_secs(30), receiver.recv())
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for {what}"))
        .unwrap_or_else(|| panic!("channel closed before {what}"))
}

struct Fixture {
    runtime: Arc<RecordingReplyRuntime>,
    protocol: SessionRunApplication,
}

async fn fixture(sessions: Vec<PersistedSession>, pending: Option<Pending>) -> Fixture {
    let repo = Arc::new(
        awaken_session_store::SqliteManagedSessionRepository::open_in_memory()
            .await
            .expect("observation repository"),
    );
    for session in sessions {
        create(repo.as_ref(), session).await;
    }
    let runtime = Arc::new(RecordingReplyRuntime::new(ReplyRuntimeOutcome::Accepted));
    let application = application_with_runtime(
        runtime.clone(),
        repo,
        Arc::new(RecordingEnvironmentSource::default()),
    );
    let protocol = SessionRunApplication::new(
        Arc::new(PendingProjection(pending)),
        application.run_admissions(),
        application.coordination(),
        |_| Ok(OWNER.into()),
        |_| Ok(Some("agent".into())),
    );
    Fixture { runtime, protocol }
}

fn commit(fixture: &Fixture, session: &str, snapshot: RunRecoverySnapshot) {
    fixture
        .runtime
        .boundaries
        .set_recovery_snapshot(session, &ThreadId(session.into()), snapshot);
}

#[tokio::test]
async fn a1_unknown_and_foreign_threads_have_nothing_to_resume() {
    let fixture = fixture(vec![persisted("observed-owned", false, "idle")], None).await;
    for (owner, thread) in [
        (OWNER, "never-created"),
        ("foreign-workspace", "observed-owned"),
    ] {
        let (sink, mut receiver) = channel();
        let observed = fixture
            .protocol
            .observe_in_flight_for_owner(owner, thread, None, sink)
            .await
            .expect("an unseen Thread is not an error");
        assert!(observed.is_none(), "{owner}/{thread}");
        assert!(
            receiver.try_recv().is_err(),
            "{owner}/{thread} sent nothing"
        );
    }
}

#[tokio::test]
async fn a2_a_running_run_is_followed_to_its_ended_outcome() {
    let session = "observed-ended";
    let fixture = fixture(vec![persisted(session, false, "idle")], None).await;
    commit(
        &fixture,
        session,
        thread_snapshot(
            session,
            RunState::Running,
            vec![text("u1", Role::User, "hi")],
        ),
    );
    let (sink, mut receiver) = channel();
    let protocol = Arc::new(fixture.protocol);
    let observing = {
        let protocol = protocol.clone();
        tokio::spawn(async move {
            protocol
                .observe_in_flight_for_owner(OWNER, session, Some("u1"), sink)
                .await
        })
    };
    assert_eq!(
        next(&mut receiver, "RunStarted").await,
        AgentEvent::Fact(Fact::RunStarted)
    );
    fixture.runtime.boundaries.set_recovery_snapshot(
        session,
        &ThreadId(session.into()),
        thread_snapshot(
            session,
            RunState::Ended(EndCause::NaturalEnd),
            vec![
                text("u1", Role::User, "hi"),
                text("a1", Role::Assistant, "answer"),
            ],
        ),
    );
    assert_eq!(
        next(&mut receiver, "the committed answer").await,
        AgentEvent::Delta(Delta::TextDelta {
            delta: "answer".into()
        })
    );
    let outcome = observing
        .await
        .unwrap()
        .unwrap()
        .expect("a Run was in flight");
    assert_eq!(outcome.state(), &RunState::Ended(EndCause::NaturalEnd));
    assert_eq!(outcome.run_id(), Some(&RunId(RUN.into())));
    assert_eq!(
        outcome
            .new_messages
            .iter()
            .map(|message| message.id.0.as_str())
            .collect::<Vec<_>>(),
        vec!["a1"]
    );
}

#[tokio::test]
async fn a3_an_awaiting_settlement_carries_the_projected_pending_tool() {
    let session = "observed-awaiting";
    let pending = Pending {
        tool_use_id: "approve-me".into(),
        name: "write".into(),
        input: serde_json::json!({"path": "a.txt"}),
        client_executed: false,
    };
    let fixture = fixture(
        vec![persisted(session, false, "idle")],
        Some(pending.clone()),
    )
    .await;
    commit(
        &fixture,
        session,
        thread_snapshot(
            session,
            RunState::Running,
            vec![text("u1", Role::User, "hi")],
        ),
    );
    let (sink, mut receiver) = channel();
    let runtime = fixture.runtime.clone();
    let observing = tokio::spawn(async move {
        fixture
            .protocol
            .observe_in_flight_for_owner(OWNER, session, Some("u1"), sink)
            .await
    });
    next(&mut receiver, "RunStarted").await;
    runtime.boundaries.set_recovery_snapshot(
        session,
        &ThreadId(session.into()),
        thread_snapshot(
            session,
            RunState::Awaiting,
            vec![text("u1", Role::User, "hi")],
        ),
    );
    let outcome = observing
        .await
        .unwrap()
        .unwrap()
        .expect("a Run was in flight");
    assert_eq!(outcome.state(), &RunState::Awaiting);
    assert_eq!(outcome.pending(), Some(&pending));
}

#[tokio::test]
async fn a4_an_admitted_run_is_announced_from_the_session_root_before_its_first_commit() {
    let session = "observed-admitted";
    let session_id = SessionId::from(session);
    let legacy = persisted(session, false, "idle");
    let mut root = PersistedSession::frozen_with_budget(
        session,
        legacy.frozen_baseline().unwrap().clone(),
        legacy.resources,
        legacy.mcp,
        legacy.title,
        legacy.metadata,
        legacy.tools,
        legacy.budget,
    );
    let run = RunId(RUN.into());
    let operation =
        awaken_session_execution_contract::session_run_activity_operation_id(&session_id, &run);
    assert!(root.begin_activity_epoch_at(
        1,
        Some((operation.as_str(), &ThreadId(session.into()), &run))
    ));
    let fixture = fixture(vec![root], None).await;
    // No committed Run of this id yet: the Thread holds an older, ended one.
    let mut before = thread_snapshot(
        session,
        RunState::Ended(EndCause::NaturalEnd),
        vec![text("u0", Role::User, "earlier")],
    );
    before.runs[0].id = RunId("earlier-run".into());
    before.latest_run_id = Some(RunId("earlier-run".into()));
    before.claimed_run_id = RunId("earlier-run".into());
    commit(&fixture, session, before);
    let (sink, mut receiver) = channel();
    let runtime = fixture.runtime.clone();
    let observing = tokio::spawn(async move {
        fixture
            .protocol
            .observe_in_flight_for_owner(OWNER, session, Some("u0"), sink)
            .await
    });
    assert_eq!(
        next(&mut receiver, "RunStarted before the first commit").await,
        AgentEvent::Fact(Fact::RunStarted)
    );
    let mut settled = thread_snapshot(
        session,
        RunState::Ended(EndCause::NaturalEnd),
        vec![
            text("u0", Role::User, "earlier"),
            text("u1", Role::User, "hi"),
            text("a1", Role::Assistant, "answer"),
        ],
    );
    settled.runs.insert(
        0,
        RunRecord {
            id: RunId("earlier-run".into()),
            thread_id: ThreadId(session.into()),
            state: RunState::Ended(EndCause::NaturalEnd),
        },
    );
    runtime
        .boundaries
        .set_recovery_snapshot(session, &ThreadId(session.into()), settled);
    let outcome = observing
        .await
        .unwrap()
        .unwrap()
        .expect("the admitted Run was followed");
    assert_eq!(outcome.run_id(), Some(&run));
    assert_eq!(
        outcome
            .new_messages
            .iter()
            .map(|message| message.id.0.as_str())
            .collect::<Vec<_>>(),
        vec!["u1", "a1"]
    );
}

#[tokio::test]
async fn a5_child_thread_observation_streams_owned_child_and_hides_unowned_or_foreign() {
    // Cause/effect decision table (P0-2) through the REAL SessionRunApplication:
    // - A5a: unowned child id or foreign workspace -> Ok(None), nothing sent;
    // - A5b: owned child with no running Run -> Ok(None), nothing sent;
    // - A5c: owned child with an in-flight Run (while parent has no running Run) ->
    //        emits RunStarted, follows child snapshot to NaturalEnd, returns child messages.
    let parent = "parent-observed-child";
    // `RecordingReplyRuntime::coordinated_threads` owns `reply-child` for any parent Session.
    let child = "reply-child";
    let fixture = fixture(vec![persisted(parent, false, "idle")], None).await;

    // A5a: unowned child & foreign workspace return Ok(None) with zero events.
    for (owner, child_id) in [(OWNER, "sthr_not_owned"), ("foreign-workspace", child)] {
        let (sink, mut receiver) = channel();
        let observed = fixture
            .protocol
            .observe_in_flight_child_thread_for_owner(owner, parent, child_id, None, sink)
            .await
            .expect("unowned/foreign child is not an error");
        assert!(observed.is_none(), "A5a {owner}/{child_id}");
        assert!(receiver.try_recv().is_err(), "A5a {owner}/{child_id}");
    }

    // A5b: owned child with no running Run returns Ok(None).
    {
        let (sink, mut receiver) = channel();
        let observed = fixture
            .protocol
            .observe_in_flight_child_thread_for_owner(OWNER, parent, child, None, sink)
            .await
            .expect("idle child returns Ok(None)");
        assert!(observed.is_none(), "A5b idle child");
        assert!(receiver.try_recv().is_err(), "A5b idle child");
    }

    // A5c: owned child has a running Run while parent is idle -> follows child Run to End.
    fixture.runtime.boundaries.set_recovery_snapshot(
        parent,
        &ThreadId(child.into()),
        thread_snapshot(
            child,
            RunState::Running,
            vec![text("cu1", Role::User, "dig")],
        ),
    );
    let (sink, mut receiver) = channel();
    let runtime = fixture.runtime.clone();
    let protocol = Arc::new(fixture.protocol);
    let observing = {
        let protocol = protocol.clone();
        tokio::spawn(async move {
            protocol
                .observe_in_flight_child_thread_for_owner(OWNER, parent, child, Some("cu1"), sink)
                .await
        })
    };
    assert_eq!(
        next(&mut receiver, "child RunStarted").await,
        AgentEvent::Fact(Fact::RunStarted)
    );
    runtime.boundaries.set_recovery_snapshot(
        parent,
        &ThreadId(child.into()),
        thread_snapshot(
            child,
            RunState::Ended(EndCause::NaturalEnd),
            vec![
                text("cu1", Role::User, "dig"),
                text("ca1", Role::Assistant, "child findings"),
            ],
        ),
    );
    let outcome = observing
        .await
        .unwrap()
        .unwrap()
        .expect("A5c child Run followed to settlement");
    assert_eq!(outcome.run_id(), Some(&RunId(RUN.into())));
    assert_eq!(
        outcome
            .new_messages
            .iter()
            .map(|message| message.id.0.as_str())
            .collect::<Vec<_>>(),
        vec!["ca1"]
    );
}
