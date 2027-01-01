// @formal surface requirement=protocol.ui_adapters.stream_projection
// @formal reason: Static owner: AG-UI route, resume, and SSE anti-corruption mapping over the neutral
// @formal reason: Runs port. Dynamic path: an AG-UI request is decoded into one Run or matching
// @formal reason: pending-tool resume and committed Runtime outcomes are projected back to the protocol
// @formal reason: stream; Runtime remains the lifecycle and permission authority. Evidence:
// @formal reason: protocol.ui_adapters.stream_projection and AG-UI router and streaming tests; this is a
// @formal reason: product-requirement classification, not a direct proof claim.
//! The axum router: AG-UI routes over a `Runs`. Handlers decode the
//! `RunAgentInput`, drive one turn or resume through the port, and project the
//! committed step into an AG-UI SSE event stream.

use std::collections::HashSet;
use std::convert::Infallible;
use std::sync::Arc;

use awaken_agent_contract::agent::awaiting::PermissionDecision;
use awaken_agent_contract::agent::content::ContentBlock;
use awaken_agent_contract::agent::message::Message;
use awaken_agent_contract::event::{AgentEvent, Fact, Transcoder};
use awaken_agent_contract::page::CursorParams;
use awaken_agent_contract::stream::sink::Sink as StreamSink;
use axum::Router;
use axum::body::Body;
use axum::extract::rejection::JsonRejection;
use axum::extract::{Extension, FromRequest, Json, Path, Query, Request, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use tokio::sync::mpsc;
use tokio_stream::StreamExt;
use tokio_stream::wrappers::ReceiverStream;

use awaken_runtime_contract::runs::scope::{
    PresentedThreadId, ResolvedAgentId, ResolvedParentSessionId, ResolvedResourceId, WorkspaceScope,
};
use awaken_runtime_contract::runs::{
    OwnedRuns, Pending, RunError, RunErrorKind, RunMode, RunResume, Runs, StepOutcome,
    paginate_history,
};

const AG_UI_LIVE_CHANNEL_CAPACITY: usize = 256;

struct BoundedStreamSink(mpsc::Sender<AgentEvent>);

#[async_trait::async_trait]
impl StreamSink for BoundedStreamSink {
    async fn send(
        &self,
        event: awaken_agent_contract::stream::Event,
    ) -> Result<(), awaken_agent_contract::stream::sink::Error> {
        self.0
            .send(event.kind)
            .await
            .map_err(|_| awaken_agent_contract::stream::sink::Error::Closed)
    }
}

use crate::encoder::{AgUiEncoder, encode_history, encode_step};
use crate::request::{ToolResultInput, process};
use crate::types::{AgUiEvent, RunAgentInput};

type Runtime = Arc<dyn Runs>;
type ScopedRuntime = Arc<dyn OwnedRuns>;
type RuntimeState = (Runtime, RunMode);

struct ThreadIds {
    runtime: String,
    presented: String,
}

/// A JSON body extractor for the AG-UI routes. On a decode failure (malformed
/// JSON, wrong field type, bad content-type) it returns a bare `RUN_ERROR` event
/// stream rather than axum's plain-text 400, so an AG-UI client sees the failure
/// as a run error. The body never parsed, so there is no run to bracket with
/// `RUN_STARTED`.
struct AgUiJson<T>(T);

impl<S, T> FromRequest<S> for AgUiJson<T>
where
    Json<T>: FromRequest<S, Rejection = JsonRejection>,
    S: Send + Sync,
{
    type Rejection = Response;

    async fn from_request(req: Request, state: &S) -> Result<Self, Self::Rejection> {
        match Json::<T>::from_request(req, state).await {
            Ok(Json(value)) => Ok(Self(value)),
            Err(rejection) => Err(sse_response(vec![AgUiEvent::error(rejection.body_text())])),
        }
    }
}

/// Build the AG-UI router. Mount it alongside other protocol routers; the paths
/// are the `/v1/ag-ui...` surface an AG-UI `HttpAgent` posts to.
pub fn router(runtime: Runtime, local_workspace: String) -> Router {
    router_with_ports(runtime, RunMode::Local).layer(Extension(WorkspaceScope(local_workspace)))
}

/// Require the owner-qualified port at a guarded composition root, while the
/// AG-UI wire and the Session Run lifecycle retain their one implementation.
pub fn router_with_owner_scope<T>(runtime: Arc<T>) -> Router
where
    T: OwnedRuns + 'static,
{
    let unscoped: Runtime = runtime.clone();
    let scoped: ScopedRuntime = runtime;
    router_with_ports(unscoped, RunMode::OwnerScoped(scoped))
}

fn router_with_ports(runtime: Runtime, mode: RunMode) -> Router {
    Router::new()
        .route("/v1/ag-ui", post(run_agent))
        .route("/v1/ag-ui/agents/{agent_id}", post(run_agent_scoped))
        .route(
            "/v1/ag-ui/threads/{thread_id}/runs",
            axum::routing::delete(interrupt_threaded),
        )
        .route(
            "/v1/ag-ui/threads/{thread_id}/messages",
            get(thread_messages),
        )
        .route(
            "/v1/ag-ui/threads/{thread_id}/children",
            get(thread_children),
        )
        .with_state((runtime, mode))
}

async fn thread_children(
    State((_, mode)): State<RuntimeState>,
    Path(thread_id): Path<String>,
    resolved: Option<Extension<ResolvedResourceId>>,
    Extension(scope): Extension<WorkspaceScope>,
) -> Response {
    let session_id = resolved
        .map(|Extension(thread)| thread.0)
        .unwrap_or(thread_id);
    let items = match &mode {
        RunMode::OwnerScoped(port) => match port
            .list_child_threads_for_owner(&scope.0, &session_id)
            .await
        {
            Ok(items) => items,
            Err(error) => return query_error(error),
        },
        RunMode::Local => Vec::new(),
    };
    Json(serde_json::json!({ "items": items })).into_response()
}

/// `GET /v1/ag-ui/threads/{id}/messages` — the server-persisted history of a
/// thread, projected to AG-UI messages. AG-UI is client-forward (the client
/// replays history in each run), so this endpoint lets a client that lost its
/// state rehydrate from committed truth. Paginated by cursor (`next_page`).
async fn thread_messages(
    State((rt, mode)): State<RuntimeState>,
    Path(thread_id): Path<String>,
    resolved: Option<Extension<ResolvedResourceId>>,
    parent_session: Option<Extension<ResolvedParentSessionId>>,
    Extension(scope): Extension<WorkspaceScope>,
    Query(params): Query<CursorParams>,
) -> Response {
    let thread_id = resolved
        .map(|Extension(thread)| thread.0)
        .unwrap_or(thread_id);
    let history = match (parent_session, &mode) {
        (Some(Extension(parent)), RunMode::OwnerScoped(port)) => match port
            .history_child_thread_for_owner(&scope.0, &parent.0, &thread_id)
            .await
        {
            Ok(history) => history,
            Err(error) => return query_error(error),
        },
        _ => match rt.history(&thread_id).await {
            Ok(history) => history,
            Err(error) => return query_error(error),
        },
    };
    match paginate_history(&history, params.cursor.as_deref(), params.limit()) {
        // Keep the cursor-page wire shape without a Git-only dependency.
        Ok(page) => Json(serde_json::json!({
            "items": encode_history(page.items),
            "cursor": page.next_page,
        }))
        .into_response(),
        // A stale or fabricated cursor is a caller fault: a plain 400. This GET is
        // a JSON read, not a run, so it is not framed as an SSE RUN_ERROR.
        Err(err) => (StatusCode::BAD_REQUEST, err.to_string()).into_response(),
    }
}

async fn run_agent(
    State((rt, mode)): State<RuntimeState>,
    resolved_agent: Option<Extension<ResolvedAgentId>>,
    presented_thread: Option<Extension<PresentedThreadId>>,
    Extension(owner): Extension<WorkspaceScope>,
    AgUiJson(input): AgUiJson<RunAgentInput>,
) -> Response {
    run(
        rt,
        mode,
        input,
        resolved_agent.map(|Extension(agent)| agent.0),
        owner.0,
        presented_thread.map(|Extension(thread)| thread.0),
    )
    .await
}

async fn run_agent_scoped(
    State((rt, mode)): State<RuntimeState>,
    Path(agent_id): Path<String>,
    resolved_agent: Option<Extension<ResolvedAgentId>>,
    presented_thread: Option<Extension<PresentedThreadId>>,
    Extension(owner): Extension<WorkspaceScope>,
    AgUiJson(input): AgUiJson<RunAgentInput>,
) -> Response {
    run(
        rt,
        mode,
        input,
        Some(
            resolved_agent
                .map(|Extension(agent)| agent.0)
                .unwrap_or(agent_id),
        ),
        owner.0,
        presented_thread.map(|Extension(thread)| thread.0),
    )
    .await
}

/// A deliberate client Stop uses the existing neutral interrupt command. The
/// application guard resolves an external Thread only for this exact token.
async fn interrupt_threaded(
    State((rt, mode)): State<RuntimeState>,
    Path(thread_id): Path<String>,
    resolved: Option<Extension<ResolvedResourceId>>,
    parent_session: Option<Extension<ResolvedParentSessionId>>,
    owner: Extension<WorkspaceScope>,
) -> Response {
    let thread = resolved
        .map(|Extension(thread)| thread.0)
        .unwrap_or(thread_id);
    if thread.trim().is_empty() {
        return query_error(RunError::bad_request("thread id is required"));
    }
    let result = match (parent_session, &mode) {
        (Some(Extension(parent)), RunMode::OwnerScoped(port)) => {
            port.stop_child_thread_for_owner(&owner.0.0, &parent.0, &thread)
                .await
        }
        _ => rt.stop(&thread).await,
    };
    match result {
        Ok(receipt) => (StatusCode::ACCEPTED, Json(receipt)).into_response(),
        Err(error) => query_error(error),
    }
}

async fn run(
    rt: Runtime,
    mode: RunMode,
    input: RunAgentInput,
    agent_id: Option<String>,
    owner_scope: String,
    presented_thread: Option<String>,
) -> Response {
    let peek = input
        .thread_id
        .clone()
        .map(|t| t.trim().to_string())
        .filter(|t| !t.is_empty());
    let known_ids: HashSet<String> = match &peek {
        Some(thread) => match rt.history(thread).await {
            Ok(history) => history.into_iter().map(|message| message.id.0).collect(),
            Err(error) => {
                let error_run = input
                    .run_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|id| !id.is_empty())
                    .unwrap_or("unknown-run");
                return sse_error(
                    presented_thread.as_deref().unwrap_or(thread),
                    error_run,
                    error,
                );
            }
        },
        None => HashSet::new(),
    };
    let error_thread = presented_thread
        .clone()
        .or_else(|| peek.clone())
        .unwrap_or_else(|| "unknown-thread".into());
    let error_run = input
        .run_id
        .as_deref()
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .unwrap_or("unknown-run")
        .to_string();

    let processed = match process(input, agent_id, &known_ids) {
        Ok(processed) => processed,
        Err(error) => {
            return sse_error(
                &error_thread,
                &error_run,
                RunError::bad_request(error.to_string()),
            );
        }
    };
    let thread = processed.thread_id.clone();
    let wire_thread = presented_thread.unwrap_or_else(|| thread.clone());
    let run_id = processed.run_id.clone();

    if processed.messages.is_empty() {
        // RunResume answers an awaiting tool decision — one committed step, framed whole.
        match resume_step(
            &rt,
            &mode,
            &owner_scope,
            &run_id,
            &thread,
            &processed.tool_results,
        )
        .await
        {
            Ok(outcome) => sse_response(encode_step(&outcome, &wire_thread, &run_id)),
            Err(err) => sse_error(&wire_thread, &run_id, err),
        }
    } else {
        // A fresh turn: stream the engine's live progress, then the committed tail.
        stream_turn(
            rt,
            mode,
            ThreadIds {
                runtime: thread,
                presented: wire_thread,
            },
            run_id,
            processed.agent_id,
            processed.messages,
            owner_scope,
        )
    }
}

