// @formal surface obligation=compaction.trigger_is_total
// @formal reason: Deterministic CJK-aware, full-content-block token estimation shared by full compaction and micro-compaction.
//! Unified deterministic token estimator for compaction triggers.
//!
//! Uses a quarter-token scale (matching `awaken-ext-builtin-tools`'s
//! `EstimatedTokenBudget`):
//! - 4 ASCII scalars = 1 token (`1` quarter per ASCII char)
//! - 1 non-ASCII scalar (CJK, emoji, etc.) = 1 token (`4` quarters per char)
//!
//! Both full compaction and micro-compaction consume these exact functions so
//! total estimation and reclaimed-token subtraction share one unit scale.

use std::collections::BTreeMap;

use awaken_agent_contract::agent::content::{ContentBlock, DocumentSource};
use awaken_agent_contract::agent::message::{Message, Role};
use serde_json::Value;

/// A full-size image costs about 1600×1600/750 ≈ 3400 tokens on the provider
/// published scale. Round up to 4000 tokens (16,000 quarters) because this also
/// drives the compaction trigger.
pub(crate) const IMAGE_ESTIMATE_CHARS: usize = 4_000 * 4;

/// Binary/referenced documents whose text is not inline cost the same flat
/// estimate as an image (4,000 tokens = 16,000 quarters) without counting raw
/// base64 noise.
const DOCUMENT_ESTIMATE_QUARTERS: usize = 4_000 * 4;

/// Count quarter-tokens in `text` (1 per ASCII char, 4 per non-ASCII char).
#[must_use]
pub(crate) fn estimate_text_quarters(text: &str) -> usize {
    let mut quarters = 0usize;
    for ch in text.chars() {
        quarters = quarters.saturating_add(if ch.is_ascii() { 1 } else { 4 });
    }
    quarters
}

/// Estimate quarter-tokens for a JSON value without allocating a serialized
/// string, so large `ToolUse.input` payloads (`write`, `edit`, etc.) are
/// accounted for accurately.
#[must_use]
pub(crate) fn estimate_json_quarters(value: &Value) -> usize {
    match value {
        Value::Null => 4,
        Value::Bool(true) => 4,
        Value::Bool(false) => 5,
        Value::Number(n) => n.to_string().len(),
        Value::String(s) => estimate_text_quarters(s).saturating_add(2),
        Value::Array(items) => {
            let mut total = 2usize;
            for (idx, item) in items.iter().enumerate() {
                if idx > 0 {
                    total = total.saturating_add(1);
                }
                total = total.saturating_add(estimate_json_quarters(item));
            }
            total
        }
        Value::Object(map) => {
            let mut total = 2usize;
            for (idx, (key, val)) in map.iter().enumerate() {
                if idx > 0 {
                    total = total.saturating_add(1);
                }
                total = total
                    .saturating_add(estimate_text_quarters(key))
                    .saturating_add(3)
                    .saturating_add(estimate_json_quarters(val));
            }
            total
        }
    }
}

fn estimate_block_quarters(
    block: &ContentBlock,
    prunes: Option<&BTreeMap<String, String>>,
) -> usize {
    match block {
        ContentBlock::Text { text } => estimate_text_quarters(text),
        ContentBlock::Image { .. } => IMAGE_ESTIMATE_CHARS,
        ContentBlock::Document {
            source,
            title,
            context,
        } => {
            let mut total = 0usize;
            if let Some(title) = title {
                total = total.saturating_add(estimate_text_quarters(title));
            }
            if let Some(context) = context {
                total = total.saturating_add(estimate_text_quarters(context));
            }
            let body = match source {
                DocumentSource::Text { data, .. } => estimate_text_quarters(data),
                DocumentSource::Base64 { .. }
                | DocumentSource::Url { .. }
                | DocumentSource::File { .. } => DOCUMENT_ESTIMATE_QUARTERS,
            };
            total.saturating_add(body)
        }
        ContentBlock::SearchResult {
            source,
            title,
            content,
            ..
        } => {
            let mut total =
                estimate_text_quarters(source).saturating_add(estimate_text_quarters(title));
            for item in content {
                total = total.saturating_add(estimate_text_quarters(&item.text));
            }
            total
        }
        ContentBlock::ToolReference { tool_name } => estimate_text_quarters(tool_name),
        ContentBlock::ToolUse { name, input, .. } => {
            estimate_text_quarters(name).saturating_add(estimate_json_quarters(input))
        }
        ContentBlock::ToolResult {
            tool_use_id,
            content,
            ..
        } => {
            if let Some(stub) = prunes.and_then(|map| map.get(tool_use_id)) {
                // Micro-compaction replaces text blocks inside the ToolResult
                // with `stub` while preserving any non-text media blocks.
                let media_quarters: usize = content
                    .iter()
                    .filter(|inner| !matches!(inner, ContentBlock::Text { .. }))
                    .map(|inner| estimate_block_quarters(inner, None))
                    .sum();
                estimate_text_quarters(stub).saturating_add(media_quarters)
            } else {
                content
                    .iter()
                    .map(|inner| estimate_block_quarters(inner, None))
                    .sum()
            }
        }
        ContentBlock::Thinking { text, .. } => estimate_text_quarters(text),
        ContentBlock::Redacted => 0,
    }
}

