// @formal surface requirement=product.public_dto.anti_corruption
// @formal reason: Translates Anthropic Messages payloads to/from gateway neutral chat types and
// @formal reason: Anthropic SSE frames; rejects unsupported Anthropic-specific features fail-closed.
//! Anthropic Messages ↔ [`GatewayChatRequest`]/[`GatewayChatResponse`] translation.

use awaken_agent_contract::agent::content::{ContentBlock, ImageSource};
use awaken_agent_contract::agent::message::Role;
use serde_json::{Value, json};

use crate::types::{
    GatewayChatMessage, GatewayChatRequest, GatewayChatResponse, GatewayStopReason, GatewayToolDef,
};

use super::TranslationError;

/// Anthropic-only top-level features that cannot be faithfully emulated on non-Anthropic upstreams.
const UNSUPPORTED_CROSS_DIALECT_FIELDS: &[&str] = &[
    "container",
    "mcp_servers",
    "context_management",
    "service_tier",
    "output_config",
    "response_format",
];

/// Parse an Anthropic `POST /v1/messages` JSON object into a [`GatewayChatRequest`].
pub(crate) fn request_to_neutral(
    payload: &Value,
    provider_id: &str,
    upstream_model: &str,
) -> Result<GatewayChatRequest, TranslationError> {
    let obj = payload
        .as_object()
        .ok_or_else(|| TranslationError::new("request body must be a JSON object"))?;

    for field in UNSUPPORTED_CROSS_DIALECT_FIELDS {
        if obj.get(*field).is_some_and(|v| !v.is_null()) {
            return Err(TranslationError::new(format!(
                "Anthropic field `{field}` is not supported when translating to a non-Anthropic upstream dialect"
            )));
        }
    }
    if let Some(tool_choice) = obj.get("tool_choice")
        && !tool_choice.is_null()
    {
        let kind = tool_choice
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("");
        if kind != "auto" {
            return Err(TranslationError::new(format!(
                "Anthropic `tool_choice.type = \"{kind}\"` is not supported in cross-dialect translation"
            )));
        }
    }

    let mut messages = Vec::new();
    if let Some(system) = obj.get("system")
        && !system.is_null()
    {
        let text = parse_system_prompt(system)?;
        if !text.is_empty() {
            messages.push(GatewayChatMessage {
                role: Role::System,
                content: vec![ContentBlock::text(text)],
            });
        }
    }

    let raw_messages = obj
        .get("messages")
        .and_then(Value::as_array)
        .ok_or_else(|| TranslationError::new("`messages` must be a non-empty array"))?;
    if raw_messages.is_empty() {
        return Err(TranslationError::new("`messages` must not be empty"));
    }

    for msg in raw_messages {
        messages.push(parse_anthropic_message(msg)?);
    }

    let mut tools = Vec::new();
    if let Some(raw_tools) = obj.get("tools")
        && !raw_tools.is_null()
    {
        let arr = raw_tools
            .as_array()
            .ok_or_else(|| TranslationError::new("`tools` must be an array"))?;
        for tool in arr {
            tools.push(parse_anthropic_tool(tool)?);
        }
    }

    Ok(GatewayChatRequest {
        provider_id: provider_id.to_string(),
        upstream_model: upstream_model.to_string(),
        messages,
        tools,
    })
}

fn parse_system_prompt(system: &Value) -> Result<String, TranslationError> {
    if let Some(text) = system.as_str() {
        return Ok(text.to_string());
    }
    let blocks = system.as_array().ok_or_else(|| {
        TranslationError::new("`system` must be a string or array of text blocks")
    })?;
    let mut parts = Vec::new();
    for block in blocks {
        let kind = block.get("type").and_then(Value::as_str).unwrap_or("");
        if kind != "text" {
            return Err(TranslationError::new(format!(
                "unsupported Anthropic system block type `{kind}` in cross-dialect translation"
            )));
        }
        let text = block
            .get("text")
            .and_then(Value::as_str)
            .ok_or_else(|| TranslationError::new("system text block missing `text`"))?;
        parts.push(text.to_string());
    }
    Ok(parts.join("\n"))
}

