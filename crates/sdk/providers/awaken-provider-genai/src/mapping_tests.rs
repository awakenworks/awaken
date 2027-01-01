//! The adapter maps neutral requests onto genai types and routes on the
//! selected model binding without substituting a different model (G22).

use crate::{
    AdapterKind, GenaiExecutor, classify_error, from_genai_response, from_genai_tool_call,
    map_assistant_output, map_usage, to_genai_request, to_genai_request_for_adapter,
    to_genai_request_for_provider,
};
use awaken_agent_contract::agent::content::{
    ContentBlock, DocumentSource, SearchResultCitations, SearchResultContent,
};
use awaken_agent_contract::agent::message::Role;
use awaken_runtime_contract::llm::{AssistantOutput, ChatMessage, ChatRequest};
use awaken_runtime_contract::resolved::{ModelBinding, ToolDescriptor};
use genai::chat::{
    ChatRole as GenaiRole, ContentPart, MessageContent, PromptTokensDetails,
    ToolCall as GenaiToolCall, ToolResponse, Usage,
};

fn binding(model: &str) -> ModelBinding {
    ModelBinding::new("p", model, "b")
}

#[test]
fn maps_roles_and_tools_onto_genai_request() {
    // Cause/effect rule P1: a legacy zero-argument object schema reaches the
    // provider adapter -> the one ToolDescriptor projection adds explicit empty
    // properties before any provider request is built.
    let request = ChatRequest {
        model_binding: binding("gpt-4o-mini"),
        inference: Default::default(),
        messages: vec![
            ChatMessage {
                role: Role::System,
                content: vec![ContentBlock::text("be brief")],
            },
            ChatMessage {
                role: Role::User,
                content: vec![ContentBlock::text("hi")],
            },
            ChatMessage {
                role: Role::Assistant,
                content: vec![ContentBlock::text("ok")],
            },
        ],
        tools: vec![ToolDescriptor::pinned(
            "test",
            "search",
            "search the web",
            serde_json::json!({"type": "object"}),
        )],
    };

    let genai = to_genai_request(&request).unwrap();
    assert_eq!(genai.messages.len(), 3);
    assert!(matches!(genai.messages[0].role, GenaiRole::System));
    assert!(matches!(genai.messages[1].role, GenaiRole::User));
    assert!(matches!(genai.messages[2].role, GenaiRole::Assistant));
    assert_eq!(genai.tools.as_ref().map(|t| t.len()), Some(1));
    assert_eq!(
        genai.tools.as_ref().unwrap()[0].schema.as_ref().unwrap()["properties"],
        serde_json::json!({})
    );
}

#[test]
fn invalid_tool_schema_fails_before_provider_projection() {
    // Cause/effect rule P2: contradictory root argument type -> fail closed at
    // the neutral descriptor boundary; no provider-specific sanitizer may turn
    // it into a different callable contract.
    assert!(
        ToolDescriptor::try_pinned(
            "test",
            "broken",
            "broken",
            serde_json::json!({"type":"string"}),
        )
        .is_err()
    );
}

#[test]
fn tool_result_maps_to_a_genai_tool_message() {
    // Test design — Causes: a neutral Role::Tool row carries a correlated result.
    // Effects: provider projection emits one Tool-role message. Constraints/
    // invariants: tool results never masquerade as User input. Decision rule
    // T1: Role::Tool+ToolResult=>one GenaiRole::Tool message.
    // A tool result must become a genai *tool* message (not a user message), or a
    // strict provider rejects the multi-Step tool conversation with
    // "tool_call_ids did not have response messages". Regression for that bug.
    let request = ChatRequest {
        model_binding: binding("gpt-4o-mini"),
        inference: Default::default(),
        messages: vec![ChatMessage {
            role: Role::Tool,
            content: vec![ContentBlock::tool_result(
                "call-1",
                vec![ContentBlock::text("file body")],
            )],
        }],
        tools: Vec::new(),
    };

    let genai = to_genai_request(&request).unwrap();
    assert_eq!(genai.messages.len(), 1);
    assert!(matches!(genai.messages[0].role, GenaiRole::Tool));
}

/// Cause/effect design: C1 one assistant message requests two tools; C2 the two
/// matching neutral Tool messages are adjacent. Effects: E1 projection preserves
/// the assistant message first; E2 both results coalesce into one provider Tool
/// message with two `ToolResponse` parts, avoiding invalid same-role adjacency.
/// Decision rule A1=C1+C2=>E1+E2.
/// Constraints/invariants: coalescing preserves correlation/order and does not
/// merge across a nonadjacent or non-Tool boundary.
#[test]
fn adjacent_tool_results_coalesce_for_anthropic_message_ordering() {
    let request = ChatRequest {
        model_binding: binding("deepseek-v4-pro"),
        inference: Default::default(),
        messages: vec![
            ChatMessage {
                role: Role::Assistant,
                content: vec![
                    ContentBlock::tool_use("call-1", "bash", serde_json::json!({"command":"one"})),
                    ContentBlock::tool_use("call-2", "bash", serde_json::json!({"command":"two"})),
                ],
            },
            ChatMessage {
                role: Role::Tool,
                content: vec![ContentBlock::tool_result(
                    "call-1",
                    vec![ContentBlock::text("one complete")],
                )],
            },
            ChatMessage {
                role: Role::Tool,
                content: vec![ContentBlock::tool_result(
                    "call-2",
                    vec![ContentBlock::text("two complete")],
                )],
            },
        ],
        tools: Vec::new(),
    };

    let genai = to_genai_request(&request).unwrap();
    assert_eq!(genai.messages.len(), 2);
    assert!(matches!(genai.messages[0].role, GenaiRole::Assistant));
    assert!(matches!(genai.messages[1].role, GenaiRole::Tool));
    assert_eq!(genai.messages[1].content.parts().len(), 2);
    assert!(
        genai.messages[1]
            .content
            .parts()
            .iter()
            .all(|part| matches!(part, ContentPart::ToolResponse(_)))
    );
}

