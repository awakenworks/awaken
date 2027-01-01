#![no_main]

use awaken_tool_pattern::{
    ToolCallPattern, pattern_matches, tool_id_match, validate_tool_id_pattern, wildcard_match,
};
use libfuzzer_sys::fuzz_target;
use serde_json::json;

fuzz_target!(|data: &[u8]| {
    let Ok(input) = std::str::from_utf8(data) else {
        return;
    };
    // Cap length so regex compilation cannot exhaust fuzz RSS on multi-megabyte inputs.
    if input.len() > 4096 {
        return;
    }

    // 1. Permission pattern parser + matcher.
    if let Ok(pattern) = ToolCallPattern::parse(input) {
        let sample_args = json!({
            "command": input,
            "file_path": input,
            "items": [input]
        });
        let _ = pattern_matches(&pattern, "Bash", &sample_args);
        let _ = pattern_matches(&pattern, input, &sample_args);
        let rendered = pattern.to_string();
        let _ = ToolCallPattern::parse(&rendered);
    }

    // 2. Wildcard matcher UTF-8 reflexivity on literal strings (catches non-ASCII corruption).
    // Note: `glob-match` also treats leading `!` as a negation metacharacter.
    if !input.starts_with('!') && !input.contains(['*', '?', '[', ']', '{', '}', '\\']) {
        assert!(
            wildcard_match(input, input),
            "literal string without glob metacharacters must match itself"
        );
    }

    // 3. Tool-ID pattern validator and matcher.
    if validate_tool_id_pattern(input).is_ok() {
        let _ = tool_id_match(input, "mcp__github__create_issue");
        let _ = tool_id_match(input, input);
    }
});
