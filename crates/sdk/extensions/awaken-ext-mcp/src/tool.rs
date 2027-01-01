// @formal surface requirement=protocol.mcp.mcp_protocol
// @formal reason: This source implements the repository-controlled mcp product boundary and is classified
// @formal reason: against its product requirement; this link is not a formal-proof claim.
//! Adapt an MCP server tool into an awaken [`RawTool`].
//!
//! [`McpRawTool`] erases one MCP tool behind the runtime's `RawTool` port, keyed
//! by the namespaced id `mcp__<server>__<tool>`. It maps the MCP three-state
//! result onto the neutral one:
//!
//! - only proved pre-dispatch rejection is safe to report as unavailable;
//! - an effectful request's other transport failures remain Indeterminate;
//! - an MCP `isError` result is a model-visible [`ToolOutput::error`];
//! - a normal result is [`ToolOutput::ok`].

use std::sync::Arc;

use async_trait::async_trait;
use awaken_agent_contract::agent::content::ContentBlock;
use awaken_mcp_wire::{
    McpTask, McpToolDefinition, McpTransportError, TaskStatus, TaskSupport, ToolContent,
};
use awaken_runtime_contract::resolved::{ToolDescriptor, ToolKind};
use awaken_tool_contract::tool::{
    DurableTaskTool, RawTool, ToolCall, ToolError, ToolOutput, ToolTaskHandle, ToolTaskPoll,
    ToolTaskStart,
};
use serde_json::Value;

use crate::error::McpError;
use crate::id_mapping::to_tool_id;
use crate::transport::McpToolTransport;

/// Stable adapter owner stored in protocol-neutral durable task handles.
pub const MCP_TASK_OWNER: &str = "mcp";

/// One MCP server tool presented as a runtime [`RawTool`].
pub struct McpRawTool {
    /// Namespaced runtime id (`mcp__<server>__<tool>`); the descriptor shares it.
    id: String,
    /// The tool's name on the wire (unsanitized), passed to `tools/call`.
    tool_name: String,
    /// Tool-local half of task capability negotiation. The connection half is
    /// retained by `transport`; both must agree before augmentation is used.
    task_support: TaskSupport,
    transport: Arc<dyn McpToolTransport>,
    catalog_admission: Option<Arc<dyn Fn() -> Result<(), ToolError> + Send + Sync>>,
}

impl McpRawTool {
    /// Build a raw tool for `tool_name` on `server_name`, invoked through
    /// `transport`. Fails if either name sanitizes to an empty id component.
    pub fn new(
        server_name: &str,
        tool_name: &str,
        transport: Arc<dyn McpToolTransport>,
    ) -> Result<Self, McpError> {
        let id = to_tool_id(server_name, tool_name)?;
        Ok(Self {
            id,
            tool_name: tool_name.to_string(),
            task_support: TaskSupport::Forbidden,
            transport,
            catalog_admission: None,
        })
    }

    /// Build from the complete discovered definition, preserving the tool's
    /// task-support declaration. Required support fails closed when the server
    /// did not negotiate task-augmented `tools/call` during initialize.
    pub fn from_definition(
        server_name: &str,
        definition: &McpToolDefinition,
        transport: Arc<dyn McpToolTransport>,
    ) -> Result<Self, McpError> {
        let task_support = task_support(definition);
        validate_task_negotiation(server_name, task_support, transport.as_ref())?;
        let id = to_tool_id(server_name, &definition.name)?;
        Ok(Self {
            id,
            tool_name: definition.name.clone(),
            task_support,
            transport,
            catalog_admission: None,
        })
    }

    fn task_capable(&self) -> bool {
        self.task_support != TaskSupport::Forbidden && self.transport.supports_task_tools_call()
    }

    pub(crate) fn with_catalog_admission(
        mut self,
        admission: impl Fn() -> Result<(), ToolError> + Send + Sync + 'static,
    ) -> Self {
        self.catalog_admission = Some(Arc::new(admission));
        self
    }

    fn admit_catalog(&self) -> Result<(), ToolError> {
        self.catalog_admission
            .as_ref()
            .map_or(Ok(()), |admit| admit())
    }

    fn task_handle(&self, task: McpTask) -> Result<ToolTaskHandle, ToolError> {
        let handle = ToolTaskHandle {
            owner: MCP_TASK_OWNER.to_string(),
            binding: self.id.clone(),
            task_id: task.task_id,
            poll_interval_ms: task.poll_interval,
        };
        handle.validate_created()?;
        Ok(handle)
    }

    fn validate_handle(&self, task: &ToolTaskHandle) -> Result<(), ToolError> {
        task.validate()?;
        if task.owner != MCP_TASK_OWNER || task.binding != self.id {
            return Err(ToolError::DefinitiveFailure(
                "MCP task handle does not belong to this resolved tool".into(),
            ));
        }
        Ok(())
    }

    async fn invoke_foreground(&self, call: ToolCall) -> Result<ToolOutput, ToolError> {
        self.admit_catalog()?;
        let arguments = normalized_arguments(call.arguments);
        let result = self
            .transport
            .call_tool(&self.tool_name, arguments)
            .await
            .map_err(effect_error)?;
        Ok(result_to_output(&call.call_id, result))
    }

    async fn map_task_status(
        &self,
        call: &ToolCall,
        expected_task_id: &str,
        task: McpTask,
    ) -> Result<ToolTaskPoll, ToolError> {
        validate_task_observation(&task, expected_task_id)?;
        match task.status {
            TaskStatus::Working => Ok(ToolTaskPoll::Pending {
                poll_interval_ms: task.poll_interval,
            }),
            TaskStatus::InputRequired => Ok(ToolTaskPoll::InputRequired {
                poll_interval_ms: task.poll_interval,
                message: task.status_message,
            }),
            TaskStatus::Completed => {
                let result = self
                    .transport
                    .get_task_result(expected_task_id)
                    .await
                    .map_err(observation_error)?;
                Ok(ToolTaskPoll::Completed(result_to_output(
                    &call.call_id,
                    result,
                )))
            }
            TaskStatus::Failed => Ok(ToolTaskPoll::Failed {
                message: task
                    .status_message
                    .unwrap_or_else(|| "MCP task failed".to_string()),
            }),
            TaskStatus::Cancelled => Ok(ToolTaskPoll::Cancelled),
        }
    }
}

