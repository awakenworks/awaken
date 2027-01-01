// @formal surface requirement=protocol.mcp.mcp_protocol
// @formal reason: This source implements the repository-controlled mcp product boundary and is classified
// @formal reason: against its product requirement; this link is not a formal-proof claim.
//! Stdio MCP transport.
//!
//! Spawns an MCP server subprocess and drives it through the [`JsonRpcPeer`]
//! demux, so — unlike the SDK's client — server notifications
//! (`progress`, `tools/list_changed`, `resources/updated`) and server->client
//! requests (`sampling`) are surfaced rather than dropped. `tools/list` and
//! `tools/call` go through the peer's request path, which preserves the raw
//! [`CallToolResult`] (and its `isError` flag) for the three-state mapping in
//! [`McpRawTool`](crate::tool::McpRawTool).

use std::collections::HashMap;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use awaken_mcp_wire::McpTransportError;
use awaken_mcp_wire::{
    CallToolParams, CallToolResult, CreateTaskResult, InitializeParams, InitializeResult, McpTask,
    McpToolDefinition, TaskIdParams, TaskMetadata,
};
use serde_json::Value;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite};
use tokio::process::{Child, ChildStderr, Command};
use tokio::sync::{Mutex, broadcast, mpsc};

use crate::jsonrpc::{JsonRpcPeer, ServerRequestHandler};
use crate::progress::McpProgressUpdate;
use crate::router::{NotificationSinks, spawn_router};
use crate::transport::{ListChangedKind, McpToolTransport};
use crate::types::{
    ListPromptsResult, ListResourcesResult, McpPromptDefinition, McpPromptResult,
    McpResourceDefinition,
};

/// Per-request timeout used when a caller does not supply one.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);

/// Maximum bytes retained from a spawned MCP subprocess's stderr stream.
/// Draining stderr continuously prevents the OS pipe buffer (64 KiB on Linux)
/// from stalling the child while capping host memory against stderr floods.
const MAX_STDERR_RING_BYTES: usize = 8 * 1024;

fn configure_process_group(command: &mut Command) {
    #[cfg(not(unix))]
    let _ = command;
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.as_std_mut().process_group(0);
    }
}

/// Reaps the entire spawned MCP subprocess group (including grandchildren
/// spawned by wrapper launchers like `npx`, `uvx`, or `sh -c`) on drop or
/// explicit `stop()`.
struct ProcessGroupGuard {
    #[cfg(unix)]
    group: Option<nix::unistd::Pid>,
}

impl ProcessGroupGuard {
    fn new(pid: Option<u32>) -> Self {
        #[cfg(not(unix))]
        let _ = pid;
        Self {
            #[cfg(unix)]
            group: pid
                .and_then(|value| i32::try_from(value).ok())
                .map(nix::unistd::Pid::from_raw),
        }
    }

    fn kill_tree(&self) {
        #[cfg(unix)]
        if let Some(group) = self.group {
            let _ = nix::sys::signal::killpg(group, nix::sys::signal::Signal::SIGKILL);
        }
    }
}

impl Drop for ProcessGroupGuard {
    fn drop(&mut self) {
        self.kill_tree();
    }
}

struct AbortOnDrop(tokio::task::AbortHandle);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

fn spawn_bounded_stderr_drain(mut stderr: ChildStderr) -> AbortOnDrop {
    let handle = tokio::spawn(async move {
        let mut ring = std::collections::VecDeque::<u8>::with_capacity(MAX_STDERR_RING_BYTES);
        let mut buf = [0_u8; 4096];
        while let Ok(read) = stderr.read(&mut buf).await {
            if read == 0 {
                break;
            }
            let slice = &buf[..read];
            if slice.len() >= MAX_STDERR_RING_BYTES {
                ring.clear();
                ring.extend(&slice[slice.len() - MAX_STDERR_RING_BYTES..]);
            } else {
                let overflow = (ring.len() + slice.len()).saturating_sub(MAX_STDERR_RING_BYTES);
                if overflow > 0 {
                    ring.drain(..overflow);
                }
                ring.extend(slice);
            }
        }
    });
    AbortOnDrop(handle.abort_handle())
}