/// Drive a turn while streaming the engine's best-effort live progress
/// (`RUN_STARTED`/`TEXT_MESSAGE_*`/`TOOL_CALL_START`+`ARGS`) to a chunked SSE body
/// as it runs, then append the committed authoritative tail (`TOOL_CALL_END` +
/// `RUN_FINISHED`). A runtime that streams nothing falls back to the full
/// committed projection, so the committed step stays the source of truth.
fn stream_turn(
    rt: Runtime,
    mode: RunMode,
    threads: ThreadIds,
    run_id: String,
    agent: Option<String>,
    messages: Vec<Message>,
    owner_scope: String,
) -> Response {
    let ThreadIds {
        runtime: thread,
        presented: wire_thread,
    } = threads;
    const AG_UI_SSE_CHANNEL_CAPACITY: usize = 256;
    const AG_UI_KEEP_ALIVE_INTERVAL: std::time::Duration = std::time::Duration::from_secs(15);
    let (out_tx, out_rx) = mpsc::channel::<String>(AG_UI_SSE_CHANNEL_CAPACITY);
    tokio::spawn(async move {
        let (live_tx, mut live_rx) = mpsc::channel::<AgentEvent>(AG_UI_LIVE_CHANNEL_CAPACITY);
        let sink: Arc<dyn StreamSink> = Arc::new(BoundedStreamSink(live_tx));
        // One transcoder instance for both tiers (ADR-0058 Axis 9): live `delta()`
        // for increments + `fact(RunStarted)` to open the stream. The authoritative
        // the end comes from the committed tail, not the live channel (G10/G13).
        let mut transcoder = AgUiEncoder::new(wire_thread, run_id.clone());
        let close_thread = thread.clone();
        // Keep the selected Run port out of the turn task so disconnects use
        // the same local/owner-scoped policy as AI SDK.
        let rt_for_disconnect = rt.clone();
        let disconnect_mode = mode.clone();
        let operation_id = run_id.clone();
        let mut turn = tokio::spawn(async move {
            match mode {
                RunMode::OwnerScoped(port) => {
                    port.run_streaming_for_owner(
                        &owner_scope,
                        &operation_id,
                        &thread,
                        agent,
                        messages,
                        sink,
                    )
                    .await
                }
                RunMode::Local => {
                    rt.run_streaming(&operation_id, &thread, agent, messages, sink)
                        .await
                }
            }
        });
        let mut keep_alive = tokio::time::interval(AG_UI_KEEP_ALIVE_INTERVAL);
        keep_alive.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        keep_alive.tick().await;
        let mut disconnected = false;
        let mut live_closed = false;
        let mut turn_result = None;
        'live: loop {
            if disconnected || (live_closed && turn_result.is_some()) {
                break;
            }
            tokio::select! {
                biased;
                _ = out_tx.closed() => {
                    disconnected = true;
                    break 'live;
                }
                event = live_rx.recv(), if !live_closed => match event {
                    Some(event) => {
                        let wires = match &event {
                            AgentEvent::Delta(delta) => transcoder.delta(delta),
                            AgentEvent::Fact(fact @ Fact::RunStarted) => transcoder.fact(fact),
                            AgentEvent::Fact(_) => Vec::new(),
                        };
                        for wire in wires {
                            if out_tx.send(sse_line(&wire)).await.is_err() {
                                disconnected = true;
                                break 'live;
                            }
                        }
                    }
                    None => live_closed = true,
                },
                result = &mut turn, if turn_result.is_none() => {
                    turn_result = Some(result);
                    while let Ok(event) = live_rx.try_recv() {
                        let wires = match &event {
                            AgentEvent::Delta(delta) => transcoder.delta(delta),
                            AgentEvent::Fact(fact @ Fact::RunStarted) => transcoder.fact(fact),
                            AgentEvent::Fact(_) => Vec::new(),
                        };
                        for wire in wires {
                            if out_tx.send(sse_line(&wire)).await.is_err() {
                                disconnected = true;
                                break 'live;
                            }
                        }
                    }
                    live_closed = true;
                }
                _ = keep_alive.tick() => {
                    if out_tx.send(": keep-alive\n\n".to_string()).await.is_err() {
                        disconnected = true;
                        break 'live;
                    }
                }
            }
        }
        drop(live_rx);
        if disconnected {
            let _ = disconnect_mode
                .on_stream_disconnect(rt_for_disconnect.as_ref(), &close_thread)
                .await;
            return;
        }
        let close = match turn_result.expect("turn completes before stream closes") {
            Ok(Ok(outcome)) => transcoder.complete(&outcome),
            Ok(Err(err)) => transcoder.fail_with_code(err.code, err.message),
            Err(_) => transcoder.fail("turn task cancelled"),
        };
        for event in close {
            if out_tx.send(sse_line(&event)).await.is_err() {
                return;
            }
        }
    });
    stream_response(out_rx)
}

