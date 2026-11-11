//! The AI SDK v6 UI Message Stream wire types (anti-corruption boundary).
//!
//! These are the only place Vercel AI SDK protocol vocabulary lives. Outbound
//! frames are the UI Message Stream parts the `useChat` transport consumes;
//! inbound is the `DefaultChatTransport` request body. Message content reuses the
//! neutral [`ContentBlock`], which already serializes SDK-compatibly.

use awaken_agent_contract::agent::content::ContentBlock;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// One UI Message Stream part. Serializes as `{ "type": "text-delta", ... }`,
/// byte-compatible with the AI SDK v6 `ai` package.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub enum UIStreamEvent {
    Start,
    StartStep,
    TextStart {
        id: String,
    },
    TextDelta {
        id: String,
        delta: String,
    },
    TextEnd {
        id: String,
    },
    ReasoningStart {
        id: String,
    },
    ReasoningEnd {
        id: String,
    },
    SourceUrl {
        #[serde(rename = "sourceId")]
        source_id: String,
        url: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        title: Option<String>,
    },
    SourceDocument {
        #[serde(rename = "sourceId")]
        source_id: String,
        #[serde(rename = "mediaType")]
        media_type: String,
        title: String,
    },
    /// A tool call has begun streaming its input, before any argument bytes.
    /// `useChat` opens an `input-streaming` tool part on this frame.
    ToolInputStart {
        #[serde(rename = "toolCallId")]
        tool_call_id: String,
        #[serde(rename = "toolName")]
        tool_name: String,
    },
    /// An incremental fragment of a tool call's input JSON, as the model streams
    /// it. `inputTextDelta` is a raw text delta the SDK concatenates; the final
    /// authoritative input arrives in the later `ToolInputAvailable`.
    ToolInputDelta {
        #[serde(rename = "toolCallId")]
        tool_call_id: String,
        #[serde(rename = "inputTextDelta")]
        input_text_delta: String,
    },
    ToolInputAvailable {
        #[serde(rename = "toolCallId")]
        tool_call_id: String,
        #[serde(rename = "toolName")]
        tool_name: String,
        input: Value,
        #[serde(rename = "providerExecuted")]
        provider_executed: bool,
    },
    /// A server-side tool is paused at its permission gate. `approval_id` is
    /// stable across stream/history reloads and intentionally reuses the
    /// runtime's unique tool-call identity.
    ToolApprovalRequest {
        #[serde(rename = "approvalId")]
        approval_id: String,
        #[serde(rename = "toolCallId")]
        tool_call_id: String,
    },
    ToolOutputAvailable {
        #[serde(rename = "toolCallId")]
        tool_call_id: String,
        output: Value,
    },
    ToolOutputError {
        #[serde(rename = "toolCallId")]
        tool_call_id: String,
        #[serde(rename = "errorText")]
        error_text: String,
    },
    FinishStep,
    Finish {
        #[serde(rename = "finishReason", skip_serializing_if = "Option::is_none")]
        finish_reason: Option<String>,
        // The UI-message-stream `finish` chunk carries app-defined `messageMetadata`
        // (usage is not a top-level field here — that is `streamText`'s TextStreamPart).
        #[serde(rename = "messageMetadata", skip_serializing_if = "Option::is_none")]
        message_metadata: Option<FinishMetadata>,
    },
    Error {
        #[serde(rename = "errorText")]
        error_text: String,
    },
}

/// The `messageMetadata` we attach to the `finish` chunk: the run's token
/// accounting under `totalUsage`, the key the AI SDK client surfaces on the message.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct FinishMetadata {
    #[serde(rename = "totalUsage")]
    pub total_usage: Usage,
}

/// Token accounting matching the AI SDK `LanguageModelUsage` shape.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Usage {
    #[serde(rename = "inputTokens")]
    pub input_tokens: u64,
    #[serde(rename = "outputTokens")]
    pub output_tokens: u64,
    #[serde(rename = "totalTokens")]
    pub total_tokens: u64,
}