/// A stdio-spawned MCP server connection presented as an [`McpToolTransport`].
pub struct StdioTransport {
    peer: JsonRpcPeer,
    timeout: Duration,
    tool_call_timeout: Duration,
    /// The child is kept alive here (its stdio is owned by the peer's tasks);
    /// `kill_on_drop` reaps it when this transport is dropped.
    child: Option<Mutex<Child>>,
    /// Dedicated process-group guard so dropping or stopping the transport
    /// kills grandchild processes (e.g. `npx`/`uvx`/`sh -c`) as well.
    process_group: Option<ProcessGroupGuard>,
    /// Background task draining child stderr into a bounded ring buffer.
    _stderr_drain: Option<AbortOnDrop>,
    /// Typed notification sinks fed by the background router.
    sinks: Arc<NotificationSinks>,
    /// Allocates a unique `progressToken` per progress-tracked call.
    next_progress_token: AtomicI64,
    /// Frozen capability facts learned from this connection's initialize
    /// response. Absence remains false; tool definitions alone cannot grant a
    /// task protocol operation.
    task_tools_call: AtomicBool,
    task_cancel: AtomicBool,
}

impl StdioTransport {
    /// Spawn `command args...` and complete the MCP handshake.
    pub async fn connect(
        command: &str,
        args: &[String],
        timeout: Duration,
    ) -> Result<Self, McpTransportError> {
        Self::spawn_and_init(command, args, HashMap::new(), None, timeout, None).await
    }

    /// Spawn with extra environment variables and an optional `initialize`
    /// config payload.
    pub async fn connect_with_env(
        command: &str,
        args: &[String],
        env: HashMap<String, String>,
        config: Option<Value>,
        timeout: Duration,
    ) -> Result<Self, McpTransportError> {
        Self::spawn_and_init(command, args, env, config, timeout, None).await
    }

    /// Spawn with a handler for server->client requests (e.g. sampling).
    pub async fn connect_with_handler(
        command: &str,
        args: &[String],
        env: HashMap<String, String>,
        config: Option<Value>,
        timeout: Duration,
        request_handler: Arc<dyn ServerRequestHandler>,
    ) -> Result<Self, McpTransportError> {
        Self::spawn_and_init(command, args, env, config, timeout, Some(request_handler)).await
    }

    /// Spawn with a sampling handler bound: server-initiated
    /// `sampling/createMessage` runs through `sampling`, everything else is
    /// rejected method-not-found.
    pub async fn connect_with_sampling(
        command: &str,
        args: &[String],
        env: HashMap<String, String>,
        config: Option<Value>,
        timeout: Duration,
        sampling: Arc<dyn crate::sampling::SamplingHandler>,
    ) -> Result<Self, McpTransportError> {
        let handler: Arc<dyn ServerRequestHandler> =
            Arc::new(crate::sampling::SamplingBridge::new(sampling));
        Self::spawn_and_init(command, args, env, config, timeout, Some(handler)).await
    }

