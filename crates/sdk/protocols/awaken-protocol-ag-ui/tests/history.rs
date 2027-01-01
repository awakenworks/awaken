//! The AG-UI message-history endpoint over the real router: a client that lost
//! its in-band state rehydrates a thread's committed messages from the server, and
//! walks them by cursor. Drives `GET /v1/ag-ui/threads/{id}/messages` against a
//! runtime that persists a fixed transcript.

use std::sync::Arc;

use awaken_agent_contract::agent::content::ContentBlock;
use awaken_agent_contract::agent::message::{Id, Message, Role};
use awaken_runtime_contract::runs::{Pending, RunError, RunResume, Runs, StepOutcome};
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use serde_json::Value;
use tower::ServiceExt;

/// A runtime whose `history` returns a fixed, server-persisted transcript for the
/// one known thread, and an empty list for anything else — the read model the
/// history endpoint projects.
struct PersistedRuntime {
    thread: String,
    messages: Vec<Message>,
    unavailable: bool,
}

#[async_trait::async_trait]
impl Runs for PersistedRuntime {
    async fn run(
        &self,
        _operation_id: &str,
        _thread: &str,
        _agent: Option<String>,
        _messages: Vec<Message>,
    ) -> Result<StepOutcome, RunError> {
        unreachable!("history tests never drive a run")
    }

    async fn resume(
        &self,
        _operation_id: &str,
        _thread: &str,
        _tool_use_id: &str,
        _resume: RunResume,
    ) -> Result<StepOutcome, RunError> {
        unreachable!("history tests never resume")
    }

    async fn pending(&self, _thread: &str) -> Result<Option<Pending>, RunError> {
        Ok(None)
    }

    async fn history(&self, thread: &str) -> Result<Vec<Message>, RunError> {
        if self.unavailable {
            return Err(RunError::unavailable("history store offline"));
        }
        Ok(if thread == self.thread {
            self.messages.clone()
        } else {
            Vec::new()
        })
    }

    fn model(&self) -> String {
        "test".into()
    }
}

fn transcript(n: usize) -> Vec<Message> {
    let mut messages = Vec::new();
    for i in 0..n {
        messages.push(Message::text(
            Id(format!("u{i}")),
            Role::User,
            format!("ask {i}"),
        ));
        messages.push(Message::text(
            Id(format!("a{i}")),
            Role::Assistant,
            format!("answer {i}"),
        ));
    }
    messages
}

async fn get(rt: Arc<PersistedRuntime>, uri: &str) -> (StatusCode, Value) {
    let app = awaken_protocol_ag_ui::router::router(rt, "test-workspace".into());
    let response = app
        .oneshot(
            Request::builder()
                .method("GET")
                .uri(uri)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let json = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, json)
}

fn runtime(messages: Vec<Message>) -> Arc<PersistedRuntime> {
    Arc::new(PersistedRuntime {
        thread: "t-hist".into(),
        messages,
        unavailable: false,
    })
}

#[tokio::test]
async fn returns_the_persisted_transcript_in_ag_ui_message_shape() {
    let rt = runtime(vec![
        Message::text(Id("u0".into()), Role::User, "hi"),
        Message {
            id: Id("a0".into()),
            role: Role::Assistant,
            content: vec![
                ContentBlock::text("on it"),
                ContentBlock::ToolUse {
                    id: "c1".into(),
                    name: "read".into(),
                    input: serde_json::json!({ "path": "x" }),
                },
            ],
        },
        Message {
            id: Id("t0".into()),
            role: Role::Tool,
            content: vec![ContentBlock::ToolResult {
                tool_use_id: "c1".into(),
                content: vec![ContentBlock::text("42")],
                is_error: false,
            }],
        },
    ]);
    let (status, body) = get(rt, "/v1/ag-ui/threads/t-hist/messages").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["cursor"], Value::Null);
    let msgs = body["items"].as_array().unwrap();
    assert_eq!(msgs.len(), 3);
    assert_eq!(
        msgs[0],
        serde_json::json!({ "id": "u0", "role": "user", "content": "hi" })
    );
    assert_eq!(msgs[1]["role"], "assistant");
    assert_eq!(msgs[1]["toolCalls"][0]["function"]["name"], "read");
    assert_eq!(
        msgs[2],
        serde_json::json!({ "id": "t0", "role": "tool", "content": "42", "toolCallId": "c1" })
    );
}

