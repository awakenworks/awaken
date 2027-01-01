//! Pattern matching engine for [`ToolCallPattern`].
//!
//! Evaluates a pattern against a `(tool_id, tool_args)` pair and returns a
//! [`MatchResult`] with specificity information for priority-based rule ordering.

use std::borrow::Cow;
use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::Arc;

use serde_json::Value;

use crate::types::{
    ArgMatcher, FieldCondition, MatchOp, MatchResult, PathSegment, Specificity, ToolCallPattern,
    ToolMatcher,
};

const PATTERN_CACHE_MAX_ENTRIES: usize = 512;

thread_local! {
    static REGEX_CACHE: RefCell<HashMap<String, Option<Arc<regex::Regex>>>> =
        RefCell::new(HashMap::new());
    static NORMALIZED_GLOB_CACHE: RefCell<HashMap<String, Arc<str>>> =
        RefCell::new(HashMap::new());
}

fn cached_regex(pattern: &str) -> Option<Arc<regex::Regex>> {
    REGEX_CACHE.with(|cell| {
        let mut cache = cell.borrow_mut();
        if let Some(entry) = cache.get(pattern) {
            return entry.clone();
        }
        let compiled = regex::RegexBuilder::new(pattern)
            .size_limit(1 << 20)
            .build()
            .ok()
            .map(Arc::new);
        if cache.len() >= PATTERN_CACHE_MAX_ENTRIES {
            cache.clear();
        }
        cache.insert(pattern.to_owned(), compiled.clone());
        compiled
    })
}

fn cached_normalized_glob(pattern: &str) -> Arc<str> {
    NORMALIZED_GLOB_CACHE.with(|cell| {
        let mut cache = cell.borrow_mut();
        if let Some(entry) = cache.get(pattern) {
            return Arc::clone(entry);
        }
        let normalized: Arc<str> = Arc::from(normalize_wildcards(pattern));
        if cache.len() >= PATTERN_CACHE_MAX_ENTRIES {
            cache.clear();
        }
        cache.insert(pattern.to_owned(), Arc::clone(&normalized));
        normalized
    })
}

/// Evaluate whether a pattern matches a tool call.
#[must_use]
pub fn pattern_matches(pattern: &ToolCallPattern, tool_id: &str, tool_args: &Value) -> MatchResult {
    // 1. Match tool name
    let tool_kind = match &pattern.tool {
        ToolMatcher::Exact(name) => {
            if name != tool_id {
                return MatchResult::NoMatch;
            }
            3
        }
        ToolMatcher::Glob(pat) => {
            if !wildcard_match(pat, tool_id) {
                return MatchResult::NoMatch;
            }
            2
        }
        ToolMatcher::Regex(re) => {
            if !re.is_match(tool_id) {
                return MatchResult::NoMatch;
            }
            1
        }
    };

    // 2. Match arguments
    match &pattern.args {
        ArgMatcher::Any => MatchResult::Match {
            specificity: Specificity {
                tool_kind,
                has_args: false,
                field_count: 0,
                field_precision: 0,
            },
        },
        ArgMatcher::Primary { op, value } => {
            let primary_value = infer_primary_value(tool_args);
            if evaluate_op(op, value, &primary_value) {
                MatchResult::Match {
                    specificity: Specificity {
                        tool_kind,
                        has_args: true,
                        field_count: 1,
                        field_precision: op_precision(op),
                    },
                }
            } else {
                MatchResult::NoMatch
            }
        }
        ArgMatcher::Fields(conditions) => {
            let mut field_precision = 0u8;
            for cond in conditions {
                if !evaluate_field_condition(cond, tool_args) {
                    return MatchResult::NoMatch;
                }
                field_precision = field_precision.saturating_add(op_precision(&cond.op));
            }
            MatchResult::Match {
                specificity: Specificity {
                    tool_kind,
                    has_args: true,
                    field_count: conditions.len().min(255) as u8,
                    field_precision,
                },
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Field resolution
// ---------------------------------------------------------------------------

/// Resolve a dotted path against a JSON value, returning all matching leaf values.
#[must_use]
pub fn resolve_path<'a>(value: &'a Value, path: &[PathSegment]) -> Vec<&'a Value> {
    if path.is_empty() {
        return vec![value];
    }

    let Some((head, tail)) = path.split_first() else {
        return vec![];
    };

    match head {
        PathSegment::Field(name) => match value.get(name.as_str()) {
            Some(child) => resolve_path(child, tail),
            None => vec![],
        },
        PathSegment::Index(i) => match value.as_array().and_then(|arr| arr.get(*i)) {
            Some(child) => resolve_path(child, tail),
            None => vec![],
        },
        PathSegment::AnyIndex => match value.as_array() {
            Some(arr) => arr
                .iter()
                .flat_map(|elem| resolve_path(elem, tail))
                .collect(),
            None => vec![],
        },
        PathSegment::Wildcard => match value.as_object() {
            Some(obj) => obj.values().flat_map(|v| resolve_path(v, tail)).collect(),
            None => vec![],
        },
    }
}

/// Infer the "primary" field value from tool args without unnecessary cloning.
fn infer_primary_value(args: &Value) -> Cow<'_, str> {
    if let Some(obj) = args.as_object()
        && obj.len() == 1
        && let Some(v) = obj.values().next()
    {
        return value_to_cow(v);
    }
    value_to_cow(args)
}

fn value_to_cow(v: &Value) -> Cow<'_, str> {
    match v {
        Value::String(s) => Cow::Borrowed(s.as_str()),
        Value::Null => Cow::Borrowed(""),
        Value::Bool(true) => Cow::Borrowed("true"),
        Value::Bool(false) => Cow::Borrowed("false"),
        Value::Number(n) => Cow::Owned(n.to_string()),
        other => Cow::Owned(other.to_string()),
    }
}