    async fn spawn_and_init(
        command: &str,
        args: &[String],
        env: HashMap<String, String>,
        config: Option<Value>,
        timeout: Duration,
        request_handler: Option<Arc<dyn ServerRequestHandler>>,
    ) -> Result<Self, McpTransportError> {
        let mut cmd = Command::new(command);
        cmd.args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        configure_process_group(&mut cmd);
        for (key, value) in env {
            cmd.env(key, value);
        }
        let mut child = cmd.spawn().map_err(|e| {
            McpTransportError::TransportError(format!("failed to spawn '{command}': {e}"))
        })?;
        let process_group = ProcessGroupGuard::new(child.id());
        let stderr_drain = child.stderr.take().map(spawn_bounded_stderr_drain);
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| McpTransportError::TransportError("child has no stdout".to_string()))?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| McpTransportError::TransportError("child has no stdin".to_string()))?;

        Self::initialize_stream(
            stdout,
            stdin,
            Some(child),
            Some(process_group),
            stderr_drain,
            config,
            timeout,
            request_handler,
        )
        .await
    }

    /// Connect MCP over an already-attached duplex process stream.
    ///
    /// The caller owns the process lifecycle. This is used by a Runtime Host
    /// whose MCP server was launched inside a Session sandbox: the sandbox
    /// provider supplies the bytes while this transport remains responsible only
    /// for MCP framing, initialization, notifications, and requests.
    pub async fn connect_stream<S>(
        stream: S,
        config: Option<Value>,
        timeout: Duration,
        request_handler: Option<Arc<dyn ServerRequestHandler>>,
    ) -> Result<Self, McpTransportError>
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        let (reader, writer) = tokio::io::split(stream);
        Self::initialize_stream(
            reader,
            writer,
            None,
            None,
            None,
            config,
            timeout,
            request_handler,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn initialize_stream<R, W>(
        reader: R,
        writer: W,
        child: Option<Child>,
        process_group: Option<ProcessGroupGuard>,
        stderr_drain: Option<AbortOnDrop>,
        config: Option<Value>,
        timeout: Duration,
        request_handler: Option<Arc<dyn ServerRequestHandler>>,
    ) -> Result<Self, McpTransportError>
    where
        R: AsyncRead + Unpin + Send + 'static,
        W: AsyncWrite + Unpin + Send + 'static,
    {
        let (peer, notifications) = JsonRpcPeer::new(reader, writer, request_handler);
        let sinks = Arc::new(NotificationSinks::new());
        spawn_router(notifications, Arc::clone(&sinks));
        let transport = Self {
            peer,
            timeout,
            tool_call_timeout: timeout,
            child: child.map(Mutex::new),
            process_group,
            _stderr_drain: stderr_drain,
            sinks,
            next_progress_token: AtomicI64::new(1),
            task_tools_call: AtomicBool::new(false),
            task_cancel: AtomicBool::new(false),
        };
        transport.initialize(config).await?;
        Ok(transport)
    }

    /// MCP lifecycle handshake: the `initialize` request, then the
    /// `notifications/initialized` acknowledgement.
    async fn initialize(&self, config: Option<Value>) -> Result<(), McpTransportError> {
        let params = InitializeParams::new(config);
        let value = self
            .peer
            .request("initialize", serde_json::to_value(&params)?, self.timeout)
            .await?;
        let result: InitializeResult = serde_json::from_value(value)?;
        let tasks = result.capabilities.tasks.unwrap_or_default();
        self.task_tools_call
            .store(tasks.supports_tool_call(), Ordering::SeqCst);
        self.task_cancel
            .store(tasks.supports_cancel(), Ordering::SeqCst);
        self.peer
            .notify("notifications/initialized", serde_json::json!({}))
            .await?;
        Ok(())
    }

    /// Subscribe to `list_changed` signals (tool/prompt/resource catalog
    /// changes) — the dynamic-refresh trigger.
    pub fn subscribe_list_changed(&self) -> broadcast::Receiver<ListChangedKind> {
        self.sinks.list_changed.subscribe()
    }

    /// Subscribe to `resources/updated` uris.
    pub fn subscribe_resource_updated(&self) -> broadcast::Receiver<String> {
        self.sinks.resource_updated.subscribe()
    }

    /// Whether the connection is still open.
    pub fn is_alive(&self) -> bool {
        self.peer.is_alive()
    }

    /// Select an execution deadline without extending handshake/discovery or
    /// task-observation deadlines. The caller remains the budget authority.
    pub fn tool_call_timeout(mut self, timeout: Duration) -> Self {
        self.tool_call_timeout = timeout;
        self
    }

    /// Terminate the child process and its entire spawned process group.
    pub async fn stop(&self) -> Result<(), McpTransportError> {
        if let Some(group) = &self.process_group {
            group.kill_tree();
        }
        match &self.child {
            Some(child) => {
                let mut child = child.lock().await;
                let _ = child.start_kill();
                let _ = child.wait().await;
                Ok(())
            }
            None => Ok(()),
        }
    }
}

