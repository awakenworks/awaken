// @formal evidence tool_result.only_matching_call_is_accepted
//! The axum router: AI SDK v6 UI Message Stream routes over a `Runs`.
//!
//! Handlers decode the request, drive one turn or resume through the port, and
//! project the committed step into a UI Message Stream SSE response. No runtime or
//! protocol logic lives here beyond routing and framing.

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
    ResolvedParentSessionId, ResolvedResourceId, WorkspaceScope,
};
use awaken_runtime_contract::runs::{
    EventForwardingSink, OwnedRuns, Pending, RunError, RunMode, RunResume, Runs, StepOutcome,
    paginate_history,
};

use crate::encoder::{AiSdkEncoder, encode_history};
use crate::request::{DecisionKind, process_request, result_text};
use crate::types::{AiSdkChatRequest, UIStreamEvent, attach_usage};

type Runtime = Arc<dyn Runs>;
type ScopedRuntime = Arc<dyn OwnedRuns>;
type RuntimeState = (Runtime, RunMode);

struct RequestOwner {
    scope: String,
    mode: RunMode,
}

impl RequestOwner {
    fn new(Extension(scope): Extension<WorkspaceScope>, mode: RunMode) -> Self {
        Self {
            scope: scope.0,
            mode,
        }
    }
}

const STREAM_KEEP_ALIVE_INTERVAL: std::time::Duration = std::time::Duration::from_secs(15);
const AI_SDK_LIVE_CHANNEL_CAPACITY: usize = 256;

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

/// The AI SDK v6 header `DefaultChatTransport` uses to identify the stream format.
const AI_SDK_STREAM_HEADER: &str = "x-vercel-ai-ui-message-stream";

/// A JSON body extractor for the AI SDK routes. On a decode failure (malformed
/// JSON, wrong field type, bad content-type) it returns the UI Message Stream
/// error frame (`error` + `finish("error")`) rather than axum's plain-text 400,
/// so `useChat` sees the failure as a stream error like any driver error.
struct AiSdkJson<T>(T);

impl<S, T> FromRequest<S> for AiSdkJson<T>
where
    Json<T>: FromRequest<S, Rejection = JsonRejection>,
    S: Send + Sync,
{
    type Rejection = Response;

    async fn from_request(req: Request, state: &S) -> Result<Self, Self::Rejection> {
        match Json::<T>::from_request(req, state).await {
            Ok(Json(value)) => Ok(Self(value)),
            Err(rejection) => Err(sse_error(RunError::bad_request(rejection.body_text()))),
        }
    }
}

/// Build the AI SDK router. Mount it alongside other protocol routers; the paths
/// are the `/v1/ai-sdk/...` surface the `useChat` transport expects.
pub fn router(runtime: Runtime, local_workspace: String) -> Router {
    router_with_ports(runtime, RunMode::Local).layer(Extension(WorkspaceScope(local_workspace)))
}

/// Hosted composition requires the owner-qualified Run capability at startup;
/// all handlers below remain the same protocol and Session admission path.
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
        .route("/v1/ai-sdk/chat", post(chat))
        // Native Vercel AI SDK `DefaultChatTransport` reconnect convention
        // (`${api}/${chatId}/stream` when `api` is `/v1/ai-sdk/chat`).
        .route(
            "/v1/ai-sdk/chat/{thread_id}/stream",
            get(reconnect_threaded),
        )
        .route(
            "/v1/ai-sdk/threads/{thread_id}/runs",
            post(chat_threaded).delete(interrupt_threaded),
        )
        .route("/v1/ai-sdk/agents/{agent_id}/runs", post(chat_agent_scoped))
        .route(
            "/v1/ai-sdk/threads/{thread_id}/messages",
            get(thread_messages),
        )
        .route(
            "/v1/ai-sdk/threads/{thread_id}/children",
            get(thread_children),
        )
        .route(
            "/v1/ai-sdk/threads/{thread_id}/stream",
            get(reconnect_threaded),
        )
        .with_state((runtime, mode))
}

async fn chat(
    State((rt, mode)): State<RuntimeState>,
    owner: Extension<WorkspaceScope>,
    AiSdkJson(payload): AiSdkJson<AiSdkChatRequest>,
) -> Response {
    run(rt, payload, RequestOwner::new(owner, mode)).await
}

