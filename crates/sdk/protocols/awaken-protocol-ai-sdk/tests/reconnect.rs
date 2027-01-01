//! `GET /v1/ai-sdk/threads/{thread}/stream`: the AI SDK `resumeStream`
//! convention over the neutral in-flight observer port.
//!
//! Cause/effect decision table. Causes: C1 the router's Run port is the
//! connection-bound Local one or the owner-scoped one; C2 the port finds no Run
//! in flight / attaches / refuses; C3 the `after` cursor in the query; C4 the
//! client hangs up while attached. Effects: E1 `204 No Content` (AI SDK: nothing
//! to resume); E2 a `200` UI Message Stream from `start` through the committed
//! `finish` and `[DONE]`, with each text fragment exactly once; E3 the port's
//! refusal as an HTTP status, not a stream frame; E4 the observer is dropped and
//! no interrupt reaches the Run.
//!
//! | Rule | C1 | C2 | C3 | C4 | Effect |
//! |---|---|---|---|---|---|
//! | R1 | Local | – | any | – | E1, the port is never asked |
//! | R2 | owner | none | trimmed / blank | – | E1, owner+thread+cursor forwarded |
//! | R3 | owner | attaches | given | – | E2 |
//! | R4 | owner | refuses, or the query has an unmodeled key | unknown | – | E3 |
//! | R5 | owner | attaches | any | yes | E4 |

use std::sync::{Arc, Mutex};
use std::time::Duration;

use awaken_agent_contract::agent::message::{Id as MessageId, Message, Role};
use awaken_agent_contract::agent::run::EndCause;
use awaken_agent_contract::event::{AgentEvent, Delta, Fact};
use awaken_agent_contract::stream::sink::Sink as StreamSink;
use awaken_runtime_contract::runs::scope::{ResolvedResourceId, WorkspaceScope};
use awaken_runtime_contract::runs::{
    EventForwardingSink, OwnedRuns, Pending, RunError, RunResume, Runs, StepOutcome,
};
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt;
use tokio::sync::Notify;
use tower::ServiceExt;

const OWNER: &str = "reconnect-workspace";

#[derive(Clone, Copy)]
enum Behavior {
    Nothing,
    Attach,
    Refuse,
    AttachAndHold,
}

/// Records every observer request and plays one scripted attachment.
struct Observer {
    behavior: Behavior,
    calls: Mutex<Vec<(String, String, Option<String>)>>,
    interrupts: Mutex<Vec<String>>,
    dropped: Arc<Notify>,
}

impl Observer {
    fn new(behavior: Behavior) -> Arc<Self> {
        Arc::new(Self {
            behavior,
            calls: Mutex::default(),
            interrupts: Mutex::default(),
            dropped: Arc::new(Notify::new()),
        })
    }
}

struct DropSignal(Arc<Notify>);

impl Drop for DropSignal {
    fn drop(&mut self) {
        self.0.notify_one();
    }
}

async fn emit(observer: &Arc<EventForwardingSink>, kind: AgentEvent) {
    assert!(observer.emit(kind), "the attached client is listening");
}

#[async_trait::async_trait]
impl Runs for Observer {
    async fn run(
        &self,
        _: &str,
        _: &str,
        _: Option<String>,
        _: Vec<Message>,
    ) -> Result<StepOutcome, RunError> {
        unreachable!("reconnect never submits")
    }

    async fn resume(
        &self,
        _: &str,
        _: &str,
        _: &str,
        _: RunResume,
    ) -> Result<StepOutcome, RunError> {
        unreachable!("reconnect never resumes")
    }

    async fn interrupt(&self, thread: &str) -> Result<(), RunError> {
        self.interrupts.lock().unwrap().push(thread.to_owned());
        Ok(())
    }

    async fn pending(&self, _: &str) -> Result<Option<Pending>, RunError> {
        Ok(None)
    }

    async fn history(&self, _: &str) -> Result<Vec<Message>, RunError> {
        Ok(Vec::new())
    }

    fn model(&self) -> String {
        "reconnect".into()
    }
}