#[async_trait]
impl McpToolTransport for StdioTransport {
    fn set_notification_handler(
        &self,
        methods: Vec<String>,
        handler: Option<Arc<dyn crate::notification::McpNotificationHandler>>,
    ) -> Result<(), McpTransportError> {
        self.sinks.install_application(methods, handler)
    }

    async fn list_tools(&self) -> Result<Vec<McpToolDefinition>, McpTransportError> {
        crate::tool_catalog::list_all(self.timeout, |params| {
            self.peer.request("tools/list", params, self.timeout)
        })
        .await
    }

    async fn call_tool(
        &self,
        tool_name: &str,
        arguments: Value,
    ) -> Result<CallToolResult, McpTransportError> {
        let params = CallToolParams {
            name: tool_name.to_string(),
            arguments: Some(arguments),
            task: None,
            meta: None,
        };
        let result = self
            .peer
            .request(
                "tools/call",
                serde_json::to_value(&params)?,
                self.tool_call_timeout,
            )
            .await?;
        // Preserve the raw result — including `isError` — so the three-state
        // mapping in `McpRawTool` stays intact.
        let call_result: CallToolResult = serde_json::from_value(result)?;
        Ok(call_result)
    }

    async fn call_tool_with_progress(
        &self,
        tool_name: &str,
        arguments: Value,
        progress_tx: mpsc::Sender<McpProgressUpdate>,
    ) -> Result<CallToolResult, McpTransportError> {
        // Register the per-call progress channel under a fresh token, thread the
        // token through `_meta`, and clean up once the call returns.
        let token = self.next_progress_token.fetch_add(1, Ordering::SeqCst);
        self.sinks.progress.lock().await.insert(token, progress_tx);
        let params = CallToolParams {
            name: tool_name.to_string(),
            arguments: Some(arguments),
            task: None,
            meta: Some(serde_json::json!({ "progressToken": token })),
        };
        let result = self
            .peer
            .request(
                "tools/call",
                serde_json::to_value(&params)?,
                self.tool_call_timeout,
            )
            .await;
        self.sinks.progress.lock().await.remove(&token);
        let call_result: CallToolResult = serde_json::from_value(result?)?;
        Ok(call_result)
    }

    fn supports_task_tools_call(&self) -> bool {
        self.task_tools_call.load(Ordering::SeqCst)
    }

    fn supports_task_cancel(&self) -> bool {
        self.task_cancel.load(Ordering::SeqCst)
    }

    async fn call_tool_as_task(
        &self,
        tool_name: &str,
        arguments: Value,
        ttl_ms: Option<u64>,
    ) -> Result<CreateTaskResult, McpTransportError> {
        if !self.supports_task_tools_call() {
            return Err(McpTransportError::NotSupported(
                "task-augmented tools/call".into(),
            ));
        }
        let params = CallToolParams {
            name: tool_name.to_string(),
            arguments: Some(arguments),
            task: Some(TaskMetadata { ttl: ttl_ms }),
            meta: None,
        };
        let result = self
            .peer
            .request(
                "tools/call",
                serde_json::to_value(&params)?,
                self.tool_call_timeout,
            )
            .await?;
        Ok(serde_json::from_value(result)?)
    }

    async fn get_task(&self, task_id: &str) -> Result<McpTask, McpTransportError> {
        let params = TaskIdParams {
            task_id: task_id.to_string(),
        };
        let result = self
            .peer
            .request("tasks/get", serde_json::to_value(params)?, self.timeout)
            .await?;
        Ok(serde_json::from_value(result)?)
    }