async fn chat_threaded(
    State((rt, mode)): State<RuntimeState>,
    Path(thread_id): Path<String>,
    resolved: Option<Extension<ResolvedResourceId>>,
    owner: Extension<WorkspaceScope>,
    AiSdkJson(mut payload): AiSdkJson<AiSdkChatRequest>,
) -> Response {
    payload.thread_id = Some(
        resolved
            .map(|Extension(thread)| thread.0)
            .unwrap_or(thread_id),
    );
    run(rt, payload, RequestOwner::new(owner, mode)).await
}

/// An explicit browser Stop is a Run command, unlike a passive SSE hang-up.
/// The application guard has already bound the presented path Thread to this
/// token's exact managed Session before the route sees `ResolvedResourceId`.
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

async fn chat_agent_scoped(
    State((rt, mode)): State<RuntimeState>,
    Path(agent_id): Path<String>,
    owner: Extension<WorkspaceScope>,
    AiSdkJson(mut payload): AiSdkJson<AiSdkChatRequest>,
) -> Response {
    payload.agent_id = Some(agent_id);
    run(rt, payload, RequestOwner::new(owner, mode)).await
}

/// The core chat handler: decode, drive one step, project to an SSE stream.
async fn run(rt: Runtime, payload: AiSdkChatRequest, owner: RequestOwner) -> Response {
    // Peek the thread id so history dedup can run before decoding.
    let peek = payload
        .thread_id
        .clone()
        .map(|t| t.trim().to_string())
        .filter(|t| !t.is_empty());
    let committed_history = match &peek {
        Some(thread) => match rt.history(thread).await {
            Ok(history) => history,
            Err(error) => return sse_error(error),
        },
        None => Vec::new(),
    };

    let processed = match process_request(payload, &committed_history) {
        Ok(processed) => processed,
        Err(error) => return sse_error(RunError::bad_request(error.to_string())),
    };
    let thread = processed.thread_id.clone();
    let operation_id = processed.operation_id.clone();

    if processed.is_resume_only() {
        match resume_command(&rt, &thread, &processed.decisions).await {
            Ok(command) => stream_command(
                rt,
                operation_id,
                thread,
                command,
                owner,
                STREAM_KEEP_ALIVE_INTERVAL,
            ),
            Err(response) => response,
        }
    } else if !processed.messages.is_empty() {
        // Admit the fresh turn against pending requires_action state BEFORE
        // opening an SSE stream, so a follow-up message on a thread awaiting
        // tool confirmation/client execution fails fast with an explicit error
        // frame instead of hanging with 0 bytes.
        match admit_turn_command(&rt, &thread, processed.agent_id, processed.messages).await {
            Ok(command) => stream_command(
                rt,
                operation_id,
                thread,
                command,
                owner,
                STREAM_KEEP_ALIVE_INTERVAL,
            ),
            Err(response) => response,
        }
    } else {
        sse_error(RunError::bad_request(
            "AI SDK request contains neither a turn nor a tool decision",
        ))
    }
}

/// Compile-time proof that an AI SDK stream command passed pre-stream admission
/// (either matching the awaiting tool for a resume, or verifying no pending
/// `requires_action` blocks a new turn).
struct AdmittedAiSdkCommand(StreamCommand);

/// Verify that `thread` is not paused in `requires_action` before admitting a
/// new turn into the SSE stream.
async fn admit_turn_command(
    rt: &Runtime,
    thread: &str,
    agent: Option<String>,
    messages: Vec<Message>,
) -> Result<AdmittedAiSdkCommand, Response> {
    if let Some(pending) = rt.pending(thread).await.map_err(sse_error)? {
        let kind = if pending.client_executed {
            "client tool result"
        } else {
            "tool confirmation"
        };
        return Err(sse_error(RunError::conflict_classified(
            "session_requires_action",
            format!(
                "thread `{thread}` requires action ({kind} for tool `{}` / `{}`) before starting a new turn",
                pending.name, pending.tool_use_id
            ),
        )));
    }
    Ok(AdmittedAiSdkCommand(StreamCommand::Turn {
        agent,
        messages,
    }))
}

