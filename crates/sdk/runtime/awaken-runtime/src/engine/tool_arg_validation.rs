//! Pre-dispatch JSON Schema argument validation with actionable self-healing diagnostics.
//!
//! Validates model-emitted tool call arguments against the declared `ToolDescriptor.parameters`
//! schema right before executor dispatch (after permission evaluation). Weak and mid-size models
//! often drop required keys, pass stringified numbers/booleans, or miss enum spellings; failing
//! deterministically before side effects with field-level schema guidance enables 1-turn self-healing
//! without invoking external MCP servers or local executors on malformed input.

use std::borrow::Cow;
use std::collections::BTreeSet;

use awaken_runtime_contract::resolved::ToolDescriptor;
use serde_json::Value;

/// Coerce unambiguous stringified JSON literals (e.g. `"[84, 100]"`, `"120000"`,
/// `"true"`) into their declared non-string JSON Schema types before validation
/// and dispatch.
///
/// Safety invariants:
/// - Never alters fields whose schema permits `"string"` (or has no declared type).
/// - Never alters non-string values or strings that do not parse into a JSON
///   value matching the declared type (malformed strings remain untouched so
///   [`validate_tool_arguments`] fails closed with field-level guidance).
pub(crate) fn normalize_tool_arguments<'a>(
    descriptor: &ToolDescriptor,
    arguments: &'a Value,
) -> Cow<'a, Value> {
    let Some(schema) = descriptor.parameters.as_object() else {
        return Cow::Borrowed(arguments);
    };
    let Some(prop_map) = schema.get("properties").and_then(Value::as_object) else {
        return Cow::Borrowed(arguments);
    };
    let Some(args) = arguments.as_object() else {
        return Cow::Borrowed(arguments);
    };
    let required_keys: BTreeSet<&str> = schema
        .get("required")
        .and_then(Value::as_array)
        .map(|items| items.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();

    let mut mutated: Option<serde_json::Map<String, Value>> = None;
    for (key, value) in args {
        let Some(raw) = value.as_str() else {
            continue;
        };
        let Some(prop_schema) = prop_map.get(key).and_then(Value::as_object) else {
            continue;
        };
        let Some(expected_type) = prop_schema.get("type") else {
            continue;
        };
        if schema_type_allows(expected_type, "string") {
            continue;
        }
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(parsed) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        let allows_null = !required_keys.contains(key.as_str()) || schema_allows_null(prop_schema);
        let accepted =
            matches_schema_type(&parsed, expected_type) || (parsed.is_null() && allows_null);
        if accepted {
            let map = mutated.get_or_insert_with(|| args.clone());
            map.insert(key.clone(), parsed);
        }
    }

    match mutated {
        Some(map) => Cow::Owned(Value::Object(map)),
        None => Cow::Borrowed(arguments),
    }
}

/// Validate `arguments` against explicitly declared constraints in `descriptor.parameters`.
///
/// Loose schemas (those declaring neither `properties` nor `required`) pass through unchanged.
pub(crate) fn validate_tool_arguments(
    descriptor: &ToolDescriptor,
    arguments: &Value,
) -> Result<(), String> {
    let Some(schema) = descriptor.parameters.as_object() else {
        return Ok(());
    };
    let props = schema.get("properties").and_then(Value::as_object);
    let required = schema.get("required").and_then(Value::as_array);
    if props.is_none() && required.is_none() {
        return Ok(());
    }

    let Some(args) = arguments.as_object() else {
        return Err(format!(
            "invalid arguments for `{}`: expected JSON object, got {}. Retry with a JSON object matching the tool schema.",
            descriptor.id,
            json_kind(arguments)
        ));
    };

    let mut violations = Vec::new();
    let mut required_keys = BTreeSet::new();

    if let Some(req_keys) = required {
        for req in req_keys {
            let Some(key) = req.as_str() else {
                continue;
            };
            required_keys.insert(key);
            match args.get(key) {
                None => violations.push(format!("missing required field `{key}`")),
                Some(Value::Null) if !property_allows_null(props, key) => {
                    violations.push(format!("required field `{key}` must not be null"));
                }
                Some(_) => {}
            }
        }
    }

    if let Some(prop_map) = props {
        let forbid_extra = schema.get("additionalProperties") == Some(&Value::Bool(false));
        for (key, value) in args {
            let Some(prop_schema) = prop_map.get(key).and_then(Value::as_object) else {
                if forbid_extra {
                    let mut allowed: Vec<&str> = prop_map.keys().map(String::as_str).collect();
                    allowed.sort_unstable();
                    violations.push(format!(
                        "unexpected field `{key}` (allowed fields: {})",
                        allowed.join(", ")
                    ));
                }
                continue;
            };
            if value.is_null()
                && (!required_keys.contains(key.as_str()) || schema_allows_null(prop_schema))
            {
                continue;
            }
            if let Some(expected_type) = prop_schema.get("type")
                && !matches_schema_type(value, expected_type)
            {
                violations.push(format!(
                    "field `{key}` must have type {} (got {})",
                    format_expected_type(expected_type),
                    json_kind(value)
                ));
                continue;
            }
            if let Some(allowed_values) = prop_schema.get("enum").and_then(Value::as_array)
                && !allowed_values.is_empty()
                && !allowed_values.iter().any(|allowed| allowed == value)
            {
                let rendered: Vec<String> = allowed_values.iter().map(Value::to_string).collect();
                violations.push(format!(
                    "field `{key}` must be one of [{}] (got {value})",
                    rendered.join(", ")
                ));
            }
            if let Some(num) = value.as_f64() {
                if let Some(min) = prop_schema.get("minimum").and_then(Value::as_f64)
                    && num < min
                {
                    violations.push(format!("field `{key}` must be >= {min} (got {value})"));
                }
                if let Some(max) = prop_schema.get("maximum").and_then(Value::as_f64)
                    && num > max
                {
                    violations.push(format!("field `{key}` must be <= {max} (got {value})"));
                }
            }
        }
    }

    if violations.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "invalid arguments for `{}`: {}. Retry with valid arguments matching the tool schema.",
            descriptor.id,
            violations.join("; ")
        ))
    }
}