#[tokio::test]
async fn walks_the_thread_by_cursor() {
    // 3 user/assistant rounds = 6 messages: u0 a0 u1 a1 u2 a2.
    let rt = runtime(transcript(3));

    // First page of 2, more remain, cursor points at the 2nd message.
    let (status, page1) = get(Arc::clone(&rt), "/v1/ag-ui/threads/t-hist/messages?size=2").await;
    assert_eq!(status, StatusCode::OK);
    let ids1: Vec<&str> = page1["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids1, vec!["u0", "a0"]);
    assert_eq!(page1["cursor"], "a0");

    // RunResume after the cursor.
    let (_, page2) = get(
        Arc::clone(&rt),
        "/v1/ag-ui/threads/t-hist/messages?size=2&cursor=a0",
    )
    .await;
    let ids2: Vec<&str> = page2["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids2, vec!["u1", "a1"]);
    assert_eq!(page2["cursor"], "a1");

    // Final page: no more, no cursor.
    let (_, page3) = get(
        Arc::clone(&rt),
        "/v1/ag-ui/threads/t-hist/messages?size=2&cursor=a1",
    )
    .await;
    let ids3: Vec<&str> = page3["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids3, vec!["u2", "a2"]);
    assert_eq!(page3.get("cursor"), Some(&Value::Null));
}

#[tokio::test]
async fn an_unknown_thread_is_an_empty_page_not_an_error() {
    let rt = runtime(transcript(1));
    let (status, body) = get(rt, "/v1/ag-ui/threads/does-not-exist/messages").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, serde_json::json!({"items": [], "cursor": null}));
}

#[tokio::test]
async fn a_fabricated_cursor_is_a_400() {
    let rt = runtime(transcript(1));
    let (status, _) = get(rt, "/v1/ag-ui/threads/t-hist/messages?cursor=nope").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn an_unavailable_history_store_is_not_projected_as_an_empty_thread() {
    // Cause/effect table: R1 successful empty durable read => 200 empty page;
    // R2 unavailable durable read => 503; R3 corrupt/internal read => 500 (the
    // same exhaustive router mapping). This pins R2 against the former false
    // empty-history behavior; R1 is covered by the unknown-thread test.
    let rt = Arc::new(PersistedRuntime {
        thread: "t-hist".into(),
        messages: Vec::new(),
        unavailable: true,
    });
    let (status, _) = get(rt, "/v1/ag-ui/threads/t-hist/messages").await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "R2");
}

#[tokio::test]
async fn flat_child_thread_list_history_and_isolated_stop() {
    use awaken_agent_contract::stream::sink::Sink as StreamSink;
    use awaken_runtime_contract::runs::scope::{
        ResolvedParentSessionId, ResolvedResourceId, WorkspaceScope,
    };
    use awaken_runtime_contract::runs::{
        ChildThreadSummary, EventForwardingSink, OwnedRuns, StopReceipt,
    };
    use std::sync::Mutex;

    struct ChildProbe {
        primary_stops: Mutex<Vec<String>>,
        child_stops: Mutex<Vec<(String, String, String)>>,
        child_histories: Mutex<Vec<(String, String, String)>>,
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
            unreachable!("not used")
        }
        async fn resume(
            &self,
            _: &str,
            _: &str,
            _: &str,
            _: RunResume,
        ) -> Result<StepOutcome, RunError> {
            unreachable!("not used")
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
            "test".into()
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
            unreachable!("not used")
        }
        async fn resume_for_owner(
            &self,
            _: &str,
            _: &str,
            _: &str,
            _: &str,
            _: RunResume,
        ) -> Result<StepOutcome, RunError> {
            unreachable!("not used")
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
            assert_eq!(owner_scope, "ws-test");
            assert_eq!(session_id, "sesn_parent_agui");
            Ok(vec![ChildThreadSummary {
                id: "sthr_agui_1".into(),
                parent_thread_id: session_id.into(),
                target_kind: "agent".into(),
                agent_id: Some("analyst".into()),
                latest_run_id: Some("run_agui_sub".into()),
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
                Id("m_agui_child".into()),
                Role::Assistant,
                "analyst findings",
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
    }

    let probe = Arc::new(ChildProbe {
        primary_stops: Mutex::new(Vec::new()),
        child_stops: Mutex::new(Vec::new()),
        child_histories: Mutex::new(Vec::new()),
    });

    // 1. GET .../children lists child threads for the resolved parent Session.
    let list_res = awaken_protocol_ag_ui::router::router_with_owner_scope(probe.clone())
        .layer(axum::Extension(WorkspaceScope("ws-test".into())))
        .layer(axum::Extension(ResolvedResourceId(
            "sesn_parent_agui".into(),
        )))
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/v1/ag-ui/threads/external-thread/children")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(list_res.status(), StatusCode::OK);
    let list_bytes = to_bytes(list_res.into_body(), usize::MAX).await.unwrap();
    let list_json: Value = serde_json::from_slice(&list_bytes).unwrap();
    assert_eq!(list_json["items"][0]["id"], "sthr_agui_1");
    assert_eq!(list_json["items"][0]["agent_id"], "analyst");

    // 2. Flat child GET /v1/ag-ui/threads/sthr_agui_1/messages routes to child history.
    let hist_res = awaken_protocol_ag_ui::router::router_with_owner_scope(probe.clone())
        .layer(axum::Extension(WorkspaceScope("ws-test".into())))
        .layer(axum::Extension(ResolvedResourceId("sthr_agui_1".into())))
        .layer(axum::Extension(ResolvedParentSessionId(
            "sesn_parent_agui".into(),
        )))
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/v1/ag-ui/threads/sthr_agui_1/messages")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(hist_res.status(), StatusCode::OK);
    let hist_bytes = to_bytes(hist_res.into_body(), usize::MAX).await.unwrap();
    let hist_json: Value = serde_json::from_slice(&hist_bytes).unwrap();
    assert_eq!(hist_json["items"][0]["id"], "m_agui_child");
    assert_eq!(
        *probe.child_histories.lock().unwrap(),
        vec![(
            "ws-test".to_owned(),
            "sesn_parent_agui".to_owned(),
            "sthr_agui_1".to_owned(),
        )]
    );

    // 3. Flat child DELETE /v1/ag-ui/threads/sthr_agui_1/runs stops ONLY the child thread.
    let stop_res = awaken_protocol_ag_ui::router::router_with_owner_scope(probe.clone())
        .layer(axum::Extension(WorkspaceScope("ws-test".into())))
        .layer(axum::Extension(ResolvedResourceId("sthr_agui_1".into())))
        .layer(axum::Extension(ResolvedParentSessionId(
            "sesn_parent_agui".into(),
        )))
        .oneshot(
            Request::builder()
                .method("DELETE")
                .uri("/v1/ag-ui/threads/sthr_agui_1/runs")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(stop_res.status(), StatusCode::ACCEPTED);
    assert!(probe.primary_stops.lock().unwrap().is_empty());
    assert_eq!(
        *probe.child_stops.lock().unwrap(),
        vec![(
            "ws-test".to_owned(),
            "sesn_parent_agui".to_owned(),
            "sthr_agui_1".to_owned(),
        )]
    );
}