impl UIStreamEvent {
    pub fn error(message: impl Into<String>) -> Self {
        UIStreamEvent::Error {
            error_text: message.into(),
        }
    }

    pub fn finish(reason: &str) -> Self {
        UIStreamEvent::Finish {
            finish_reason: Some(reason.to_string()),
            message_metadata: None,
        }
    }
}

/// Attach `(input, output)` token usage to the terminal `finish` chunk's
/// `messageMetadata.totalUsage` — the AI-SDK-standard slot for run usage.
pub fn attach_usage(events: &mut [UIStreamEvent], usage: (u64, u64)) {
    for event in events.iter_mut() {
        if let UIStreamEvent::Finish {
            message_metadata, ..
        } = event
        {
            *message_metadata = Some(FinishMetadata {
                total_usage: Usage {
                    input_tokens: usage.0,
                    output_tokens: usage.1,
                    total_tokens: usage.0 + usage.1,
                },
            });
        }
    }
}

/// `DefaultChatTransport` request body (`prepareSendMessagesRequest` sends
/// `{ threadId, messages }`; `agentId` arrives via the route path; the default
/// transport body also carries `trigger` and `messageId`).
#[derive(Debug, Clone, Deserialize)]
pub struct AiSdkChatRequest {
    #[serde(default)]
    pub messages: Vec<UIMessage>,
    #[serde(rename = "threadId", alias = "thread_id", default)]
    pub thread_id: Option<String>,
    #[serde(rename = "agentId", alias = "agent_id", default)]
    pub agent_id: Option<String>,
    /// `submit-message` or `regenerate-message`; absent means submit.
    #[serde(default)]
    pub(crate) trigger: Option<String>,
    /// The assistant message a `regenerate-message` request replaces.
    #[serde(rename = "messageId", alias = "message_id", default)]
    pub(crate) message_id: Option<String>,
}

/// An AI SDK v6 `UIMessage`. Dynamic `tool-<name>` discriminators are classified
/// by [`UIMessagePart`]; they do not make the whole container untyped.
#[derive(Debug, Clone, Deserialize)]
pub struct UIMessage {
    #[serde(default)]
    pub id: Option<String>,
    pub role: String,
    #[serde(default)]
    pub parts: Vec<UIMessagePart>,
}