fn property_allows_null(props: Option<&serde_json::Map<String, Value>>, key: &str) -> bool {
    props
        .and_then(|map| map.get(key))
        .and_then(Value::as_object)
        .is_some_and(schema_allows_null)
}

fn schema_allows_null(prop_schema: &serde_json::Map<String, Value>) -> bool {
    match prop_schema.get("type") {
        Some(Value::String(kind)) if kind == "null" => return true,
        Some(Value::Array(kinds)) if kinds.iter().any(|v| v.as_str() == Some("null")) => {
            return true;
        }
        _ => {}
    }
    for comb in ["anyOf", "oneOf"] {
        if let Some(variants) = prop_schema.get(comb).and_then(Value::as_array)
            && variants
                .iter()
                .any(|v| v.get("type").and_then(Value::as_str) == Some("null"))
        {
            return true;
        }
    }
    false
}

fn schema_type_allows(expected: &Value, needle: &str) -> bool {
    match expected {
        Value::String(kind) => kind == needle,
        Value::Array(kinds) => kinds.iter().any(|kind| kind.as_str() == Some(needle)),
        _ => false,
    }
}

fn matches_schema_type(value: &Value, expected: &Value) -> bool {
    match expected {
        Value::String(kind) => matches_single_type(value, kind),
        Value::Array(kinds) => kinds
            .iter()
            .filter_map(Value::as_str)
            .any(|kind| matches_single_type(value, kind)),
        _ => true,
    }
}

fn matches_single_type(value: &Value, kind: &str) -> bool {
    match kind {
        "string" => value.is_string(),
        "boolean" => value.is_boolean(),
        "array" => value.is_array(),
        "object" => value.is_object(),
        "null" => value.is_null(),
        "number" => value.is_number(),
        "integer" => value.is_i64() || value.is_u64(),
        _ => true,
    }
}

fn format_expected_type(expected: &Value) -> String {
    match expected {
        Value::String(kind) => kind.clone(),
        Value::Array(kinds) => kinds
            .iter()
            .filter_map(Value::as_str)
            .collect::<Vec<_>>()
            .join("|"),
        _ => "valid".into(),
    }
}

