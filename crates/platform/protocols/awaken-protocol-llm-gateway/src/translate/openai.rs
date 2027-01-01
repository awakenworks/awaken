// @formal surface requirement=product.public_dto.anti_corruption
// @formal reason: Translates OpenAI Chat Completions and Responses payloads to/from gateway neutral
// @formal reason: chat types; rejects unsupported OpenAI-specific features fail-closed.
//! OpenAI Chat Completions & Responses ↔ [`GatewayChatRequest`]/[`GatewayChatResponse`] translation.

use awaken_agent_contract::agent::content::{ContentBlock, ImageSource};
use awaken_agent_contract::agent::message::Role;
use serde_json::{Value, json};

use crate::types::{
    GatewayChatMessage, GatewayChatRequest, GatewayChatResponse, GatewayStopReason, GatewayToolDef,
};

use super::TranslationError;

const UNSUPPORTED_CHAT_FIELDS: &[&str] = &[
    "audio",
    "prediction",
    "web_search_options",
    "logprobs",
    "top_logprobs",
];

const UNSUPPORTED_RESPONSES_FIELDS: &[&str] = &["previous_response_id", "background", "store"];

/// Parse an OpenAI `POST /v1/chat/completions` JSON payload into a [`GatewayChatRequest`].
pub(crate) fn chat_request_to_neutral(
    payload: &Value,
    provider_id: &str,
    upstream_model: &str,
) -> Result<GatewayChatRequest, TranslationError> {
    let obj = payload
        .as_object()
        .ok_or_else(|| TranslationError::new("request body must be a JSON object"))?;

    for field in UNSUPPORTED_CHAT_FIELDS {
        if obj
            .get(*field)
            .is_some_and(|v| !v.is_null() && v != &Value::Bool(false))
        {
            return Err(TranslationError::new(format!(
                "OpenAI field `{field}` is not supported when translating to a non-OpenAI upstream dialect"
            )));
        }
    }
    if obj.get("n").and_then(Value::as_u64).is_some_and(|n| n != 1) {
        return Err(TranslationError::new(
            "OpenAI parameter `n > 1` is not supported in cross-dialect translation",
        ));
    }
    if let Some(rf) = obj.get("response_format")
        && !rf.is_null()
        && rf.get("type").and_then(Value::as_str) != Some("text")
    {
        return Err(TranslationError::new(
            "OpenAI `response_format` other than `text` is not supported in cross-dialect translation",
        ));
    }
    if let Some(tc) = obj.get("tool_choice")
        && !tc.is_null()
        && tc.as_str() != Some("auto")
    {
        return Err(TranslationError::new(
            "OpenAI `tool_choice` other than `\"auto\"` is not supported in cross-dialect translation",
        ));
    }

    let raw_messages = obj
        .get("messages")
        .and_then(Value::as_array)
        .ok_or_else(|| TranslationError::new("`messages` must be an array"))?;
    if raw_messages.is_empty() {
        return Err(TranslationError::new("`messages` must not be empty"));
    }

    let mut messages = Vec::with_capacity(raw_messages.len());
    for msg in raw_messages {
        push_merged_message(&mut messages, parse_openai_chat_message(msg)?);
    }

    let mut tools = Vec::new();
    if let Some(raw_tools) = obj.get("tools")
        && !raw_tools.is_null()
    {
        let arr = raw_tools
            .as_array()
            .ok_or_else(|| TranslationError::new("`tools` must be an array"))?;
        for tool in arr {
            tools.push(parse_openai_chat_tool(tool)?);
        }
    }

    Ok(GatewayChatRequest {
        provider_id: provider_id.to_string(),
        upstream_model: upstream_model.to_string(),
        messages,
        tools,
    })
}

fn push_merged_message(messages: &mut Vec<GatewayChatMessage>, next: GatewayChatMessage) {
    if next.role == Role::User
        && !next.content.is_empty()
        && next
            .content
            .iter()
            .all(|b| matches!(b, ContentBlock::ToolResult { .. }))
        && let Some(prev) = messages.last_mut()
        && prev.role == Role::User
        && !prev.content.is_empty()
        && prev
            .content
            .iter()
            .all(|b| matches!(b, ContentBlock::ToolResult { .. }))
    {
        prev.content.extend(next.content);
        return;
    }
    messages.push(next);
}