/// Count image blocks (including those nested inside `ToolResult`) for tests.
#[cfg(test)]
pub(crate) fn image_count(blocks: &[ContentBlock]) -> usize {
    blocks
        .iter()
        .map(|block| match block {
            ContentBlock::Image { .. } => 1,
            ContentBlock::ToolResult { content, .. } => image_count(content),
            _ => 0,
        })
        .sum()
}

/// Deterministic token estimate over a message slice, accounting for ASCII/CJK
/// ratio, images, documents, search results, and `ToolUse` JSON arguments.
#[must_use]
pub(crate) fn estimate_tokens(messages: &[Message]) -> u64 {
    let quarters: usize = messages
        .iter()
        .flat_map(|m| m.content.iter())
        .map(|b| estimate_block_quarters(b, None))
        .sum();
    (quarters / 4) as u64
}

/// Deterministic token estimate over a message slice after applying a
/// micro-compaction `ToolResultPruneMap`.
#[must_use]
pub(crate) fn estimate_tokens_with_prunes(
    messages: &[Message],
    prunes: &BTreeMap<String, String>,
) -> u64 {
    if prunes.is_empty() {
        return estimate_tokens(messages);
    }
    let quarters: usize = messages
        .iter()
        .flat_map(|m| {
            let is_tool = m.role == Role::Tool;
            m.content
                .iter()
                .map(move |b| estimate_block_quarters(b, is_tool.then_some(prunes)))
        })
        .sum();
    (quarters / 4) as u64
}

#[cfg(test)]
mod multimodal_tool_result_tests {
    use super::*;
    use awaken_agent_contract::agent::message::Id as MessageId;

    #[test]
    fn web_fetch_multimodal_tool_result_token_accounting_and_micro_compact_preservation() {
        let large_caption = "A".repeat(4000);
        let msg = Message::new(
            MessageId("m_wf".into()),
            Role::Tool,
            vec![ContentBlock::tool_result(
                "call_wf",
                vec![
                    ContentBlock::text(large_caption),
                    ContentBlock::Document {
                        source: DocumentSource::Base64 {
                            media_type: "application/pdf".into(),
                            data: "JVBERi0xLjQK".into(),
                        },
                        title: Some("report.pdf".into()),
                        context: None,
                    },
                    ContentBlock::image_base64("image/png", "iVBORw0KGgo="),
                ],
            )],
        );

        let media_only = Message::new(
            MessageId("m_media".into()),
            Role::Tool,
            vec![ContentBlock::tool_result(
                "call_media",
                vec![
                    ContentBlock::Document {
                        source: DocumentSource::Base64 {
                            media_type: "application/pdf".into(),
                            data: "JVBERi0xLjQK".into(),
                        },
                        title: Some("report.pdf".into()),
                        context: None,
                    },
                    ContentBlock::image_base64("image/png", "iVBORw0KGgo="),
                ],
            )],
        );

        let full_tokens = estimate_tokens(std::slice::from_ref(&msg));
        let media_tokens = estimate_tokens(std::slice::from_ref(&media_only));
        assert!(
            full_tokens > media_tokens,
            "full multimodal ToolResult ({full_tokens}) must exceed media-only ({media_tokens})"
        );
        assert!(
            media_tokens > 0,
            "Document + Image inside ToolResult must have positive token accounting"
        );

        // When micro-compact prunes the text caption of call_wf to a short stub,
        // text tokens shrink while Document + Image accounting stays preserved!
        let mut prunes = BTreeMap::new();
        prunes.insert("call_wf".to_owned(), "[pruned]".to_owned());
        let pruned_tokens = estimate_tokens_with_prunes(std::slice::from_ref(&msg), &prunes);
        assert!(
            pruned_tokens < full_tokens,
            "pruning bulky caption must reduce estimated tokens"
        );
        assert!(
            pruned_tokens >= media_tokens,
            "micro-compacting ToolResult text must preserve Document + Image token accounting ({pruned_tokens} < {media_tokens})"
        );
    }
}