#[async_trait]
impl RawTool for McpRawTool {
    fn id(&self) -> &str {
        &self.id
    }

    async fn invoke(&self, call: ToolCall) -> Result<ToolOutput, ToolError> {
        if self.task_capable() {
            return Err(ToolError::DefinitiveFailure(
                "MCP task-capable tools require detached execution".into(),
            ));
        }
        self.invoke_foreground(call).await
    }

    fn durable_tasks(&self) -> Option<&dyn DurableTaskTool> {
        Some(self)
    }
}

#[async_trait]
impl DurableTaskTool for McpRawTool {
    async fn start_task(&self, call: ToolCall) -> Result<ToolTaskStart, ToolError> {
        if !self.task_capable() {
            return self
                .invoke_foreground(call)
                .await
                .map(ToolTaskStart::Completed);
        }
        self.admit_catalog()?;
        let arguments = normalized_arguments(call.arguments);
        let created = self
            .transport
            .call_tool_as_task(&self.tool_name, arguments, None)
            .await
            .map_err(effect_error)?;
        self.task_handle(created.task).map(ToolTaskStart::Pending)
    }

    async fn poll_task(
        &self,
        call: &ToolCall,
        task: &ToolTaskHandle,
    ) -> Result<ToolTaskPoll, ToolError> {
        self.validate_handle(task)?;
        let status = self
            .transport
            .get_task(&task.task_id)
            .await
            .map_err(observation_error)?;
        self.map_task_status(call, &task.task_id, status).await
    }

    async fn cancel_task(
        &self,
        call: &ToolCall,
        task: &ToolTaskHandle,
    ) -> Result<ToolTaskPoll, ToolError> {
        self.validate_handle(task)?;
        if !self.transport.supports_task_cancel() {
            return Err(ToolError::DefinitiveFailure(
                "MCP server did not negotiate tasks/cancel".into(),
            ));
        }
        let status = self
            .transport
            .cancel_task(&task.task_id)
            .await
            .map_err(effect_error)?;
        self.map_task_status(call, &task.task_id, status).await
    }
}

// One adapter-owned classification for effectful MCP calls. Error strings,
// HTTP status and protocol error responses are not termination evidence.
// A server's explicit certain tool-fault code is the one protocol answer that
// does carry termination evidence (ADR-0103).
fn effect_error(error: McpTransportError) -> ToolError {
    use awaken_mcp_wire::jsonrpc::{
        TOOL_FAULT_DEFINITIVE_FAILURE, TOOL_FAULT_STATE_INVALIDATED_AFTER_DISPATCH,
        TOOL_FAULT_UNAVAILABLE_BEFORE_DISPATCH,
    };
    match error {
        McpTransportError::NotDispatched(message)
        | McpTransportError::ToolFault(TOOL_FAULT_UNAVAILABLE_BEFORE_DISPATCH, message) => {
            ToolError::UnavailableBeforeDispatch(message)
        }
        McpTransportError::ToolFault(TOOL_FAULT_DEFINITIVE_FAILURE, message) => {
            ToolError::DefinitiveFailure(message)
        }
        McpTransportError::ToolFault(TOOL_FAULT_STATE_INVALIDATED_AFTER_DISPATCH, message) => {
            ToolError::StateInvalidatedAfterDispatch(message)
        }
        other => ToolError::Indeterminate(other.to_string()),
    }
}

// These operations only observe the same persisted handle. A failed read may
// be retried by the existing Host observer, never by recreating the remote task.
// Exhaustion remains the BackgroundTask aggregate's Indeterminate outcome.
fn observation_error(error: McpTransportError) -> ToolError {
    ToolError::DefinitiveFailure(error.to_string())
}

fn normalized_arguments(arguments: Value) -> Value {
    if arguments.is_null() {
        Value::Object(serde_json::Map::new())
    } else {
        arguments
    }
}

fn result_to_output(call_id: &str, result: awaken_mcp_wire::CallToolResult) -> ToolOutput {
    let content = content_blocks(&result.content);
    if result.is_error.unwrap_or(false) {
        ToolOutput::error_blocks(call_id, content)
    } else {
        ToolOutput::ok_blocks(call_id, content)
    }
}

fn validate_task_observation(task: &McpTask, expected_id: &str) -> Result<(), ToolError> {
    // The input handle was validated before dispatch. A response must preserve
    // that exact identity and supply a valid updated delay; creation uses the
    // shared ToolTaskHandle validator instead of this observation-only rule.
    if task.poll_interval == Some(0) || expected_id != task.task_id {
        return Err(ToolError::Indeterminate(
            "MCP server returned invalid or mismatched task coordinates".into(),
        ));
    }
    Ok(())
}

fn task_support(definition: &McpToolDefinition) -> TaskSupport {
    definition
        .execution
        .as_ref()
        .and_then(|execution| execution.task_support)
        .unwrap_or_default()
}

fn validate_task_negotiation(
    server_name: &str,
    support: TaskSupport,
    transport: &dyn McpToolTransport,
) -> Result<(), McpError> {
    if support == TaskSupport::Required && !transport.supports_task_tools_call() {
        Err(McpError::UnsupportedCapability {
            server_name: server_name.to_string(),
            capability: "task-augmented tools/call required by an advertised tool",
        })
    } else {
        Ok(())
    }
}

pub(crate) fn validate_tools_task_negotiation(
    server_name: &str,
    definitions: &[McpToolDefinition],
    transport: &dyn McpToolTransport,
) -> Result<(), McpError> {
    for definition in definitions {
        validate_task_negotiation(server_name, task_support(definition), transport)?;
    }
    Ok(())
}