fn parse_anthropic_message(msg: &Value) -> Result<GatewayChatMessage, TranslationError> {
    let role_str = msg
        .get("role")
        .and_then(Value::as_str)
        .ok_or_else(|| TranslationError::new("message missing `role`"))?;
    let role = match role_str {
        "user" => Role::User,
        "assistant" => Role::Assistant,
        other => {
            return Err(TranslationError::new(format!(
                "unsupported Anthropic message role `{other}`"
            )));
        }
    };
    let content_val = msg
        .get("content")
        .ok_or_else(|| TranslationError::new("message missing `content`"))?;
    let content = parse_content_blocks(content_val)?;
    Ok(GatewayChatMessage { role, content })
}

fn parse_content_blocks(content: &Value) -> Result<Vec<ContentBlock>, TranslationError> {
    if let Some(text) = content.as_str() {
        return Ok(vec![ContentBlock::text(text)]);
    }
    let blocks = content.as_array().ok_or_else(|| {
        TranslationError::new("message `content` must be a string or block array")
    })?;
    let mut out = Vec::with_capacity(blocks.len());
    for block in blocks {
        let kind = block
            .get("type")
            .and_then(Value::as_str)
            .ok_or_else(|| TranslationError::new("content block missing `type`"))?;
        match kind {
            "text" => {
                let text = block
                    .get("text")
                    .and_then(Value::as_str)
                    .ok_or_else(|| TranslationError::new("text block missing `text`"))?;
                out.push(ContentBlock::text(text));
            }
            "image" => {
                let source = block
                    .get("source")
                    .ok_or_else(|| TranslationError::new("image block missing `source`"))?;
                let src_type = source
                    .get("type")
                    .and_then(Value::as_str)
                    .ok_or_else(|| TranslationError::new("image source missing `type`"))?;
                let image_source = match src_type {
                    "base64" => ImageSource::Base64 {
                        media_type: source
                            .get("media_type")
                            .and_then(Value::as_str)
                            .ok_or_else(|| {
                                TranslationError::new("base64 image missing `media_type`")
                            })?
                            .to_string(),
                        data: source
                            .get("data")
                            .and_then(Value::as_str)
                            .ok_or_else(|| TranslationError::new("base64 image missing `data`"))?
                            .to_string(),
                    },
                    "url" => ImageSource::Url {
                        url: source
                            .get("url")
                            .and_then(Value::as_str)
                            .ok_or_else(|| TranslationError::new("url image missing `url`"))?
                            .to_string(),
                    },
                    other => {
                        return Err(TranslationError::new(format!(
                            "unsupported Anthropic image source type `{other}` in cross-dialect translation"
                        )));
                    }
                };
                out.push(ContentBlock::Image {
                    source: image_source,
                });
            }
            "tool_use" => {
                let id = block
                    .get("id")
                    .and_then(Value::as_str)
                    .ok_or_else(|| TranslationError::new("tool_use block missing `id`"))?;
                let name = block
                    .get("name")
                    .and_then(Value::as_str)
                    .ok_or_else(|| TranslationError::new("tool_use block missing `name`"))?;
                let input = block.get("input").cloned().unwrap_or_else(|| json!({}));
                out.push(ContentBlock::tool_use(id, name, input));
            }
            "tool_result" => {
                let tool_use_id = block
                    .get("tool_use_id")
                    .and_then(Value::as_str)
                    .ok_or_else(|| {
                        TranslationError::new("tool_result block missing `tool_use_id`")
                    })?;
                let is_error = block
                    .get("is_error")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let nested = match block.get("content") {
                    None | Some(Value::Null) => Vec::new(),
                    Some(v) => parse_content_blocks(v)?,
                };
                out.push(ContentBlock::ToolResult {
                    tool_use_id: tool_use_id.to_string(),
                    content: nested,
                    is_error,
                });
            }
            "thinking" => {
                let text = block
                    .get("thinking")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                let signature = block
                    .get("signature")
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned);
                out.push(ContentBlock::Thinking { text, signature });
            }
            other => {
                return Err(TranslationError::new(format!(
                    "unsupported Anthropic content block type `{other}` in cross-dialect translation"
                )));
            }
        }
    }
    Ok(out)
}