#[async_trait::async_trait]
impl OwnedRuns for Observer {
    async fn run_streaming_for_owner(
        &self,
        _: &str,
        _: &str,
        _: &str,
        _: Option<String>,
        _: Vec<Message>,
        _: Arc<dyn StreamSink>,
    ) -> Result<StepOutcome, RunError> {
        unreachable!("reconnect never submits")
    }

    async fn resume_for_owner(
        &self,
        _: &str,
        _: &str,
        _: &str,
        _: &str,
        _: RunResume,
    ) -> Result<StepOutcome, RunError> {
        unreachable!("reconnect never resumes")
    }

    async fn observe_in_flight_for_owner(
        &self,
        owner_scope: &str,
        thread: &str,
        after_message_id: Option<&str>,
        sink: Arc<EventForwardingSink>,
    ) -> Result<Option<StepOutcome>, RunError> {
        self.calls.lock().unwrap().push((
            owner_scope.to_owned(),
            thread.to_owned(),
            after_message_id.map(str::to_owned),
        ));
        match self.behavior {
            Behavior::Nothing => Ok(None),
            Behavior::Refuse => Err(RunError::bad_request("message `x` is not committed")),
            Behavior::Attach => {
                emit(&sink, AgentEvent::Fact(Fact::RunStarted)).await;
                for chunk in ["Hel", "lo"] {
                    emit(
                        &sink,
                        AgentEvent::Delta(Delta::TextDelta {
                            delta: chunk.into(),
                        }),
                    )
                    .await;
                }
                Ok(Some(StepOutcome::ended(
                    vec![Message::text(
                        MessageId("a1".into()),
                        Role::Assistant,
                        "Hello",
                    )],
                    EndCause::NaturalEnd,
                )))
            }
            Behavior::AttachAndHold => {
                let _signal = DropSignal(self.dropped.clone());
                emit(&sink, AgentEvent::Fact(Fact::RunStarted)).await;
                std::future::pending().await
            }
        }
    }
}

fn owner_app(observer: Arc<Observer>) -> Router {
    awaken_protocol_ai_sdk::router::router_with_owner_scope(observer)
        .layer(axum::Extension(WorkspaceScope(OWNER.into())))
}

fn get(uri: &str) -> Request<Body> {
    Request::builder().uri(uri).body(Body::empty()).unwrap()
}

async fn body(response: axum::response::Response) -> String {
    let bytes = tokio::time::timeout(
        Duration::from_secs(30),
        to_bytes(response.into_body(), usize::MAX),
    )
    .await
    .expect("the stream closes")
    .unwrap();
    String::from_utf8(bytes.to_vec()).unwrap()
}

#[tokio::test]
async fn r1_a_connection_bound_local_port_has_nothing_to_resume() {
    let observer = Observer::new(Behavior::Attach);
    let response = awaken_protocol_ai_sdk::router(observer.clone(), OWNER.into())
        .oneshot(get("/v1/ai-sdk/threads/t1/stream"))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    assert!(observer.calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn r2_nothing_in_flight_is_no_content_and_forwards_owner_thread_and_cursor() {
    let observer = Observer::new(Behavior::Nothing);
    for (uri, cursor) in [
        ("/v1/ai-sdk/threads/t1/stream?after=%20m7%20", Some("m7")),
        ("/v1/ai-sdk/threads/t1/stream?after=", None),
        ("/v1/ai-sdk/threads/t1/stream", None),
    ] {
        let response = owner_app(observer.clone()).oneshot(get(uri)).await.unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT, "{uri}");
        assert_eq!(
            response.headers()["cache-control"],
            "no-store",
            "{uri} a reconnect answer is never cached"
        );
        assert_eq!(
            observer.calls.lock().unwrap().pop(),
            Some((OWNER.into(), "t1".into(), cursor.map(str::to_owned))),
            "{uri}"
        );
    }
    // The application guard's bound Session wins over the presented path id.
    let response = owner_app(observer.clone())
        .layer(axum::Extension(ResolvedResourceId(
            "managed-session".into(),
        )))
        .oneshot(get("/v1/ai-sdk/threads/customer-thread/stream"))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    assert_eq!(
        observer.calls.lock().unwrap().pop().map(|call| call.1),
        Some("managed-session".into())
    );
}

#[tokio::test]
async fn r3_an_attached_reconnect_streams_from_start_to_the_committed_finish() {
    let observer = Observer::new(Behavior::Attach);
    let response = owner_app(observer.clone())
        .oneshot(get("/v1/ai-sdk/threads/t1/stream?after=u1"))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["content-type"], "text/event-stream");
    assert_eq!(response.headers()["x-vercel-ai-ui-message-stream"], "v1");
    let body = body(response).await;
    let start = body.find("\"type\":\"start\"").expect(&body);
    let first = body.find("\"delta\":\"Hel\"").expect(&body);
    let second = body.find("\"delta\":\"lo\"").expect(&body);
    let finish = body.find("\"type\":\"finish\"").expect(&body);
    assert!(start < first && first < second && second < finish, "{body}");
    assert!(body.ends_with("data: [DONE]\n\n"), "{body}");
    assert!(
        !body.contains("\"Hello\""),
        "streamed text is not repeated by the committed tail: {body}"
    );
    assert!(observer.interrupts.lock().unwrap().is_empty());
}