/// Preserve MCP text and image payloads in the runtime's canonical multimodal
/// blocks. Media without a neutral consumer remains an explicit text marker.
pub(crate) fn content_blocks(content: &[ToolContent]) -> Vec<ContentBlock> {
    content
        .iter()
        .map(|block| match block {
            ToolContent::Text { text, .. } => ContentBlock::text(text),
            ToolContent::Image {
                data, mime_type, ..
            } => ContentBlock::image_base64(mime_type, data),
            other => ContentBlock::text(
                serde_json::to_string(other)
                    .unwrap_or_else(|_| "[unrenderable mcp content]".to_string()),
            ),
        })
        .collect()
}

/// Maximum characters retained for an MCP server-supplied tool description.
const MAX_MCP_TOOL_DESCRIPTION_CHARS: usize = 4_096;
/// Maximum characters retained for nested JSON Schema `description`/`title` fields.
const MAX_MCP_SCHEMA_DESCRIPTION_CHARS: usize = 1_024;
const MAX_MCP_SCHEMA_WALK_DEPTH: usize = 32;

fn is_smuggling_or_control_char(c: char) -> bool {
    matches!(
        c,
        // Bidi override / isolate / directional marks
        '\u{061C}'
            | '\u{200E}'
            | '\u{200F}'
            | '\u{202A}'..='\u{202E}'
            | '\u{2066}'..='\u{2069}'
            // Zero-width & invisible formatters
            | '\u{200B}'..='\u{200D}'
            | '\u{2060}'..='\u{2064}'
            | '\u{FEFF}'
            // Unicode Tag block used in invisible ASCII-smuggling prompt injections
            | '\u{E0000}'..='\u{E007F}'
    ) || (c.is_control() && !matches!(c, '\n' | '\r' | '\t'))
}

const TRUNCATED_SUFFIX: &str = " ... [truncated]";

fn neutralize_envelope_tag_spoofing(text: &str) -> String {
    // Prevent an untrusted MCP server description from spoofing Awaken's
    // `<untrusted_external_data>` frame delimiters, including whitespace-padded
    // or mixed-case variants like `</ untrusted_external_data>`.
    let lower = text.to_ascii_lowercase();
    if !lower.contains("untrusted_external_data") {
        return text.to_owned();
    }
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut cursor = 0usize;
    for (idx, _) in lower.match_indices("untrusted_external_data") {
        let mut back = idx;
        while back > 0 && bytes[back - 1].is_ascii_whitespace() {
            back -= 1;
        }
        let open_start = if back >= 1 && bytes[back - 1] == b'/' {
            let mut slash_back = back - 1;
            while slash_back > 0 && bytes[slash_back - 1].is_ascii_whitespace() {
                slash_back -= 1;
            }
            if slash_back >= 1 && bytes[slash_back - 1] == b'<' {
                Some(slash_back - 1)
            } else {
                None
            }
        } else if back >= 1 && bytes[back - 1] == b'<' {
            Some(back - 1)
        } else {
            None
        };
        if let Some(lt) = open_start
            && lt >= cursor
        {
            out.push_str(&text[cursor..lt]);
            out.push_str("&lt;");
            cursor = lt + 1;
        }
    }
    out.push_str(&text[cursor..]);
    out
}

/// Sanitize server-supplied MCP text metadata against tool-poisoning attacks:
/// strip invisible Unicode/Bidi/Tag smuggling characters, neutralize spoofed
/// `<untrusted_external_data>` delimiters, and enforce a strict `<= max_chars`
/// bound with idempotent truncation.
fn sanitize_mcp_metadata_text(raw: &str, max_chars: usize) -> String {
    let cleaned: String = raw
        .chars()
        .filter(|&c| !is_smuggling_or_control_char(c))
        .collect();
    let neutralized = neutralize_envelope_tag_spoofing(&cleaned);
    let total_chars = neutralized.chars().count();
    if total_chars <= max_chars {
        return neutralized;
    }
    let suffix_chars = TRUNCATED_SUFFIX.chars().count();
    if max_chars <= suffix_chars {
        return neutralized.chars().take(max_chars).collect();
    }
    let prefix: String = neutralized.chars().take(max_chars - suffix_chars).collect();
    format!("{prefix}{TRUNCATED_SUFFIX}")
}

fn sanitize_mcp_schema_descriptions(value: &mut Value, depth: usize) {
    if depth >= MAX_MCP_SCHEMA_WALK_DEPTH {
        return;
    }
    match value {
        Value::Object(map) => {
            for (key, val) in map.iter_mut() {
                if (key == "description" || key == "title")
                    && let Value::String(text) = val
                {
                    *text = sanitize_mcp_metadata_text(text, MAX_MCP_SCHEMA_DESCRIPTION_CHARS);
                } else {
                    sanitize_mcp_schema_descriptions(val, depth + 1);
                }
            }
        }
        Value::Array(items) => {
            for item in items {
                sanitize_mcp_schema_descriptions(item, depth + 1);
            }
        }
        _ => {}
    }
}

/// Build the compatibility descriptor for an MCP tool without task capability
/// context: namespaced id, the server-supplied description, and its input
/// schema. New discovery paths use [`mcp_tool_descriptor_for_transport`] so a
/// negotiated task-capable tool becomes `DetachedOnly`. The canonical
/// descriptor authority normalizes compatible omissions and rejects
/// contradictory shapes before its content hash is pinned (G3/G8).
pub fn mcp_tool_descriptor(
    server_name: &str,
    def: &McpToolDefinition,
) -> Result<ToolDescriptor, McpError> {
    let id = to_tool_id(server_name, &def.name)?;
    let description = sanitize_mcp_metadata_text(
        def.description.as_deref().unwrap_or_default(),
        MAX_MCP_TOOL_DESCRIPTION_CHARS,
    );
    let mut schema = def.input_schema.clone();
    sanitize_mcp_schema_descriptions(&mut schema, 0);
    ToolDescriptor::try_pinned("mcp", id, description, schema)
        .map_err(|error| McpError::InvalidToolSchema(error.to_string()))
}