fn parse_openai_chat_message(msg: &Value) -> Result<GatewayChatMessage, TranslationError> {
    let role_str = msg
        .get("role")
        .and_then(Value::as_str)
        .ok_or_else(|| TranslationError::new("message missing `role`"))?;
    match role_str {
        "system" | "developer" => Ok(GatewayChatMessage {
            role: Role::System,
            content: parse_openai_content(msg.get("content"))?,
        }),
        "user" => Ok(GatewayChatMessage {
            role: Role::User,
            content: parse_openai_content(msg.get("content"))?,
        }),
        "assistant" => {
            let mut content = parse_openai_content(msg.get("content"))?;
            if let Some(tool_calls) = msg.get("tool_calls").and_then(Value::as_array) {
                for call in tool_calls {
                    let id = call
                        .get("id")
                        .and_then(Value::as_str)
                        .ok_or_else(|| TranslationError::new("assistant tool_call missing `id`"))?;
                    let function = call.get("function").ok_or_else(|| {
                        TranslationError::new("assistant tool_call missing `function`")
                    })?;
                    let name = function
                        .get("name")
                        .and_then(Value::as_str)
                        .ok_or_else(|| {
                            TranslationError::new("tool_call function missing `name`")
                        })?;
                    let raw_args = function
                        .get("arguments")
                        .and_then(Value::as_str)
                        .unwrap_or("{}");
                    let parsed_args: Value = serde_json::from_str(raw_args)
                        .unwrap_or_else(|_| json!({ "raw": raw_args }));
                    content.push(ContentBlock::tool_use(id, name, parsed_args));
                }
            }
            Ok(GatewayChatMessage {
                role: Role::Assistant,
                content,
            })
        }
        "tool" => {
            let tool_call_id = msg
                .get("tool_call_id")
                .and_then(Value::as_str)
                .ok_or_else(|| TranslationError::new("tool message missing `tool_call_id`"))?;
            let nested = parse_openai_content(msg.get("content"))?;
            Ok(GatewayChatMessage {
                role: Role::User,
                content: vec![ContentBlock::ToolResult {
                    tool_use_id: tool_call_id.to_string(),
                    content: nested,
                    is_error: false,
                }],
            })
        }
        other => Err(TranslationError::new(format!(
            "unsupported OpenAI chat role `{other}`"
        ))),
    }
}

fn parse_openai_content(content: Option<&Value>) -> Result<Vec<ContentBlock>, TranslationError> {
    let Some(content) = content else {
        return Ok(Vec::new());
    };
    if content.is_null() {
        return Ok(Vec::new());
    }
    if let Some(text) = content.as_str() {
        return Ok(vec![ContentBlock::text(text)]);
    }
    let arr = content
        .as_array()
        .ok_or_else(|| TranslationError::new("message `content` must be string, null, or array"))?;
    let mut blocks = Vec::with_capacity(arr.len());
    for part in arr {
        let kind = part
            .get("type")
            .and_then(Value::as_str)
            .ok_or_else(|| TranslationError::new("content part missing `type`"))?;
        match kind {
            "text" | "input_text" | "output_text" => {
                let text = part
                    .get("text")
                    .and_then(Value::as_str)
                    .ok_or_else(|| TranslationError::new("text content part missing `text`"))?;
                blocks.push(ContentBlock::text(text));
            }
            "image_url" | "input_image" => {
                let url = part
                    .get("image_url")
                    .and_then(|v| v.get("url").and_then(Value::as_str).or_else(|| v.as_str()))
                    .ok_or_else(|| TranslationError::new("image part missing `image_url.url`"))?;
                blocks.push(ContentBlock::Image {
                    source: parse_image_url_or_data_uri(url)?,
                });
            }
            other => {
                return Err(TranslationError::new(format!(
                    "unsupported OpenAI content part type `{other}` in cross-dialect translation"
                )));
            }
        }
    }
    Ok(blocks)
}

fn parse_image_url_or_data_uri(url: &str) -> Result<ImageSource, TranslationError> {
    if let Some(rest) = url.strip_prefix("data:")
        && let Some((meta, data)) = rest.split_once(',')
        && let Some(media_type) = meta.strip_suffix(";base64")
    {
        return Ok(ImageSource::Base64 {
            media_type: media_type.to_string(),
            data: data.to_string(),
        });
    }
    Ok(ImageSource::Url {
        url: url.to_string(),
    })
}

