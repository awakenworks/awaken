// @formal surface obligation=mcp.sensitive_marker_projection_is_never_public_or_widened
// @formal reason: Captures schema-redacted ToolApprovalReview previews and applies defense-in-depth
// @formal reason: inline credential scrubbing over unannotated command strings before persistence;
// @formal reason: the canonical schema redaction kernel stays in awaken-tool-contract/src/sensitive.rs.
//! Capture public review at the one executable-catalog / Requested-batch seam.

use awaken_agent_contract::agent::awaiting::ToolApprovalReview;
use awaken_runtime_contract::resolved::ToolDescriptor;
use awaken_tool_contract::tool::ToolCall;

pub(super) fn requested_reviews(
    descriptors: &[ToolDescriptor],
    calls: &[ToolCall],
) -> Vec<(String, ToolApprovalReview)> {
    calls
        .iter()
        .filter_map(|call| {
            let mut matching = descriptors
                .iter()
                .filter(|descriptor| descriptor.id == call.tool_id);
            let descriptor = matching.next()?;
            if matching.next().is_some() {
                return None;
            }
            let review = match awaken_tool_contract::sensitive::capture_arguments(
                &descriptor.parameters,
                &call.arguments,
            ) {
                ToolApprovalReview::Arguments { arguments_json } => ToolApprovalReview::Arguments {
                    arguments_json: scrub_inline_secrets(&arguments_json),
                },
                other => other,
            };
            Some((call.call_id.clone(), review))
        })
        .collect()
}

/// Defense-in-depth scrubbing for inline credentials embedded inside unannotated
/// tool arguments (for example `bash` commands carrying `Authorization: Bearer ...`,
/// `https://user:pass@host`, `GITHUB_TOKEN=...`, or provider API key prefixes)
/// before persisting `ToolApprovalReview` for UI/audit display. Raw execution
/// arguments on `ToolBatch` remain untouched.
fn scrub_inline_secrets(input: &str) -> String {
    let mut scrubbed = scrub_url_userinfo(input);
    scrubbed = scrub_auth_schemes(&scrubbed);
    scrubbed = scrub_env_assignments(&scrubbed);
    scrub_prefixed_tokens(&scrubbed)
}

fn is_token_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'+' | b'/' | b'=' | b':' | b'~')
}

fn is_word_boundary(bytes: &[u8], idx: usize) -> bool {
    idx == 0 || !bytes[idx - 1].is_ascii_alphanumeric()
}

/// Scrub `scheme://user:password@host` -> `scheme://user:[redacted]@host`.
fn scrub_url_userinfo(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(scheme_pos) = rest.find("://") {
        let after_scheme = scheme_pos + 3;
        out.push_str(&rest[..after_scheme]);
        rest = &rest[after_scheme..];
        let auth_end = rest
            .find(|c: char| c.is_whitespace() || matches!(c, '/' | '?' | '#' | '"' | '\'' | '\\'))
            .unwrap_or(rest.len());
        let authority = &rest[..auth_end];
        if let Some(at) = authority.rfind('@') {
            let userinfo = &authority[..at];
            if let Some(colon) = userinfo.find(':') {
                out.push_str(&userinfo[..=colon]);
                out.push_str(awaken_tool_contract::sensitive::REDACTED);
                out.push_str(&authority[at..]);
                rest = &rest[auth_end..];
                continue;
            }
        }
        out.push_str(authority);
        rest = &rest[auth_end..];
    }
    out.push_str(rest);
    out
}

