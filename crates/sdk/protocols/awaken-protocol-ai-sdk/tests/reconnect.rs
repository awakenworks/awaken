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