fn parse_openai_chat_tool(tool: &Value) -> Result<GatewayToolDef, TranslationError> {
    let kind = tool.get("type").and_then(Value::as_str).unwrap_or("");
    if kind != "function" {
        return Err(TranslationError::new(format!(
            "OpenAI tool type `{kind}` is not supported in cross-dialect translation"
        )));
    }
    let func = tool
        .get("function")
        .ok_or_else(|| TranslationError::new("function tool missing `function` object"))?;
    let name = func
        .get("name")
        .and_then(Value::as_str)
        .ok_or_else(|| TranslationError::new("function tool missing `name`"))?;
    let description = func
        .get("description")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let input_schema = func
        .get("parameters")
        .cloned()
        .unwrap_or_else(|| json!({ "type": "object", "properties": {} }));
    Ok(GatewayToolDef {
        name: name.to_string(),
        description,
        input_schema,
    })
}

/// Parse an OpenAI `POST /v1/responses` JSON payload into a [`GatewayChatRequest`].
pub(crate) fn responses_request_to_neutral(
    payload: &Value,
    provider_id: &str,
    upstream_model: &str,
) -> Result<GatewayChatRequest, TranslationError> {
    let obj = payload
        .as_object()
        .ok_or_else(|| TranslationError::new("request body must be a JSON object"))?;

    for field in UNSUPPORTED_RESPONSES_FIELDS {
        if obj
            .get(*field)
            .is_some_and(|v| !v.is_null() && v != &Value::Bool(false))
        {
            return Err(TranslationError::new(format!(
                "OpenAI Responses field `{field}` is not supported when translating to a non-Responses upstream dialect"
            )));
        }
    }
    if let Some(fmt) = obj.get("text").and_then(|t| t.get("format"))
        && !fmt.is_null()
        && fmt.get("type").and_then(Value::as_str) != Some("text")
    {
        return Err(TranslationError::new(
            "OpenAI Responses `text.format` other than `text` is not supported in cross-dialect translation",
        ));
    }
    if let Some(tc) = obj.get("tool_choice")
        && !tc.is_null()
        && tc.as_str() != Some("auto")
    {
        return Err(TranslationError::new(
            "OpenAI Responses `tool_choice` other than `\"auto\"` is not supported in cross-dialect translation",
        ));
    }

    let mut messages = Vec::new();
    if let Some(instructions) = obj.get("instructions").and_then(Value::as_str)
        && !instructions.is_empty()
    {
        messages.push(GatewayChatMessage {
            role: Role::System,
            content: vec![ContentBlock::text(instructions)],
        });
    }

    let input = obj
        .get("input")
        .ok_or_else(|| TranslationError::new("Responses request missing `input`"))?;
    if let Some(text) = input.as_str() {
        messages.push(GatewayChatMessage {
            role: Role::User,
            content: vec![ContentBlock::text(text)],
        });
    } else if let Some(items) = input.as_array() {
        for item in items {
            let item_type = item
                .get("type")
                .and_then(Value::as_str)
                .unwrap_or("message");
            match item_type {
                "message" => push_merged_message(&mut messages, parse_openai_chat_message(item)?),
                "function_call" => {
                    let call_id = item
                        .get("call_id")
                        .and_then(Value::as_str)
                        .ok_or_else(|| TranslationError::new("function_call missing `call_id`"))?;
                    let name = item
                        .get("name")
                        .and_then(Value::as_str)
                        .ok_or_else(|| TranslationError::new("function_call missing `name`"))?;
                    let raw_args = item
                        .get("arguments")
                        .and_then(Value::as_str)
                        .unwrap_or("{}");
                    let parsed_args: Value = serde_json::from_str(raw_args)
                        .unwrap_or_else(|_| json!({ "raw": raw_args }));
                    let block = ContentBlock::tool_use(call_id, name, parsed_args);
                    if let Some(prev) = messages.last_mut()
                        && prev.role == Role::Assistant
                    {
                        prev.content.push(block);
                    } else {
                        messages.push(GatewayChatMessage {
                            role: Role::Assistant,
                            content: vec![block],
                        });
                    }
                }
                "function_call_output" => {
                    let call_id = item.get("call_id").and_then(Value::as_str).ok_or_else(|| {
                        TranslationError::new("function_call_output missing `call_id`")
                    })?;
                    let output_blocks = parse_openai_content(item.get("output"))?;
                    push_merged_message(
                        &mut messages,
                        GatewayChatMessage {
                            role: Role::User,
                            content: vec![ContentBlock::ToolResult {
                                tool_use_id: call_id.to_string(),
                                content: output_blocks,
                                is_error: false,
                            }],
                        },
                    );
                }
                other => {
                    return Err(TranslationError::new(format!(
                        "unsupported Responses input item type `{other}` in cross-dialect translation"
                    )));
                }
            }
        }
    } else {
        return Err(TranslationError::new(
            "Responses `input` must be a string or array of input items",
        ));
    }

    let mut tools = Vec::new();
    if let Some(raw_tools) = obj.get("tools")
        && !raw_tools.is_null()
    {
        let arr = raw_tools
            .as_array()
            .ok_or_else(|| TranslationError::new("`tools` must be an array"))?;
        for tool in arr {
            let kind = tool.get("type").and_then(Value::as_str).unwrap_or("");
            if kind != "function" {
                return Err(TranslationError::new(format!(
                    "OpenAI Responses built-in tool `{kind}` is not supported in cross-dialect translation"
                )));
            }
            let name = tool
                .get("name")
                .and_then(Value::as_str)
                .ok_or_else(|| TranslationError::new("Responses function tool missing `name`"))?;
            let description = tool
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let input_schema = tool
                .get("parameters")
                .cloned()
                .unwrap_or_else(|| json!({ "type": "object", "properties": {} }));
            tools.push(GatewayToolDef {
                name: name.to_string(),
                description,
                input_schema,
            });
        }
    }

    Ok(GatewayChatRequest {
        provider_id: provider_id.to_string(),
        upstream_model: upstream_model.to_string(),
        messages,
        tools,
    })
}