/// RunResume the awaiting tool with the matching tool result. Fails closed when there
/// is no awaiting tool or no matching result.
async fn resume_step(
    rt: &Runtime,
    mode: &RunMode,
    owner_scope: &str,
    operation_id: &str,
    thread: &str,
    tool_results: &[ToolResultInput],
) -> Result<StepOutcome, RunError> {
    let pending = rt
        .pending(thread)
        .await?
        .ok_or_else(|| RunError::bad_request("no awaiting run to resume"))?;
    let result = tool_results
        .iter()
        .find(|r| r.tool_call_id == pending.tool_use_id)
        .ok_or_else(|| {
            RunError::bad_request(format!(
                "no tool result matches the awaiting tool {}",
                pending.tool_use_id
            ))
        })?;
    let resume = to_resume(&result.content, result.error.as_deref(), &pending);
    match mode {
        RunMode::OwnerScoped(port) => {
            port.resume_for_owner(
                owner_scope,
                operation_id,
                thread,
                &pending.tool_use_id,
                resume,
            )
            .await
        }
        RunMode::Local => {
            rt.resume(operation_id, thread, &pending.tool_use_id, resume)
                .await
        }
    }
}

/// Map an AG-UI tool result to a neutral resume, matching the pending tool's
/// binding. A client-executed tool delivers its content, flagged as an error when
/// the message's `error` (the AG-UI `ToolMessage.error` string) is present; a
/// built-in tool awaiting approval reads a present `error` as a denial (carrying it
/// as the note) and anything else as an allow.
fn to_resume(content: &str, error: Option<&str>, pending: &Pending) -> RunResume {
    if pending.client_executed {
        RunResume::ClientResult {
            content: vec![ContentBlock::text(content)],
            is_error: error.is_some(),
        }
    } else {
        RunResume::Permission(match error {
            None => PermissionDecision::Allow { note: None },
            Some(reason) => PermissionDecision::Deny {
                reason: Some(reason.to_string()),
            },
        })
    }
}