#[test]
fn reasoning_only_history_rows_are_not_replayed_as_empty_provider_messages() {
    // Cause/effect rule R1: a standalone Thinking-only synthetic history row
    // has no public answer or tool call -> omit the incomplete assistant message
    // rather than send a provider-invalid empty message. Reasoning attached to
    // a real assistant tool message is covered separately by R2 below.
    // Effects: the two complete User rows remain and no empty provider row is
    // emitted. Constraints/invariants: private reasoning alone is not replayable.
    let request = ChatRequest {
        model_binding: binding("deepseek-v4-pro"),
        inference: Default::default(),
        messages: vec![
            ChatMessage {
                role: Role::User,
                content: vec![ContentBlock::text("produce typed output")],
            },
            ChatMessage {
                role: Role::Assistant,
                content: vec![ContentBlock::thinking("internal reasoning")],
            },
            ChatMessage {
                role: Role::User,
                content: vec![ContentBlock::text("repair the typed output")],
            },
        ],
        tools: Vec::new(),
    };

    let genai = to_genai_request(&request).unwrap();
    assert_eq!(genai.messages.len(), 2);
    assert!(
        genai
            .messages
            .iter()
            .all(|message| !message.content.parts().is_empty())
    );
}

#[test]
fn assistant_reasoning_is_replayed_with_its_tool_call() {
    // Cause/effect graph and decision table: C1 assistant reasoning exists; C2
    // a typed tool call exists in the same committed Step message. E1 preserve reasoning
    // as genai ReasoningContent; E2 preserve the correlated ToolCall. R2=C1&C2
    // => E1+E2. This is the DeepSeek OpenAI-compatible continuation contract:
    // dropping E1 makes the tool-result follow-up fail or lose its reasoning
    // context, while dropping E2 detaches the subsequent tool response.
    // Constraints/invariants: reasoning and ToolUse remain in the same ordered
    // assistant row and retain their correlation through provider projection.
    let request = ChatRequest {
        model_binding: binding("deepseek-v4-pro"),
        inference: Default::default(),
        messages: vec![ChatMessage {
            role: Role::Assistant,
            content: vec![
                ContentBlock::thinking("select the deterministic fixture"),
                ContentBlock::tool_use(
                    "call-1",
                    "read_fixture",
                    serde_json::json!({"id":"compat"}),
                ),
            ],
        }],
        tools: Vec::new(),
    };

    let genai = to_genai_request(&request).unwrap();
    let parts = genai.messages[0].content.parts();
    assert!(
        parts
            .iter()
            .any(|part| matches!(part, ContentPart::ReasoningContent(text) if text == "select the deterministic fixture")),
        "R2/E1"
    );
    assert!(
        parts
            .iter()
            .any(|part| matches!(part, ContentPart::ToolCall(call) if call.call_id == "call-1")),
        "R2/E2"
    );
}