    async fn get_task_result(&self, task_id: &str) -> Result<CallToolResult, McpTransportError> {
        let params = TaskIdParams {
            task_id: task_id.to_string(),
        };
        let result = self
            .peer
            .request("tasks/result", serde_json::to_value(params)?, self.timeout)
            .await?;
        Ok(serde_json::from_value(result)?)
    }

    async fn cancel_task(&self, task_id: &str) -> Result<McpTask, McpTransportError> {
        if !self.supports_task_cancel() {
            return Err(McpTransportError::NotSupported("tasks/cancel".into()));
        }
        let params = TaskIdParams {
            task_id: task_id.to_string(),
        };
        let result = self
            .peer
            .request("tasks/cancel", serde_json::to_value(params)?, self.timeout)
            .await?;
        Ok(serde_json::from_value(result)?)
    }

    async fn list_prompts(&self) -> Result<Vec<McpPromptDefinition>, McpTransportError> {
        let result = self
            .peer
            .request("prompts/list", serde_json::json!({}), self.timeout)
            .await?;
        let parsed: ListPromptsResult = serde_json::from_value(result)?;
        Ok(parsed.prompts)
    }

    async fn get_prompt(
        &self,
        name: &str,
        arguments: Option<HashMap<String, String>>,
    ) -> Result<McpPromptResult, McpTransportError> {
        let result = self
            .peer
            .request(
                "prompts/get",
                serde_json::json!({ "name": name, "arguments": arguments }),
                self.timeout,
            )
            .await?;
        Ok(serde_json::from_value(result)?)
    }

    async fn list_resources(&self) -> Result<Vec<McpResourceDefinition>, McpTransportError> {
        let result = self
            .peer
            .request("resources/list", serde_json::json!({}), self.timeout)
            .await?;
        let parsed: ListResourcesResult = serde_json::from_value(result)?;
        Ok(parsed.resources)
    }

    async fn read_resource(&self, uri: &str) -> Result<Value, McpTransportError> {
        self.peer
            .request(
                "resources/read",
                serde_json::json!({ "uri": uri }),
                self.timeout,
            )
            .await
    }

    fn is_alive(&self) -> bool {
        self.peer.is_alive()
    }
}

#[cfg(test)]
mod stream_tests {
    use super::*;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    struct GatedRequests {
        gate: Arc<tokio::sync::Notify>,
        seen: mpsc::UnboundedSender<String>,
    }

    #[async_trait]
    impl ServerRequestHandler for GatedRequests {
        async fn handle(
            &self,
            _id: &Value,
            method: &str,
            params: Value,
        ) -> Result<Value, crate::jsonrpc::ServerRequestError> {
            if method == "initialize" {
                return Ok(serde_json::json!({
                    "protocolVersion":"2025-06-18", "serverInfo":{"name":"budget","version":"1"},
                    "capabilities":{"tasks":{"requests":{"tools":{"call":{}}},"cancel":{}}}
                }));
            }
            self.seen.send(method.to_owned()).unwrap();
            self.gate.notified().await;
            Ok(match method {
                "tools/call" if params.get("task").is_some() => serde_json::json!({
                    "task":{"taskId":"task-1","status":"working","createdAt":"2026-01-01T00:00:00Z","lastUpdatedAt":"2026-01-01T00:00:00Z","ttl":null}
                }),
                "tools/call" => serde_json::json!({"content":[{"type":"text","text":"returned"}]}),
                "tools/list" => serde_json::json!({"tools":[]}),
                _ => return Err(crate::jsonrpc::ServerRequestError::method_not_found(method)),
            })
        }
    }