/// Scrub `Bearer <token>` and `Basic <token>` (case-insensitive).
fn scrub_auth_schemes(input: &str) -> String {
    let lower = input.to_ascii_lowercase();
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    while i < bytes.len() {
        let matched = ["bearer ", "basic "]
            .into_iter()
            .find(|scheme| lower[i..].starts_with(scheme) && is_word_boundary(bytes, i));
        if let Some(scheme) = matched {
            let prefix_end = i + scheme.len();
            let mut val_start = prefix_end;
            while val_start < bytes.len() && bytes[val_start] == b' ' {
                val_start += 1;
            }
            let mut val_end = val_start;
            while val_end < bytes.len() && is_token_char(bytes[val_end]) {
                val_end += 1;
            }
            if val_end > val_start {
                out.push_str(&input[i..val_start]);
                out.push_str(awaken_tool_contract::sensitive::REDACTED);
                i = val_end;
                continue;
            }
        }
        let ch = input[i..].chars().next().expect("valid utf-8 boundary");
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// Scrub sensitive `*_TOKEN=val`, `*_SECRET=val`, `*_PASSWORD=val`, `*_API_KEY=val`
/// assignments in shell commands and config strings.
fn scrub_env_assignments(input: &str) -> String {
    let suffixes = [
        "_TOKEN=",
        "_SECRET=",
        "_PASSWORD=",
        "_API_KEY=",
        "API_KEY=",
        "SECRET_KEY=",
        "ACCESS_KEY=",
        "PRIVATE_KEY=",
        "AUTH_TOKEN=",
        "PASSWORD=",
    ];
    let upper = input.to_ascii_uppercase();
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    while i < bytes.len() {
        if let Some(suffix) = suffixes.iter().find(|s| upper[i..].starts_with(*s)) {
            let val_start = i + suffix.len();
            if val_start < bytes.len()
                && !bytes[val_start].is_ascii_whitespace()
                && !matches!(bytes[val_start], b'"' | b'\'' | b'\\')
            {
                let mut val_end = val_start;
                while val_end < bytes.len() && is_token_char(bytes[val_end]) {
                    val_end += 1;
                }
                if val_end > val_start {
                    out.push_str(&input[i..val_start]);
                    out.push_str(awaken_tool_contract::sensitive::REDACTED);
                    i = val_end;
                    continue;
                }
            }
        }
        let ch = input[i..].chars().next().expect("valid utf-8 boundary");
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// Scrub well-known high-entropy credential prefixes (`sk-`, `ghp_`, `gho_`,
/// `github_pat_`, `AKIA`).
fn scrub_prefixed_tokens(input: &str) -> String {
    let prefixes = [
        ("github_pat_", 16usize),
        ("ghp_", 12),
        ("gho_", 12),
        ("sk-proj-", 12),
        ("sk-live-", 12),
        ("sk-", 16),
        ("AKIA", 16),
    ];
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    while i < bytes.len() {
        let matched = prefixes
            .iter()
            .find(|(prefix, _)| input[i..].starts_with(prefix) && is_word_boundary(bytes, i));
        if let Some((prefix, min_len)) = matched {
            let mut end = i + prefix.len();
            while end < bytes.len()
                && (bytes[end].is_ascii_alphanumeric() || matches!(bytes[end], b'_' | b'-'))
            {
                end += 1;
            }
            if end - i >= *min_len {
                out.push_str(awaken_tool_contract::sensitive::REDACTED);
                i = end;
                continue;
            }
        }
        let ch = input[i..].chars().next().expect("valid utf-8 boundary");
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Runtime;
    use awaken_runtime_contract::{
        ExecutableAgentSnapshot,
        resolved::{ModelBinding, ResolvedRun},
    };

    #[test]
    fn requested_batch_captures_the_actual_dynamic_schema_once_without_changing_execution() {
        // C1 same-id static placeholder + marked dynamic face -> actual dynamic
        // mask; C2 nested/array markers -> original shared redactor; C3 next
        // catalog changes -> old captured value stays unchanged; C4 missing or
        // ambiguous exact descriptor -> no review. No invocation occurs.
        let descriptor = |marked| {
            ToolDescriptor::client_executed(
                "tool",
                "display",
                serde_json::json!({
                    "type":"object", "properties":{"token":{"type":"string","x-sensitive":marked},"plain":{"type":"string"}}
                }),
            )
        };
        let snapshot = ExecutableAgentSnapshot::builder("agent")
            .model(ModelBinding::parse("provider", "model", "native").unwrap())
            .tool(descriptor(false))
            .build();
        let resolved = ResolvedRun {
            snapshot_id: snapshot.id,
            agent_id: snapshot.root_agent_id,
            spec: snapshot.resolved_spec,
        };
        let actual = super::super::executable_tool_descriptors(&resolved.spec, &[descriptor(true)]);
        let call = ToolCall {
            tool_id: "tool".into(),
            call_id: "call".into(),
            arguments: serde_json::json!({"token":"private-value","plain":"keep"}), // awaken-allow(secret): test-only privacy sentinel, not a credential
        };
        let batch = super::super::requested_tool_batch(
            &Runtime::new(),
            None,
            &resolved,
            &actual,
            &awaken_agent_contract::RunId("run".into()),
            0,
            std::slice::from_ref(&call),
        )
        .unwrap();
        let wire = serde_json::to_value(&batch).unwrap();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(
                wire["reviews"][0]["review"]["arguments_json"]
                    .as_str()
                    .unwrap()
            )
            .unwrap(),
            serde_json::json!({"token":"[redacted]","plain":"keep"})
        );
        assert_eq!(wire["calls"][0]["call"]["arguments"], call.arguments);
        assert!(requested_reviews(&[], std::slice::from_ref(&call)).is_empty());
        assert!(requested_reviews(&[descriptor(true), descriptor(false)], &[call]).is_empty());
        assert_eq!(serde_json::to_value(batch).unwrap(), wire);
    }
}
