//! Integration test: a streamed AG-UI turn emits `TOOL_CALL_START` +
//! `TOOL_CALL_ARGS` argument deltas live and closes with `TOOL_CALL_END` +
//! `RUN_FINISHED`, over a real chunked SSE body driven through the axum router.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use awaken_agent_contract::agent::content::ContentBlock;
use awaken_agent_contract::agent::message::{Id, Message, Role};
use awaken_agent_contract::agent::run::Id as RunId;
use awaken_agent_contract::event::{AgentEvent, Delta, Fact};
use awaken_agent_contract::stream::event::Event;
use awaken_agent_contract::stream::sink::Sink as StreamSink;
use awaken_runtime_contract::runs::{OwnedRuns, Pending, RunError, RunResume, Runs, StepOutcome};
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use serde_json::{Value, json};
use tokio::sync::Notify;
use tower::ServiceExt;

struct StreamingMock;

#[async_trait::async_trait]
impl Runs for StreamingMock {
    async fn run(
        &self,
        _operation_id: &str,
        _thread: &str,
        _agent: Option<String>,
        _messages: Vec<Message>,
    ) -> Result<StepOutcome, RunError> {
        Ok(committed())
    }

    async fn run_streaming(
        &self,
        _operation_id: &str,
        _thread: &str,
        _agent: Option<String>,
        _messages: Vec<Message>,
        sink: Arc<dyn StreamSink>,
    ) -> Result<StepOutcome, RunError> {
        let run = RunId("r1".into());
        for kind in [
            AgentEvent::Fact(Fact::RunStarted),
            AgentEvent::Delta(Delta::TextDelta {
                delta: "reading ".into(),
            }),
            AgentEvent::Delta(Delta::ToolCallDelta {
                id: "c1".into(),
                name: "read".into(),
                args_delta: "".into(),
            }),
            AgentEvent::Delta(Delta::ToolCallDelta {
                id: "c1".into(),
                name: "read".into(),
                args_delta: "{\"path\":".into(),
            }),
            AgentEvent::Delta(Delta::ToolCallDelta {
                id: "c1".into(),
                name: "read".into(),
                args_delta: "\"x\"}".into(),
            }),
            AgentEvent::Fact(Fact::RunFinished { exhausted: false }),
        ] {
            sink.send(Event {
                run_id: run.clone(),
                kind,
            })
            .await
            .unwrap();
        }
        Ok(committed())
    }

    async fn resume(
        &self,
        _operation_id: &str,
        _thread: &str,
        _tool_use_id: &str,
        _resume: RunResume,
    ) -> Result<StepOutcome, RunError> {
        unreachable!()
    }

    async fn pending(&self, _thread: &str) -> Result<Option<Pending>, RunError> {
        Ok(None)
    }

    async fn history(&self, _thread: &str) -> Result<Vec<Message>, RunError> {
        Ok(Vec::new())
    }

    fn model(&self) -> String {
        "mock".into()
    }
}

fn committed() -> StepOutcome {
    StepOutcome::awaiting(
        vec![Message {
            id: Id("a1".into()),
            role: Role::Assistant,
            content: vec![ContentBlock::ToolUse {
                id: "c1".into(),
                name: "read".into(),
                input: json!({"path": "x"}),
            }],
        }],
        Some(Pending {
            tool_use_id: "c1".into(),
            name: "read".into(),
            input: json!({"path": "x"}),
            client_executed: true,
        }),
    )
}

async fn frames() -> Vec<Value> {
    frames_for(Arc::new(StreamingMock)).await
}

async fn frames_for(runtime: Arc<dyn Runs>) -> Vec<Value> {
    let app = awaken_protocol_ag_ui::router::router(runtime, "test-workspace".into());
    let body = json!({
        "threadId": "t1",
        "runId": "r1",
        "messages": [{ "role": "user", "content": "go" }],
    });
    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/ag-ui")
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let text = String::from_utf8(bytes.to_vec()).unwrap();
    text.lines()
        .filter_map(|l| l.strip_prefix("data: "))
        .map(|d| serde_json::from_str(d).unwrap())
        .collect()
}