    #[tokio::test(start_paused = true)]
    async fn tool_budgets_apply_to_all_call_modes_without_extending_control() {
        // Decision table: B1 no override => every request retains the supplied
        // control deadline; B2 override + plain/progress/task tools/call =>
        // survives the shorter control boundary, then returns exactly once;
        // B3 override + tools/list => original control timeout. B4 tool budget
        // expires => Timeout, never an invented return/termination receipt.
        // Both ends use the canonical JsonRpcPeer over real duplex bytes;
        // virtual time exposes policy selection without wall-clock sleeps.
        for overridden in [false, true] {
            for mode in ["plain", "progress", "task", "control", "expired"] {
                let (client, server) = tokio::io::duplex(64 * 1024);
                let gate = Arc::new(tokio::sync::Notify::new());
                let (seen, mut received) = mpsc::unbounded_channel();
                let (reader, writer) = tokio::io::split(server);
                let (_server_peer, _notifications) = JsonRpcPeer::new(
                    reader,
                    writer,
                    Some(Arc::new(GatedRequests {
                        gate: gate.clone(),
                        seen,
                    })),
                );
                let transport =
                    StdioTransport::connect_stream(client, None, Duration::from_millis(10), None)
                        .await
                        .unwrap();
                let transport = if overridden {
                    transport.tool_call_timeout(Duration::from_millis(100))
                } else {
                    transport
                };
                let mut call = Box::pin(async {
                    match mode {
                        "control" => transport.list_tools().await.map(|_| ()),
                        "task" => transport
                            .call_tool_as_task("echo", Value::Null, None)
                            .await
                            .map(|_| ()),
                        "progress" => {
                            let (tx, _rx) = mpsc::channel(1);
                            transport
                                .call_tool_with_progress("echo", Value::Null, tx)
                                .await
                                .map(|_| ())
                        }
                        _ => transport.call_tool("echo", Value::Null).await.map(|_| ()),
                    }
                });
                tokio::select! {
                    result = &mut call => panic!("request returned before its gated peer: {result:?}"),
                    method = received.recv() => assert_eq!(method.unwrap(), if mode == "control" {"tools/list"} else {"tools/call"}),
                }
                tokio::time::advance(Duration::from_millis(if mode == "expired" {
                    101
                } else {
                    20
                }))
                .await;
                if overridden && mode != "control" && mode != "expired" {
                    tokio::select! { biased;
                        result = &mut call => panic!("tool call used the control deadline: {result:?}"),
                        _ = tokio::task::yield_now() => {}
                    }
                    gate.notify_one();
                    call.await
                        .expect("B2 original request returns within its tool budget");
                } else {
                    assert!(
                        matches!(call.await, Err(McpTransportError::Timeout(_))),
                        "B1/B3/B4"
                    );
                    gate.notify_one();
                }
                assert!(
                    received.try_recv().is_err(),
                    "no duplicate request or implicit retry"
                );
            }
        }
    }

    #[tokio::test]
    async fn attached_duplex_stream_drives_the_same_mcp_client() {
        let (client, server) = tokio::io::duplex(64 * 1024);
        tokio::spawn(async move {
            let (reader, mut writer) = tokio::io::split(server);
            let mut lines = BufReader::new(reader).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let value: Value = serde_json::from_str(&line).unwrap();
                let Some(id) = value.get("id").cloned() else {
                    continue;
                };
                let result = match value["method"].as_str() {
                    Some("initialize") => serde_json::json!({
                        "protocolVersion": "2025-06-18",
                        "capabilities": {},
                        "serverInfo": {"name": "attached", "version": "1"}
                    }),
                    Some("tools/list") => match value["params"]["cursor"].as_str() {
                        None => serde_json::json!({
                            "tools": [{"name": "browser_navigate", "inputSchema": {"type": "object"}}],
                            "nextCursor": "next/page"
                        }),
                        Some("next/page") => serde_json::json!({
                            "tools": [{"name": "browser_title", "inputSchema": {"type": "object"}}]
                        }),
                        cursor => panic!("unexpected cursor {cursor:?}"),
                    },
                    method => panic!("unexpected method: {method:?}"),
                };
                let reply = serde_json::json!({"jsonrpc": "2.0", "id": id, "result": result});
                writer
                    .write_all(format!("{reply}\n").as_bytes())
                    .await
                    .unwrap();
            }
        });