#[cfg(test)]
fn stream_turn_with_keep_alive(
    rt: Runtime,
    operation_id: String,
    thread: String,
    agent: Option<String>,
    messages: Vec<Message>,
    owner: RequestOwner,
    keep_alive_interval: std::time::Duration,
) -> Response {
    stream_command(
        rt,
        operation_id,
        thread,
        AdmittedAiSdkCommand(StreamCommand::Turn { agent, messages }),
        owner,
        keep_alive_interval,
    )
}

enum StreamCommand {
    Turn {
        agent: Option<String>,
        messages: Vec<Message>,
    },
    Resume {
        tool_use_id: String,
        resume: RunResume,
    },
}

// One live drain/encoder/keep-alive/interrupt path for messages and tool replies.
fn stream_command(
    rt: Runtime,
    operation_id: String,
    thread: String,
    command: AdmittedAiSdkCommand,
    owner: RequestOwner,
    keep_alive_interval: std::time::Duration,
) -> Response {
    let command = command.0;
    let (live_tx, live_rx) = mpsc::channel::<AgentEvent>(AI_SDK_LIVE_CHANNEL_CAPACITY);
    let sink: Arc<dyn StreamSink> = Arc::new(BoundedStreamSink(live_tx));
    // Kept for the post-turn usage read (the turn future consumes `rt`/`thread`).
    let rt_usage = Arc::clone(&rt);
    let thread_usage = thread.clone();
    let disconnect_mode = owner.mode.clone();
    // Drive the turn on its own task so live events drain concurrently. The
    // sink lives inside that future; when the turn ends it drops, closing
    // `live_rx` and ending the drain loop.
    let turn = tokio::spawn(async move {
        match (command, &owner.mode) {
            (StreamCommand::Turn { agent, messages }, RunMode::OwnerScoped(port)) => {
                port.run_streaming_for_owner(
                    &owner.scope,
                    &operation_id,
                    &thread,
                    agent,
                    messages,
                    sink,
                )
                .await
            }
            (StreamCommand::Turn { agent, messages }, RunMode::Local) => {
                rt.run_streaming(&operation_id, &thread, agent, messages, sink)
                    .await
            }
            (
                StreamCommand::Resume {
                    tool_use_id,
                    resume,
                },
                RunMode::OwnerScoped(port),
            ) => {
                port.resume_streaming_for_owner(
                    &owner.scope,
                    &operation_id,
                    &thread,
                    &tool_use_id,
                    resume,
                    sink,
                )
                .await
            }
            (
                StreamCommand::Resume {
                    tool_use_id,
                    resume,
                },
                RunMode::Local,
            ) => {
                rt.resume_streaming(&operation_id, &thread, &tool_use_id, resume, sink)
                    .await
            }
        }
    });
    drain_to_sse(
        LiveDrain {
            rt_usage,
            thread_usage,
            disconnect_mode,
            turn,
            live_rx,
            first: None,
            abort_on_disconnect: false,
        },
        keep_alive_interval,
    )
}

/// The inputs of one live drain: a Run future whose sink feeds `live_rx`.
struct LiveDrain {
    rt_usage: Runtime,
    thread_usage: String,
    disconnect_mode: RunMode,
    turn: tokio::task::JoinHandle<Result<StepOutcome, RunError>>,
    live_rx: mpsc::Receiver<AgentEvent>,
    /// An event already taken from `live_rx` before the response was chosen.
    first: Option<AgentEvent>,
    /// A pure observer has nothing to settle once its client is gone.
    abort_on_disconnect: bool,
}

