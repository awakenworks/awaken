// @formal surface obligation=compaction.trigger_is_total
// @formal reason: Deterministic request-only micro-compaction evaluated before full compaction trigger thresholds.
//! Deterministic zero-LLM-token micro-compaction for bulky stale tool results.
//!
//! Inspired by Claude Code's micro-compact layer: before triggering an expensive
//! full LLM summarization fold, prune bulky old `ToolResult` payloads in the
//! request view while keeping the most recent tool results, error results, and
//! exempt tools verbatim. Committed thread history is never modified.

use std::collections::{BTreeMap, BTreeSet};

use awaken_agent_contract::agent::content::ContentBlock;
use awaken_agent_contract::agent::message::{Message, Role};
use serde::{Deserialize, Serialize};

/// Configurable micro-compaction settings inside `CompactConfig`.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct MicroCompactConfig {
    /// Enable zero-LLM-token micro-compaction of bulky old tool results.
    pub enabled: bool,
    /// Activate micro-compaction once estimated tokens reach this fraction of
    /// `compact.max_tokens`. Must be in `(0, 1)`. Defaults to `0.55`.
    pub trigger_ratio: f64,
    /// Number of most recent tool results kept completely verbatim. Defaults to `4`.
    pub keep_recent_tool_results: usize,
    /// Minimum character length for a tool result to be eligible for pruning.
    /// Defaults to `2_000`.
    pub min_result_chars: usize,
    /// Leading preview characters retained inside the cleared stub (`0` uses
    /// the minimal Claude Code-style `[Old tool result content cleared]` marker).
    /// Defaults to `0`.
    pub preview_chars: usize,
    /// Keep tool error results verbatim so the model remembers failed actions.
    /// Defaults to `true`.
    pub preserve_errors: bool,
    /// Canonical tool ids whose results are never micro-compacted.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub exempt_tools: Vec<String>,
}

impl Default for MicroCompactConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            trigger_ratio: 0.55,
            keep_recent_tool_results: 4,
            min_result_chars: 2_000,
            preview_chars: 0,
            preserve_errors: true,
            exempt_tools: vec!["Skill".to_owned()],
        }
    }
}

impl<'de> Deserialize<'de> for MicroCompactConfig {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(default, deny_unknown_fields)]
        struct Shadow {
            enabled: bool,
            trigger_ratio: f64,
            keep_recent_tool_results: usize,
            min_result_chars: usize,
            preview_chars: usize,
            preserve_errors: bool,
            exempt_tools: Vec<String>,
        }

        impl Default for Shadow {
            fn default() -> Self {
                let d = MicroCompactConfig::default();
                Self {
                    enabled: d.enabled,
                    trigger_ratio: d.trigger_ratio,
                    keep_recent_tool_results: d.keep_recent_tool_results,
                    min_result_chars: d.min_result_chars,
                    preview_chars: d.preview_chars,
                    preserve_errors: d.preserve_errors,
                    exempt_tools: d.exempt_tools,
                }
            }
        }

        let s = Shadow::deserialize(deserializer)?;
        if !s.trigger_ratio.is_finite() || s.trigger_ratio <= 0.0 || s.trigger_ratio >= 1.0 {
            return Err(serde::de::Error::custom(
                "compact.micro_compact.trigger_ratio must be in (0, 1)",
            ));
        }
        if s.min_result_chars < 128 {
            return Err(serde::de::Error::custom(
                "compact.micro_compact.min_result_chars must be >= 128",
            ));
        }
        if s.preview_chars > 2_048 {
            return Err(serde::de::Error::custom(
                "compact.micro_compact.preview_chars must be <= 2048",
            ));
        }
        Ok(Self {
            enabled: s.enabled,
            trigger_ratio: s.trigger_ratio,
            keep_recent_tool_results: s.keep_recent_tool_results,
            min_result_chars: s.min_result_chars,
            preview_chars: s.preview_chars,
            preserve_errors: s.preserve_errors,
            exempt_tools: s.exempt_tools,
        })
    }
}

/// Deterministic micro-compaction result for one `BeforeInference` evaluation.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MicroCompactPlan {
    /// `tool_use_id -> compact stub` for request-view substitution.
    pub replacements: BTreeMap<String, String>,
    /// Total characters reclaimed from the request view.
    pub chars_reclaimed: usize,
    /// Estimated token count remaining after applying `replacements`.
    pub estimated_tokens_after: u64,
}