fn json_kind(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(n) if n.is_i64() || n.is_u64() => "integer",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn desc(parameters: Value) -> ToolDescriptor {
        ToolDescriptor::pinned(
            "test",
            "create_ticket",
            "Create a support ticket",
            parameters,
        )
    }

    #[test]
    fn reports_missing_required_type_enum_bounds_and_extra_fields() {
        let descriptor = desc(json!({
            "type": "object",
            "properties": {
                "title": { "type": "string" },
                "priority": { "type": "integer", "minimum": 1, "maximum": 5 },
                "state": { "type": "string", "enum": ["open", "closed"] }
            },
            "required": ["title", "priority"],
            "additionalProperties": false
        }));

        let err = validate_tool_arguments(
            &descriptor,
            &json!({
                "priority": "high",
                "state": "ACTIVE",
                "bogus": true
            }),
        )
        .unwrap_err();
        assert!(err.contains("missing required field `title`"), "{err}");
        assert!(
            err.contains("field `priority` must have type integer"),
            "{err}"
        );
        assert!(
            err.contains("must be one of [\"open\", \"closed\"]"),
            "{err}"
        );
        assert!(err.contains("unexpected field `bogus`"), "{err}");

        let range_err =
            validate_tool_arguments(&descriptor, &json!({ "title": "Fix login", "priority": 9 }))
                .unwrap_err();
        assert!(range_err.contains("must be <= 5"), "{range_err}");

        assert!(
            validate_tool_arguments(
                &descriptor,
                &json!({ "title": "Fix login", "priority": 2, "state": "open" })
            )
            .is_ok()
        );
    }

    #[test]
    fn passes_loose_schemas_and_nullable_unions() {
        let loose = desc(json!({ "type": "object" }));
        assert!(validate_tool_arguments(&loose, &json!({ "any": 123 })).is_ok());

        let nullable = desc(json!({
            "type": "object",
            "properties": {
                "note": { "type": ["string", "null"] }
            },
            "required": ["note"]
        }));
        assert!(validate_tool_arguments(&nullable, &json!({ "note": null })).is_ok());
    }

    #[test]
    fn normalizes_stringified_non_string_literals_and_fails_closed_otherwise() {
        // Cause/effect decision table:
        // C1 schema type = {array, integer, boolean, object, string, string|integer}
        // C2 raw string value = {valid matching literal, wrong JSON type, non-JSON prose, "null"}
        // Rules:
        // R1: array + "[84, 100]" -> Array([84, 100]) (passes validation)
        // R2: integer + "120000" -> Number(120000) (passes validation)
        // R3: boolean + "true" -> Bool(true) (passes validation)
        // R4: string + "123" -> stays String("123") (never mutates string-typed fields)
        // R5: integer + "12.5" or "high" -> left untouched -> rejected fail-closed
        // R6: optional array + null (or "null") -> accepted; required integer + "null" -> rejected
        let descriptor = desc(json!({
            "type": "object",
            "properties": {
                "file_path": { "type": "string" },
                "view_range": { "type": "array", "items": { "type": "integer" } },
                "timeout_ms": { "type": "integer", "minimum": 0, "maximum": 600000 },
                "replace_all": { "type": "boolean" },
                "label": { "type": ["string", "integer"] },
                "req_count": { "type": "integer" }
            },
            "required": ["file_path", "req_count"]
        }));

        let raw_coerced = json!({
            "file_path": "123",
            "view_range": "[84, 100]",
            "timeout_ms": "120000",
            "replace_all": "true",
            "label": "42",
            "req_count": "5"
        });
        let coerced = normalize_tool_arguments(&descriptor, &raw_coerced);
        assert_eq!(coerced["file_path"], json!("123"), "R4 string untouched");
        assert_eq!(coerced["view_range"], json!([84, 100]), "R1 array coerced");
        assert_eq!(coerced["timeout_ms"], json!(120000), "R2 integer coerced");
        assert_eq!(coerced["replace_all"], json!(true), "R3 boolean coerced");
        assert_eq!(
            coerced["label"],
            json!("42"),
            "R4 union allowing string untouched"
        );
        assert_eq!(
            coerced["req_count"],
            json!(5),
            "R2 required integer coerced"
        );
        assert!(validate_tool_arguments(&descriptor, coerced.as_ref()).is_ok());

        // R5: float/prose strings for integer stay untouched and fail closed.
        for bad in ["12.5", "high", "[1,2]"] {
            let args = json!({"file_path": "a.py", "req_count": bad});
            let normalized = normalize_tool_arguments(&descriptor, &args);
            assert_eq!(normalized.as_ref(), &args, "R5 no coercion for {bad}");
            assert!(
                validate_tool_arguments(&descriptor, normalized.as_ref()).is_err(),
                "R5 rejects {bad}"
            );
        }

        // R6: optional field accepts explicit null and stringified "null"; required non-nullable rejects both.
        let raw_opt_null = json!({"file_path": "a.py", "req_count": 1, "view_range": "null"});
        let opt_null = normalize_tool_arguments(&descriptor, &raw_opt_null);
        assert_eq!(opt_null["view_range"], Value::Null, "R6 optional null");
        assert!(validate_tool_arguments(&descriptor, opt_null.as_ref()).is_ok());

        let raw_req_null = json!({"file_path": "a.py", "req_count": "null"});
        let req_null = normalize_tool_arguments(&descriptor, &raw_req_null);
        assert!(
            validate_tool_arguments(&descriptor, req_null.as_ref()).is_err(),
            "R6 required rejects null"
        );
    }
}