fn parse_anthropic_tool(tool: &Value) -> Result<GatewayToolDef, TranslationError> {
    if let Some(kind) = tool.get("type").and_then(Value::as_str)
        && kind != "custom"
    {
        return Err(TranslationError::new(format!(
            "Anthropic built-in server tool `{kind}` is not supported when translating to a non-Anthropic upstream dialect"
        )));
    }
    let name = tool
        .get("name")
        .and_then(Value::as_str)
        .ok_or_else(|| TranslationError::new("tool definition missing `name`"))?;
    let description = tool
        .get("description")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let input_schema = tool
        .get("input_schema")
        .cloned()
        .unwrap_or_else(|| json!({ "type": "object", "properties": {} }));
    Ok(GatewayToolDef {
        name: name.to_string(),
        description,
        input_schema,
    })
}

/// Convert a [`GatewayChatResponse`] into an Anthropic Messages response JSON object.
#[must_use]
pub(crate) fn response_from_neutral(
    message_id: &str,
    public_model: &str,
    response: &GatewayChatResponse,
) -> Value {
    let mut content = Vec::new();
    for block in &response.blocks {
        match block {
            ContentBlock::Text { text } => {
                content.push(json!({ "type": "text", "text": text }));
            }
            ContentBlock::ToolUse { id, name, input } => {
                content.push(json!({
                    "type": "tool_use",
                    "id": id,
                    "name": name,
                    "input": input,
                }));
            }
            ContentBlock::Thinking { text, signature } => {
                let mut obj = json!({ "type": "thinking", "thinking": text });
                if let Some(sig) = signature {
                    obj["signature"] = json!(sig);
                }
                content.push(obj);
            }
            _ => {}
        }
    }
    let stop_reason =
        map_stop_reason_to_anthropic(response.stop_reason, !response.tool_calls().is_empty());
    let input_tokens = response.usage.as_ref().map_or(0, |u| u.input_tokens);
    let output_tokens = response.usage.as_ref().map_or(0, |u| u.output_tokens);
    let mut usage = json!({
        "input_tokens": input_tokens,
        "output_tokens": output_tokens,
    });
    if let Some(cache_read) = response.usage.as_ref().and_then(|u| u.cache_read_tokens) {
        usage["cache_read_input_tokens"] = json!(cache_read);
    }
    if let Some(cache_creation) = response
        .usage
        .as_ref()
        .and_then(|u| u.cache_creation_tokens)
    {
        usage["cache_creation_input_tokens"] = json!(cache_creation);
    }
    json!({
        "id": message_id,
        "type": "message",
        "role": "assistant",
        "model": public_model,
        "content": content,
        "stop_reason": stop_reason,
        "stop_sequence": Value::Null,
        "usage": usage,
    })
}

#[must_use]
pub(crate) fn map_stop_reason_to_anthropic(
    reason: Option<GatewayStopReason>,
    has_tool_calls: bool,
) -> &'static str {
    match reason {
        Some(GatewayStopReason::ToolUse) => "tool_use",
        Some(GatewayStopReason::MaxTokens) => "max_tokens",
        Some(GatewayStopReason::StopSequence) => "stop_sequence",
        Some(GatewayStopReason::ContentFilter) => "refusal",
        Some(GatewayStopReason::NaturalEnd) | None => {
            if has_tool_calls {
                "tool_use"
            } else {
                "end_turn"
            }
        }
    }
}

/// Format one Anthropic SSE frame (`event: <name>\ndata: <json>\n\n`).
#[must_use]
pub(crate) fn sse_frame(event: &str, data: &Value) -> String {
    format!("event: {event}\ndata: {data}\n\n")
}