/// Compute a deterministic, request-only micro-compaction plan over `conversation`.
#[must_use]
pub fn plan_micro_compact(
    conversation: &[Message],
    estimated_tokens_before: u64,
    max_tokens: Option<u32>,
    config: &MicroCompactConfig,
) -> MicroCompactPlan {
    if !config.enabled {
        return MicroCompactPlan {
            estimated_tokens_after: estimated_tokens_before,
            ..Default::default()
        };
    }
    if let Some(window) = max_tokens
        && (estimated_tokens_before as f64) < f64::from(window) * config.trigger_ratio
    {
        return MicroCompactPlan {
            estimated_tokens_after: estimated_tokens_before,
            ..Default::default()
        };
    }

    let exempt: BTreeSet<&str> = config.exempt_tools.iter().map(String::as_str).collect();
    let mut call_meta: BTreeMap<&str, (&str, &serde_json::Value)> = BTreeMap::new();
    for msg in conversation {
        if msg.role == Role::Assistant {
            for block in &msg.content {
                if let ContentBlock::ToolUse { id, name, input } = block {
                    call_meta.insert(id.as_str(), (name.as_str(), input));
                }
            }
        }
    }

    // Collect all tool-result entries in transcript order.
    struct Candidate<'a> {
        tool_use_id: &'a str,
        tool_name: Option<&'a str>,
        tool_input: Option<&'a serde_json::Value>,
        is_error: bool,
        text: String,
    }
    let mut all_results: Vec<Candidate<'_>> = Vec::new();
    for msg in conversation {
        if msg.role != Role::Tool {
            continue;
        }
        for block in &msg.content {
            if let ContentBlock::ToolResult {
                tool_use_id,
                content,
                is_error,
            } = block
            {
                let text = content
                    .iter()
                    .filter_map(|inner| match inner {
                        ContentBlock::Text { text } => Some(text.as_str()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                let meta = call_meta.get(tool_use_id.as_str()).copied();
                all_results.push(Candidate {
                    tool_use_id: tool_use_id.as_str(),
                    tool_name: meta.map(|(name, _)| name),
                    tool_input: meta.map(|(_, input)| input),
                    is_error: *is_error,
                    text,
                });
            }
        }
    }

    let eligible_end = all_results
        .len()
        .saturating_sub(config.keep_recent_tool_results);
    let mut replacements = BTreeMap::new();
    let mut chars_reclaimed = 0usize;
    let mut quarters_reclaimed = 0usize;

    for candidate in &all_results[..eligible_end] {
        if config.preserve_errors && candidate.is_error {
            continue;
        }
        if candidate
            .tool_name
            .is_some_and(|name| exempt.contains(name))
        {
            continue;
        }
        let orig_chars = candidate.text.chars().count();
        if orig_chars < config.min_result_chars {
            continue;
        }
        let base_stub =
            build_cleared_stub(candidate.tool_name, candidate.tool_input, &candidate.text);
        let stub = if config.preview_chars == 0 {
            base_stub
        } else {
            let preview: String = candidate
                .text
                .chars()
                .take(config.preview_chars)
                .collect::<String>()
                .replace('\n', " ");
            let trimmed = base_stub.strip_suffix(']').unwrap_or(&base_stub);
            format!("{trimmed} Preview: {preview}...]")
        };
        let stub_chars = stub.chars().count();
        let orig_quarters = crate::tokens::estimate_text_quarters(&candidate.text);
        let stub_quarters = crate::tokens::estimate_text_quarters(&stub);
        if orig_chars > stub_chars && orig_quarters > stub_quarters {
            chars_reclaimed += orig_chars - stub_chars;
            quarters_reclaimed += orig_quarters - stub_quarters;
            replacements.insert(candidate.tool_use_id.to_owned(), stub);
        }
    }

    let reclaimed_tokens = (quarters_reclaimed / 4) as u64;
    let estimated_tokens_after = estimated_tokens_before.saturating_sub(reclaimed_tokens);
    MicroCompactPlan {
        replacements,
        chars_reclaimed,
        estimated_tokens_after,
    }
}

/// Extract a `.awaken/tool-results/...` spill path if the original tool result
/// was already spilled to disk by `SandboxToolOutputSpiller`.
fn extract_spilled_path(text: &str) -> Option<&str> {
    const MARKERS: &[&str] = &[".awaken/tool-results/", ".awaken\\tool-results\\"];
    for marker in MARKERS {
        if let Some(start) = text.find(marker) {
            let rest = &text[start..];
            let end = rest
                .find(|c: char| {
                    c.is_whitespace() || matches!(c, '`' | '"' | '\'' | ')' | ']' | ',' | ';')
                })
                .unwrap_or(rest.len());
            let candidate = rest[..end].trim_end_matches('.');
            if candidate.len() > marker.len() {
                return Some(candidate);
            }
        }
    }
    None
}

fn input_str<'a>(input: Option<&'a serde_json::Value>, keys: &[&str]) -> Option<&'a str> {
    let obj = input?.as_object()?;
    for key in keys {
        if let Some(value) = obj.get(*key).and_then(serde_json::Value::as_str)
            && !value.trim().is_empty()
        {
            return Some(value.trim());
        }
    }
    None
}