/// The AG-UI SSE response headers (including anti-caching and reverse-proxy
/// anti-buffering so Nginx/Ingress flushes events without hoarding chunks).
fn sse_headers() -> [(header::HeaderName, HeaderValue); 3] {
    [
        (
            header::CONTENT_TYPE,
            HeaderValue::from_static("text/event-stream"),
        ),
        (
            header::CACHE_CONTROL,
            HeaderValue::from_static("no-cache, no-transform"),
        ),
        (
            header::HeaderName::from_static("x-accel-buffering"),
            HeaderValue::from_static("no"),
        ),
    ]
}

/// Frame one AG-UI event as an SSE data line (`data: <json>\n\n`).
fn sse_line(event: &AgUiEvent) -> String {
    let json = serde_json::to_string(event).expect("ag-ui event serializes");
    format!("data: {json}\n\n")
}

/// A chunked SSE body fed from `out_rx`: each frame flushes as the producer
/// sends it, so an AG-UI client sees the run progress live.
fn stream_response(out_rx: mpsc::Receiver<String>) -> Response {
    let stream = ReceiverStream::new(out_rx).map(Ok::<String, Infallible>);
    (StatusCode::OK, sse_headers(), Body::from_stream(stream)).into_response()
}

/// Frame a whole event list as one buffered SSE body (the non-streaming resume
/// and error paths).
fn sse_response(events: Vec<AgUiEvent>) -> Response {
    let mut body = String::new();
    for event in &events {
        body.push_str(&sse_line(event));
    }
    (StatusCode::OK, sse_headers(), body).into_response()
}