#[derive(Debug, Clone)]
pub enum UIMessagePart {
    Text {
        text: String,
    },
    /// AI SDK v6 file part: `{ type: "file", mediaType, url }`, where `url` is a
    /// `data:` URI or a remote link.
    File {
        media_type: String,
        url: String,
    },
    /// Awaken's typed AI SDK data-part extension for a pre-uploaded logical File.
    /// The id is not authority: attempt-bound materialization re-resolves it in
    /// the authenticated Workspace before any provider request.
    AwakenFile {
        file_id: String,
        kind: AwakenFileKind,
    },
    Tool(ToolDecisionPart),
    /// A valid UI part without neutral input semantics (`reasoning`, `step-start`,
    /// `source-*`, or dynamic `data-*`). Its discriminator is retained for
    /// diagnostics, while its provider-defined payload is intentionally discarded.
    Other {
        kind: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AwakenFileKind {
    Image,
    Document,
}

fn awaken_file_part(value: &Value) -> Result<UIMessagePart, String> {
    let part = value
        .as_object()
        .ok_or_else(|| "data-awaken-file part must be an object".to_string())?;
    if part.len() != 2 || !part.contains_key("type") || !part.contains_key("data") {
        return Err("data-awaken-file part accepts only `type` and `data`".into());
    }
    let data = part
        .get("data")
        .and_then(Value::as_object)
        .ok_or_else(|| "data-awaken-file requires object `data`".to_string())?;
    if data.len() != 3
        || !data.contains_key("object")
        || !data.contains_key("fileRef")
        || !data.contains_key("kind")
    {
        return Err("data-awaken-file data accepts only `object`, `fileRef`, and `kind`".into());
    }
    if data.get("object").and_then(Value::as_str) != Some("awaken.file_reference") {
        return Err("data-awaken-file object must be `awaken.file_reference`".into());
    }
    let file_id = data
        .get("fileRef")
        .and_then(Value::as_str)
        .ok_or_else(|| "data-awaken-file requires string `fileRef`".to_string())?;
    let suffix = file_id
        .strip_prefix("file_")
        .filter(|suffix| {
            suffix.len() == 32
                && suffix
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        })
        .ok_or_else(|| "data-awaken-file fileRef is not a canonical File id".to_string())?;
    debug_assert_eq!(suffix.len(), 32);
    let kind = match data.get("kind").and_then(Value::as_str) {
        Some("image") => AwakenFileKind::Image,
        Some("document") => AwakenFileKind::Document,
        _ => return Err("data-awaken-file kind must be `image` or `document`".into()),
    };
    Ok(UIMessagePart::AwakenFile {
        file_id: file_id.to_string(),
        kind,
    })
}

impl<'de> Deserialize<'de> for UIMessagePart {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let value = Value::deserialize(deserializer)?;
        let kind = value
            .get("type")
            .and_then(Value::as_str)
            .ok_or_else(|| serde::de::Error::custom("UI message part requires string `type`"))?;
        match kind {
            "text" => value
                .get("text")
                .and_then(Value::as_str)
                .map(|text| Self::Text { text: text.into() })
                .ok_or_else(|| serde::de::Error::custom("text part requires string `text`")),
            "file" => {
                let media_type =
                    value
                        .get("mediaType")
                        .and_then(Value::as_str)
                        .ok_or_else(|| {
                            serde::de::Error::custom("file part requires string `mediaType`")
                        })?;
                let url = value
                    .get("url")
                    .and_then(Value::as_str)
                    .ok_or_else(|| serde::de::Error::custom("file part requires string `url`"))?;
                Ok(Self::File {
                    media_type: media_type.into(),
                    url: url.into(),
                })
            }
            "data-awaken-file" => awaken_file_part(&value).map_err(serde::de::Error::custom),
            _ if kind.starts_with("tool-") => serde_json::from_value(value)
                .map(Self::Tool)
                .map_err(serde::de::Error::custom),
            _ => Ok(Self::Other { kind: kind.into() }),
        }
    }
}

/// A typed view of an assistant tool part carrying a client's decision. The
/// `type` is the dynamic `tool-<name>`, so it is read as a string, not enumerated.
#[derive(Debug, Clone, Deserialize)]
pub struct ToolDecisionPart {
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(rename = "toolCallId")]
    pub tool_call_id: Option<String>,
    pub state: Option<String>,
    #[serde(default, rename = "providerExecuted")]
    pub provider_executed: bool,
    pub output: Option<Value>,
    #[serde(rename = "errorText")]
    pub error_text: Option<String>,
    pub approval: Option<ApprovalResponse>,
}

/// A client's answer to a tool-approval request.
#[derive(Debug, Clone, Deserialize)]
pub struct ApprovalResponse {
    #[serde(default)]
    pub approved: bool,
}

/// A history UI message: `{ id, role, parts }`.
pub fn history_message(id: &str, role: &str, parts: Vec<Value>) -> Value {
    serde_json::json!({ "id": id, "role": role, "parts": parts })
}

/// Convert neutral content blocks to UI text parts (only text survives; images
/// and tool blocks are handled by the caller).
pub fn text_parts(content: &[ContentBlock]) -> Vec<Value> {
    content
        .iter()
        .filter_map(|b| match b {
            ContentBlock::Text { text } => {
                Some(serde_json::json!({ "type": "text", "text": text }))
            }
            _ => None,
        })
        .collect()
}

fn replayable_history_part(block: &ContentBlock) -> Option<Value> {
    match block {
        ContentBlock::Text { text } => Some(serde_json::json!({ "type": "text", "text": text })),
        ContentBlock::Image {
            source: awaken_agent_contract::agent::content::ImageSource::File { file_id },
        } => Some(serde_json::json!({
            "type": "data-awaken-file",
            "data": {
                "object": "awaken.file_reference",
                "fileRef": file_id,
                "kind": "image"
            }
        })),
        ContentBlock::Document {
            source: awaken_agent_contract::agent::content::DocumentSource::File { file_id },
            ..
        } => Some(serde_json::json!({
            "type": "data-awaken-file",
            "data": {
                "object": "awaken.file_reference",
                "fileRef": file_id,
                "kind": "document"
            }
        })),
        _ => None,
    }
}