/// Convert a [`GatewayChatResponse`] into an OpenAI Chat Completions JSON response.
#[must_use]
pub(crate) fn chat_response_from_neutral(
    completion_id: &str,
    created_unix_secs: i64,
    public_model: &str,
    response: &GatewayChatResponse,
) -> Value {
    let text = response.text_content();
    let tool_calls: Vec<Value> = response
        .tool_calls()
        .into_iter()
        .map(|(call_id, tool_id, arguments)| {
            json!({
                "id": call_id,
                "type": "function",
                "function": {
                    "name": tool_id,
                    "arguments": serde_json::to_string(arguments).unwrap_or_else(|_| "{}".to_string()),
                }
            })
        })
        .collect();
    let finish_reason = map_stop_reason_to_openai(response.stop_reason, !tool_calls.is_empty());
    let mut message = json!({
        "role": "assistant",
        "content": if text.is_empty() && !tool_calls.is_empty() { Value::Null } else { json!(text) },
        "refusal": Value::Null,
    });
    if !tool_calls.is_empty() {
        message["tool_calls"] = Value::Array(tool_calls);
    }
    let prompt_tokens = response.usage.as_ref().map_or(0, |u| u.input_tokens);
    let completion_tokens = response.usage.as_ref().map_or(0, |u| u.output_tokens);
    let mut usage = json!({
        "prompt_tokens": prompt_tokens,
        "completion_tokens": completion_tokens,
        "total_tokens": prompt_tokens.saturating_add(completion_tokens),
    });
    if let Some(cached) = response.usage.as_ref().and_then(|u| u.cache_read_tokens) {
        usage["prompt_tokens_details"] = json!({ "cached_tokens": cached });
    }
    json!({
        "id": completion_id,
        "object": "chat.completion",
        "created": created_unix_secs,
        "model": public_model,
        "choices": [{
            "index": 0,
            "message": message,
            "logprobs": Value::Null,
            "finish_reason": finish_reason,
        }],
        "usage": usage,
    })
}

/// Build an in-progress OpenAI Responses skeleton for `response.created` / `response.in_progress`.
#[must_use]
pub(crate) fn responses_in_progress_skeleton(
    response_id: &str,
    created_unix_secs: i64,
    public_model: &str,
) -> Value {
    json!({
        "id": response_id,
        "object": "response",
        "created_at": created_unix_secs,
        "status": "in_progress",
        "error": Value::Null,
        "incomplete_details": Value::Null,
        "instructions": Value::Null,
        "model": public_model,
        "output": [],
        "parallel_tool_calls": true,
        "temperature": Value::Null,
        "tool_choice": "auto",
        "tools": [],
        "top_p": Value::Null,
        "metadata": {},
    })
}