#[tokio::test]
async fn streams_tool_call_args_then_closes_with_end_and_finish() {
    let frames = frames().await;
    let types: Vec<&str> = frames.iter().map(|f| f["type"].as_str().unwrap()).collect();

    let idx = |t: &str| types.iter().position(|k| *k == t);
    let start = idx("RUN_STARTED").expect("RUN_STARTED");
    let tool_start = idx("TOOL_CALL_START").expect("TOOL_CALL_START");
    let first_args = idx("TOOL_CALL_ARGS").expect("TOOL_CALL_ARGS");
    let tool_end = idx("TOOL_CALL_END").expect("TOOL_CALL_END");
    let finish = idx("RUN_FINISHED").expect("RUN_FINISHED");
    assert!(start < tool_start && tool_start < first_args && first_args < tool_end);
    assert!(tool_end < finish);
    assert_eq!(types.iter().filter(|k| **k == "RUN_STARTED").count(), 1);

    // The argument deltas concatenate to the full tool input JSON.
    let joined: String = frames
        .iter()
        .filter(|f| f["type"] == "TOOL_CALL_ARGS")
        .map(|f| f["delta"].as_str().unwrap())
        .collect();
    assert_eq!(joined, "{\"path\":\"x\"}");
}

struct PrefixMock {
    events: Vec<AgentEvent>,
    outcome: StepOutcome,
}

#[async_trait::async_trait]
impl Runs for PrefixMock {
    async fn run(
        &self,
        _operation_id: &str,
        _thread: &str,
        _agent: Option<String>,
        _messages: Vec<Message>,
    ) -> Result<StepOutcome, RunError> {
        Ok(self.outcome.clone())
    }

    async fn run_streaming(
        &self,
        _operation_id: &str,
        _thread: &str,
        _agent: Option<String>,
        _messages: Vec<Message>,
        sink: Arc<dyn StreamSink>,
    ) -> Result<StepOutcome, RunError> {
        for kind in self.events.clone() {
            sink.send(Event {
                run_id: RunId("r1".into()),
                kind,
            })
            .await
            .unwrap();
        }
        Ok(self.outcome.clone())
    }

    async fn resume(
        &self,
        _operation_id: &str,
        _thread: &str,
        _tool_use_id: &str,
        _resume: RunResume,
    ) -> Result<StepOutcome, RunError> {
        unreachable!()
    }

    async fn pending(&self, _thread: &str) -> Result<Option<Pending>, RunError> {
        Ok(None)
    }

    async fn history(&self, _thread: &str) -> Result<Vec<Message>, RunError> {
        Ok(Vec::new())
    }

    fn model(&self) -> String {
        "mock".into()
    }
}

#[tokio::test]
async fn run_started_and_reasoning_only_prefix_keeps_committed_text_once() {
    /* Router/SSE decision table. Causes: C1 one RunStarted fact; C2 a private
     * reasoning delta; C3 completion commits public text. Effects: E1 exactly
     * one RUN_STARTED; E2 balanced REASONING_START/END with the same id and no
     * private bytes; E3 reasoning ends before text starts; E4 text uses a
     * different id and appears once; E5 RUN_FINISHED is last. Rule
     * CE-AG3/AG4: C1+C2+C3=>E1+E2+E3+E4+E5. The shared Runtime and committed
     * outcome remain authoritative; this test covers only Router serialization. */
    let frames = frames_for(Arc::new(PrefixMock {
        events: vec![
            AgentEvent::Fact(Fact::RunStarted),
            AgentEvent::Delta(Delta::ReasoningDelta {
                delta: "hmm".into(),
            }),
        ],
        outcome: StepOutcome::ended(
            vec![Message::text(Id("a1".into()), Role::Assistant, "answer")],
            awaken_agent_contract::agent::run::EndCause::NaturalEnd,
        ),
    }))
    .await;
    assert_eq!(
        frames
            .iter()
            .filter(|frame| frame["type"] == "RUN_STARTED")
            .count(),
        1
    );
    assert_eq!(
        frames
            .iter()
            .filter(|frame| frame["type"] == "TEXT_MESSAGE_CONTENT" && frame["delta"] == "answer")
            .count(),
        1
    );
    let position = |kind: &str| {
        frames
            .iter()
            .position(|frame| frame["type"] == kind)
            .unwrap_or_else(|| panic!("missing {kind}: {frames:?}"))
    };
    let reasoning_start = position("REASONING_START");
    let reasoning_end = position("REASONING_END");
    let text_start = position("TEXT_MESSAGE_START");
    let finish = position("RUN_FINISHED");
    assert!(reasoning_start < reasoning_end && reasoning_end < text_start && text_start < finish);
    assert_eq!(
        frames[reasoning_start]["messageId"],
        frames[reasoning_end]["messageId"]
    );
    assert_ne!(
        frames[reasoning_start]["messageId"],
        frames[text_start]["messageId"]
    );
    assert!(
        !serde_json::to_string(&frames).unwrap().contains("hmm"),
        "private reasoning bytes reached SSE: {frames:?}"
    );
    assert_eq!(frames.last().unwrap()["type"], "RUN_FINISHED");
}