fn citation_part(block: &ContentBlock) -> Option<Value> {
    match block {
        ContentBlock::SearchResult {
            source,
            title,
            citations,
            ..
        } if citations.enabled
            && (source.starts_with("https://") || source.starts_with("http://")) =>
        {
            Some(serde_json::json!({
                "type": "source-url",
                "sourceId": source,
                "url": source,
                "title": title,
            }))
        }
        ContentBlock::SearchResult {
            source,
            title,
            citations,
            ..
        } if citations.enabled => Some(serde_json::json!({
            "type": "source-document",
            "sourceId": source,
            "mediaType": "text/plain",
            "title": title,
        })),
        _ => None,
    }
}

/// Project replayable user-visible content. Standard text stays standard AI SDK;
/// logical File identities use the same closed custom data part accepted inbound.
pub fn history_parts(content: &[ContentBlock]) -> Vec<Value> {
    content.iter().filter_map(replayable_history_part).collect()
}

/// Project assistant history without choosing between citations and logical Files.
/// Search content remains runtime-owned; only committed source identity/title and
/// canonical File references cross the public wire.
pub fn assistant_parts(content: &[ContentBlock]) -> Vec<Value> {
    content
        .iter()
        .filter_map(|block| replayable_history_part(block).or_else(|| citation_part(block)))
        .collect()
}