/// Build a failed OpenAI Responses object for `response.failed`.
#[must_use]
pub(crate) fn responses_failed_skeleton(
    response_id: &str,
    created_unix_secs: i64,
    public_model: &str,
    error_code: &str,
    error_message: &str,
) -> Value {
    json!({
        "id": response_id,
        "object": "response",
        "created_at": created_unix_secs,
        "status": "failed",
        "error": {
            "code": error_code,
            "message": error_message,
        },
        "incomplete_details": Value::Null,
        "instructions": Value::Null,
        "model": public_model,
        "output": [],
        "parallel_tool_calls": true,
        "temperature": Value::Null,
        "tool_choice": "auto",
        "tools": [],
        "top_p": Value::Null,
        "metadata": {},
    })
}

/// Convert a [`GatewayChatResponse`] into an OpenAI Responses JSON response, using
/// caller-supplied `output` items (so streaming preserves identical item IDs).
#[must_use]
pub(crate) fn responses_response_from_neutral_with_output(
    response_id: &str,
    created_unix_secs: i64,
    public_model: &str,
    response: &GatewayChatResponse,
    output: Vec<Value>,
) -> Value {
    let (status, incomplete_details) = match response.stop_reason {
        Some(GatewayStopReason::MaxTokens) => {
            ("incomplete", json!({ "reason": "max_output_tokens" }))
        }
        Some(GatewayStopReason::ContentFilter) => {
            ("incomplete", json!({ "reason": "content_filter" }))
        }
        _ => ("completed", Value::Null),
    };
    let input_tokens = response.usage.as_ref().map_or(0, |u| u.input_tokens);
    let output_tokens = response.usage.as_ref().map_or(0, |u| u.output_tokens);
    let cached_tokens = response
        .usage
        .as_ref()
        .and_then(|u| u.cache_read_tokens)
        .unwrap_or(0);
    json!({
        "id": response_id,
        "object": "response",
        "created_at": created_unix_secs,
        "status": status,
        "error": Value::Null,
        "incomplete_details": incomplete_details,
        "instructions": Value::Null,
        "model": public_model,
        "output": output,
        "parallel_tool_calls": true,
        "temperature": Value::Null,
        "tool_choice": "auto",
        "tools": [],
        "top_p": Value::Null,
        "metadata": {},
        "usage": {
            "input_tokens": input_tokens,
            "input_tokens_details": {
                "cached_tokens": cached_tokens,
            },
            "output_tokens": output_tokens,
            "output_tokens_details": {
                "reasoning_tokens": 0,
            },
            "total_tokens": input_tokens.saturating_add(output_tokens),
        }
    })
}

/// Convert a [`GatewayChatResponse`] into an OpenAI Responses JSON response.
#[must_use]
pub(crate) fn responses_response_from_neutral(
    response_id: &str,
    created_unix_secs: i64,
    public_model: &str,
    response: &GatewayChatResponse,
) -> Value {
    let mut output = Vec::new();
    let text = response.text_content();
    if !text.is_empty() {
        output.push(json!({
            "id": format!("msg_{}", uuid::Uuid::now_v7().simple()),
            "type": "message",
            "status": "completed",
            "role": "assistant",
            "content": [{
                "type": "output_text",
                "text": text,
                "annotations": [],
                "logprobs": [],
            }]
        }));
    }
    for (call_id, tool_id, arguments) in response.tool_calls() {
        output.push(json!({
            "id": format!("fc_{}", uuid::Uuid::now_v7().simple()),
            "type": "function_call",
            "status": "completed",
            "call_id": call_id,
            "name": tool_id,
            "arguments": serde_json::to_string(arguments).unwrap_or_else(|_| "{}".to_string()),
        }));
    }
    responses_response_from_neutral_with_output(
        response_id,
        created_unix_secs,
        public_model,
        response,
        output,
    )
}

#[must_use]
pub(crate) fn map_stop_reason_to_openai(
    reason: Option<GatewayStopReason>,
    has_tool_calls: bool,
) -> &'static str {
    match reason {
        Some(GatewayStopReason::ToolUse) => "tool_calls",
        Some(GatewayStopReason::MaxTokens) => "length",
        Some(GatewayStopReason::ContentFilter) => "content_filter",
        Some(GatewayStopReason::NaturalEnd) | Some(GatewayStopReason::StopSequence) | None => {
            if has_tool_calls {
                "tool_calls"
            } else {
                "stop"
            }
        }
    }
}