/// Convert a JSON value to a string for matching.
pub fn value_to_string(v: &Value) -> String {
    value_to_cow(v).into_owned()
}

// ---------------------------------------------------------------------------
// Condition evaluation
// ---------------------------------------------------------------------------

/// Fast zero-allocation lookup for paths that contain no wildcards (`AnyIndex`/`Wildcard`).
/// Returns `Some(resolved)` if the path is deterministic, or `None` if it contains wildcards.
fn resolve_deterministic_path<'a>(
    mut value: &'a Value,
    path: &[PathSegment],
) -> Option<Option<&'a Value>> {
    for seg in path {
        match seg {
            PathSegment::Field(name) => match value.get(name.as_str()) {
                Some(child) => value = child,
                None => return Some(None),
            },
            PathSegment::Index(i) => match value.as_array().and_then(|arr| arr.get(*i)) {
                Some(child) => value = child,
                None => return Some(None),
            },
            PathSegment::AnyIndex | PathSegment::Wildcard => return None,
        }
    }
    Some(Some(value))
}

/// Evaluate a single field condition against a JSON value.
///
/// If the field path does not resolve to any value, the condition evaluates
/// to `false` regardless of operator polarity.
#[must_use]
pub fn evaluate_field_condition(cond: &FieldCondition, args: &Value) -> bool {
    if let Some(maybe_leaf) = resolve_deterministic_path(args, &cond.path) {
        let Some(leaf) = maybe_leaf else {
            return false;
        };
        return evaluate_op(&cond.op, &cond.value, &value_to_cow(leaf));
    }
    let resolved = resolve_path(args, &cond.path);
    if resolved.is_empty() {
        return false;
    }
    // Existential: any resolved value matching -> condition passes.
    match &cond.op {
        MatchOp::Regex => {
            let Some(re) = cached_regex(&cond.value) else {
                return false;
            };
            resolved.iter().any(|v| re.is_match(&value_to_cow(v)))
        }
        MatchOp::NotRegex => {
            let Some(re) = cached_regex(&cond.value) else {
                return true;
            };
            resolved.iter().any(|v| !re.is_match(&value_to_cow(v)))
        }
        MatchOp::Glob => {
            let normalized = cached_normalized_glob(&cond.value);
            resolved
                .iter()
                .any(|v| glob_match::glob_match(&normalized, &value_to_cow(v)))
        }
        MatchOp::NotGlob => {
            let normalized = cached_normalized_glob(&cond.value);
            resolved
                .iter()
                .any(|v| !glob_match::glob_match(&normalized, &value_to_cow(v)))
        }
        MatchOp::Exact => resolved
            .iter()
            .any(|v| value_to_cow(v).as_ref() == cond.value.as_str()),
        MatchOp::NotExact => resolved
            .iter()
            .any(|v| value_to_cow(v).as_ref() != cond.value.as_str()),
    }
}

/// Evaluate a match operator against a string value.
#[must_use]
pub fn evaluate_op(op: &MatchOp, pattern: &str, value: &str) -> bool {
    match op {
        MatchOp::Glob => wildcard_match(pattern, value),
        MatchOp::Exact => pattern == value,
        MatchOp::Regex => cached_regex(pattern).is_some_and(|re| re.is_match(value)),
        MatchOp::NotGlob => !wildcard_match(pattern, value),
        MatchOp::NotExact => pattern != value,
        MatchOp::NotRegex => cached_regex(pattern).is_none_or(|re| !re.is_match(value)),
    }
}

/// Wildcard match where `*` matches any characters including `/`.
#[must_use]
pub fn wildcard_match(pattern: &str, value: &str) -> bool {
    let normalized = cached_normalized_glob(pattern);
    glob_match::glob_match(&normalized, value)
}