#[cfg(test)]
mod wire_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn ui_part_admission_classifies_dynamic_discriminators_once() {
        // Causal graph: UI JSON part -> UIMessagePart admission -> content/decision ACL.
        //
        // Decision table:
        // | discriminator       | required payload     | result             |
        // | text                | string text          | typed Text         |
        // | file                | mediaType + url      | typed File         |
        // | data-awaken-file    | exact logical ref    | typed AwakenFile   |
        // | tool-<dynamic>      | optional state/id    | typed Tool         |
        // | data-*/reasoning    | provider-defined     | explicit Other     |
        // | known + bad payload | —                    | reject whole body  |
        let text: UIMessagePart =
            serde_json::from_value(json!({"type":"text","text":"hi"})).unwrap();
        assert!(matches!(text, UIMessagePart::Text { text } if text == "hi"));
        let tool: UIMessagePart = serde_json::from_value(json!({
            "type":"tool-any-runtime-name","toolCallId":"c1","state":"output-available","output":{"ok":true}
        })).unwrap();
        assert!(
            matches!(tool, UIMessagePart::Tool(ToolDecisionPart { kind, .. }) if kind == "tool-any-runtime-name")
        );
        let file: UIMessagePart = serde_json::from_value(json!({
            "type":"data-awaken-file",
            "data": {
                "object":"awaken.file_reference",
                "fileRef":"file_0123456789abcdef0123456789abcdef",
                "kind":"document"
            }
        }))
        .unwrap();
        assert!(matches!(
            file,
            UIMessagePart::AwakenFile {
                file_id,
                kind: AwakenFileKind::Document
            } if file_id == "file_0123456789abcdef0123456789abcdef"
        ));
        let other: UIMessagePart =
            serde_json::from_value(json!({"type":"data-weather","data":{"c":20}})).unwrap();
        assert!(matches!(other, UIMessagePart::Other { kind } if kind == "data-weather"));
        for invalid in [
            json!({"text":"missing discriminator"}),
            json!({"type":"text","text":7}),
            json!({"type":"file","mediaType":"image/png"}),
            json!({
                "type":"data-awaken-file",
                "data": {"object":"awaken.file_reference","fileRef":"file_short","kind":"document"}
            }),
            json!({
                "type":"data-awaken-file",
                "data": {
                    "object":"awaken.file_reference",
                    "fileRef":"file_0123456789abcdef0123456789abcdef",
                    "kind":"document",
                    "downloadUrl":"https://example.test/private"
                }
            }),
        ] {
            assert!(serde_json::from_value::<UIMessagePart>(invalid).is_err());
        }
    }

    #[test]
    fn tool_input_start_wire_shape() {
        let ev = UIStreamEvent::ToolInputStart {
            tool_call_id: "c1".into(),
            tool_name: "read".into(),
        };
        assert_eq!(
            serde_json::to_value(&ev).unwrap(),
            json!({ "type": "tool-input-start", "toolCallId": "c1", "toolName": "read" })
        );
    }

    #[test]
    fn standard_source_wire_shapes_are_exact() {
        let url = UIStreamEvent::SourceUrl {
            source_id: "source-1".into(),
            url: "https://example.test/docs".into(),
            title: Some("Docs".into()),
        };
        assert_eq!(
            serde_json::to_value(url).unwrap(),
            json!({
                "type": "source-url",
                "sourceId": "source-1",
                "url": "https://example.test/docs",
                "title": "Docs",
            })
        );
        let document = UIStreamEvent::SourceDocument {
            source_id: "kb:runbook".into(),
            media_type: "text/plain".into(),
            title: "Runbook".into(),
        };
        assert_eq!(
            serde_json::to_value(document).unwrap(),
            json!({
                "type": "source-document",
                "sourceId": "kb:runbook",
                "mediaType": "text/plain",
                "title": "Runbook",
            })
        );
    }

    #[test]
    fn assistant_history_projects_only_citation_enabled_sources() {
        use awaken_agent_contract::agent::content::{SearchResultCitations, SearchResultContent};

        let parts = assistant_parts(&[
            ContentBlock::SearchResult {
                source: "https://example.test/docs".into(),
                title: "Docs".into(),
                content: vec![SearchResultContent::text("answer")],
                citations: SearchResultCitations { enabled: true },
            },
            ContentBlock::SearchResult {
                source: "https://example.test/private".into(),
                title: "Private".into(),
                content: vec![SearchResultContent::text("hidden")],
                citations: SearchResultCitations { enabled: false },
            },
        ]);
        assert_eq!(
            parts,
            vec![json!({
                "type": "source-url",
                "sourceId": "https://example.test/docs",
                "url": "https://example.test/docs",
                "title": "Docs",
            })]
        );
    }

    #[test]
    fn tool_input_delta_wire_shape() {
        let ev = UIStreamEvent::ToolInputDelta {
            tool_call_id: "c1".into(),
            input_text_delta: "{\"pa".into(),
        };
        assert_eq!(
            serde_json::to_value(&ev).unwrap(),
            json!({ "type": "tool-input-delta", "toolCallId": "c1", "inputTextDelta": "{\"pa" })
        );
    }

    #[test]
    fn finish_with_usage_wire_shape() {
        // Usage rides in `messageMetadata.totalUsage` on the UI-message-stream
        // finish chunk (the AI-SDK-standard slot), not as a top-level field.
        let ev = UIStreamEvent::Finish {
            finish_reason: Some("stop".into()),
            message_metadata: Some(FinishMetadata {
                total_usage: Usage {
                    input_tokens: 3,
                    output_tokens: 5,
                    total_tokens: 8,
                },
            }),
        };
        assert_eq!(
            serde_json::to_value(&ev).unwrap(),
            json!({
                "type": "finish",
                "finishReason": "stop",
                "messageMetadata": {
                    "totalUsage": { "inputTokens": 3, "outputTokens": 5, "totalTokens": 8 }
                }
            })
        );
    }

    #[test]
    fn finish_without_usage_omits_the_field() {
        let ev = UIStreamEvent::finish("stop");
        assert_eq!(
            serde_json::to_value(&ev).unwrap(),
            json!({ "type": "finish", "finishReason": "stop" })
        );
    }

    // BYTE-COMPAT PIN: `ToolInputAvailable` is the authoritative committed tool
    // call the `useChat` transport keys on. The exact camelCase field spellings —
    // `toolCallId`, `toolName`, and especially `providerExecuted` (the flag that
    // decides whether the client runs the tool or renders a server result) — are
    // load-bearing. A snake_case regression (`provider_executed`, `tool_call_id`)
    // would silently break every AI SDK client, so pin the literal wire shape.
    #[test]
    fn tool_input_available_wire_shape_pins_provider_executed() {
        let ev = UIStreamEvent::ToolInputAvailable {
            tool_call_id: "c1".into(),
            tool_name: "read".into(),
            input: json!({ "path": "x" }),
            provider_executed: true,
        };
        assert_eq!(
            serde_json::to_value(&ev).unwrap(),
            json!({
                "type": "tool-input-available",
                "toolCallId": "c1",
                "toolName": "read",
                "input": { "path": "x" },
                "providerExecuted": true,
            })
        );
    }

    // BYTE-COMPAT PIN: `ToolOutputAvailable` carries the tool result under the exact
    // `tool-output-available` tag with camelCase `toolCallId` + `output`. A
    // snake_case rename must fail this.
    #[test]
    fn tool_output_available_wire_shape() {
        let ev = UIStreamEvent::ToolOutputAvailable {
            tool_call_id: "c1".into(),
            output: json!({ "ok": true }),
        };
        assert_eq!(
            serde_json::to_value(&ev).unwrap(),
            json!({ "type": "tool-output-available", "toolCallId": "c1", "output": { "ok": true } })
        );
    }

    // BYTE-COMPAT PIN: the step-boundary frame serializes as `"finish-step"` (the
    // kebab-case rename of the `FinishStep` variant), NOT `"finish"`. The AI SDK
    // treats `finish-step` (end of one step in a multi-step turn) and `finish` (end
    // of the whole message) as distinct chunks; collapsing them would truncate the
    // stream. Pin both the positive tag and the negative (not `finish`).
    #[test]
    fn finish_step_serializes_as_finish_step_not_finish() {
        let value = serde_json::to_value(UIStreamEvent::FinishStep).unwrap();
        assert_eq!(value, json!({ "type": "finish-step" }));
        assert_ne!(
            value["type"], "finish",
            "finish-step must not collapse to finish"
        );
    }

    #[test]
    fn tool_output_error_wire_shape() {
        let ev = UIStreamEvent::ToolOutputError {
            tool_call_id: "c1".into(),
            error_text: "boom".into(),
        };
        assert_eq!(
            serde_json::to_value(&ev).unwrap(),
            json!({ "type": "tool-output-error", "toolCallId": "c1", "errorText": "boom" })
        );
    }

    #[test]
    fn error_wire_shape() {
        let ev = UIStreamEvent::error("nope");
        assert_eq!(
            serde_json::to_value(&ev).unwrap(),
            json!({ "type": "error", "errorText": "nope" })
        );
    }

    #[test]
    fn text_parts_keeps_only_text_blocks() {
        use awaken_agent_contract::agent::content::ContentBlock;
        let parts = text_parts(&[
            ContentBlock::text("hi"),
            ContentBlock::image_url("https://x/y.png"),
        ]);
        assert_eq!(parts.len(), 1);
        assert_eq!(parts[0], json!({ "type": "text", "text": "hi" }));
    }

    #[test]
    fn history_parts_preserves_only_canonical_logical_file_identity() {
        // One text plus image/document logical ids become replayable UI parts;
        // inline/remote bytes remain outside this reference-only extension.
        let parts = history_parts(&[
            ContentBlock::text("inspect"),
            ContentBlock::image_file("file_0123456789abcdef0123456789abcdef"),
            ContentBlock::document_file("file_fedcba9876543210fedcba9876543210"),
            ContentBlock::image_url("https://example.test/image.png"),
        ]);
        assert_eq!(parts.len(), 3);
        assert_eq!(parts[1]["type"], "data-awaken-file");
        assert_eq!(parts[1]["data"]["kind"], "image");
        assert_eq!(
            parts[2]["data"]["fileRef"],
            "file_fedcba9876543210fedcba9876543210"
        );
        assert!(parts.iter().all(|part| part.get("url").is_none()));
    }
}