/// Project one Run's best-effort live events, then its committed outcome and
/// usage, onto a chunked UI Message Stream response.
fn drain_to_sse(drain: LiveDrain, keep_alive_interval: std::time::Duration) -> Response {
    const AI_SDK_SSE_CHANNEL_CAPACITY: usize = 256;
    let (out_tx, out_rx) = mpsc::channel::<String>(AI_SDK_SSE_CHANNEL_CAPACITY);
    let LiveDrain {
        rt_usage,
        thread_usage,
        disconnect_mode,
        mut turn,
        mut live_rx,
        first,
        abort_on_disconnect,
    } = drain;
    tokio::spawn(async move {
        // One transcoder instance for both tiers (ADR-0058 Axis 9): live `delta()`
        // for increments + `fact(RunStarted)` to open the stream. The authoritative
        // the end comes from the committed tail, so terminal/whole-unit facts on
        // the live channel are not wired here (G10/G13).
        let mut transcoder = AiSdkEncoder::new();
        let mut keep_alive = tokio::time::interval(keep_alive_interval);
        keep_alive.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut disconnected = match first.as_ref() {
            Some(event) => !forward_live_event(&mut transcoder, &out_tx, event).await,
            None => false,
        };
        let mut live_closed = false;
        let mut turn_result = None;
        'live: loop {
            if disconnected || (live_closed && turn_result.is_some()) {
                break;
            }
            tokio::select! {
                _ = out_tx.closed() => {
                    disconnected = true;
                    break 'live;
                },
                event = live_rx.recv(), if !live_closed => match event {
                    Some(event) => {
                        if !forward_live_event(&mut transcoder, &out_tx, &event).await {
                            disconnected = true;
                            break 'live;
                        }
                    }
                    None => live_closed = true,
                },
                result = &mut turn, if turn_result.is_none() => {
                    turn_result = Some(result);
                    // Completion of the Run future is the production boundary:
                    // every live event it emitted is already queued before this
                    // result becomes observable. Drain that finite queue, then
                    // stop waiting even if another runtime component retained a
                    // clone of the best-effort sink. The committed outcome below
                    // is authoritative and must always close the client stream.
                    while let Ok(event) = live_rx.try_recv() {
                        if !forward_live_event(&mut transcoder, &out_tx, &event).await {
                            disconnected = true;
                            break 'live;
                        }
                    }
                    live_closed = true;
                },
                _ = keep_alive.tick() => {
                    if out_tx.send(": keep-alive\n\n".to_string()).await.is_err() {
                        disconnected = true;
                        break;
                    }
                }
            }
        }
        drop(live_rx);
        if disconnected {
            if abort_on_disconnect {
                turn.abort();
                return;
            }
            // The shared Run port distinguishes a connection-bound local turn
            // from a durable owner-scoped Run. Losing this best-effort stream
            // alone must never cancel the latter's physical attempt.
            let _ = disconnect_mode
                .on_stream_disconnect(rt_usage.as_ref(), &thread_usage)
                .await;
            return;
        }
        let mut close = match turn_result.expect("turn completes before stream closes") {
            Ok(Ok(outcome)) => transcoder.complete(&outcome),
            Ok(Err(err)) => transcoder.fail(driver_error_message(err)),
            Err(_) => transcoder.fail("turn task cancelled"),
        };
        // The AI SDK `finish` part carries the run's token accounting.
        match rt_usage.usage(&thread_usage).await {
            Ok(usage) => attach_usage(&mut close, usage),
            Err(error) => close = transcoder.fail(driver_error_message(error)),
        }
        for event in close {
            if out_tx.send(sse_line(&event)).await.is_err() {
                return;
            }
        }
        let _ = out_tx.send("data: [DONE]\n\n".to_string()).await;
    });
    stream_response(out_rx)
}

struct AbortOnDrop(tokio::task::AbortHandle);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Query of the AI SDK reconnect route.
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct ReconnectQuery {
    /// Id of the last committed message the client already holds.
    after: Option<String>,
}

/// AI SDK `resumeStream`: reattach this client to the Run in flight on the
/// Thread. `204 No Content` is the AI SDK answer for "nothing to resume".
///
/// | Rule | port / Thread | response |
/// |---|---|---|
/// | R1 | connection-bound Local port | 204: a lost stream already interrupted its Run |
/// | R2 | owner-scoped, nothing running | 204 |
/// | R3 | owner-scoped, a Run running | 200 UI Message Stream from `start` to `finish` |
/// | R4 | owner-scoped, port refuses (cursor, owner) | the port error as an HTTP status |
async fn reconnect_threaded(
    State((rt, mode)): State<RuntimeState>,
    Path(thread_id): Path<String>,
    resolved: Option<Extension<ResolvedResourceId>>,
    parent_session: Option<Extension<ResolvedParentSessionId>>,
    Extension(owner): Extension<WorkspaceScope>,
    Query(query): Query<ReconnectQuery>,
) -> Response {
    let thread = resolved
        .map(|Extension(thread)| thread.0)
        .unwrap_or(thread_id);
    if thread.trim().is_empty() {
        return query_error(RunError::bad_request("thread id is required"));
    }
    let RunMode::OwnerScoped(port) = mode.clone() else {
        return no_store(StatusCode::NO_CONTENT.into_response());
    };
    let after = query
        .after
        .map(|after| after.trim().to_owned())
        .filter(|after| !after.is_empty());
    no_store(
        reconnect_stream(
            rt,
            port,
            mode,
            owner.0,
            parent_session.map(|Extension(parent)| parent.0),
            thread,
            after,
            STREAM_KEEP_ALIVE_INTERVAL,
        )
        .await,
    )
}