        let transport = StdioTransport::connect_stream(client, None, Duration::from_secs(2), None)
            .await
            .unwrap();
        let tools = transport.list_tools().await.unwrap();
        assert_eq!(tools.len(), 2);
        assert_eq!(tools[0].name, "browser_navigate");
        assert_eq!(tools[1].name, "browser_title");
        assert!(!transport.supports_task_tools_call());
        assert!(!transport.supports_task_cancel());
        assert!(matches!(
            transport
                .call_tool_as_task("browser_navigate", Value::Null, None)
                .await,
            Err(McpTransportError::NotSupported(_))
        ));
    }

    #[tokio::test]
    async fn negotiated_task_methods_follow_one_typed_stdio_path() {
        // Cause/effect graph: C1=initialize advertises task tools/call and
        // cancel; C2=augmented call carries TTL; C3=get/result/cancel address
        // the returned taskId. Effects: E1=both capability gates open; E2=call
        // returns a typed durable task; E3=status, original CallToolResult, and
        // cancellation are decoded without creating model-visible management
        // tools. Decision rule S1=C1+C2+C3=>E1+E2+E3.
        let (client, server) = tokio::io::duplex(64 * 1024);
        tokio::spawn(async move {
            let (reader, mut writer) = tokio::io::split(server);
            let mut lines = BufReader::new(reader).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let value: Value = serde_json::from_str(&line).unwrap();
                let Some(id) = value.get("id").cloned() else {
                    continue;
                };
                let result = match value["method"].as_str() {
                    Some("initialize") => serde_json::json!({
                        "protocolVersion": "2025-11-25",
                        "capabilities": {"tasks": {
                            "cancel": {},
                            "requests": {"tools": {"call": {}}}
                        }},
                        "serverInfo": {"name": "tasks", "version": "1"}
                    }),
                    Some("tools/call") => {
                        assert_eq!(value["params"]["name"], "slow");
                        assert_eq!(value["params"]["task"]["ttl"], 5_000);
                        serde_json::json!({"task": task_json("working")})
                    }
                    Some("tasks/get") => {
                        assert_eq!(value["params"]["taskId"], "remote-stdio");
                        task_json("working")
                    }
                    Some("tasks/result") => {
                        assert_eq!(value["params"]["taskId"], "remote-stdio");
                        serde_json::json!({
                            "content": [{"type": "text", "text": "done"}],
                            "isError": false
                        })
                    }
                    Some("tasks/cancel") => {
                        assert_eq!(value["params"]["taskId"], "remote-stdio");
                        task_json("cancelled")
                    }
                    method => panic!("unexpected method: {method:?}"),
                };
                let reply = serde_json::json!({"jsonrpc": "2.0", "id": id, "result": result});
                writer
                    .write_all(format!("{reply}\n").as_bytes())
                    .await
                    .unwrap();
            }
        });

        fn task_json(status: &str) -> Value {
            serde_json::json!({
                "taskId": "remote-stdio",
                "status": status,
                "createdAt": "2026-08-30T00:00:00Z",
                "lastUpdatedAt": "2026-08-30T00:00:01Z",
                "ttl": 5_000,
                "pollInterval": 25
            })
        }

        let transport = StdioTransport::connect_stream(client, None, Duration::from_secs(2), None)
            .await
            .expect("S1 initializes");
        assert!(transport.supports_task_tools_call(), "S1/E1");
        assert!(transport.supports_task_cancel(), "S1/E1");
        let created = transport
            .call_tool_as_task("slow", serde_json::json!({"q": 1}), Some(5_000))
            .await
            .expect("S1/E2");
        assert_eq!(created.task.task_id, "remote-stdio", "S1/E2");
        assert_eq!(
            transport.get_task("remote-stdio").await.unwrap().status,
            awaken_mcp_wire::TaskStatus::Working,
            "S1/E3"
        );
        assert_eq!(
            transport
                .get_task_result("remote-stdio")
                .await
                .unwrap()
                .content
                .len(),
            1,
            "S1/E3"
        );
        assert_eq!(
            transport.cancel_task("remote-stdio").await.unwrap().status,
            awaken_mcp_wire::TaskStatus::Cancelled,
            "S1/E3"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn stdio_drop_and_stop_reap_grandchild_process_tree() {
        // Non-LLM F1 (Claude Code / MCP SDK zombie process multiplication):
        // Wrapper launchers (`npx`, `uvx`, `sh -c`) spawn grandchild processes.
        // Both `stop()` and `drop()` must reap the ENTIRE process group so no
        // grandchild survives as an orphan with PPID=1.
        for use_explicit_stop in [false, true] {
            let pid_file = std::env::temp_dir().join(format!(
                "awaken-mcp-grandchild-{}-{}.pid",
                std::process::id(),
                use_explicit_stop
            ));
            let _ = std::fs::remove_file(&pid_file);
            let script = format!(
                r#"sleep 60 &
echo $! > "{pid_path}"
while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*)
      printf '%s\n' '{{"jsonrpc":"2.0","id":1,"result":{{"protocolVersion":"2025-06-18","serverInfo":{{"name":"tree","version":"1"}},"capabilities":{{}}}}}}'
      ;;
  esac
done"#,
                pid_path = pid_file.display()
            );

            let transport = StdioTransport::connect(
                "/bin/sh",
                &["-c".to_string(), script],
                Duration::from_secs(5),
            )
            .await
            .expect("handshake succeeds");

            let grandchild_pid: i32 = tokio::time::timeout(Duration::from_secs(2), async {
                loop {
                    if let Ok(text) = std::fs::read_to_string(&pid_file)
                        && let Ok(pid) = text.trim().parse::<i32>()
                    {
                        return pid;
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("grandchild pid recorded");
            let _ = std::fs::remove_file(&pid_file);

            let pid = nix::unistd::Pid::from_raw(grandchild_pid);
            assert!(
                nix::sys::signal::kill(pid, None).is_ok(),
                "grandchild {grandchild_pid} should be alive while transport is open"
            );

            if use_explicit_stop {
                transport.stop().await.expect("stop succeeds");
            }
            drop(transport);

            // Wait boundedly for OS process-group reaping to finish.
            let reaped = tokio::time::timeout(Duration::from_secs(2), async {
                loop {
                    match nix::sys::signal::kill(pid, None) {
                        Err(nix::errno::Errno::ESRCH) => return true,
                        _ => tokio::task::yield_now().await,
                    }
                }
            })
            .await
            .unwrap_or(false);
            assert!(
                reaped,
                "grandchild {grandchild_pid} must be reaped (explicit_stop={use_explicit_stop})"
            );
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn stdio_bounded_stderr_drain_survives_multi_megabyte_flood() {
        // Non-LLM F1 (stderr pipe buffer deadlock / OOM):
        // A chatty MCP server writing >2 MiB to stderr (far exceeding the 64 KiB
        // OS pipe buffer) must never stall handshake or tools/list.
        let script = r#"
dd if=/dev/zero bs=4096 count=512 2>/dev/null | tr '\0' 'E' >&2
while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*)
      printf '%s\n' '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":"2025-06-18","serverInfo":{"name":"noisy","version":"1"},"capabilities":{}}}'
      ;;
    *'"method":"tools/list"'*)
      printf '%s\n' '{"jsonrpc":"2.0","id":2,"result":{"tools":[]}}'
      ;;
  esac
done
"#;
        let transport = StdioTransport::connect(
            "/bin/sh",
            &["-c".to_string(), script.to_string()],
            Duration::from_secs(5),
        )
        .await
        .expect("handshake survives 2 MiB stderr flood");
        let tools = transport
            .list_tools()
            .await
            .expect("tools/list succeeds after stderr flood");
        assert!(tools.is_empty());
        transport.stop().await.expect("stop cleans up");
    }
}