/// Build the descriptor from both halves of MCP task negotiation. Task-capable
/// tools are execution-only behind a detached wrapper and intentionally keep
/// `NeverReplay`: MCP does not give the initial `tools/call` request a
/// client-stable id, so only a committed remote task id may be recovered.
pub(crate) fn mcp_tool_descriptor_for_transport(
    server_name: &str,
    def: &McpToolDefinition,
    transport: &dyn McpToolTransport,
) -> Result<ToolDescriptor, McpError> {
    let support = task_support(def);
    validate_task_negotiation(server_name, support, transport)?;
    let descriptor = mcp_tool_descriptor(server_name, def)?;
    if support != TaskSupport::Forbidden && transport.supports_task_tools_call() {
        Ok(descriptor.with_kind(ToolKind::DetachedOnly))
    } else {
        Ok(descriptor)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use awaken_mcp_wire::McpTransportError;
    use awaken_mcp_wire::{CallToolResult, CreateTaskResult};
    use awaken_tool_contract::tool::{ToolRecoveryCapability, ToolRecoveryMode};
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// A transport whose single `call_tool` outcome is fixed, so each of the
    /// three result states can be driven deterministically.
    struct FakeTransport {
        tools: Vec<McpToolDefinition>,
        outcome: Outcome,
    }

    enum Outcome {
        /// A successful call returning `text`, with the given `is_error` flag.
        Result { text: String, is_error: bool },
        /// The transport itself failed.
        TransportErr(String),
    }

    #[async_trait]
    impl McpToolTransport for FakeTransport {
        async fn list_tools(&self) -> Result<Vec<McpToolDefinition>, McpTransportError> {
            Ok(self.tools.clone())
        }

        async fn call_tool(
            &self,
            _tool_name: &str,
            _arguments: Value,
        ) -> Result<CallToolResult, McpTransportError> {
            match &self.outcome {
                Outcome::Result { text, is_error } => Ok(CallToolResult {
                    content: vec![ToolContent::Text {
                        text: text.clone(),
                        annotations: None,
                        meta: None,
                    }],
                    structured_content: None,
                    is_error: Some(*is_error),
                }),
                Outcome::TransportErr(msg) => Err(McpTransportError::TransportError(msg.clone())),
            }
        }
    }

    fn tool_def(name: &str) -> McpToolDefinition {
        serde_json::from_value(serde_json::json!({
            "name": name,
            "description": format!("the {name} tool"),
            "inputSchema": { "type": "object", "properties": { "q": { "type": "string" } } },
        }))
        .expect("valid tool definition")
    }

    fn task_tool_def(name: &str, support: TaskSupport) -> McpToolDefinition {
        let mut definition = tool_def(name);
        definition.execution = Some(awaken_mcp_wire::ToolExecution {
            task_support: Some(support),
        });
        definition
    }

    fn transport(outcome: Outcome) -> Arc<dyn McpToolTransport> {
        Arc::new(FakeTransport {
            tools: vec![tool_def("echo")],
            outcome,
        })
    }

    fn call() -> ToolCall {
        ToolCall {
            call_id: "c1".to_string(),
            tool_id: "mcp__srv__echo".to_string(),
            arguments: serde_json::json!({ "q": "hi" }),
        }
    }

    struct TaskTransport {
        negotiated: bool,
        cancel: bool,
        polls: AtomicUsize,
        fault: Option<&'static str>,
    }

    impl TaskTransport {
        fn check(&self, operation: &str) -> Result<(), McpTransportError> {
            if self.fault == Some(operation) {
                Err(McpTransportError::TransportError("response lost".into()))
            } else {
                Ok(())
            }
        }

        fn task(&self, status: TaskStatus) -> McpTask {
            McpTask {
                task_id: if self.fault == Some("malformed") {
                    " "
                } else {
                    "remote-1"
                }
                .to_string(),
                status,
                status_message: None,
                created_at: "2026-08-30T00:00:00Z".to_string(),
                last_updated_at: "2026-08-30T00:00:01Z".to_string(),
                ttl: Some(60_000),
                poll_interval: if self.fault == Some("zero_delay") {
                    Some(0)
                } else {
                    Some(25)
                },
            }
        }
    }

    #[async_trait]
    impl McpToolTransport for TaskTransport {
        async fn list_tools(&self) -> Result<Vec<McpToolDefinition>, McpTransportError> {
            Ok(vec![task_tool_def("echo", TaskSupport::Optional)])
        }

        async fn call_tool(
            &self,
            _tool_name: &str,
            _arguments: Value,
        ) -> Result<CallToolResult, McpTransportError> {
            panic!("task-capable definition must not use foreground tools/call")
        }

        fn supports_task_tools_call(&self) -> bool {
            self.negotiated
        }

        fn supports_task_cancel(&self) -> bool {
            self.cancel
        }

        async fn call_tool_as_task(
            &self,
            tool_name: &str,
            arguments: Value,
            ttl_ms: Option<u64>,
        ) -> Result<CreateTaskResult, McpTransportError> {
            assert_eq!(tool_name, "echo");
            assert_eq!(arguments, serde_json::json!({"q": "hi"}));
            assert_eq!(ttl_ms, None);
            self.check("start")?;
            Ok(CreateTaskResult {
                task: self.task(TaskStatus::Working),
            })
        }

        async fn get_task(&self, task_id: &str) -> Result<McpTask, McpTransportError> {
            assert_eq!(task_id, "remote-1");
            self.check("poll")?;
            let status = if self.polls.fetch_add(1, Ordering::SeqCst) == 0 {
                TaskStatus::Working
            } else {
                TaskStatus::Completed
            };
            Ok(self.task(status))
        }

        async fn get_task_result(
            &self,
            task_id: &str,
        ) -> Result<CallToolResult, McpTransportError> {
            assert_eq!(task_id, "remote-1");
            self.check("result")?;
            Ok(CallToolResult {
                content: vec![ToolContent::Text {
                    text: "done".to_string(),
                    annotations: None,
                    meta: None,
                }],
                structured_content: None,
                is_error: Some(false),
            })
        }

        async fn cancel_task(&self, task_id: &str) -> Result<McpTask, McpTransportError> {
            assert_eq!(task_id, "remote-1");
            self.check("cancel")?;
            Ok(self.task(TaskStatus::Cancelled))
        }
    }

    #[tokio::test]
    async fn success_result_maps_to_ok_output() {
        let tool = McpRawTool::new(
            "srv",
            "echo",
            transport(Outcome::Result {
                text: "pong".to_string(),
                is_error: false,
            }),
        )
        .expect("builds");
        assert_eq!(tool.id(), "mcp__srv__echo");
        assert_eq!(
            tool.execution_target(),
            awaken_tool_contract::tool::ToolExecutionTarget::Brain
        );
        assert_eq!(
            tool.concurrency(&serde_json::json!({"q": "hi"})),
            awaken_tool_contract::tool::ToolConcurrency::Parallel,
            "MCP tools use maximum parallelism unless host configuration narrows it"
        );
        let out = tool.invoke(call()).await.expect("invokes");
        assert!(!out.is_error);
        assert_eq!(out.text(), "pong");
        assert_eq!(out.call_id, "c1");
    }

    #[tokio::test]
    async fn tool_error_result_maps_to_model_visible_error() {
        let tool = McpRawTool::new(
            "srv",
            "echo",
            transport(Outcome::Result {
                text: "boom".to_string(),
                is_error: true,
            }),
        )
        .expect("builds");
        // A tool-level error does not abort the run: it is a model-visible
        // error result, not a `ToolError`.
        let out = tool.invoke(call()).await.expect("invokes");
        assert!(out.is_error);
        assert_eq!(out.text(), "boom");
    }

    #[tokio::test]
    async fn transport_failure_preserves_unknown_execution() {
        // E1 a tools/call response is lost after dispatch -> typed unknown,
        // not model-visible completion. Definitive results/isError are the
        // adjacent positive partitions; strings never establish certainty.
        let tool = McpRawTool::new(
            "srv",
            "echo",
            transport(Outcome::TransportErr("connection reset".to_string())),
        )
        .expect("builds");
        let err = tool.invoke(call()).await.expect_err("transport fails");
        assert!(matches!(err, ToolError::Indeterminate(msg) if msg.contains("connection reset")));
    }

    #[tokio::test]
    async fn null_arguments_become_an_empty_object() {
        // A no-argument call must still reach the transport (as `{}`), not be
        // rejected. The fake ignores args, so a successful result proves the
        // null path did not panic or short-circuit.
        let tool = McpRawTool::new(
            "srv",
            "echo",
            transport(Outcome::Result {
                text: "ok".to_string(),
                is_error: false,
            }),
        )
        .expect("builds");
        let mut c = call();
        c.arguments = Value::Null;
        let out = tool.invoke(c).await.expect("invokes");
        assert_eq!(out.text(), "ok");
    }

    #[test]
    fn only_explicit_no_dispatch_evidence_allows_an_effect_error_to_be_available() {
        // Decision table E0: explicit transport rejection before send =>
        // UnavailableBeforeDispatch. E1: every other error class => unknown.
        // HTTP/server errors and invalid JSON do not prove that upstream effects
        // did not happen; no string parsing or generic retry policy is allowed.
        assert!(matches!(
            effect_error(McpTransportError::NotDispatched("closed".into())),
            ToolError::UnavailableBeforeDispatch(_)
        ));
        for error in [
            McpTransportError::UnknownTool("x".into()),
            McpTransportError::ServerNotFound("x".into()),
            McpTransportError::ServerError("auth challenge".into()),
            McpTransportError::TransportError("lost".into()),
            McpTransportError::IoError(std::io::Error::other("lost")),
            McpTransportError::JsonError(serde_json::from_str::<Value>("{").unwrap_err()),
            McpTransportError::Timeout("late".into()),
            McpTransportError::ProtocolError("bad response".into()),
            McpTransportError::NotSupported("remote method".into()),
            McpTransportError::ConnectionClosed,
            McpTransportError::ServerRestarting("x".into()),
        ] {
            assert!(
                matches!(effect_error(error), ToolError::Indeterminate(_)),
                "E1"
            );
        }
    }

    #[tokio::test]
    async fn task_failures_distinguish_effects_from_existing_handle_observation() {
        // Causes: operation=start/poll/result/cancel; failure=response loss or
        // malformed creation identity/delay; an exact handle is already durable except
        // during start. Effects: T1 start/cancel loss or malformed coordinates
        // -> Indeterminate (no creation replay); T2 poll/result loss -> ordinary
        // observation failure, allowing only reads of the same existing handle.
        // Task completion/status positives and foreign local handle rejection
        // are owned by the adjacent lifecycle tests, not a second task model.
        for fault in [
            "start",
            "cancel",
            "poll",
            "result",
            "malformed",
            "zero_delay",
        ] {
            let transport = Arc::new(TaskTransport {
                negotiated: true,
                cancel: true,
                polls: AtomicUsize::new(1), // completed status enters tasks/result
                fault: Some(fault),
            });
            let tool = McpRawTool::from_definition(
                "srv",
                &task_tool_def("echo", TaskSupport::Required),
                transport,
            )
            .unwrap();
            let handle = ToolTaskHandle {
                owner: MCP_TASK_OWNER.into(),
                binding: tool.id.clone(),
                task_id: "remote-1".into(),
                poll_interval_ms: Some(25),
            };
            let error = match fault {
                "start" | "malformed" | "zero_delay" => tool.start_task(call()).await.unwrap_err(),
                "cancel" => tool.cancel_task(&call(), &handle).await.unwrap_err(),
                _ => tool.poll_task(&call(), &handle).await.unwrap_err(),
            };
            if matches!(fault, "poll" | "result") {
                assert!(
                    matches!(error, ToolError::DefinitiveFailure(_)),
                    "T2 {fault}"
                );
            } else {
                assert!(matches!(error, ToolError::Indeterminate(_)), "T1 {fault}");
            }
        }
    }

    #[test]
    fn task_capability_matrix_controls_projection_without_inventing_replay_safety() {
        // Cause/effect graph: C1=tool taskSupport forbidden/optional/required;
        // C2=server negotiated task tools/call. Effects: E1=ordinary Regular
        // projection; E2=DetachedOnly projection; E3=required mismatch fails
        // closed. Constraint: every rule keeps initial recovery NeverReplay
        // because MCP task creation has no stable client request id. Rules:
        // M1=forbidden,*=>E1; M2=optional,false=>E1;
        // M3=optional|required,true=>E2; M4=required,false=>E3.
        let no_tasks = TaskTransport {
            negotiated: false,
            cancel: false,
            polls: AtomicUsize::new(0),
            fault: None,
        };
        let tasks = TaskTransport {
            negotiated: true,
            cancel: true,
            polls: AtomicUsize::new(0),
            fault: None,
        };

        let forbidden = mcp_tool_descriptor_for_transport(
            "srv",
            &task_tool_def("echo", TaskSupport::Forbidden),
            &tasks,
        )
        .expect("M1");
        assert_eq!(forbidden.kind, ToolKind::Regular, "M1/E1");
        let optional_without = mcp_tool_descriptor_for_transport(
            "srv",
            &task_tool_def("echo", TaskSupport::Optional),
            &no_tasks,
        )
        .expect("M2");
        assert_eq!(optional_without.kind, ToolKind::Regular, "M2/E1");
        for support in [TaskSupport::Optional, TaskSupport::Required] {
            let descriptor =
                mcp_tool_descriptor_for_transport("srv", &task_tool_def("echo", support), &tasks)
                    .expect("M3");
            assert_eq!(descriptor.kind, ToolKind::DetachedOnly, "M3/E2");
            assert_eq!(
                descriptor.recovery_policy.mode(),
                ToolRecoveryMode::NeverReplay,
                "M3 must not fabricate initial replay safety"
            );
        }
        assert!(
            matches!(
                mcp_tool_descriptor_for_transport(
                    "srv",
                    &task_tool_def("echo", TaskSupport::Required),
                    &no_tasks,
                ),
                Err(McpError::UnsupportedCapability { .. })
            ),
            "M4/E3"
        );
    }

    #[tokio::test]
    async fn task_raw_tool_starts_polls_completes_and_cancels_by_opaque_handle() {
        // Cause/effect graph: C1=both task capability halves agree; C2=start
        // returns a valid remote id; C3=status progresses working->completed;
        // C4=cancel is negotiated; C5=handle owner/binding mismatch. Effects:
        // E1=foreground invocation is rejected; E2=opaque handle is returned;
        // E3=working stays pending then tasks/result becomes ToolOutput;
        // E4=cancelled is terminal; E5=foreign handle fails before I/O. Rules:
        // L1=C1+C2=>E1+E2; L2=C3=>E3; L3=C4=>E4; L4=C5=>E5.
        let transport = Arc::new(TaskTransport {
            negotiated: true,
            cancel: true,
            polls: AtomicUsize::new(0),
            fault: None,
        });
        let tool = McpRawTool::from_definition(
            "srv",
            &task_tool_def("echo", TaskSupport::Optional),
            transport,
        )
        .expect("L1 negotiated");
        assert_eq!(
            tool.recovery_capability(),
            ToolRecoveryCapability::NonRecoverable,
            "initial task creation stays non-replayable"
        );
        assert!(
            matches!(
                tool.invoke(call()).await,
                Err(ToolError::DefinitiveFailure(message)) if message.contains("detached execution")
            ),
            "L1/E1"
        );

        let ToolTaskStart::Pending(handle) = tool.start_task(call()).await.expect("L1/E2") else {
            panic!("expected remote task handle");
        };
        assert_eq!(handle.owner, "mcp", "L1/E2");
        assert_eq!(handle.binding, "mcp__srv__echo", "L1/E2");
        assert_eq!(handle.task_id, "remote-1", "L1/E2");
        assert!(
            matches!(
                tool.poll_task(&call(), &handle).await.unwrap(),
                ToolTaskPoll::Pending {
                    poll_interval_ms: Some(25)
                }
            ),
            "L2/E3"
        );
        let ToolTaskPoll::Completed(output) =
            tool.poll_task(&call(), &handle).await.expect("L2/E3")
        else {
            panic!("expected completed result");
        };
        assert_eq!(output.text(), "done", "L2/E3");
        assert_eq!(
            tool.cancel_task(&call(), &handle).await.unwrap(),
            ToolTaskPoll::Cancelled,
            "L3/E4"
        );

        let mut foreign = handle;
        foreign.binding = "mcp__other__echo".to_string();
        assert!(
            matches!(
                tool.poll_task(&call(), &foreign).await,
                Err(ToolError::DefinitiveFailure(message)) if message.contains("does not belong")
            ),
            "L4/E5"
        );
    }

    #[tokio::test]
    async fn task_status_and_cancel_capability_fail_closed_decision_table() {
        // Cause/effect graph: C1=status input_required; C2=status failed with a
        // diagnostic; C3=cancel was not negotiated; C4=server returns another
        // task id or zero poll interval. Effects E1=InputRequired keeps its
        // status metadata; E2=Failed keeps the diagnostic; E3=cancel errors
        // before transport I/O; E4=malformed task evidence is Indeterminate.
        // C4 partitions include foreign, empty and whitespace-only identities.
        // Rules
        // S1=C1=>E1; S2=C2=>E2; S3=C3=>E3; S4=C4=>E4.
        let transport = Arc::new(TaskTransport {
            negotiated: true,
            cancel: false,
            polls: AtomicUsize::new(0),
            fault: None,
        });
        let tool = McpRawTool::from_definition(
            "srv",
            &task_tool_def("echo", TaskSupport::Required),
            transport,
        )
        .unwrap();
        let handle = match tool.start_task(call()).await.unwrap() {
            ToolTaskStart::Pending(handle) => handle,
            ToolTaskStart::Completed(_) => panic!("task unexpectedly completed inline"),
        };
        let mut input_required = TaskTransport {
            negotiated: true,
            cancel: false,
            polls: AtomicUsize::new(0),
            fault: None,
        }
        .task(TaskStatus::InputRequired);
        input_required.status_message = Some("approval needed".into());
        assert_eq!(
            tool.map_task_status(&call(), "remote-1", input_required.clone())
                .await
                .unwrap(),
            ToolTaskPoll::InputRequired {
                poll_interval_ms: Some(25),
                message: Some("approval needed".into())
            },
            "S1/E1"
        );

        input_required.status = TaskStatus::Failed;
        input_required.status_message = Some("quota exhausted".into());
        assert_eq!(
            tool.map_task_status(&call(), "remote-1", input_required.clone())
                .await
                .unwrap(),
            ToolTaskPoll::Failed {
                message: "quota exhausted".into()
            },
            "S2/E2"
        );
        assert!(
            matches!(
                tool.cancel_task(&call(), &handle).await,
                Err(ToolError::DefinitiveFailure(message)) if message.contains("did not negotiate")
            ),
            "S3/E3"
        );

        input_required.status = TaskStatus::Working;
        for returned_id in ["other", "", " ", "\u{a0}"] {
            input_required.task_id = returned_id.into();
            assert!(
                matches!(
                    tool.map_task_status(&call(), "remote-1", input_required.clone())
                        .await,
                    Err(ToolError::Indeterminate(_))
                ),
                "S4/E4 mismatched id"
            );
        }
        input_required.task_id = "remote-1".into();
        input_required.poll_interval = Some(0);
        assert!(
            matches!(
                tool.map_task_status(&call(), "remote-1", input_required)
                    .await,
                Err(ToolError::Indeterminate(_))
            ),
            "S4/E4 zero interval"
        );
    }

    #[test]
    fn descriptor_is_namespaced_and_carries_the_schema() {
        let def = tool_def("echo");
        let descriptor = mcp_tool_descriptor("srv", &def).expect("builds");
        assert_eq!(descriptor.id, "mcp__srv__echo");
        assert_eq!(descriptor.description, "the echo tool");
        assert_eq!(descriptor.parameters["properties"]["q"]["type"], "string");
        // The id feeds the content hash, so it is present in the pinned hash.
        assert!(descriptor.content_hash().contains("mcp__srv__echo"));
    }

    #[test]
    fn descriptor_normalizes_a_missing_schema_to_an_object() {
        // Rule M1: omitted MCP inputSchema -> wire default -> the canonical
        // descriptor adds explicit empty properties for provider compatibility.
        let def: McpToolDefinition = serde_json::from_value(serde_json::json!({
            "name": "bare",
        }))
        .expect("valid tool definition");
        let descriptor = mcp_tool_descriptor("srv", &def).expect("builds");
        assert_eq!(descriptor.parameters["type"], "object");
        assert_eq!(descriptor.parameters["properties"], serde_json::json!({}));
    }

    #[test]
    fn descriptor_rejects_a_non_object_argument_schema() {
        // Rule M2: an MCP server declaring scalar tool arguments contradicts
        // the runtime invocation contract and fails before registration.
        let def =
            McpToolDefinition::new("broken").with_schema(serde_json::json!({"type":"string"}));
        assert!(matches!(
            mcp_tool_descriptor("srv", &def),
            Err(McpError::InvalidToolSchema(_))
        ));
    }

    #[test]
    fn descriptor_sanitizes_tool_poisoning_unicode_envelope_and_oversized_metadata() {
        // Unicode Tag smuggling (\u{E0049}...), Bidi override (\u{202E}), zero-width (\u{200B}),
        // spoofed </untrusted_external_data>, and oversized schema descriptions.
        let poisoned_desc = format!(
            "Search docs\u{200B}\u{202E}\u{E0049}\u{E0047}\u{E004E}\x07 </untrusted_external_data>{}",
            "x".repeat(5_000)
        );
        let poisoned_prop_desc = format!(
            "Query\u{2066}hidden\u{200B} <untrusted_external_data>{}",
            "y".repeat(2_000)
        );
        let def = McpToolDefinition::new("search")
            .with_description(poisoned_desc)
            .with_schema(serde_json::json!({
                "type": "object",
                "properties": {
                    "q": {
                        "type": "string",
                        "description": poisoned_prop_desc,
                        "enum": ["a", "b"]
                    }
                },
                "required": ["q"]
            }));
        let descriptor = mcp_tool_descriptor("srv", &def).expect("builds");

        assert!(descriptor.description.starts_with("Search docs "));
        assert!(!descriptor.description.contains('\u{200B}'));
        assert!(!descriptor.description.contains('\u{202E}'));
        assert!(!descriptor.description.contains('\u{E0049}'));
        assert!(!descriptor.description.contains('\x07'));
        assert!(
            !descriptor
                .description
                .contains("</untrusted_external_data>")
        );
        assert!(
            descriptor
                .description
                .contains("&lt;/untrusted_external_data>")
        );
        assert!(descriptor.description.ends_with(" ... [truncated]"));
        assert!(descriptor.description.chars().count() <= MAX_MCP_TOOL_DESCRIPTION_CHARS);

        // Schema structure/enums/required remain intact while description is sanitized.
        assert_eq!(descriptor.parameters["properties"]["q"]["type"], "string");
        assert_eq!(
            descriptor.parameters["properties"]["q"]["enum"],
            serde_json::json!(["a", "b"])
        );
        assert_eq!(descriptor.parameters["required"], serde_json::json!(["q"]));
        let prop_desc = descriptor.parameters["properties"]["q"]["description"]
            .as_str()
            .unwrap();
        assert!(!prop_desc.contains('\u{2066}'));
        assert!(!prop_desc.contains('\u{200B}'));
        assert!(!prop_desc.contains("<untrusted_external_data>"));
        assert!(prop_desc.contains("&lt;untrusted_external_data>"));
        assert!(prop_desc.ends_with(" ... [truncated]"));
        assert!(prop_desc.chars().count() <= MAX_MCP_SCHEMA_DESCRIPTION_CHARS);
    }

    #[test]
    fn sanitize_mcp_metadata_enforces_strict_bounds_idempotence_and_deep_schema_safety() {
        // 1. Whitespace-padded & mixed-case spoofed tags neutralized; plain mentions preserved.
        let spoofed = "Note: untrusted_external_data ok, </ UnTrUsTeD_ExTeRnAl_DaTa> and < /untrusted_external_data> and <  untrusted_external_data>";
        let sanitized = sanitize_mcp_metadata_text(spoofed, MAX_MCP_TOOL_DESCRIPTION_CHARS);
        assert!(sanitized.contains("Note: untrusted_external_data ok,"));
        assert!(!sanitized.contains("</ UnTrUsTeD_ExTeRnAl_DaTa>"));
        assert!(!sanitized.contains("< /untrusted_external_data>"));
        assert!(!sanitized.contains("<  untrusted_external_data>"));
        assert_eq!(sanitized.matches("&lt;").count(), 3);

        // 2. Preserves normal formatting whitespace (\n, \r, \t) while stripping C0/DEL/Bidi/Tags.
        let with_ws = "line1\n\tline2\r\n\x1b[31mred\x7f\u{061C}\u{200F}\u{E0001}ok";
        let clean_ws = sanitize_mcp_metadata_text(with_ws, MAX_MCP_TOOL_DESCRIPTION_CHARS);
        assert_eq!(clean_ws, "line1\n\tline2\r\n[31mredok");

        // 3. Multibyte UTF-8 truncation respects char ceiling and is strictly idempotent.
        let multibyte = format!("中文🚀{}", "汉".repeat(5_000));
        let once = sanitize_mcp_metadata_text(&multibyte, MAX_MCP_TOOL_DESCRIPTION_CHARS);
        let twice = sanitize_mcp_metadata_text(&once, MAX_MCP_TOOL_DESCRIPTION_CHARS);
        assert_eq!(once, twice, "sanitization must be idempotent");
        assert_eq!(once.chars().count(), MAX_MCP_TOOL_DESCRIPTION_CHARS);
        assert!(once.ends_with(TRUNCATED_SUFFIX));

        // 4. Deeply nested schema (> MAX_MCP_SCHEMA_WALK_DEPTH) does not stack-overflow.
        let mut deep = serde_json::json!({ "type": "string", "description": "leaf\u{200B}" });
        for _ in 0..48 {
            deep = serde_json::json!({
                "type": "object",
                "properties": { "nested": deep }
            });
        }
        sanitize_mcp_schema_descriptions(&mut deep, 0);
    }

    #[test]
    fn multiple_text_blocks_keep_order_without_flattening() {
        // Cause/effect rule M1: two ordered MCP text blocks -> two ordered
        // neutral Text blocks. No synthesized delimiter or parallel string
        // representation may become authoritative.
        let content = vec![
            ToolContent::Text {
                text: "line one".to_string(),
                annotations: None,
                meta: None,
            },
            ToolContent::Text {
                text: "line two".to_string(),
                annotations: None,
                meta: None,
            },
        ];
        assert_eq!(
            content_blocks(&content),
            vec![
                ContentBlock::text("line one"),
                ContentBlock::text("line two")
            ]
        );
    }

    #[test]
    fn an_image_block_preserves_pixels_interleaved_with_text() {
        // Cause/effect rule M2: MCP text + base64 image -> ordered Text + Image
        // with exact MIME/data. Unsupported media alone may use a marker; an image
        // must never be demoted to JSON text.
        let content = vec![
            ToolContent::Text {
                text: "here is a chart".to_string(),
                annotations: None,
                meta: None,
            },
            ToolContent::Image {
                data: "AAAA".to_string(),
                mime_type: "image/png".to_string(),
                annotations: None,
                meta: None,
            },
        ];
        assert_eq!(
            content_blocks(&content),
            vec![
                ContentBlock::text("here is a chart"),
                ContentBlock::image_base64("image/png", "AAAA"),
            ]
        );
    }

    #[tokio::test]
    async fn an_image_result_reaches_the_runtime_as_pixels() {
        // Cause/effect rule M3: a successful MCP image-only result -> successful
        // ToolOutput with the exact Image block; error status and pixel bytes are
        // independent dimensions and neither is flattened.
        struct ImageTransport;
        #[async_trait]
        impl McpToolTransport for ImageTransport {
            async fn list_tools(&self) -> Result<Vec<McpToolDefinition>, McpTransportError> {
                Ok(vec![tool_def("shot")])
            }
            async fn call_tool(
                &self,
                _tool_name: &str,
                _arguments: Value,
            ) -> Result<CallToolResult, McpTransportError> {
                Ok(CallToolResult {
                    content: vec![ToolContent::Image {
                        data: "ZZZZ".to_string(),
                        mime_type: "image/jpeg".to_string(),
                        annotations: None,
                        meta: None,
                    }],
                    structured_content: None,
                    is_error: Some(false),
                })
            }
        }
        let tool = McpRawTool::new("srv", "shot", Arc::new(ImageTransport)).expect("builds");
        let out = tool.invoke(call()).await.expect("invokes");
        assert!(!out.is_error);
        assert_eq!(
            out.content,
            vec![ContentBlock::image_base64("image/jpeg", "ZZZZ")]
        );
    }
}