/// The AG-UI error tail. When the run has not yet been bracketed live, it opens
/// with `RUN_STARTED` first; when it already streamed, only `RUN_ERROR` is added.
fn error_events(thread: &str, run_id: &str, err: RunError, started: bool) -> Vec<AgUiEvent> {
    let mut out = Vec::new();
    if !started {
        out.push(AgUiEvent::RunStarted {
            thread_id: thread.to_string(),
            run_id: run_id.to_string(),
        });
    }
    out.push(AgUiEvent::classified_error(err.code, err.message));
    out
}

/// A run bracketed by `RUN_STARTED` / `RUN_ERROR` for a non-streaming failure.
fn sse_error(thread: &str, run_id: &str, err: RunError) -> Response {
    sse_response(error_events(thread, run_id, err, false))
}

fn query_error(error: RunError) -> Response {
    let status = match error.kind {
        RunErrorKind::BadRequest => StatusCode::BAD_REQUEST,
        RunErrorKind::Internal => StatusCode::INTERNAL_SERVER_ERROR,
        RunErrorKind::Unavailable => StatusCode::SERVICE_UNAVAILABLE,
        RunErrorKind::Conflict => StatusCode::CONFLICT,
    };
    (status, error.message).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pending(client_executed: bool) -> Pending {
        Pending {
            tool_use_id: "t1".into(),
            name: "probe".into(),
            input: serde_json::Value::Null,
            client_executed,
        }
    }

    #[test]
    fn client_executed_tool_delivers_the_content_as_its_result() {
        let r = to_resume("the answer", None, &pending(true));
        assert!(
            matches!(r, RunResume::ClientResult { content, is_error: false } if content == vec![ContentBlock::text("the answer")])
        );
    }

    #[test]
    fn a_client_executed_tool_error_is_delivered_as_an_error_result() {
        let r = to_resume("it failed", Some("it failed"), &pending(true));
        assert!(
            matches!(r, RunResume::ClientResult { content, is_error: true } if content == vec![ContentBlock::text("it failed")])
        );
    }

    #[test]
    fn a_builtin_tool_result_without_an_error_is_read_as_an_approval() {
        let r = to_resume("anything", None, &pending(false));
        assert!(matches!(
            r,
            RunResume::Permission(PermissionDecision::Allow { note: None })
        ));
    }

    #[test]
    fn a_builtin_tool_result_with_an_error_is_a_denial() {
        // The AG-UI `error` message denies a built-in approval, carried as the note.
        let r = to_resume("ignored content", Some("not permitted"), &pending(false));
        assert!(matches!(
            r,
            RunResume::Permission(PermissionDecision::Deny { reason: Some(n) }) if n == "not permitted"
        ));
    }

    #[tokio::test]
    async fn disconnecting_ag_ui_stream_while_turn_is_silent_triggers_interrupt_immediately() {
        use async_trait::async_trait;
        use tokio::sync::Notify;

        struct SilentBlockingRuns {
            started: Arc<Notify>,
            interrupted: Arc<Notify>,
        }

        #[async_trait]
        impl Runs for SilentBlockingRuns {
            async fn run(
                &self,
                _operation_id: &str,
                _thread: &str,
                _agent: Option<String>,
                _messages: Vec<Message>,
            ) -> Result<StepOutcome, RunError> {
                unreachable!()
            }

            async fn run_streaming(
                &self,
                _operation_id: &str,
                _thread: &str,
                _agent: Option<String>,
                _messages: Vec<Message>,
                _sink: Arc<dyn StreamSink>,
            ) -> Result<StepOutcome, RunError> {
                self.started.notify_one();
                std::future::pending::<Result<StepOutcome, RunError>>().await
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

            async fn interrupt(&self, _thread: &str) -> Result<(), RunError> {
                self.interrupted.notify_one();
                Ok(())
            }

            async fn pending(&self, _thread: &str) -> Result<Option<Pending>, RunError> {
                Ok(None)
            }

            async fn history(&self, _thread: &str) -> Result<Vec<Message>, RunError> {
                Ok(Vec::new())
            }

            fn model(&self) -> String {
                "silent".into()
            }
        }

        let started = Arc::new(Notify::new());
        let interrupted = Arc::new(Notify::new());
        let rt: Runtime = Arc::new(SilentBlockingRuns {
            started: Arc::clone(&started),
            interrupted: Arc::clone(&interrupted),
        });
        let response = stream_turn(
            rt,
            RunMode::Local,
            ThreadIds {
                runtime: "thr-silent".into(),
                presented: "thr-silent".into(),
            },
            "run-silent".into(),
            None,
            Vec::new(),
            "ws".into(),
        );
        tokio::time::timeout(std::time::Duration::from_secs(5), started.notified())
            .await
            .expect("silent turn started");
        // Drop the SSE response before ANY live token is emitted.
        drop(response);
        tokio::time::timeout(std::time::Duration::from_secs(5), interrupted.notified())
            .await
            .expect("AG-UI must detect client disconnect immediately even when turn is silent");
    }
}