#[test]
fn deepseek_tool_history_retains_explicit_empty_reasoning() {
    // Cause/effect table: D1 exact DeepSeek + OpenAI dialect + advertised tools
    // + replayable assistant without Thinking -> one empty reasoning field.
    // D2 existing reasoning (empty, whitespace, or nonempty) -> byte-exact once.
    // D3 another/unknown provider, another dialect, or no tools -> unchanged.
    // D4 text-only assistant and tool-call assistant both obey D1-D3; User and
    // Tool rows never acquire reasoning. Missing and empty are wire-distinct:
    // the live synthetic-history probe returned HTTP 400 vs 200 respectively.
    // This projection does not alter stored history, routing, or tool arguments.
    for provider in [Some("deepseek"), Some("compatible"), None] {
        for adapter in [AdapterKind::OpenAI, AdapterKind::Anthropic] {
            for with_tools in [false, true] {
                for reasoning in [
                    None,
                    Some(""),
                    Some(" \n"),
                    Some("synthetic fixture reasoning"),
                ] {
                    for with_call in [false, true] {
                        // Anthropic independently requires a signature; using a
                        // valid synthetic pair keeps D3 about unchanged projection.
                        let mut content = reasoning
                            .map(|text| {
                                ContentBlock::signed_thinking(
                                    text,
                                    Some("fixture-signature".into()),
                                )
                            })
                            .into_iter()
                            .collect::<Vec<_>>();
                        content.push(if with_call {
                            ContentBlock::tool_use("call-1", "read_fixture", serde_json::json!({}))
                        } else {
                            ContentBlock::text("synthetic answer")
                        });
                        let request = ChatRequest {
                            model_binding: binding("deepseek-v4-pro"),
                            inference: Default::default(),
                            messages: vec![
                                ChatMessage {
                                    role: Role::User,
                                    content: vec![ContentBlock::text("read status")],
                                },
                                ChatMessage {
                                    role: Role::Assistant,
                                    content,
                                },
                                ChatMessage {
                                    role: Role::Tool,
                                    content: vec![ContentBlock::tool_result(
                                        "call-1",
                                        vec![ContentBlock::text("ready")],
                                    )],
                                },
                            ],
                            tools: if with_tools {
                                vec![ToolDescriptor::pinned(
                                    "fixture",
                                    "read_fixture",
                                    "Read synthetic status",
                                    serde_json::json!({"type":"object"}),
                                )]
                            } else {
                                Vec::new()
                            },
                        };
                        let projected = match provider {
                            Some(provider) => {
                                to_genai_request_for_provider(&request, provider, adapter)
                            }
                            None => to_genai_request_for_adapter(&request, adapter),
                        }
                        .unwrap();
                        let required = provider == Some("deepseek")
                            && adapter == AdapterKind::OpenAI
                            && with_tools;
                        let expected = reasoning.or(required.then_some(""));
                        assert_eq!(projected.messages.len(), 3);
                        assert_eq!(
                            projected.messages[1]
                                .content
                                .joined_reasoning_content()
                                .as_deref(),
                            expected,
                            "provider={provider:?}, adapter={adapter:?}, tools={with_tools}, call={with_call}, present={}",
                            reasoning.is_some()
                        );
                        let count = projected.messages[1]
                            .content
                            .parts()
                            .iter()
                            .filter(|part| matches!(part, ContentPart::ReasoningContent(_)))
                            .count();
                        assert_eq!(count, usize::from(expected.is_some()));
                        assert!(
                            projected.messages[0]
                                .content
                                .joined_reasoning_content()
                                .is_none()
                        );
                        assert!(
                            projected.messages[2]
                                .content
                                .joined_reasoning_content()
                                .is_none()
                        );
                        if with_call {
                            assert!(projected.messages[1].content.parts().iter().any(|part| matches!(part,
                                ContentPart::ToolCall(call) if call.call_id == "call-1" && call.fn_arguments == serde_json::json!({}))));
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn anthropic_signed_thinking_round_trip_preserves_order_and_signature() {
    // Cause/effect graph: C1 an Anthropic assistant message contains signed thinking;
    // C2 text, another signed thinking block, and a typed tool call follow it;
    // C3 genai also supplies its legacy aggregate reasoning scalar. Effects: E1
    // map exactly one ordered neutral message with no scalar duplicate; E2 replay
    // the same ordered Thinking/Text/Thinking/ToolCall parts on the Anthropic
    // dialect; E3 keep each signature bound to its own thinking text. Constraint:
    // OpenAI reasoning uses the existing scalar ReasoningContent path and is
    // covered by the adjacent test.
    //
    // | Rule | C1 | C2 | C3 | Dialect   | Effects    |
    // | R1   | Y  | Y  | Y  | Anthropic | E1+E2+E3 |
    let provider = MessageContent::from_parts(vec![
        ContentPart::ThoughtSignature("opaque-proof".into()),
        ContentPart::ReasoningContent("select the fixture".into()),
        ContentPart::Text("checking".into()),
        ContentPart::ThoughtSignature("opaque-proof-2".into()),
        ContentPart::ReasoningContent("verify arguments".into()),
        ContentPart::ToolCall(GenaiToolCall {
            call_id: "call-1".into(),
            fn_name: "read_fixture".into(),
            fn_arguments: serde_json::json!({"id":"compat"}),
            thought_signatures: None,
        }),
    ]);
    let model = genai::ModelIden::new(genai::adapter::AdapterKind::Anthropic, "deepseek-v4-pro");
    let neutral = from_genai_response(genai::chat::ChatResponse {
        content: provider,
        reasoning_content: Some("select the fixture\nverify arguments".into()),
        model_iden: model.clone(),
        provider_model_iden: model,
        stop_reason: Some(genai::chat::StopReason::ToolCall("tool_use".into())),
        usage: Usage::default(),
        captured_raw_body: None,
        response_id: None,
    })
    .expect("known provider stop reason maps")
    .output;
    assert_eq!(neutral.blocks.len(), 4, "R1/E1 no scalar duplicate");
    assert!(
        matches!(
            &neutral.blocks[0],
            ContentBlock::Thinking { text, signature }
                if text == "select the fixture" && signature.as_deref() == Some("opaque-proof")
        ),
        "R1/E1+E3"
    );
    assert_eq!(neutral.blocks[1], ContentBlock::text("checking"), "R1/E1");
    assert!(
        matches!(
            &neutral.blocks[2],
            ContentBlock::Thinking { text, signature }
                if text == "verify arguments" && signature.as_deref() == Some("opaque-proof-2")
        ),
        "R1/E1+E3"
    );
    assert!(
        matches!(neutral.blocks[3], ContentBlock::ToolUse { .. }),
        "R1/E1"
    );

    let request = ChatRequest {
        model_binding: binding("deepseek-v4-pro"),
        inference: Default::default(),
        messages: vec![ChatMessage {
            role: Role::Assistant,
            content: neutral.blocks,
        }],
        tools: Vec::new(),
    };
    let replayed = to_genai_request_for_adapter(&request, AdapterKind::Anthropic).unwrap();
    let parts = replayed.messages[0].content.parts();
    assert!(
        matches!(&parts[0], ContentPart::ThoughtSignature(signature) if signature == "opaque-proof"),
        "R1/E2+E3"
    );
    assert!(
        matches!(&parts[1], ContentPart::ReasoningContent(reasoning) if reasoning == "select the fixture"),
        "R1/E2+E3"
    );
    assert!(
        matches!(&parts[2], ContentPart::Text(text) if text == "checking"),
        "R1/E2"
    );
    assert!(
        matches!(&parts[3], ContentPart::ThoughtSignature(signature) if signature == "opaque-proof-2"),
        "R1/E2+E3"
    );
    assert!(
        matches!(&parts[4], ContentPart::ReasoningContent(reasoning) if reasoning == "verify arguments"),
        "R1/E2+E3"
    );
    assert!(
        matches!(&parts[5], ContentPart::ToolCall(call) if call.call_id == "call-1"),
        "R1/E2"
    );
}

#[test]
fn anthropic_replay_drops_unsigned_thinking_without_poisoning_valid_pairs() {
    // Cause: a provider handoff leaves one unsigned reasoning block beside a
    // valid Anthropic signed block. Effect: only the replayable pair reaches
    // genai, so its global signature/reasoning cardinality check cannot discard
    // the valid continuation metadata.
    let request = ChatRequest {
        model_binding: binding("deepseek-v4-pro"),
        inference: Default::default(),
        messages: vec![ChatMessage {
            role: Role::Assistant,
            content: vec![
                ContentBlock::thinking("unsigned handoff reasoning"),
                ContentBlock::signed_thinking("replayable reasoning", Some("opaque-proof".into())),
                ContentBlock::tool_use("call-1", "read_fixture", serde_json::json!({})),
            ],
        }],
        tools: Vec::new(),
    };

    let replayed = to_genai_request_for_adapter(&request, AdapterKind::Anthropic).unwrap();
    let parts = replayed.messages[0].content.parts();
    assert_eq!(parts.len(), 3);
    assert!(
        matches!(&parts[0], ContentPart::ThoughtSignature(signature) if signature == "opaque-proof")
    );
    assert!(
        matches!(&parts[1], ContentPart::ReasoningContent(reasoning) if reasoning == "replayable reasoning")
    );
    assert!(matches!(&parts[2], ContentPart::ToolCall(call) if call.call_id == "call-1"));
}

#[test]
fn image_block_maps_to_a_binary_part() {
    let request = ChatRequest {
        model_binding: binding("gpt-4o-mini"),
        inference: Default::default(),
        messages: vec![ChatMessage {
            role: Role::User,
            content: vec![
                ContentBlock::text("what is this?"),
                ContentBlock::image_base64("image/png", "iVBORw0KGgo="),
            ],
        }],
        tools: Vec::new(),
    };

    let genai = to_genai_request(&request).unwrap();
    let content = &genai.messages[0].content;
    assert!(content.contains_text(), "the text block survives");
    assert!(content.contains_binary(), "the image maps to a binary part");
    let binaries = content.binaries();
    assert_eq!(binaries.len(), 1);
    assert_eq!(binaries[0].content_type, "image/png");
}

#[test]
fn anthropic_documents_and_rich_tool_results_preserve_typed_parts() {
    // Cause/effect graph: C1 the selected dialect is Anthropic; C2 a user
    // document has an Anthropic-native text source plus title/context; C3 a
    // correlated tool result contains text, image, document, and search-result
    // blocks; C4 the result is an error. Effects: E1 retain the document's exact
    // typed source and metadata; E2 retain every nested block in order without
    // flattening it to text; E3 retain correlation and error state. Constraint:
    // these raw custom parts are emitted only on the explicit Anthropic dialect;
    // the neutral ContentBlock remains the source of truth.
    //
    // | Rule | C1 | C2 | C3 | C4 | Effects    |
    // | R1   | Y  | Y  | Y  | Y  | E1+E2+E3 |
    let request = ChatRequest {
        model_binding: binding("claude-sonnet-4"),
        inference: Default::default(),
        messages: vec![
            ChatMessage {
                role: Role::User,
                content: vec![ContentBlock::Document {
                    source: DocumentSource::Text {
                        media_type: "text/plain".into(),
                        data: "managed document".into(),
                    },
                    title: Some("fixture".into()),
                    context: Some("test context".into()),
                }],
            },
            ChatMessage {
                role: Role::Assistant,
                content: vec![ContentBlock::tool_use(
                    "call-1",
                    "read_fixture",
                    serde_json::json!({"id":"fixture"}),
                )],
            },
            ChatMessage {
                role: Role::Tool,
                content: vec![ContentBlock::tool_result_with_error(
                    "call-1",
                    vec![
                        ContentBlock::text("tool text"),
                        ContentBlock::image_base64("image/png", "iVBORw0KGgo="),
                        ContentBlock::Document {
                            source: DocumentSource::Url {
                                url: "https://example.test/report.pdf".into(),
                            },
                            title: Some("report".into()),
                            context: None,
                        },
                        ContentBlock::SearchResult {
                            source: "https://example.test/result".into(),
                            title: "Result".into(),
                            content: vec![SearchResultContent::text("answer")],
                            citations: SearchResultCitations { enabled: true },
                        },
                    ],
                    true,
                )],
            },
        ],
        tools: Vec::new(),
    };

    let genai = to_genai_request_for_adapter(&request, AdapterKind::Anthropic).unwrap();
    let ContentPart::Custom(document) = &genai.messages[0].content.parts()[0] else {
        panic!("R1/E1: Anthropic document must remain a typed custom part");
    };
    assert_eq!(
        document.data(),
        &serde_json::json!({
            "type": "document",
            "source": {
                "type": "text",
                "media_type": "text/plain",
                "data": "managed document",
            },
            "title": "fixture",
            "context": "test context",
        }),
        "R1/E1"
    );

    let ContentPart::Custom(tool_result) = &genai.messages[2].content.parts()[0] else {
        panic!("R1/E2: Anthropic tool result must remain a typed custom part");
    };
    assert_eq!(tool_result.data()["type"], "tool_result", "R1/E2");
    assert_eq!(tool_result.data()["tool_use_id"], "call-1", "R1/E3");
    assert_eq!(tool_result.data()["is_error"], true, "R1/E3");
    assert_eq!(
        tool_result.data()["content"]
            .as_array()
            .expect("R1/E2 typed content")
            .iter()
            .map(|part| part["type"].as_str().expect("R1/E2 block type"))
            .collect::<Vec<_>>(),
        vec!["text", "image", "document", "search_result"],
        "R1/E2 preserves order and block kinds"
    );
    assert_eq!(
        tool_result.data()["content"][1]["source"]["media_type"],
        "image/png",
        "R1/E2 image source"
    );
    assert_eq!(
        tool_result.data()["content"][2]["source"]["url"],
        "https://example.test/report.pdf",
        "R1/E2 document source"
    );
    assert_eq!(
        tool_result.data()["content"][3]["citations"]["enabled"],
        true,
        "R1/E2 search citations"
    );
}

#[test]
fn anthropic_tool_results_reject_non_wire_nested_blocks() {
    // Cause/effect decision table for the fail-closed branch: C1 is a redacted
    // or thinking block; C2 is a nested tool-use/result protocol block. E1 is an
    // InvalidRequest before provider I/O. R1=C1,!C2 -> E1; R2=!C1,C2 -> E1.
    // These blocks have no legal Anthropic tool_result content representation,
    // so silently dropping or flattening either class would change semantics.
    for forbidden in [
        ContentBlock::Redacted,
        ContentBlock::thinking("private"),
        ContentBlock::tool_use("nested", "tool", serde_json::json!({})),
        ContentBlock::tool_result("nested", vec![ContentBlock::text("result")]),
    ] {
        let request = ChatRequest {
            model_binding: binding("claude-sonnet-4"),
            inference: Default::default(),
            messages: vec![ChatMessage {
                role: Role::Tool,
                content: vec![ContentBlock::tool_result("call-1", vec![forbidden])],
            }],
            tools: Vec::new(),
        };

        assert!(
            to_genai_request_for_adapter(&request, AdapterKind::Anthropic).is_err(),
            "R1/R2/E1"
        );
    }
}

#[test]
fn omits_tools_when_none_are_visible() {
    let request = ChatRequest {
        model_binding: binding("m"),
        inference: Default::default(),
        messages: vec![ChatMessage {
            role: Role::User,
            content: vec![ContentBlock::text("hi")],
        }],
        tools: Vec::new(),
    };
    assert!(to_genai_request(&request).unwrap().tools.is_none());
}

#[test]
fn maps_genai_tool_call_back_to_neutral() {
    // G1 object -> preserve; G2 exactly one encoded object -> decode; G3 parsed
    // non-object / G4 malformed or twice-encoded JSON -> preserve for the
    // canonical schema boundary, never invent arguments. Cross both existing
    // captured-response and fallback mappers (G5), including Unicode/escapes.
    // The separate SSE test owns raw incremental G6: normalization must not
    // swallow the last fragment when the cumulative string becomes valid JSON.
    let object = serde_json::json!({"expr": "中文 \"quoted\" 😀", "nested": {"n": 2}});
    let encoded = serde_json::Value::String(object.to_string());
    for (rule, input, expected) in [
        ("G1", object.clone(), object.clone()),
        ("G2", encoded.clone(), object),
        (
            "G3 array",
            serde_json::json!("[1]"),
            serde_json::json!("[1]"),
        ),
        (
            "G3 null",
            serde_json::json!("null"),
            serde_json::json!("null"),
        ),
        (
            "G3 number",
            serde_json::json!("42"),
            serde_json::json!("42"),
        ),
        ("G4 empty", serde_json::json!(""), serde_json::json!("")),
        (
            "G4 whitespace",
            serde_json::json!("   "),
            serde_json::json!("   "),
        ),
        (
            "G4 malformed",
            serde_json::json!("{broken"),
            serde_json::json!("{broken"),
        ),
        (
            "G4 nested",
            serde_json::json!(encoded.to_string()),
            serde_json::json!(encoded.to_string()),
        ),
    ] {
        let call = GenaiToolCall {
            call_id: "c9".into(),
            fn_name: "calc".into(),
            fn_arguments: input,
            thought_signatures: None,
        };
        let fallback = from_genai_tool_call(&call);
        let content = MessageContent::from_tool_calls(vec![call]);
        let captured = map_assistant_output(&content).tool_calls();
        assert_eq!(captured, vec![fallback.clone()], "{rule}/G5");
        assert_eq!(fallback.call_id, "c9", "{rule}");
        assert_eq!(fallback.tool_id, "calc", "{rule}");
        assert_eq!(fallback.arguments, expected, "{rule}");
    }
}

#[test]
fn text_content_maps_to_text_output() {
    let content = MessageContent::from_text("hello world");
    assert_eq!(
        map_assistant_output(&content),
        AssistantOutput::text("hello world".to_string())
    );
}

#[test]
fn tool_call_content_maps_to_tool_calls_output() {
    let content = MessageContent::from_tool_calls(vec![GenaiToolCall {
        call_id: "c1".to_string(),
        fn_name: "search".to_string(),
        fn_arguments: serde_json::json!({"q": "rust"}),
        thought_signatures: None,
    }]);
    let calls = map_assistant_output(&content).tool_calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].tool_id, "search");
}

#[test]
fn non_streaming_reasoning_precedes_the_public_answer() {
    // Cause/effect rule R3: a non-streaming SDK response carries private
    // reasoning separately from public content -> commit one leading Thinking
    // block and retain the public text. This must match the streaming terminal
    // shape so execution behavior does not depend on transport selection.
    let model = genai::ModelIden::new(genai::adapter::AdapterKind::OpenAI, "deepseek-v4-pro");
    let response = genai::chat::ChatResponse {
        content: MessageContent::from_text("final answer"),
        reasoning_content: Some("private reasoning".into()),
        model_iden: model.clone(),
        provider_model_iden: model,
        stop_reason: Some(genai::chat::StopReason::Completed("stop".into())),
        usage: Usage::default(),
        captured_raw_body: None,
        response_id: None,
    };

    let mapped = from_genai_response(response).expect("known provider stop reason maps");
    assert!(
        matches!(
            mapped.output.blocks.first(),
            Some(ContentBlock::Thinking { text, .. }) if text == "private reasoning"
        ),
        "R3/private reasoning"
    );
    assert_eq!(
        mapped.output.text_content(),
        "final answer",
        "R3/public text"
    );
}

#[test]
fn usage_maps_and_clamps_missing_or_negative_to_zero() {
    let usage = Usage {
        prompt_tokens: Some(10),
        completion_tokens: Some(20),
        ..Default::default()
    };
    let mapped = map_usage(&usage);
    assert_eq!(mapped.prompt_tokens, 10);
    assert_eq!(mapped.completion_tokens, 20);

    // Absent counts clamp to zero rather than panicking.
    let zero = map_usage(&Usage::default());
    assert_eq!(zero.prompt_tokens, 0);
    assert_eq!(zero.completion_tokens, 0);
}

#[test]
fn executor_constructors_are_available() {
    let _ = GenaiExecutor::from_materialized_endpoint(
        AdapterKind::OpenAI,
        "https://api.openai.com/v1",
        "explicit-test-key",
    )
    .expect("explicit client construction");
}

#[test]
fn retryable_provider_errors_classify_and_are_retryable() {
    for (msg, code) in [
        ("429 Too Many Requests", "rate_limited"),
        ("rate limit exceeded", "rate_limited"),
        ("model is Overloaded", "overloaded"),
        ("503 Service Unavailable", "overloaded"),
        ("request timed out", "timeout"),
        ("connection reset by peer", "provider_error"),
        ("500 Internal Server Error", "provider_error"),
        // An unclassified message defaults to a retryable provider error.
        ("wire fell out of the socket", "provider_error"),
    ] {
        let err = classify_error(msg);
        assert_eq!(err.code(), code, "{msg:?}");
        assert!(err.is_retryable(), "{msg:?} should be retryable");
    }
}

#[test]
fn permanent_provider_errors_classify_and_are_not_retryable() {
    // Test design — Causes: provider text identifies authentication, context
    // overflow, missing model, invalid request, or content policy. Effects:
    // each partition maps to its stable neutral code and retryable=false.
    // Constraints/invariants: permanent caller/policy failures never enter the
    // transparent retry loop. Decision rationale: one representative phrase
    // for every permanent class plus numeric/phrase aliases at its boundaries.
    for (msg, code) in [
        ("invalid api key", "unauthorized"),
        ("401 Unauthorized", "unauthorized"),
        ("context length exceeded", "context_overflow"),
        (
            "prompt is too long: 250000 tokens > 200000 maximum",
            "context_overflow",
        ),
        (
            "400 maximum context length is 128000 tokens, please reduce the length",
            "context_overflow",
        ),
        ("404 model not found", "model_not_found"),
        ("400 Bad Request: invalid request body", "invalid_request"),
        ("request blocked by content filter", "content_filtered"),
    ] {
        let err = classify_error(msg);
        assert_eq!(err.code(), code, "{msg:?}");
        assert!(!err.is_retryable(), "{msg:?} should be permanent");
    }
}

#[test]
fn assistant_tool_use_block_maps_to_a_genai_tool_call() {
    // Test design — Causes: an Assistant row replays one typed ToolUse block.
    // Effects: projection emits one provider ToolCall with exact id/name/JSON.
    // Constraints/invariants: the prior call remains Assistant-owned and cannot
    // be dropped or recast as result input. Decision rule T2: typed ToolUse=>
    // one exact provider ToolCall.
    // An assistant message replaying a prior tool request (a ToolUse block) must map
    // to a genai ToolCall part, or a multi-Step tool conversation loses the model's
    // own call and a strict provider rejects the follow-up tool result.
    let request = ChatRequest {
        model_binding: binding("gpt-4o-mini"),
        inference: Default::default(),
        messages: vec![ChatMessage {
            role: Role::Assistant,
            content: vec![ContentBlock::tool_use(
                "call-7",
                "search",
                serde_json::json!({"q": "rust"}),
            )],
        }],
        tools: Vec::new(),
    };
    let genai = to_genai_request(&request).unwrap();
    let content = &genai.messages[0].content;
    assert!(
        content.contains_tool_call(),
        "the tool_use maps to a tool call"
    );
    let calls = content.tool_calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].call_id, "call-7");
    assert_eq!(calls[0].fn_name, "search");
    assert_eq!(calls[0].fn_arguments, serde_json::json!({"q": "rust"}));
}

#[test]
fn image_url_infers_content_type_from_extension() {
    // A neutral image URL carries no media type; the adapter infers a concrete MIME
    // from the extension (case-insensitively) so the provider gets a usable type,
    // falling back to the generic `image/*` for an unknown or extension-less URL.
    for (url, expected) in [
        ("https://x.test/a.png", "image/png"),
        ("https://x.test/a.PNG", "image/png"),
        ("https://x.test/a.jpg", "image/jpeg"),
        ("https://x.test/a.jpeg", "image/jpeg"),
        ("https://x.test/a.gif", "image/gif"),
        ("https://x.test/a.webp", "image/webp"),
        ("https://x.test/a.bmp", "image/*"),
        ("https://x.test/no-extension", "image/*"),
    ] {
        let request = ChatRequest {
            model_binding: binding("m"),
            inference: Default::default(),
            messages: vec![ChatMessage {
                role: Role::User,
                content: vec![ContentBlock::image_url(url)],
            }],
            tools: Vec::new(),
        };
        let genai = to_genai_request(&request).unwrap();
        let binaries = genai.messages[0].content.binaries();
        assert_eq!(binaries.len(), 1, "{url}");
        assert_eq!(binaries[0].content_type, expected, "{url}");
    }
}

#[test]
fn usage_maps_prompt_cache_breakdown_when_present() {
    // Anthropic reports cache_read / cache_creation inside prompt_tokens_details;
    // the adapter surfaces both so cost accounting sees the cache split.
    let usage = Usage {
        prompt_tokens: Some(100),
        completion_tokens: Some(40),
        prompt_tokens_details: Some(PromptTokensDetails {
            cached_tokens: Some(70),
            cache_creation_tokens: Some(12),
            ..Default::default()
        }),
        ..Default::default()
    };
    let mapped = map_usage(&usage);
    assert_eq!(mapped.prompt_tokens, 100);
    assert_eq!(mapped.completion_tokens, 40);
    assert_eq!(mapped.cache_read_tokens, 70);
    assert_eq!(mapped.cache_creation_tokens, 12);

    // No details → the cache split is zero, not an error.
    let plain = map_usage(&Usage {
        prompt_tokens: Some(5),
        ..Default::default()
    });
    assert_eq!(plain.cache_read_tokens, 0);
    assert_eq!(plain.cache_creation_tokens, 0);
}

#[test]
fn usage_clamps_negative_counts_to_zero() {
    // A stray negative count (the field is a signed i32) clamps to zero rather
    // than wrapping to a huge u64.
    let usage = Usage {
        prompt_tokens: Some(-5),
        completion_tokens: Some(-1),
        prompt_tokens_details: Some(PromptTokensDetails {
            cached_tokens: Some(-3),
            cache_creation_tokens: Some(-2),
            ..Default::default()
        }),
        ..Default::default()
    };
    let mapped = map_usage(&usage);
    assert_eq!(mapped.prompt_tokens, 0);
    assert_eq!(mapped.completion_tokens, 0);
    assert_eq!(mapped.cache_read_tokens, 0);
    assert_eq!(mapped.cache_creation_tokens, 0);
}

#[test]
fn assistant_output_preserves_order_and_drops_non_content_parts() {
    // The doc contract: text and tool requests keep their interleaved order, and
    // provider parts with no neutral equivalent (a tool response) are dropped.
    let content = MessageContent::from_parts(vec![
        ContentPart::Text("first".to_string()),
        ContentPart::ToolCall(GenaiToolCall {
            call_id: "c1".to_string(),
            fn_name: "search".to_string(),
            fn_arguments: serde_json::json!({}),
            thought_signatures: None,
        }),
        ContentPart::Text("second".to_string()),
        // A tool response has no neutral assistant-output equivalent → dropped.
        ContentPart::ToolResponse(ToolResponse::new("c1", "ignored")),
    ]);
    let output = map_assistant_output(&content);
    assert_eq!(output.blocks.len(), 3, "the tool response is dropped");
    assert_eq!(output.blocks[0], ContentBlock::text("first"));
    assert!(matches!(output.blocks[1], ContentBlock::ToolUse { .. }));
    assert_eq!(output.blocks[2], ContentBlock::text("second"));
}

#[test]
fn classify_error_numeric_status_and_precedence_boundaries() {
    // Test design — Causes: numeric 413/422/529/408/504 responses, a 400 with
    // stronger content-policy evidence, or empty provider text. Effects: each
    // maps to overflow/invalid/overloaded/timeout/content-filtered/default
    // provider error respectively. Constraints/invariants: semantic policy
    // evidence takes precedence over generic 400, while unmatched text remains
    // retryable provider_error. Decision rationale: these rows cover numeric
    // boundaries and precedence gaps left by the phrase-equivalence tests.
    for (msg, code) in [
        // 413 (payload too large) is deliberately an overflow, not a rate limit.
        ("413 Request Entity Too Large", "context_overflow"),
        ("422 Unprocessable Entity", "invalid_request"),
        ("529 site is overloaded", "overloaded"),
        ("408 Request Timeout", "timeout"),
        ("504 Gateway Timeout", "timeout"),
        // Content-filter is checked first: a 400 that is really a policy block must
        // classify as content_filtered, not the generic invalid_request bucket.
        ("400 request blocked by content policy", "content_filtered"),
        // An empty message has nothing to match → the retryable provider default.
        ("", "provider_error"),
    ] {
        assert_eq!(classify_error(msg).code(), code, "{msg:?}");
    }
}

#[test]
fn genai_stop_reasons_map_onto_neutral_stop_reasons() {
    // Test design — Causes: every known SDK stop-reason class plus Other is
    // projected. Effects: known classes map exactly and Other is rejected.
    // Constraints/invariants: unknown provider reasons cannot be guessed into a
    // terminal class. Decision rules S1-S5 enumerate the known partition; S6 is
    // the fail-closed unknown fallback below.
    use crate::map_stop_reason;
    use awaken_runtime_contract::llm::StopReason;
    use genai::chat::StopReason as GenaiStopReason;

    let cases = [
        (
            GenaiStopReason::Completed("end_turn".to_string()),
            StopReason::NaturalEnd,
        ),
        (
            GenaiStopReason::MaxTokens("max_tokens".to_string()),
            StopReason::MaxTokens,
        ),
        (
            GenaiStopReason::ToolCall("tool_use".to_string()),
            StopReason::ToolUse,
        ),
        (
            GenaiStopReason::StopSequence("stop_sequence".to_string()),
            StopReason::StopSequence,
        ),
        (
            GenaiStopReason::ContentFilter("SAFETY".to_string()),
            StopReason::ContentFilter,
        ),
    ];
    for (genai_reason, expected) in cases {
        assert_eq!(
            map_stop_reason(&genai_reason).expect("S1-S5: known stop reason"),
            expected
        );
    }
    let error = map_stop_reason(&GenaiStopReason::Other("load".to_string()))
        .expect_err("S6: unclassified stop reason fails closed");
    assert_eq!(error.code(), "provider_error", "S6");
    assert!(error.is_retryable(), "S6");
}

#[test]
fn anthropic_routes_pin_ephemeral_cache_breakpoints_on_stable_tool_and_system_prefixes() {
    use awaken_runtime_contract::resolved::TOOL_SEARCH_ID;
    use genai::chat::CacheControl;

    let td = |id: &str| {
        ToolDescriptor::pinned(
            "test",
            id,
            format!("desc {id}"),
            serde_json::json!({"type": "object"}),
        )
    };

    // Deferred catalog with a newly revealed tool appended after `tool_search`,
    // two leading static system prompts, and a trailing final-step system prompt.
    let request = ChatRequest {
        model_binding: binding("claude-sonnet-4-5"),
        inference: Default::default(),
        messages: vec![
            ChatMessage {
                role: Role::System,
                content: vec![ContentBlock::text("You are an assistant.")],
            },
            ChatMessage {
                role: Role::System,
                content: vec![ContentBlock::text("On-demand tool names: create_issue.")],
            },
            ChatMessage {
                role: Role::User,
                content: vec![ContentBlock::text("help")],
            },
            ChatMessage {
                role: Role::System,
                content: vec![ContentBlock::text("This is the final inference step.")],
            },
        ],
        tools: vec![td("read"), td(TOOL_SEARCH_ID), td("create_issue")],
    };

    let anthropic = to_genai_request_for_adapter(&request, AdapterKind::Anthropic).unwrap();
    let tools = anthropic.tools.as_ref().unwrap();
    // Breakpoint 1 stays pinned on `tool_search` (index 1), not the appended revealed tool.
    assert_eq!(tools[0].cache_control, None);
    assert_eq!(tools[1].cache_control, Some(CacheControl::Ephemeral));
    assert_eq!(tools[2].cache_control, None);
    // Breakpoint 2 sits on the last leading system prompt (index 1), never on the trailing final-step system prompt.
    assert!(anthropic.messages[0].options.is_none());
    assert_eq!(
        anthropic.messages[1]
            .options
            .as_ref()
            .and_then(|o| o.cache_control.clone()),
        Some(CacheControl::Ephemeral)
    );
    assert!(anthropic.messages[2].options.is_none());
    assert!(anthropic.messages[3].options.is_none());

    // Eager-only catalog marks the last tool.
    let eager_req = ChatRequest {
        tools: vec![td("read"), td("write")],
        ..request.clone()
    };
    let eager = to_genai_request_for_adapter(&eager_req, AdapterKind::Anthropic).unwrap();
    let eager_tools = eager.tools.as_ref().unwrap();
    assert_eq!(eager_tools[0].cache_control, None);
    assert_eq!(eager_tools[1].cache_control, Some(CacheControl::Ephemeral));

    // Non-Anthropic adapters do not receive Anthropic cache breakpoints.
    let openai = to_genai_request_for_adapter(&request, AdapterKind::OpenAI).unwrap();
    assert!(
        openai
            .tools
            .as_ref()
            .unwrap()
            .iter()
            .all(|tool| tool.cache_control.is_none())
    );
    assert!(openai.messages.iter().all(|msg| msg.options.is_none()));

    // Requests with no tools and no leading system prompt (e.g. credential probe) stay untouched.
    let probe = ChatRequest {
        model_binding: binding("claude-sonnet-4-5"),
        inference: Default::default(),
        messages: vec![ChatMessage {
            role: Role::User,
            content: vec![ContentBlock::text("ping")],
        }],
        tools: Vec::new(),
    };
    let mapped_probe = to_genai_request_for_adapter(&probe, AdapterKind::Anthropic).unwrap();
    assert!(mapped_probe.tools.is_none());
    assert!(mapped_probe.messages[0].options.is_none());
}