#[tokio::test]
async fn r4_a_refused_reconnect_is_an_http_error_not_a_stream() {
    let observer = Observer::new(Behavior::Refuse);
    let response = owner_app(observer)
        .oneshot(get("/v1/ai-sdk/threads/t1/stream?after=x"))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert!(body(response).await.contains("is not committed"));
    // An unmodeled query key is refused before the port is asked.
    let observer = Observer::new(Behavior::Attach);
    let response = owner_app(observer.clone())
        .oneshot(get("/v1/ai-sdk/threads/t1/stream?after=u1&cursor=u2"))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert!(observer.calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn r5_a_reconnected_client_hang_up_drops_the_observer_without_interrupting() {
    let observer = Observer::new(Behavior::AttachAndHold);
    let dropped = observer.dropped.notified();
    tokio::pin!(dropped);
    dropped.as_mut().enable();
    let response = owner_app(observer.clone())
        .oneshot(get("/v1/ai-sdk/threads/t1/stream"))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let mut stream = response.into_body();
    let frame = tokio::time::timeout(Duration::from_secs(30), stream.frame())
        .await
        .expect("the first frame arrives")
        .expect("a frame")
        .unwrap();
    let first = String::from_utf8(frame.into_data().unwrap().to_vec()).unwrap();
    assert!(first.contains("\"type\":\"start\""), "{first}");
    drop(stream);
    tokio::time::timeout(Duration::from_secs(30), dropped)
        .await
        .expect("the observer is dropped once its client is gone");
    assert!(
        observer.interrupts.lock().unwrap().is_empty(),
        "a reconnecting observer never cancels the Run"
    );
}

/// Decision table DT-CHAT-NATIVE:
/// C1 `GET /v1/ai-sdk/chat/{tid}/stream` (AI SDK `DefaultChatTransport` default
/// `${api}/${chatId}/stream` reconnect URL) with idle vs live Run & `after` cursor;
/// C2 `ResolvedResourceId` extension from `application_guard`.
/// Effects: E1 idle returns 204 `no-store` forwarding cursor & resolved Session;
/// E2 live Run streams identical UI Message Stream v1 SSE frames as `/threads/{tid}/stream`.
#[tokio::test]
async fn r6_native_chat_stream_alias_matches_default_chat_transport_convention() {
    let idle = Observer::new(Behavior::Nothing);
    let idle_res = owner_app(idle.clone())
        .oneshot(get("/v1/ai-sdk/chat/t1/stream?after=%20m7%20"))
        .await
        .unwrap();
    assert_eq!(idle_res.status(), StatusCode::NO_CONTENT);
    assert_eq!(idle_res.headers()["cache-control"], "no-store");
    assert_eq!(
        idle.calls.lock().unwrap().pop(),
        Some((OWNER.into(), "t1".into(), Some("m7".into())))
    );

    // Application guard's ResolvedResourceId takes precedence on /v1/ai-sdk/chat/{tid}/stream
    let guarded_res = owner_app(idle.clone())
        .layer(axum::Extension(ResolvedResourceId(
            "managed-session".into(),
        )))
        .oneshot(get("/v1/ai-sdk/chat/customer-thread/stream"))
        .await
        .unwrap();
    assert_eq!(guarded_res.status(), StatusCode::NO_CONTENT);
    assert_eq!(
        idle.calls.lock().unwrap().pop().map(|c| c.1),
        Some("managed-session".into())
    );

    // Live Run streams standard UI Message Stream v1 SSE frames
    let live = Observer::new(Behavior::Attach);
    let live_res = owner_app(live.clone())
        .oneshot(get("/v1/ai-sdk/chat/t1/stream?after=u1"))
        .await
        .unwrap();
    assert_eq!(live_res.status(), StatusCode::OK);
    assert_eq!(live_res.headers()["content-type"], "text/event-stream");
    assert_eq!(live_res.headers()["x-vercel-ai-ui-message-stream"], "v1");
    let wire = body(live_res).await;
    assert!(wire.contains("\"type\":\"start\""), "{wire}");
    assert!(wire.contains("\"delta\":\"Hel\""), "{wire}");
    assert!(wire.contains("\"type\":\"finish\""), "{wire}");
}

/// Decision table DT-CHILD-ROUTES:
/// C1 `GET /v1/ai-sdk/threads/{tid}/children` returns child thread summaries from `OwnedRuns`;
/// C2 flat child `GET /v1/ai-sdk/threads/{sthr}/messages` with `ResolvedParentSessionId` routes to
/// `history_child_thread_for_owner`;
/// C3 flat child `DELETE /v1/ai-sdk/threads/{sthr}/runs` with `ResolvedParentSessionId` routes to
/// `stop_child_thread_for_owner` and NEVER interrupts the primary Session.
#[tokio::test]
async fn r7_flat_child_thread_list_history_and_isolated_stop() {
    use awaken_runtime_contract::runs::scope::ResolvedParentSessionId;
    use awaken_runtime_contract::runs::{ChildThreadSummary, StopReceipt};

    struct ChildProbe {
        primary_stops: Mutex<Vec<String>>,
        child_stops: Mutex<Vec<(String, String, String)>>,
        child_histories: Mutex<Vec<(String, String, String)>>,
        child_streams: Mutex<Vec<(String, String, String)>>,
    }

    #[async_trait::async_trait]
    impl Runs for ChildProbe {
        async fn run(
            &self,
            _: &str,
            _: &str,
            _: Option<String>,
            _: Vec<Message>,
        ) -> Result<StepOutcome, RunError> {
            unreachable!()
        }
        async fn resume(
            &self,
            _: &str,
            _: &str,
            _: &str,
            _: RunResume,
        ) -> Result<StepOutcome, RunError> {
            unreachable!()
        }
        async fn interrupt(&self, thread: &str) -> Result<(), RunError> {
            self.primary_stops.lock().unwrap().push(thread.to_owned());
            Ok(())
        }
        async fn pending(&self, _: &str) -> Result<Option<Pending>, RunError> {
            Ok(None)
        }
        async fn history(&self, _: &str) -> Result<Vec<Message>, RunError> {
            Ok(Vec::new())
        }
        fn model(&self) -> String {
            "child-probe".into()
        }
    }

    #[async_trait::async_trait]
    impl OwnedRuns for ChildProbe {
        async fn run_streaming_for_owner(
            &self,
            _: &str,
            _: &str,
            _: &str,
            _: Option<String>,
            _: Vec<Message>,
            _: Arc<dyn StreamSink>,
        ) -> Result<StepOutcome, RunError> {
            unreachable!()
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
            _: Arc<EventForwardingSink>,
        ) -> Result<Option<StepOutcome>, RunError> {
            Ok(None)
        }
        async fn list_child_threads_for_owner(
            &self,
            owner_scope: &str,
            session_id: &str,
        ) -> Result<Vec<ChildThreadSummary>, RunError> {
            assert_eq!(owner_scope, OWNER);
            assert_eq!(session_id, "sesn_parent_1");
            Ok(vec![ChildThreadSummary {
                id: "sthr_researcher_1".into(),
                parent_thread_id: session_id.into(),
                target_kind: "agent".into(),
                agent_id: Some("researcher".into()),
                latest_run_id: Some("run_sub_1".into()),
            }])
        }
        async fn history_child_thread_for_owner(
            &self,
            owner_scope: &str,
            session_id: &str,
            child_thread_id: &str,
        ) -> Result<Vec<Message>, RunError> {
            self.child_histories.lock().unwrap().push((
                owner_scope.to_owned(),
                session_id.to_owned(),
                child_thread_id.to_owned(),
            ));
            Ok(vec![Message::text(
                awaken_agent_contract::agent::message::Id("m_child_1".into()),
                awaken_agent_contract::agent::message::Role::User,
                "child prompt",
            )])
        }
        async fn stop_child_thread_for_owner(
            &self,
            owner_scope: &str,
            session_id: &str,
            child_thread_id: &str,
        ) -> Result<StopReceipt, RunError> {
            self.child_stops.lock().unwrap().push((
                owner_scope.to_owned(),
                session_id.to_owned(),
                child_thread_id.to_owned(),
            ));
            Ok(StopReceipt::issue(child_thread_id))
        }
        async fn observe_in_flight_child_thread_for_owner(
            &self,
            owner_scope: &str,
            session_id: &str,
            child_thread_id: &str,
            _: Option<&str>,
            _: Arc<EventForwardingSink>,
        ) -> Result<Option<StepOutcome>, RunError> {
            self.child_streams.lock().unwrap().push((
                owner_scope.to_owned(),
                session_id.to_owned(),
                child_thread_id.to_owned(),
            ));
            Ok(None)
        }
    }

    let probe = Arc::new(ChildProbe {
        primary_stops: Mutex::new(Vec::new()),
        child_stops: Mutex::new(Vec::new()),
        child_histories: Mutex::new(Vec::new()),
        child_streams: Mutex::new(Vec::new()),
    });

    // C1: GET .../children lists subthreads for resolved parent session
    let list_res = awaken_protocol_ai_sdk::router_with_owner_scope(probe.clone())
        .layer(axum::Extension(WorkspaceScope(OWNER.into())))
        .layer(axum::Extension(ResolvedResourceId("sesn_parent_1".into())))
        .oneshot(get("/v1/ai-sdk/threads/customer-thread/children"))
        .await
        .unwrap();
    assert_eq!(list_res.status(), StatusCode::OK);
    let list_json: serde_json::Value = serde_json::from_str(&body(list_res).await).unwrap();
    assert_eq!(list_json["items"][0]["id"], "sthr_researcher_1");
    assert_eq!(list_json["items"][0]["agent_id"], "researcher");

    // C2: flat child GET .../messages routes through history_child_thread_for_owner
    let hist_res = awaken_protocol_ai_sdk::router_with_owner_scope(probe.clone())
        .layer(axum::Extension(WorkspaceScope(OWNER.into())))
        .layer(axum::Extension(ResolvedResourceId(
            "sthr_researcher_1".into(),
        )))
        .layer(axum::Extension(ResolvedParentSessionId(
            "sesn_parent_1".into(),
        )))
        .oneshot(get("/v1/ai-sdk/threads/sthr_researcher_1/messages"))
        .await
        .unwrap();
    assert_eq!(hist_res.status(), StatusCode::OK);
    let hist_json: serde_json::Value = serde_json::from_str(&body(hist_res).await).unwrap();
    assert_eq!(hist_json["items"].as_array().unwrap().len(), 1);
    assert_eq!(
        probe.child_histories.lock().unwrap().as_slice(),
        &[(
            OWNER.to_owned(),
            "sesn_parent_1".to_owned(),
            "sthr_researcher_1".to_owned(),
        )]
    );

    // C3: flat child DELETE .../runs routes through stop_child_thread_for_owner (primary untouched!)
    let stop_req = Request::builder()
        .method("DELETE")
        .uri("/v1/ai-sdk/threads/sthr_researcher_1/runs")
        .body(Body::empty())
        .unwrap();
    let stop_res = awaken_protocol_ai_sdk::router_with_owner_scope(probe.clone())
        .layer(axum::Extension(WorkspaceScope(OWNER.into())))
        .layer(axum::Extension(ResolvedResourceId(
            "sthr_researcher_1".into(),
        )))
        .layer(axum::Extension(ResolvedParentSessionId(
            "sesn_parent_1".into(),
        )))
        .oneshot(stop_req)
        .await
        .unwrap();
    assert_eq!(stop_res.status(), StatusCode::ACCEPTED);
    assert!(probe.primary_stops.lock().unwrap().is_empty());
    assert_eq!(
        probe.child_stops.lock().unwrap().as_slice(),
        &[(
            OWNER.to_owned(),
            "sesn_parent_1".to_owned(),
            "sthr_researcher_1".to_owned(),
        )]
    );

    // C4: flat child GET .../stream routes through observe_in_flight_child_thread_for_owner
    let stream_res = awaken_protocol_ai_sdk::router_with_owner_scope(probe.clone())
        .layer(axum::Extension(WorkspaceScope(OWNER.into())))
        .layer(axum::Extension(ResolvedResourceId(
            "sthr_researcher_1".into(),
        )))
        .layer(axum::Extension(ResolvedParentSessionId(
            "sesn_parent_1".into(),
        )))
        .oneshot(get("/v1/ai-sdk/chat/sthr_researcher_1/stream"))
        .await
        .unwrap();
    assert_eq!(stream_res.status(), StatusCode::NO_CONTENT);
    assert_eq!(
        probe.child_streams.lock().unwrap().as_slice(),
        &[(
            OWNER.to_owned(),
            "sesn_parent_1".to_owned(),
            "sthr_researcher_1".to_owned(),
        )]
    );
}

#[tokio::test]
async fn r8_native_post_chat_routes_id_and_rejects_conflicting_thread_id() {
    struct ChatProbe {
        received_threads: Mutex<Vec<String>>,
    }

    #[async_trait::async_trait]
    impl Runs for ChatProbe {
        async fn run(
            &self,
            _: &str,
            thread: &str,
            _: Option<String>,
            _: Vec<Message>,
        ) -> Result<StepOutcome, RunError> {
            self.received_threads
                .lock()
                .unwrap()
                .push(thread.to_owned());
            Ok(StepOutcome::ended(
                vec![Message::text(
                    awaken_agent_contract::agent::message::Id("a1".into()),
                    awaken_agent_contract::agent::message::Role::Assistant,
                    "pong",
                )],
                EndCause::NaturalEnd,
            ))
        }
        async fn resume(
            &self,
            _: &str,
            _: &str,
            _: &str,
            _: RunResume,
        ) -> Result<StepOutcome, RunError> {
            unreachable!()
        }
        async fn pending(&self, _: &str) -> Result<Option<Pending>, RunError> {
            Ok(None)
        }
        async fn history(&self, _: &str) -> Result<Vec<Message>, RunError> {
            Ok(Vec::new())
        }
        fn model(&self) -> String {
            "chat-probe".into()
        }
    }

    let probe = Arc::new(ChatProbe {
        received_threads: Mutex::new(Vec::new()),
    });
    let app = awaken_protocol_ai_sdk::router(probe.clone(), OWNER.into());

    // 1) Native DefaultChatTransport payload `{ id, messages }` routes to `chat_native_42`
    let ok_res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/ai-sdk/chat")
                .header("content-type", "application/json")
                .body(Body::from(
                    serde_json::json!({
                        "id": "chat_native_42",
                        "messages": [{
                            "id": "u1",
                            "role": "user",
                            "parts": [{ "type": "text", "text": "ping" }]
                        }]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(ok_res.status(), StatusCode::OK);
    let sse = body(ok_res).await;
    assert!(sse.contains("pong"), "expected assistant reply, got {sse}");
    assert_eq!(
        probe.received_threads.lock().unwrap().as_slice(),
        &["chat_native_42".to_owned()]
    );

    // 2) Conflicting `{ id, threadId }` fails closed before calling runtime
    let bad_res = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/ai-sdk/chat")
                .header("content-type", "application/json")
                .body(Body::from(
                    serde_json::json!({
                        "id": "chat_a",
                        "threadId": "thr_b",
                        "messages": [{
                            "id": "u2",
                            "role": "user",
                            "parts": [{ "type": "text", "text": "conflict" }]
                        }]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    let bad_sse = body(bad_res).await;
    assert!(
        bad_sse.contains("conflicting threadId and id"),
        "expected conflict error frame, got {bad_sse}"
    );
    assert_eq!(probe.received_threads.lock().unwrap().len(), 1);
}