/// Convert standalone `*` to `**` so glob_match treats them as crossing `/`.
fn normalize_wildcards(pattern: &str) -> String {
    let bytes = pattern.as_bytes();
    let len = bytes.len();
    let mut result = String::with_capacity(len + 8);
    let mut i = 0;
    while i < len {
        if bytes[i] == b'*' {
            let start = i;
            while i < len && bytes[i] == b'*' {
                i += 1;
            }
            let count = i - start;
            if count >= 2 {
                for _ in 0..count {
                    result.push('*');
                }
            } else {
                let preceded_by_globstar = start >= 3 && &bytes[start - 3..start] == b"**/";
                let followed_by_globstar =
                    i + 2 < len && &bytes[i..i + 2] == b"/*" && bytes[i + 2] == b'*';

                if preceded_by_globstar || followed_by_globstar {
                    result.push('*');
                } else {
                    result.push_str("**");
                }
            }
        } else {
            let ch = pattern[i..].chars().next().expect("valid UTF-8 boundary");
            result.push(ch);
            i += ch.len_utf8();
        }
    }
    result
}

// ---------------------------------------------------------------------------
// Schema validation
// ---------------------------------------------------------------------------

/// Validate that a pattern's field references exist in a tool's JSON Schema.
#[must_use]
pub fn validate_pattern_fields(
    pattern: &ToolCallPattern,
    parameters_schema: &Value,
) -> Vec<String> {
    let conditions = match &pattern.args {
        ArgMatcher::Any | ArgMatcher::Primary { .. } => return vec![],
        ArgMatcher::Fields(conditions) => conditions,
    };

    let mut warnings = Vec::new();
    for cond in conditions {
        if !schema_has_path(parameters_schema, &cond.path) {
            let path_str = cond
                .path
                .iter()
                .map(|s| s.to_string())
                .collect::<Vec<_>>()
                .join(".");
            warnings.push(path_str);
        }
    }
    warnings
}

/// Check if a JSON Schema has properties along the given path.
#[must_use]
pub fn schema_has_path(schema: &Value, path: &[PathSegment]) -> bool {
    if path.is_empty() {
        return true;
    }

    let Some((head, tail)) = path.split_first() else {
        return true;
    };
    match head {
        PathSegment::Field(name) => {
            let prop = schema.get("properties").and_then(|p| p.get(name.as_str()));
            match prop {
                Some(sub_schema) => schema_has_path(sub_schema, tail),
                None => schema
                    .get("additionalProperties")
                    .is_some_and(|ap| ap.is_object() && schema_has_path(ap, tail)),
            }
        }
        PathSegment::Index(_) | PathSegment::AnyIndex => schema
            .get("items")
            .is_some_and(|items| schema_has_path(items, tail)),
        PathSegment::Wildcard => {
            if let Some(props) = schema.get("properties").and_then(|p| p.as_object()) {
                props.values().any(|sub| schema_has_path(sub, tail))
            } else {
                schema
                    .get("additionalProperties")
                    .is_some_and(|ap| ap.is_object() && schema_has_path(ap, tail))
            }
        }
    }
}