/// Build a friendly, Claude Code-style cleared-output marker that tells the
/// model *how* to re-read the content if it is still needed, without encouraging
/// blind re-execution of side-effecting commands.
fn build_cleared_stub(
    tool_name: Option<&str>,
    tool_input: Option<&serde_json::Value>,
    original_text: &str,
) -> String {
    if let Some(spill_path) = extract_spilled_path(original_text) {
        return format!(
            "[Old tool result content cleared — full output is saved at `{spill_path}`; use `read` with `view_range` or `grep` if needed.]"
        );
    }
    match tool_name {
        Some("read") => {
            if let Some(path) = input_str(tool_input, &["file_path", "path"]) {
                format!(
                    "[Old `read` output for `{path}` cleared — call `read` (with `view_range` if large) to inspect again if needed.]"
                )
            } else {
                "[Old `read` output cleared — call `read` again if needed.]".to_owned()
            }
        }
        Some("grep") => {
            if let Some(pattern) = input_str(tool_input, &["pattern", "query"]) {
                format!(
                    "[Old `grep` output for `{pattern}` cleared — re-run `grep` if needed.]"
                )
            } else {
                "[Old `grep` output cleared — re-run `grep` if needed.]".to_owned()
            }
        }
        Some("glob") => {
            if let Some(pattern) = input_str(tool_input, &["pattern"]) {
                format!(
                    "[Old `glob` output for `{pattern}` cleared — re-run `glob` if needed.]"
                )
            } else {
                "[Old `glob` output cleared — re-run `glob` if needed.]".to_owned()
            }
        }
        Some("web_fetch") => {
            if let Some(url) = input_str(tool_input, &["url"]) {
                format!(
                    "[Old `web_fetch` output for `{url}` cleared — call `web_fetch` again if needed.]"
                )
            } else {
                "[Old `web_fetch` output cleared — call `web_fetch` again if needed.]".to_owned()
            }
        }
        Some("web_search") => {
            if let Some(query) = input_str(tool_input, &["query"]) {
                format!(
                    "[Old `web_search` output for `{query}` cleared — call `web_search` again if needed.]"
                )
            } else {
                "[Old `web_search` output cleared — call `web_search` again if needed.]".to_owned()
            }
        }
        Some("get_background_task") => {
            if let Some(task_id) = input_str(tool_input, &["task_id"]) {
                format!(
                    "[Old `get_background_task` output for `{task_id}` cleared — call `get_background_task` again if needed.]"
                )
            } else {
                "[Old `get_background_task` output cleared — call `get_background_task` again if needed.]".to_owned()
            }
        }
        Some("Skill") => {
            if let Some(skill) = input_str(tool_input, &["skill"]) {
                format!(
                    "[Old `Skill` instructions for `{skill}` cleared — call `Skill` with `skill: \"{skill}\"` to reload if needed.]"
                )
            } else {
                "[Old `Skill` output cleared — call `Skill` again to reload if needed.]".to_owned()
            }
        }
        Some("bash") => "[Old `bash` output cleared — inspect workspace files with `read`/`grep` instead of blindly re-running side-effecting commands.]".to_owned(),
        Some(name) => format!(
            "[Old `{name}` output cleared — re-run `{name}` if needed.]"
        ),
        None => "[Old tool result content cleared]".to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use awaken_agent_contract::agent::message::Id as MessageId;
    use serde_json::json;

    fn turn(id: &str, tool: &str, body: &str, is_error: bool) -> [Message; 2] {
        [
            Message::new(
                MessageId(format!("a-{id}")),
                Role::Assistant,
                vec![ContentBlock::tool_use(id, tool, json!({}))],
            ),
            Message::new(
                MessageId(format!("t-{id}")),
                Role::Tool,
                vec![ContentBlock::tool_result_with_error(
                    id,
                    vec![ContentBlock::text(body)],
                    is_error,
                )],
            ),
        ]
    }

    #[test]
    fn micro_compact_prunes_only_old_bulky_non_exempt_non_error_tool_results() {
        let big = "x".repeat(4_000);
        let small = "ok";
        let mut convo = Vec::new();
        convo.extend(turn("c1", "read", &big, false)); // old + bulky -> PRUNE
        convo.extend(turn("c2", "bash", &big, true)); // old + error -> KEEP
        convo.extend(turn("c3", "list_agents", &big, false)); // old + exempt -> KEEP
        convo.extend(turn("c4", "read", small, false)); // old + small -> KEEP
        convo.extend(turn("c5", "read", &big, false)); // recent -> KEEP
        convo.extend(turn("c6", "read", &big, false)); // recent -> KEEP

        let cfg = MicroCompactConfig {
            enabled: true,
            trigger_ratio: 0.5,
            keep_recent_tool_results: 2,
            min_result_chars: 2_000,
            preview_chars: 120,
            preserve_errors: true,
            exempt_tools: vec!["list_agents".into()],
        };
        // Below trigger ratio -> no pruning.
        let skipped = plan_micro_compact(&convo, 400, Some(1_000), &cfg);
        assert!(skipped.replacements.is_empty());

        // Above trigger ratio -> prunes ONLY c1.
        let plan = plan_micro_compact(&convo, 4_000, Some(5_000), &cfg);
        assert_eq!(plan.replacements.len(), 1);
        assert!(plan.replacements.contains_key("c1"));
        assert!(plan.replacements["c1"].contains("call `read`"));
        assert!(plan.chars_reclaimed > 3_500);
        assert!(plan.estimated_tokens_after < 4_000);
    }

    #[test]
    fn cleared_stubs_preserve_exact_recovery_instructions() {
        let big_spill = format!(
            "head... [full output saved to `.awaken/tool-results/call_99.txt`]\n{}",
            "z".repeat(3_000)
        );
        let big_read = "r".repeat(3_000);
        let big_bash = "b".repeat(3_000);
        let convo = vec![
            Message::new(
                MessageId("a1".into()),
                Role::Assistant,
                vec![ContentBlock::tool_use(
                    "c-spill",
                    "bash",
                    json!({"command": "cargo test"}),
                )],
            ),
            Message::new(
                MessageId("t1".into()),
                Role::Tool,
                vec![ContentBlock::tool_result(
                    "c-spill",
                    vec![ContentBlock::text(big_spill)],
                )],
            ),
            Message::new(
                MessageId("a2".into()),
                Role::Assistant,
                vec![ContentBlock::tool_use(
                    "c-read",
                    "read",
                    json!({"file_path": "src/main.rs"}),
                )],
            ),
            Message::new(
                MessageId("t2".into()),
                Role::Tool,
                vec![ContentBlock::tool_result(
                    "c-read",
                    vec![ContentBlock::text(big_read)],
                )],
            ),
            Message::new(
                MessageId("a3".into()),
                Role::Assistant,
                vec![ContentBlock::tool_use(
                    "c-bash",
                    "bash",
                    json!({"command": "./deploy.sh"}),
                )],
            ),
            Message::new(
                MessageId("t3".into()),
                Role::Tool,
                vec![ContentBlock::tool_result(
                    "c-bash",
                    vec![ContentBlock::text(big_bash)],
                )],
            ),
            Message::new(
                MessageId("a4".into()),
                Role::Assistant,
                vec![ContentBlock::tool_use(
                    "c-keep",
                    "read",
                    json!({"file_path": "recent.txt"}),
                )],
            ),
            Message::new(
                MessageId("t4".into()),
                Role::Tool,
                vec![ContentBlock::tool_result(
                    "c-keep",
                    vec![ContentBlock::text("fresh")],
                )],
            ),
        ];
        let cfg = MicroCompactConfig {
            enabled: true,
            trigger_ratio: 0.1,
            keep_recent_tool_results: 1,
            min_result_chars: 1_000,
            preview_chars: 0,
            preserve_errors: true,
            exempt_tools: vec!["Skill".to_owned()],
        };
        let plan = plan_micro_compact(&convo, 4_000, Some(5_000), &cfg);
        assert!(plan.replacements["c-spill"].contains(".awaken/tool-results/call_99.txt"));
        assert!(plan.replacements["c-spill"].contains("view_range"));
        assert!(plan.replacements["c-read"].contains("src/main.rs"));
        assert!(plan.replacements["c-read"].contains("call `read`"));
        assert!(plan.replacements["c-bash"].contains("instead of blindly re-running"));
        assert!(!plan.replacements.contains_key("c-keep"));
    }

    #[test]
    fn micro_compact_config_rejects_invalid_bounds() {
        assert!(
            serde_json::from_value::<MicroCompactConfig>(json!({"trigger_ratio": 0.0})).is_err()
        );
        assert!(
            serde_json::from_value::<MicroCompactConfig>(json!({"trigger_ratio": 1.0})).is_err()
        );
        assert!(
            serde_json::from_value::<MicroCompactConfig>(json!({"min_result_chars": 32})).is_err()
        );
        let valid: MicroCompactConfig = serde_json::from_value(json!({})).unwrap();
        assert!(valid.enabled);
        assert_eq!(valid.keep_recent_tool_results, 4);
    }
}