#[allow(clippy::too_many_arguments)]
async fn reconnect_stream(
    rt: Runtime,
    port: ScopedRuntime,
    mode: RunMode,
    owner_scope: String,
    parent_session_id: Option<String>,
    thread: String,
    after: Option<String>,
    keep_alive_interval: std::time::Duration,
) -> Response {
    let (live_tx, mut live_rx) = mpsc::channel::<AgentEvent>(AI_SDK_LIVE_CHANNEL_CAPACITY);
    let observer = Arc::new(EventForwardingSink::new(move |event| {
        match live_tx.try_send(event) {
            Ok(()) | Err(mpsc::error::TrySendError::Full(_)) => Ok(()),
            Err(mpsc::error::TrySendError::Closed(_)) => {
                Err(awaken_agent_contract::stream::sink::Error::Closed)
            }
        }
    }));
    let observed_thread = thread.clone();
    let mut observe = tokio::spawn(async move {
        if let Some(parent_session_id) = parent_session_id {
            port.observe_in_flight_child_thread_for_owner(
                &owner_scope,
                &parent_session_id,
                &observed_thread,
                after.as_deref(),
                observer,
            )
            .await
        } else {
            port.observe_in_flight_for_owner(
                &owner_scope,
                &observed_thread,
                after.as_deref(),
                observer,
            )
            .await
        }
    });
    // The response status must be chosen before any body byte: the port's
    // first event proves an attachment, its early return proves none.
    let first = tokio::select! {
        biased;
        event = live_rx.recv() => event,
        result = &mut observe => return match result {
            Ok(Ok(None)) => StatusCode::NO_CONTENT.into_response(),
            Ok(Ok(Some(_))) => query_error(RunError::internal(
                "the in-flight observer settled without announcing its Run",
            )),
            Ok(Err(error)) => query_error(error),
            Err(_) => query_error(RunError::internal("reconnect observer cancelled")),
        },
    };
    let Some(first) = first else {
        // The sink dropped without an event: the port answered without attaching.
        return match observe.await {
            Ok(Ok(None)) => StatusCode::NO_CONTENT.into_response(),
            Ok(Ok(Some(_))) => query_error(RunError::internal(
                "the in-flight observer settled without announcing its Run",
            )),
            Ok(Err(error)) => query_error(error),
            Err(_) => query_error(RunError::internal("reconnect observer cancelled")),
        };
    };
    let turn = tokio::spawn(async move {
        // Aborting this task on a hang-up must also stop the observer itself.
        let _observer = AbortOnDrop(observe.abort_handle());
        match observe.await {
            Ok(Ok(Some(outcome))) => Ok(outcome),
            Ok(Ok(None)) => Err(RunError::internal(
                "the in-flight observer lost its Run after attaching",
            )),
            Ok(Err(error)) => Err(error),
            Err(_) => Err(RunError::internal("reconnect observer cancelled")),
        }
    });
    drain_to_sse(
        LiveDrain {
            rt_usage: rt,
            thread_usage: thread,
            disconnect_mode: mode,
            turn,
            live_rx,
            first: Some(first),
            abort_on_disconnect: true,
        },
        keep_alive_interval,
    )
}