#[tokio::test]
async fn text_only_prefix_and_committed_tool_emit_one_complete_tool_bracket() {
    // CE-AG7 router rule: L=empty and F={c1} after visible text requires a full
    // tool bracket; the committed call must not appear as an orphan END.
    let frames = frames_for(Arc::new(PrefixMock {
        events: vec![
            AgentEvent::Fact(Fact::RunStarted),
            AgentEvent::Delta(Delta::TextDelta {
                delta: "reading".into(),
            }),
        ],
        outcome: committed(),
    }))
    .await;
    for kind in ["TOOL_CALL_START", "TOOL_CALL_ARGS", "TOOL_CALL_END"] {
        assert_eq!(
            frames.iter().filter(|frame| frame["type"] == kind).count(),
            1
        );
    }
}

#[tokio::test]
async fn live_only_tool_is_closed_when_not_present_in_committed_outcome() {
    // Causes: the fixtures below establish `live only tool` with the concrete inputs, state,
    // dependencies, and failure triggers used by this case.
    // Effects: the observable result `is closed when not present in committed outcome` and every
    // asserted state transition or side effect must hold.
    // Constraints/invariants: this adapter owns only its public wire mapping; the shared neutral
    // Runtime and committed facts remain the single execution authority.
    // Coverage rationale: `live only tool` is one independent branch selecting `is closed when not
    // present in committed outcome`; a multi-row decision table is not applicable, and sibling
    // tests own alternate causes.
    // CE-AG9 router rule: L={c1}, F=empty. Completion closes c1 before the
    // terminal event so a client never retains an open tool input bracket.
    let frames = frames_for(Arc::new(PrefixMock {
        events: vec![
            AgentEvent::Fact(Fact::RunStarted),
            AgentEvent::Delta(Delta::ToolCallDelta {
                id: "c1".into(),
                name: "read".into(),
                args_delta: "{".into(),
            }),
        ],
        outcome: StepOutcome::ended(
            Vec::new(),
            awaken_agent_contract::agent::run::EndCause::NaturalEnd,
        ),
    }))
    .await;
    assert_eq!(
        frames
            .iter()
            .filter(|frame| frame["type"] == "TOOL_CALL_START")
            .count(),
        1
    );
    assert_eq!(
        frames
            .iter()
            .filter(|frame| frame["type"] == "TOOL_CALL_END")
            .count(),
        1
    );
}

/// A runtime that streams best-effort live text until its sink closes, recording
/// when it observes the close. Paced so the buffer stays small and a client
/// disconnect propagates within a couple of iterations; the cap guards against a
/// regression that never notices the hang-up.
struct HangupProbe {
    observed_close: Arc<AtomicBool>,
    interrupted: Arc<AtomicBool>,
    interrupted_threads: Arc<Mutex<Vec<String>>>,
    closed: Arc<Notify>,
    release_after_close: Option<Arc<Notify>>,
    finished: Arc<Notify>,
}