/// Precision score for an operator (used in specificity).
#[must_use]
pub fn op_precision(op: &MatchOp) -> u8 {
    match op {
        MatchOp::Exact | MatchOp::NotExact => 3,
        MatchOp::Glob | MatchOp::NotGlob => 2,
        MatchOp::Regex | MatchOp::NotRegex => 1,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn exact(name: &str) -> ToolCallPattern {
        ToolCallPattern::tool(name)
    }

    fn primary(name: &str, pat: &str) -> ToolCallPattern {
        ToolCallPattern::tool_with_primary(name, pat)
    }

    fn field_rule(name: &str, field: &str, op: MatchOp, value: &str) -> ToolCallPattern {
        ToolCallPattern {
            tool: ToolMatcher::Exact(name.into()),
            args: ArgMatcher::Fields(vec![FieldCondition {
                path: vec![PathSegment::Field(field.into())],
                op,
                value: value.into(),
            }]),
        }
    }

    // --- Tool name matching ---

    #[test]
    fn exact_tool_matches() {
        assert!(pattern_matches(&exact("Bash"), "Bash", &json!({})).is_match());
    }

    #[test]
    fn exact_tool_no_match() {
        assert!(!pattern_matches(&exact("Bash"), "Read", &json!({})).is_match());
    }

    #[test]
    fn glob_tool_matches() {
        let p = ToolCallPattern::tool_glob("mcp__github__*");
        assert!(pattern_matches(&p, "mcp__github__create_issue", &json!({})).is_match());
        assert!(pattern_matches(&p, "mcp__github__list_repos", &json!({})).is_match());
        assert!(!pattern_matches(&p, "mcp__slack__post", &json!({})).is_match());
    }

    #[test]
    fn regex_tool_matches() {
        let p = ToolCallPattern {
            tool: ToolMatcher::Regex(regex::Regex::new(r"mcp__(github|gitlab)__.*").unwrap()),
            args: ArgMatcher::Any,
        };
        assert!(pattern_matches(&p, "mcp__github__create_issue", &json!({})).is_match());
        assert!(pattern_matches(&p, "mcp__gitlab__merge", &json!({})).is_match());
        assert!(!pattern_matches(&p, "mcp__slack__post", &json!({})).is_match());
    }

    // --- Primary arg matching ---

    #[test]
    fn primary_glob_matches() {
        let p = primary("Bash", "npm *");
        assert!(pattern_matches(&p, "Bash", &json!({"command": "npm install"})).is_match());
        assert!(!pattern_matches(&p, "Bash", &json!({"command": "git status"})).is_match());
    }

    #[test]
    fn primary_glob_multi_key_uses_stringify() {
        let p = primary("Bash", "*npm*");
        assert!(pattern_matches(&p, "Bash", &json!({"a": "npm", "b": "x"})).is_match());
        let p2 = primary("Bash", "*cargo*");
        assert!(!pattern_matches(&p2, "Bash", &json!({"a": "npm", "b": "x"})).is_match());
    }

    // --- Named field matching ---

    #[test]
    fn named_field_glob() {
        let p = field_rule("Edit", "file_path", MatchOp::Glob, "src/**/*.rs");
        assert!(pattern_matches(&p, "Edit", &json!({"file_path": "src/main.rs"})).is_match());
        assert!(pattern_matches(&p, "Edit", &json!({"file_path": "src/sub/lib.rs"})).is_match());
        assert!(!pattern_matches(&p, "Edit", &json!({"file_path": "tests/test.rs"})).is_match());
    }

    #[test]
    fn named_field_exact() {
        let p = field_rule("Bash", "command", MatchOp::Exact, "ls");
        assert!(pattern_matches(&p, "Bash", &json!({"command": "ls"})).is_match());
        assert!(!pattern_matches(&p, "Bash", &json!({"command": "ls -la"})).is_match());
    }

    #[test]
    fn named_field_regex() {
        let p = field_rule("Bash", "command", MatchOp::Regex, "(?i)eval|exec");
        assert!(pattern_matches(&p, "Bash", &json!({"command": "eval foo"})).is_match());
        assert!(pattern_matches(&p, "Bash", &json!({"command": "EXEC bar"})).is_match());
        assert!(!pattern_matches(&p, "Bash", &json!({"command": "npm install"})).is_match());
    }

    #[test]
    fn named_field_not_glob() {
        let p = field_rule("Bash", "command", MatchOp::NotGlob, "rm *");
        assert!(!pattern_matches(&p, "Bash", &json!({"command": "rm -rf /"})).is_match());
        assert!(pattern_matches(&p, "Bash", &json!({"command": "ls"})).is_match());
    }

    #[test]
    fn missing_field_positive_op_no_match() {
        let p = field_rule("Bash", "command", MatchOp::Glob, "npm *");
        assert!(!pattern_matches(&p, "Bash", &json!({})).is_match());
    }

    #[test]
    fn missing_field_negative_op_no_match() {
        let p = field_rule("Bash", "command", MatchOp::NotGlob, "rm *");
        assert!(!pattern_matches(&p, "Bash", &json!({})).is_match());
    }

    // --- Nested paths ---

    #[test]
    fn nested_path_dot_notation() {
        let p = ToolCallPattern {
            tool: ToolMatcher::Exact("Tool".into()),
            args: ArgMatcher::Fields(vec![FieldCondition {
                path: vec![
                    PathSegment::Field("config".into()),
                    PathSegment::Field("host".into()),
                ],
                op: MatchOp::Exact,
                value: "localhost".into(),
            }]),
        };
        assert!(pattern_matches(&p, "Tool", &json!({"config": {"host": "localhost"}})).is_match());
        assert!(!pattern_matches(&p, "Tool", &json!({"config": {"host": "prod"}})).is_match());
    }

    #[test]
    fn nested_path_any_index() {
        let p = ToolCallPattern {
            tool: ToolMatcher::Exact("Tool".into()),
            args: ArgMatcher::Fields(vec![FieldCondition {
                path: vec![
                    PathSegment::Field("items".into()),
                    PathSegment::AnyIndex,
                    PathSegment::Field("name".into()),
                ],
                op: MatchOp::Exact,
                value: "target".into(),
            }]),
        };
        assert!(
            pattern_matches(
                &p,
                "Tool",
                &json!({"items": [{"name": "other"}, {"name": "target"}]})
            )
            .is_match()
        );
        assert!(
            !pattern_matches(
                &p,
                "Tool",
                &json!({"items": [{"name": "a"}, {"name": "b"}]})
            )
            .is_match()
        );
    }

    #[test]
    fn specificity_exact_tool_higher_than_glob() {
        let exact_result = pattern_matches(&exact("Bash"), "Bash", &json!({}));
        let glob_result = pattern_matches(&ToolCallPattern::tool_glob("Bas*"), "Bash", &json!({}));
        if let (MatchResult::Match { specificity: a }, MatchResult::Match { specificity: b }) =
            (&exact_result, &glob_result)
        {
            assert!(a > b);
        } else {
            panic!("both should match");
        }
    }

    #[test]
    fn specificity_with_args_higher_than_without() {
        let no_args = pattern_matches(&exact("Bash"), "Bash", &json!({"command": "npm install"}));
        let with_args = pattern_matches(
            &primary("Bash", "npm *"),
            "Bash",
            &json!({"command": "npm install"}),
        );
        if let (MatchResult::Match { specificity: a }, MatchResult::Match { specificity: b }) =
            (&no_args, &with_args)
        {
            assert!(b > a);
        } else {
            panic!("both should match");
        }
    }

    #[test]
    fn wildcard_match_crosses_slashes() {
        assert!(wildcard_match("rm *", "rm -rf /"));
        assert!(wildcard_match("curl *", "curl https://example.com"));
        assert!(wildcard_match("npm *", "npm install"));
        assert!(wildcard_match("mcp__*", "mcp__github__create"));
        assert!(wildcard_match("rm **", "rm -rf /"));
        assert!(wildcard_match("src/**/*.rs", "src/main.rs"));
        assert!(wildcard_match("src/**/*.rs", "src/sub/lib.rs"));
        assert!(!wildcard_match("src/**/*.rs", "tests/test.rs"));
    }

    #[test]
    fn validate_pattern_fields_ok() {
        let schema = json!({
            "type": "object",
            "properties": {
                "command": { "type": "string" }
            }
        });
        let p = field_rule("Bash", "command", MatchOp::Glob, "npm *");
        assert!(validate_pattern_fields(&p, &schema).is_empty());
    }

    #[test]
    fn validate_pattern_fields_missing() {
        let schema = json!({
            "type": "object",
            "properties": {
                "file_path": { "type": "string" }
            }
        });
        let p = field_rule("Edit", "command", MatchOp::Glob, "npm *");
        let warnings = validate_pattern_fields(&p, &schema);
        assert_eq!(warnings, vec!["command"]);
    }

    // --- value_to_string ---

    #[test]
    fn value_to_string_variants() {
        assert_eq!(value_to_string(&json!("hello")), "hello");
        assert_eq!(value_to_string(&json!(null)), "");
        assert_eq!(value_to_string(&json!(true)), "true");
        assert_eq!(value_to_string(&json!(false)), "false");
        assert_eq!(value_to_string(&json!(42)), "42");
        assert_eq!(value_to_string(&json!(2.5)), "2.5");
        // Array / object fall through to serde stringify
        assert_eq!(value_to_string(&json!([1, 2])), "[1,2]");
        assert_eq!(value_to_string(&json!({"a": 1})), "{\"a\":1}");
    }

    // --- evaluate_op edge cases ---

    #[test]
    fn evaluate_op_not_exact() {
        assert!(evaluate_op(&MatchOp::NotExact, "a", "b"));
        assert!(!evaluate_op(&MatchOp::NotExact, "a", "a"));
    }

    #[test]
    fn evaluate_op_not_regex() {
        assert!(evaluate_op(&MatchOp::NotRegex, "^rm", "ls"));
        assert!(!evaluate_op(&MatchOp::NotRegex, "^rm", "rm -rf"));
    }

    #[test]
    fn evaluate_op_invalid_regex_returns_false() {
        // Invalid regex pattern for positive match returns false
        assert!(!evaluate_op(&MatchOp::Regex, "[invalid", "anything"));
    }

    #[test]
    fn evaluate_op_invalid_not_regex_returns_true() {
        // Invalid regex for negated match returns true
        assert!(evaluate_op(&MatchOp::NotRegex, "[invalid", "anything"));
    }

    // --- resolve_path edge cases ---

    #[test]
    fn resolve_path_specific_index() {
        let val = json!({"items": ["a", "b", "c"]});
        let path = vec![PathSegment::Field("items".into()), PathSegment::Index(1)];
        let resolved = resolve_path(&val, &path);
        assert_eq!(resolved, vec![&json!("b")]);
    }

    #[test]
    fn resolve_path_index_out_of_bounds() {
        let val = json!({"items": ["a"]});
        let path = vec![PathSegment::Field("items".into()), PathSegment::Index(99)];
        assert!(resolve_path(&val, &path).is_empty());
    }

    #[test]
    fn resolve_path_index_on_non_array() {
        let val = json!({"items": "not_array"});
        let path = vec![PathSegment::Field("items".into()), PathSegment::Index(0)];
        assert!(resolve_path(&val, &path).is_empty());
    }

    #[test]
    fn resolve_path_any_index_on_non_array() {
        let val = json!({"items": "not_array"});
        let path = vec![PathSegment::Field("items".into()), PathSegment::AnyIndex];
        assert!(resolve_path(&val, &path).is_empty());
    }

    #[test]
    fn resolve_path_wildcard() {
        let val = json!({"a": {"x": 1}, "b": {"x": 2}});
        let path = vec![PathSegment::Wildcard, PathSegment::Field("x".into())];
        let resolved = resolve_path(&val, &path);
        assert_eq!(resolved.len(), 2);
    }

    #[test]
    fn resolve_path_wildcard_on_non_object() {
        let val = json!("string");
        let path = vec![PathSegment::Wildcard];
        assert!(resolve_path(&val, &path).is_empty());
    }

    #[test]
    fn resolve_path_empty() {
        let val = json!({"a": 1});
        let resolved = resolve_path(&val, &[]);
        assert_eq!(resolved, vec![&json!({"a": 1})]);
    }

    #[test]
    fn resolve_path_missing_field() {
        let val = json!({"a": 1});
        let path = vec![PathSegment::Field("b".into())];
        assert!(resolve_path(&val, &path).is_empty());
    }

    // --- normalize_wildcards edge cases ---

    #[test]
    fn normalize_single_star_adjacent_to_globstar() {
        // */** should keep the first * single since it's followed by globstar
        assert!(wildcard_match("*/**/*.rs", "src/sub/lib.rs"));
    }

    #[test]
    fn normalize_preserves_triple_stars() {
        // *** should be preserved as-is (count >= 2)
        assert!(wildcard_match("***", "anything"));
    }

    // --- schema_has_path edge cases ---

    #[test]
    fn schema_has_path_additional_properties() {
        let schema = json!({
            "type": "object",
            "additionalProperties": {
                "type": "string"
            }
        });
        assert!(schema_has_path(
            &schema,
            &[PathSegment::Field("anything".into())]
        ));
    }

    #[test]
    fn schema_has_path_additional_properties_false() {
        // additionalProperties: false (not an object) should not match
        let schema = json!({
            "type": "object",
            "additionalProperties": false
        });
        assert!(!schema_has_path(
            &schema,
            &[PathSegment::Field("missing".into())]
        ));
    }

    #[test]
    fn schema_has_path_array_items() {
        let schema = json!({
            "type": "object",
            "properties": {
                "list": {
                    "type": "array",
                    "items": {
                        "type": "object",
                        "properties": {
                            "name": { "type": "string" }
                        }
                    }
                }
            }
        });
        assert!(schema_has_path(
            &schema,
            &[
                PathSegment::Field("list".into()),
                PathSegment::AnyIndex,
                PathSegment::Field("name".into()),
            ]
        ));
        assert!(schema_has_path(
            &schema,
            &[
                PathSegment::Field("list".into()),
                PathSegment::Index(0),
                PathSegment::Field("name".into()),
            ]
        ));
    }

    #[test]
    fn schema_has_path_no_items() {
        let schema = json!({
            "type": "object",
            "properties": {
                "list": { "type": "string" }
            }
        });
        assert!(!schema_has_path(
            &schema,
            &[PathSegment::Field("list".into()), PathSegment::AnyIndex,]
        ));
    }

    #[test]
    fn schema_has_path_wildcard() {
        let schema = json!({
            "type": "object",
            "properties": {
                "a": {
                    "type": "object",
                    "properties": {
                        "id": { "type": "string" }
                    }
                },
                "b": {
                    "type": "object",
                    "properties": {
                        "id": { "type": "string" }
                    }
                }
            }
        });
        assert!(schema_has_path(
            &schema,
            &[PathSegment::Wildcard, PathSegment::Field("id".into())]
        ));
    }

    #[test]
    fn schema_has_path_wildcard_no_properties() {
        let schema = json!({
            "type": "object",
            "additionalProperties": {
                "type": "object",
                "properties": {
                    "name": { "type": "string" }
                }
            }
        });
        // Wildcard without properties falls back to additionalProperties
        assert!(schema_has_path(
            &schema,
            &[PathSegment::Wildcard, PathSegment::Field("name".into())]
        ));
    }

    #[test]
    fn schema_has_path_wildcard_no_props_no_additional() {
        let schema = json!({"type": "object"});
        assert!(!schema_has_path(
            &schema,
            &[PathSegment::Wildcard, PathSegment::Field("x".into())]
        ));
    }

    // --- validate_pattern_fields edge cases ---

    #[test]
    fn validate_pattern_fields_any_args() {
        let schema = json!({"type": "object"});
        let p = exact("Bash");
        assert!(validate_pattern_fields(&p, &schema).is_empty());
    }

    #[test]
    fn validate_pattern_fields_primary_args() {
        let schema = json!({"type": "object"});
        let p = primary("Bash", "npm *");
        assert!(validate_pattern_fields(&p, &schema).is_empty());
    }

    // --- op_precision ---

    #[test]
    fn op_precision_values() {
        assert_eq!(op_precision(&MatchOp::Exact), 3);
        assert_eq!(op_precision(&MatchOp::NotExact), 3);
        assert_eq!(op_precision(&MatchOp::Glob), 2);
        assert_eq!(op_precision(&MatchOp::NotGlob), 2);
        assert_eq!(op_precision(&MatchOp::Regex), 1);
        assert_eq!(op_precision(&MatchOp::NotRegex), 1);
    }

    // --- Multiple field conditions matching ---

    #[test]
    fn multiple_field_conditions_all_must_match() {
        let p = ToolCallPattern {
            tool: ToolMatcher::Exact("Tool".into()),
            args: ArgMatcher::Fields(vec![
                FieldCondition {
                    path: vec![PathSegment::Field("a".into())],
                    op: MatchOp::Exact,
                    value: "1".into(),
                },
                FieldCondition {
                    path: vec![PathSegment::Field("b".into())],
                    op: MatchOp::Exact,
                    value: "2".into(),
                },
            ]),
        };
        assert!(pattern_matches(&p, "Tool", &json!({"a": "1", "b": "2"})).is_match());
        assert!(!pattern_matches(&p, "Tool", &json!({"a": "1", "b": "3"})).is_match());
        assert!(!pattern_matches(&p, "Tool", &json!({"a": "1"})).is_match());
    }

    // --- Named field not_exact and not_regex ---

    #[test]
    fn named_field_not_exact() {
        let p = field_rule("Bash", "command", MatchOp::NotExact, "rm");
        assert!(pattern_matches(&p, "Bash", &json!({"command": "ls"})).is_match());
        assert!(!pattern_matches(&p, "Bash", &json!({"command": "rm"})).is_match());
    }

    #[test]
    fn named_field_not_regex() {
        let p = field_rule("Bash", "command", MatchOp::NotRegex, "^rm");
        assert!(pattern_matches(&p, "Bash", &json!({"command": "ls"})).is_match());
        assert!(!pattern_matches(&p, "Bash", &json!({"command": "rm -rf"})).is_match());
    }

    // --- infer_primary_value edge cases ---

    #[test]
    fn infer_primary_from_non_object() {
        let p = primary("Tool", "*hello*");
        assert!(pattern_matches(&p, "Tool", &json!("hello world")).is_match());
    }

    #[test]
    fn infer_primary_from_multi_key_object() {
        let p = primary("Tool", "*a*b*");
        // Multi-key objects get stringified
        assert!(pattern_matches(&p, "Tool", &json!({"a": 1, "b": 2})).is_match());
    }

    // --- Characterization: negated op on a MISSING field never matches --------
    //
    // `evaluate_field_condition` returns `false` for an unresolved field path
    // *regardless of operator polarity* (matcher.rs `resolved.is_empty()` guard).
    // So a negated condition (`!~`, `!=`, `!=~`) matches only when the field is
    // PRESENT and differs; against an ABSENT field it does NOT match. A rule like
    // "deny Bash unless command != rm" therefore does NOT fire when `command` is
    // absent — the root of a permission fail-open. Pinned here; do not "fix" the
    // shared matcher (a permission-layer fix is planned separately).
    #[test]
    fn negated_op_present_field_matches_absent_field_does_not() {
        for (op, present_hit, present_miss) in [
            (
                MatchOp::NotExact,
                json!({"command": "ls"}),
                json!({"command": "rm"}),
            ),
            (
                MatchOp::NotGlob,
                json!({"command": "ls"}),
                json!({"command": "rm -rf /"}),
            ),
            (
                MatchOp::NotRegex,
                json!({"command": "ls"}),
                json!({"command": "rm -rf"}),
            ),
        ] {
            let value = match op {
                MatchOp::NotExact => "rm",
                MatchOp::NotGlob => "rm *",
                MatchOp::NotRegex => "^rm",
                _ => unreachable!(),
            };
            let p = field_rule("Bash", "command", op, value);
            // Present & differing ⇒ the negated condition matches.
            assert!(
                pattern_matches(&p, "Bash", &present_hit).is_match(),
                "present differing field should match for {op:?}"
            );
            // Present & equal/covered ⇒ negated condition fails.
            assert!(
                !pattern_matches(&p, "Bash", &present_miss).is_match(),
                "present matching field should not match for {op:?}"
            );
            // ABSENT ⇒ negated condition does NOT match (the fail-open pin).
            assert!(
                !pattern_matches(&p, "Bash", &json!({})).is_match(),
                "absent field must NOT match even for negated op {op:?}"
            );
        }
    }

    // --- Characterization: negated op over an array path is EXISTENTIAL -------
    //
    // `evaluate_field_condition` is `resolved.iter().any(...)`. With a multi-value
    // path (`items[*].name`) a negated condition matches when *at least one*
    // element differs — NOT when *all* differ. So `items[*].name != "x"` matches
    // even if some element equals "x", as long as another differs.
    #[test]
    fn negated_op_over_array_matches_if_any_element_differs() {
        let p = ToolCallPattern {
            tool: ToolMatcher::Exact("Tool".into()),
            args: ArgMatcher::Fields(vec![FieldCondition {
                path: vec![
                    PathSegment::Field("items".into()),
                    PathSegment::AnyIndex,
                    PathSegment::Field("name".into()),
                ],
                op: MatchOp::NotExact,
                value: "x".into(),
            }]),
        };
        // One element equals "x", another differs ⇒ existential `any` ⇒ MATCH.
        assert!(
            pattern_matches(
                &p,
                "Tool",
                &json!({"items": [{"name": "x"}, {"name": "y"}]})
            )
            .is_match()
        );
        // Every element equals "x" ⇒ no element differs ⇒ no match.
        assert!(
            !pattern_matches(
                &p,
                "Tool",
                &json!({"items": [{"name": "x"}, {"name": "x"}]})
            )
            .is_match()
        );
    }

    // --- Characterization: tool_kind dominates arg specificity ----------------
    //
    // `Specificity` derives `Ord` field-by-field in declaration order, so
    // `tool_kind` outranks `has_args`: an exact-tool/no-args match is MORE
    // specific than a glob-tool/with-args match.
    #[test]
    fn specificity_tool_kind_outranks_args() {
        let exact_no_args = pattern_matches(&exact("Bash"), "Bash", &json!({"command": "npm i"}));
        let glob_with_args = pattern_matches(
            &ToolCallPattern::tool_glob("Bas*").with_args(ArgMatcher::Primary {
                op: MatchOp::Glob,
                value: "npm *".into(),
            }),
            "Bash",
            &json!({"command": "npm i"}),
        );
        if let (MatchResult::Match { specificity: a }, MatchResult::Match { specificity: b }) =
            (&exact_no_args, &glob_with_args)
        {
            assert!(a > b, "exact-tool/no-args outranks glob-tool/with-args");
        } else {
            panic!("both should match");
        }
    }

    // --- Specificity saturating boundaries -----------------------------------
    //
    // `field_count` is `conditions.len().min(255) as u8`, and `field_precision`
    // is accumulated with `u8::saturating_add`. Both cap at 255. These pin the
    // exact cap semantics at / below / over the boundary.

    /// Build `Fields` with `n` identical conditions on `f` that all match
    /// `{"f": "x"}` under the given operator.
    fn n_fields(n: usize, op: MatchOp, value: &str) -> ToolCallPattern {
        let conditions = (0..n)
            .map(|_| FieldCondition {
                path: vec![PathSegment::Field("f".into())],
                op,
                value: value.into(),
            })
            .collect();
        ToolCallPattern {
            tool: ToolMatcher::Exact("T".into()),
            args: ArgMatcher::Fields(conditions),
        }
    }

    fn matched_specificity(p: &ToolCallPattern, args: &Value) -> Specificity {
        match pattern_matches(p, "T", args) {
            MatchResult::Match { specificity } => specificity,
            MatchResult::NoMatch => panic!("expected a match"),
        }
    }

    #[test]
    fn field_count_saturates_at_255() {
        // Glob against value "*" matches any string -> all conditions pass.
        let args = json!({"f": "x"});
        // Below the cap: field_count reflects the real count.
        assert_eq!(
            matched_specificity(&n_fields(254, MatchOp::Glob, "*"), &args).field_count,
            254
        );
        // Exactly at the cap.
        assert_eq!(
            matched_specificity(&n_fields(255, MatchOp::Glob, "*"), &args).field_count,
            255
        );
        // Over the cap: `.min(255)` saturates.
        assert_eq!(
            matched_specificity(&n_fields(300, MatchOp::Glob, "*"), &args).field_count,
            255
        );
    }

    #[test]
    fn field_precision_saturates_at_255() {
        let args = json!({"f": "x"});
        // Below the cap: precision is the true sum (Exact => 3 each).
        let below = matched_specificity(&n_fields(3, MatchOp::Exact, "x"), &args);
        assert_eq!(below.field_precision, 9);
        assert_eq!(below.field_count, 3);
        // Enough Exact conditions (3 each) overflow a u8; saturating_add caps
        // the sum at 255 even though the field_count keeps climbing to its own
        // 255 cap.
        let over = matched_specificity(&n_fields(100, MatchOp::Exact, "x"), &args);
        assert_eq!(over.field_precision, 255);
        assert_eq!(over.field_count, 100);
    }

    #[test]
    fn wildcard_match_preserves_multibyte_utf8_characters() {
        // normalize_wildcards previously pushed raw bytes as Latin-1 chars,
        // silently breaking every non-ASCII glob/deny rule.
        assert!(wildcard_match("café", "café"));
        assert!(wildcard_match("*删除*", "rm -rf 删除文件"));
        assert!(wildcard_match("src/**/*中文*.rs", "src/模块/中文测试.rs"));
        assert!(!wildcard_match("*删除*", "rm -rf safe"));
    }
}