/// The single live-event projection used by both concurrent receive and the
/// finite completion drain. A retained sink can affect neither event semantics
/// nor response termination by selecting a second forwarding path.
async fn forward_live_event(
    transcoder: &mut AiSdkEncoder,
    out_tx: &mpsc::Sender<String>,
    event: &AgentEvent,
) -> bool {
    let wires = match event {
        AgentEvent::Delta(delta) => transcoder.delta(delta),
        AgentEvent::Fact(fact @ Fact::RunStarted) => transcoder.fact(fact),
        AgentEvent::Fact(_) => Vec::new(),
    };
    for wire in wires {
        if out_tx.send(sse_line(&wire)).await.is_err() {
            return false;
        }
    }
    true
}

/// Translate the request's decisions into a resume against the awaiting tool and
/// run it. Fails closed when there is no awaiting tool, or when the request
/// carries no decision authored for exactly that tool call: a decision for some
/// other call — a stale replay, a UI re-send, or the losing side of a
/// parallel-tool race — is never substituted for the one the runtime awaits.
async fn resume_command(
    rt: &Runtime,
    thread: &str,
    decisions: &crate::request::Decisions,
) -> Result<AdmittedAiSdkCommand, Response> {
    let Some(pending) = rt.pending(thread).await.map_err(sse_error)? else {
        return Err(sse_error(RunError::bad_request(
            "no awaiting run to resume",
        )));
    };
    let decision = decisions
        .for_tool_call(&pending.tool_use_id)
        .ok_or_else(|| {
            sse_error(RunError::bad_request(format!(
                "no tool decision matches the awaiting tool {} (the request addressed {:?})",
                pending.tool_use_id,
                decisions.addressed_tool_calls()
            )))
        })?;
    let resume = to_resume(&decision.kind, &pending);
    Ok(AdmittedAiSdkCommand(StreamCommand::Resume {
        tool_use_id: pending.tool_use_id,
        resume,
    }))
}

/// Map a client decision to a neutral resume, choosing the variant that matches
/// the pending tool's binding (client-executed vs built-in awaiting approval).
fn to_resume(kind: &DecisionKind, pending: &Pending) -> RunResume {
    if pending.client_executed {
        match kind {
            DecisionKind::Output(v) => RunResume::ClientResult {
                content: vec![ContentBlock::text(result_text(v))],
                is_error: false,
            },
            DecisionKind::Error(e) => RunResume::ClientResult {
                content: vec![ContentBlock::text(e)],
                is_error: true,
            },
            DecisionKind::Denied => RunResume::ClientResult {
                content: vec![ContentBlock::text("client denied the tool")],
                is_error: true,
            },
            DecisionKind::Approved => RunResume::ClientResult {
                content: Vec::new(),
                is_error: false,
            },
        }
    } else {
        match kind {
            DecisionKind::Approved | DecisionKind::Output(_) => {
                RunResume::Permission(PermissionDecision::Allow { note: None })
            }
            DecisionKind::Denied => {
                RunResume::Permission(PermissionDecision::Deny { reason: None })
            }
            DecisionKind::Error(error) => RunResume::Permission(PermissionDecision::Deny {
                reason: Some(error.clone()),
            }),
        }
    }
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
            Err(error) => return no_store(query_error(error)),
        },
        RunMode::Local => Vec::new(),
    };
    no_store(Json(serde_json::json!({ "items": items })).into_response())
}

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
            Err(error) => return no_store(query_error(error)),
        },
        _ => match rt.history(&thread_id).await {
            Ok(history) => history,
            Err(error) => return no_store(query_error(error)),
        },
    };
    let pending = match rt.pending(&thread_id).await {
        Ok(pending) => pending,
        Err(error) => return no_store(query_error(error)),
    };
    let response = match paginate_history(&history, params.cursor.as_deref(), params.limit()) {
        // Keep the cursor-page wire shape without a Git-only dependency.
        Ok(page) => Json(serde_json::json!({
            "items": encode_history(page.items, pending.as_ref()),
            "cursor": page.next_page,
        }))
        .into_response(),
        // A stale or fabricated cursor is a caller fault: a plain 400, not the UI
        // stream error frame (this GET is not a chat stream).
        Err(err) => (StatusCode::BAD_REQUEST, err.to_string()).into_response(),
    };
    no_store(response)
}