#[async_trait::async_trait]
impl Runs for HangupProbe {
    async fn run(
        &self,
        _operation_id: &str,
        _thread: &str,
        _agent: Option<String>,
        _messages: Vec<Message>,
    ) -> Result<StepOutcome, RunError> {
        unreachable!("the disconnect test only streams")
    }

    async fn run_streaming(
        &self,
        _operation_id: &str,
        _thread: &str,
        _agent: Option<String>,
        _messages: Vec<Message>,
        sink: Arc<dyn StreamSink>,
    ) -> Result<StepOutcome, RunError> {
        let run = RunId("r1".into());
        for _ in 0..10_000 {
            let sent = sink
                .send(Event {
                    run_id: run.clone(),
                    kind: AgentEvent::Delta(Delta::TextDelta { delta: "x".into() }),
                })
                .await;
            if sent.is_err() {
                self.observed_close.store(true, Ordering::SeqCst);
                self.closed.notify_one();
                if let Some(release) = &self.release_after_close {
                    release.notified().await;
                }
                break;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        self.finished.notify_one();
        Ok(StepOutcome::ended(
            Vec::new(),
            awaken_agent_contract::agent::run::EndCause::NaturalEnd,
        ))
    }

    async fn resume(
        &self,
        _operation_id: &str,
        _thread: &str,
        _tool_use_id: &str,
        _resume: RunResume,
    ) -> Result<StepOutcome, RunError> {
        unreachable!()
    }
    async fn interrupt(&self, thread: &str) -> Result<(), RunError> {
        self.interrupted.store(true, Ordering::SeqCst);
        self.interrupted_threads.lock().unwrap().push(thread.into());
        Ok(())
    }
    async fn pending(&self, _thread: &str) -> Result<Option<Pending>, RunError> {
        Ok(None)
    }
    async fn history(&self, _thread: &str) -> Result<Vec<Message>, RunError> {
        Ok(Vec::new())
    }
    fn model(&self) -> String {
        "mock".into()
    }
}

#[async_trait::async_trait]
impl OwnedRuns for HangupProbe {
    async fn run_streaming_for_owner(
        &self,
        _: &str,
        operation_id: &str,
        thread: &str,
        agent: Option<String>,
        messages: Vec<Message>,
        sink: Arc<dyn StreamSink>,
    ) -> Result<StepOutcome, RunError> {
        self.run_streaming(operation_id, thread, agent, messages, sink)
            .await
    }

    async fn resume_for_owner(
        &self,
        _: &str,
        _: &str,
        _: &str,
        _: &str,
        _: RunResume,
    ) -> Result<StepOutcome, RunError> {
        unreachable!()
    }

    async fn observe_in_flight_for_owner(
        &self,
        _: &str,
        _: &str,
        _: Option<&str>,
        _: std::sync::Arc<awaken_runtime_contract::runs::EventForwardingSink>,
    ) -> Result<
        Option<awaken_runtime_contract::runs::StepOutcome>,
        awaken_runtime_contract::runs::RunError,
    > {
        Ok(None)
    }
}

#[tokio::test]
async fn a_client_hangup_mid_stream_stops_the_producer_without_hanging() {
    let observed_close = Arc::new(AtomicBool::new(false));
    let interrupted = Arc::new(AtomicBool::new(false));
    let finished = Arc::new(Notify::new());
    let rt = Arc::new(HangupProbe {
        observed_close: observed_close.clone(),
        interrupted: interrupted.clone(),
        interrupted_threads: Arc::new(Mutex::new(Vec::new())),
        closed: Arc::new(Notify::new()),
        release_after_close: None,
        finished: finished.clone(),
    });
    let app = awaken_protocol_ag_ui::router::router(rt, "test-workspace".into());
    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/ag-ui")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({ "threadId": "t1", "messages": [{ "role": "user", "content": "go" }] })
                        .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);

    // The client disconnects mid-stream: drop the response and its streaming body
    // without reading it. The producer's `out_tx.send(...).is_err()` branch must
    // fire and return, dropping the sink receiver so the runtime sees the close —
    // and the whole thing must terminate, not hang or spin.
    drop(response);
    tokio::time::timeout(Duration::from_secs(5), finished.notified())
        .await
        .expect("run_streaming must terminate after the client hangs up (no hang)");
    assert!(
        observed_close.load(Ordering::SeqCst),
        "the runtime observed the sink closing once the client disconnected"
    );
    assert!(interrupted.load(Ordering::SeqCst));
}

#[tokio::test]
async fn owner_scoped_hangup_detaches_without_interrupting_the_turn() {
    // Causes: C1 an owner-scoped Session Run starts; C2 the AG-UI observer
    // leaves; C3 the original executor later returns. Effects: E1 C2 closes
    // only the live sink, without interrupt; E2 C3 completes that same drive.
    // R1=C1+C2->E1, R2=R1+C3->E2. The adjacent local case retains interrupt.
    let observed_close = Arc::new(AtomicBool::new(false));
    let interrupted = Arc::new(AtomicBool::new(false));
    let closed = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let finished = Arc::new(Notify::new());
    let rt = Arc::new(HangupProbe {
        observed_close: observed_close.clone(),
        interrupted: interrupted.clone(),
        interrupted_threads: Arc::new(Mutex::new(Vec::new())),
        closed: closed.clone(),
        release_after_close: Some(release.clone()),
        finished: finished.clone(),
    });
    let app = awaken_protocol_ag_ui::router::router_with_owner_scope(rt).layer(axum::Extension(
        awaken_runtime_contract::runs::scope::WorkspaceScope("test-workspace".into()),
    ));
    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/ag-ui")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({ "threadId": "t1", "messages": [{ "role": "user", "content": "go" }] })
                        .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    drop(response);
    tokio::time::timeout(Duration::from_secs(5), closed.notified())
        .await
        .expect("the best-effort sink closes after the observer leaves");
    assert!(observed_close.load(Ordering::SeqCst), "R1");
    assert!(!interrupted.load(Ordering::SeqCst), "R1");
    release.notify_one();
    tokio::time::timeout(Duration::from_secs(5), finished.notified())
        .await
        .expect("the original hosted drive completes after disconnection");
    assert!(!interrupted.load(Ordering::SeqCst), "R2");
}

#[tokio::test]
async fn explicit_stop_uses_the_bound_ag_ui_thread() {
    // C1 a guarded DELETE presents the public Thread while the application
    // guard supplies its exact managed Session. E1 the existing interrupt port
    // sees only that resolved Session and responds 202 with its own Stop receipt; passive hang-up above
    // still does not issue this command (R1=C1->E1).
    let interrupted = Arc::new(AtomicBool::new(false));
    let interrupted_threads = Arc::new(Mutex::new(Vec::<String>::new()));
    let rt = Arc::new(HangupProbe {
        observed_close: Arc::new(AtomicBool::new(false)),
        interrupted: interrupted.clone(),
        interrupted_threads: interrupted_threads.clone(),
        closed: Arc::new(Notify::new()),
        release_after_close: None,
        finished: Arc::new(Notify::new()),
    });
    let app = awaken_protocol_ag_ui::router::router_with_owner_scope(rt)
        .layer(axum::Extension(
            awaken_runtime_contract::runs::scope::WorkspaceScope("test-workspace".into()),
        ))
        .layer(axum::Extension(
            awaken_runtime_contract::runs::scope::ResolvedResourceId("sesn_existing".into()),
        ));
    let response = app
        .oneshot(
            Request::builder()
                .method("DELETE")
                .uri("/v1/ag-ui/threads/customer-thread/runs")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::ACCEPTED);
    assert!(interrupted.load(Ordering::SeqCst), "R1");
    assert_eq!(
        interrupted_threads.lock().unwrap().as_slice(),
        &["sesn_existing"]
    );
}