fn no_store(mut response: Response) -> Response {
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

/// The AI SDK UI Message Stream response headers (SSE + the transport marker +
/// reverse-proxy anti-buffering header so Nginx/Ingress flushes chunks live).
fn sse_headers() -> [(header::HeaderName, HeaderValue); 4] {
    [
        (
            header::CONTENT_TYPE,
            HeaderValue::from_static("text/event-stream"),
        ),
        (
            header::HeaderName::from_static(AI_SDK_STREAM_HEADER),
            HeaderValue::from_static("v1"),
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

/// Frame one UI stream event as an SSE data line (`data: <json>\n\n`).
fn sse_line(event: &UIStreamEvent) -> String {
    let json = serde_json::to_string(event).expect("ui stream event serializes");
    format!("data: {json}\n\n")
}

/// A chunked SSE body fed from `out_rx`: each frame is flushed as the producer
/// sends it, so `useChat` paints in-flight instead of awaiting for the whole turn.
fn stream_response(out_rx: mpsc::Receiver<String>) -> Response {
    let stream = ReceiverStream::new(out_rx).map(Ok::<String, Infallible>);
    (StatusCode::OK, sse_headers(), Body::from_stream(stream)).into_response()
}

/// Frame a whole event list as one buffered SSE body (used for the non-streaming
/// resume and error paths), terminated by `[DONE]`.
fn sse_response(events: Vec<UIStreamEvent>) -> Response {
    let mut body = String::new();
    for event in &events {
        body.push_str(&sse_line(event));
    }
    body.push_str("data: [DONE]\n\n");
    (StatusCode::OK, sse_headers(), body).into_response()
}

/// The AI SDK error tail (`error` + `finish("error")`).
fn error_events(err: RunError) -> Vec<UIStreamEvent> {
    let message = driver_error_message(err);
    vec![
        UIStreamEvent::error(message),
        UIStreamEvent::finish("error"),
    ]
}

fn driver_error_message(err: RunError) -> String {
    err.message
}

/// A single buffered SSE error stream (AI SDK errors use `errorText`).
fn sse_error(err: RunError) -> Response {
    sse_response(error_events(err))
}

fn query_error(error: RunError) -> Response {
    use awaken_runtime_contract::runs::RunErrorKind;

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
    use awaken_runtime_contract::runs::StepOutcome;

    /* Idle-stream cause/effect decision table. Causes: C1 the run is live but
     * its best-effort AgentEvent sink closes before the authoritative turn;
     * C2 the authoritative turn later completes; C3 the client receiver closes.
     * Effects: E1 keep emitting protocol-neutral SSE comments after C1 without
     * inventing UIMessage events; E2 append the committed terminal projection
     * after C2; E3 the existing send-failure path interrupts a detached run.
     * Rules: K1=C1&&!C2=>E1; K2=C1+C2=>E1+E2; K3=C3=>E3. The disconnect
     * integration suite owns E3. */
    #[tokio::test]
    async fn idle_turn_outlives_its_closed_detail_sink_without_closing_the_sse() {
        // Constraints/invariants: this adapter owns only its public wire mapping; the shared
        // neutral Runtime and committed facts remain the single execution authority.
        // Decision rule: evaluate every labeled cause partition in this test; each matching rule
        // selects only its stated effect and preserves the authority constraint.
        struct DelayedSilent {
            complete: Arc<tokio::sync::Notify>,
        }
        #[async_trait::async_trait]
        impl Runs for DelayedSilent {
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
                sink: Arc<dyn StreamSink>,
            ) -> Result<StepOutcome, RunError> {
                drop(sink);
                self.complete.notified().await;
                Ok(StepOutcome::ended(
                    vec![Message::text(
                        awaken_agent_contract::agent::message::Id("a1".into()),
                        awaken_agent_contract::agent::message::Role::Assistant,
                        "done",
                    )],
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

            async fn pending(&self, _thread: &str) -> Result<Option<Pending>, RunError> {
                Ok(None)
            }

            async fn history(&self, _thread: &str) -> Result<Vec<Message>, RunError> {
                Ok(Vec::new())
            }

            fn model(&self) -> String {
                "delayed-silent".into()
            }
        }

        let complete = Arc::new(tokio::sync::Notify::new());
        let response = stream_turn_with_keep_alive(
            Arc::new(DelayedSilent {
                complete: complete.clone(),
            }),
            "operation-1".into(),
            "thread-1".into(),
            None,
            vec![Message::text(
                awaken_agent_contract::agent::message::Id("u1".into()),
                awaken_agent_contract::agent::message::Role::User,
                "go",
            )],
            RequestOwner {
                scope: "test-workspace".into(),
                mode: RunMode::Local,
            },
            std::time::Duration::from_millis(5),
        );
        assert_eq!(
            response.headers().get(header::CACHE_CONTROL).unwrap(),
            "no-cache, no-transform"
        );
        use http_body_util::BodyExt as _;
        let mut stream = response.into_body();
        let mut prefix = Vec::new();
        // Observe three actual comments while the authoritative turn is held,
        // then release it. Timer granularity cannot decide how many fit in 18ms.
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while String::from_utf8_lossy(&prefix)
                .matches(": keep-alive\n\n")
                .count()
                < 3
            {
                let frame = stream.frame().await.expect("live SSE").unwrap();
                if let Ok(bytes) = frame.into_data() {
                    prefix.extend_from_slice(&bytes);
                }
            }
        })
        .await
        .expect("closed detail sink must leave the live SSE responsive");
        assert!(!String::from_utf8_lossy(&prefix).contains("\"type\":\"finish\""));
        complete.notify_one();
        let body = axum::body::to_bytes(stream, usize::MAX).await.unwrap();
        prefix.extend_from_slice(&body);
        let body = String::from_utf8(prefix).unwrap();
        assert!(body.matches(": keep-alive\n\n").count() >= 3, "{body}");
        assert!(body.contains("\"type\":\"text-delta\""), "{body}");
        assert!(body.contains("\"type\":\"finish\""), "{body}");
    }

    fn pending(client_executed: bool) -> Pending {
        Pending {
            tool_use_id: "t1".into(),
            name: "probe".into(),
            input: serde_json::Value::Null,
            client_executed,
        }
    }

    // ── client-executed tool: the client runs it and returns the result ──

    #[test]
    fn client_output_delivers_a_non_error_result() {
        let r = to_resume(
            &DecisionKind::Output(serde_json::json!("42")),
            &pending(true),
        );
        assert!(
            matches!(r, RunResume::ClientResult { content, is_error: false } if content == vec![ContentBlock::text("42")])
        );
    }

    #[test]
    fn client_error_delivers_an_error_result() {
        let r = to_resume(&DecisionKind::Error("boom".into()), &pending(true));
        assert!(
            matches!(r, RunResume::ClientResult { content, is_error: true } if content == vec![ContentBlock::text("boom")])
        );
    }

    #[test]
    fn client_denied_delivers_an_error_result() {
        let r = to_resume(&DecisionKind::Denied, &pending(true));
        assert!(matches!(r, RunResume::ClientResult { is_error: true, .. }));
    }

    #[test]
    fn client_approved_delivers_an_empty_result() {
        let r = to_resume(&DecisionKind::Approved, &pending(true));
        assert!(
            matches!(r, RunResume::ClientResult { content, is_error: false } if content.is_empty())
        );
    }

    // ── built-in tool: a permission gate awaiting a decision ──

    #[test]
    fn builtin_approved_allows() {
        assert!(matches!(
            to_resume(&DecisionKind::Approved, &pending(false)),
            RunResume::Permission(PermissionDecision::Allow { note: None })
        ));
    }

    #[test]
    fn builtin_output_is_treated_as_allow() {
        assert!(matches!(
            to_resume(
                &DecisionKind::Output(serde_json::Value::Null),
                &pending(false)
            ),
            RunResume::Permission(PermissionDecision::Allow { note: None })
        ));
    }

    #[test]
    fn builtin_denied_rejects() {
        assert!(matches!(
            to_resume(&DecisionKind::Denied, &pending(false)),
            RunResume::Permission(PermissionDecision::Deny { reason: None })
        ));
    }

    #[test]
    fn builtin_error_rejects_with_a_note() {
        let r = to_resume(&DecisionKind::Error("bad args".into()), &pending(false));
        assert!(
            matches!(r, RunResume::Permission(PermissionDecision::Deny { reason: Some(n) }) if n == "bad args")
        );
    }
}
