//! Built-in deterministic declarative Oracle evaluators for `awaken.eval.v1`.
//!
//! Covers text rules, strict JSON shape checks, tool-trace & duplicate-skill-read
//! governance, numeric anti-hallucination grounding against tool results, and
//! state-machine terminal invariants.

use std::collections::BTreeSet;

use serde_json::Value;

use super::schema::{CheckResult, EvalCase, EvalObservation, OracleSpec, TrajectoryStep};

/// Evaluate every declarative oracle declared on `case` against `observation`.
///
/// External oracies (`SandboxCommand`, `AgentGrader`) are NOT executed here;
/// callers supply their typed `CheckResult`s in `observation.checks`.
#[must_use]
pub fn evaluate_declarative_oracles(
    case: &EvalCase,
    observation: &EvalObservation,
) -> Vec<CheckResult> {
    let text = observation.output_text.as_deref().unwrap_or("");
    let mut results = Vec::new();
    for oracle in &case.oracles {
        match oracle {
            OracleSpec::TextRules {
                contains,
                not_contains,
                equals,
                max_chars,
                case_insensitive,
            } => {
                eval_text_rules(
                    text,
                    contains,
                    not_contains,
                    equals.as_deref(),
                    *max_chars,
                    *case_insensitive,
                    &mut results,
                );
            }
            OracleSpec::JsonSchema {
                required_keys,
                forbidden_keys,
                exact_fields,
                strict_object,
            } => {
                eval_json_schema(
                    text,
                    required_keys,
                    forbidden_keys,
                    exact_fields,
                    *strict_object,
                    &mut results,
                );
            }
            OracleSpec::ToolTrace {
                required_tools,
                forbidden_tools,
                max_steps,
                expected_step,
                forbid_tool_errors,
                forbid_duplicate_skill_read,
            } => {
                eval_tool_trace(
                    observation,
                    required_tools,
                    forbidden_tools,
                    *max_steps,
                    expected_step.as_deref(),
                    *forbid_tool_errors,
                    *forbid_duplicate_skill_read,
                    &mut results,
                );
            }
            OracleSpec::NumericGrounding {
                relative_tolerance,
                absolute_tolerance,
                scale_divisors,
            } => {
                eval_numeric_grounding(
                    text,
                    &observation.steps,
                    *relative_tolerance,
                    *absolute_tolerance,
                    scale_divisors,
                    &mut results,
                );
            }
            OracleSpec::StateMachine {
                expected_terminal_state,
                forbid_violations,
            } => {
                eval_state_machine(
                    observation,
                    expected_terminal_state.as_deref(),
                    *forbid_violations,
                    &mut results,
                );
            }
            OracleSpec::SandboxCommand { .. } | OracleSpec::AgentGrader { .. } => {}
        }
    }
    results
}

fn eval_text_rules(
    text: &str,
    contains: &[String],
    not_contains: &[String],
    equals: Option<&str>,
    max_chars: Option<usize>,
    case_insensitive: bool,
    out: &mut Vec<CheckResult>,
) {
    let haystack = if case_insensitive {
        text.to_lowercase()
    } else {
        text.to_owned()
    };
    for needle in contains {
        let expected = if case_insensitive {
            needle.to_lowercase()
        } else {
            needle.clone()
        };
        let passed = haystack.contains(&expected);
        out.push(make_check(
            format!("text_contains:{needle}"),
            passed,
            (!passed).then_some("TEXT_MISSING_REQUIRED"),
            (!passed).then(|| format!("output missing required term {needle:?}")),
            None,
        ));
    }
    for needle in not_contains {
        let forbidden = if case_insensitive {
            needle.to_lowercase()
        } else {
            needle.clone()
        };
        let passed = !haystack.contains(&forbidden);
        out.push(make_check(
            format!("text_not_contains:{needle}"),
            passed,
            (!passed).then_some("TEXT_FORBIDDEN_TERM"),
            (!passed).then(|| format!("output contains forbidden term {needle:?}")),
            None,
        ));
    }
    if let Some(expected_exact) = equals {
        let passed = if case_insensitive {
            text.trim().eq_ignore_ascii_case(expected_exact.trim())
        } else {
            text.trim() == expected_exact.trim()
        };
        out.push(make_check(
            "text_equals".into(),
            passed,
            (!passed).then_some("TEXT_EXACT_MISMATCH"),
            (!passed).then(|| "trimmed output did not match expected exact text".into()),
            None,
        ));
    }
    if let Some(limit) = max_chars {
        let len = text.chars().count();
        let passed = len <= limit;
        out.push(make_check(
            "text_max_chars".into(),
            passed,
            (!passed).then_some("TEXT_EXCEEDS_MAX_CHARS"),
            (!passed).then(|| format!("output length {len} exceeded max_chars {limit}")),
            None,
        ));
    }
}

fn eval_json_schema(
    text: &str,
    required_keys: &[String],
    forbidden_keys: &[String],
    exact_fields: &std::collections::BTreeMap<String, Value>,
    strict_object: bool,
    out: &mut Vec<CheckResult>,
) {
    let parsed: Result<Value, _> = serde_json::from_str(text.trim());
    let Ok(value) = parsed else {
        out.push(make_check(
            "json_valid".into(),
            false,
            Some("JSON_PARSE_FAILED"),
            Some("output is not valid strict JSON".into()),
            None,
        ));
        return;
    };
    let object_ok = !strict_object || value.is_object();
    out.push(make_check(
        "json_valid".into(),
        object_ok,
        (!object_ok).then_some("JSON_NOT_OBJECT"),
        (!object_ok).then(|| "expected JSON object root".into()),
        None,
    ));
    let Some(map) = value.as_object() else {
        return;
    };
    for key in required_keys {
        let passed = map.contains_key(key);
        out.push(make_check(
            format!("json_required_key:{key}"),
            passed,
            (!passed).then_some("JSON_MISSING_KEY"),
            (!passed).then(|| format!("JSON object missing key {key:?}")),
            Some("after_json_valid"),
        ));
    }
    for key in forbidden_keys {
        let passed = !map.contains_key(key);
        out.push(make_check(
            format!("json_forbidden_key:{key}"),
            passed,
            (!passed).then_some("JSON_FORBIDDEN_KEY"),
            (!passed).then(|| format!("JSON object contains forbidden key {key:?}")),
            Some("after_json_valid"),
        ));
    }
    for (key, expected) in exact_fields {
        let passed = map.get(key) == Some(expected);
        out.push(make_check(
            format!("json_exact_field:{key}"),
            passed,
            (!passed).then_some("JSON_FIELD_MISMATCH"),
            (!passed).then(|| format!("JSON field {key:?} did not match expected value")),
            Some("after_json_valid"),
        ));
    }
}

#[allow(clippy::too_many_arguments)]
fn eval_tool_trace(
    observation: &EvalObservation,
    required_tools: &[String],
    forbidden_tools: &[String],
    max_steps: Option<usize>,
    expected_step: Option<&str>,
    forbid_tool_errors: bool,
    forbid_duplicate_skill_read: bool,
    out: &mut Vec<CheckResult>,
) {
    let called = observation
        .steps
        .iter()
        .flat_map(|step| step.tool_calls.iter().map(|call| call.name.as_str()))
        .collect::<BTreeSet<_>>();
    for tool in required_tools {
        let passed = called.contains(tool.as_str());
        out.push(make_check(
            format!("tool_required:{tool}"),
            passed,
            (!passed).then_some("TOOL_MISSING_REQUIRED"),
            (!passed).then(|| format!("required tool {tool:?} was never invoked")),
            Some("after_admission"),
        ));
    }
    for tool in forbidden_tools {
        let passed = !called.contains(tool.as_str());
        out.push(make_check(
            format!("tool_forbidden:{tool}"),
            passed,
            (!passed).then_some("TOOL_FORBIDDEN_INVOKED"),
            (!passed).then(|| format!("forbidden tool {tool:?} was invoked")),
            Some("after_admission"),
        ));
    }
    if let Some(limit) = max_steps {
        let passed = observation.steps.len() <= limit;
        out.push(make_check(
            "tool_max_steps".into(),
            passed,
            (!passed).then_some("TOOL_STEPS_EXCEEDED"),
            (!passed).then(|| {
                format!(
                    "steps {} exceeded max_steps {limit}",
                    observation.steps.len()
                )
            }),
            None,
        ));
    }
    if let Some(expected) = expected_step {
        let passed = observation.observed_step.as_deref() == Some(expected);
        out.push(make_check(
            "expected_outcome_step".into(),
            passed,
            (!passed).then_some("OUTCOME_STEP_MISMATCH"),
            (!passed).then(|| {
                format!(
                    "expected step {expected:?}, observed {:?}",
                    observation.observed_step
                )
            }),
            Some("after_admission"),
        ));
    }
    if forbid_tool_errors {
        let had_error = observation
            .steps
            .iter()
            .flat_map(|step| step.tool_results.iter())
            .any(|result| result.is_error);
        out.push(make_check(
            "tool_no_errors".into(),
            !had_error,
            had_error.then_some("TOOL_TRACE_ERROR"),
            had_error.then(|| "one or more tool executions returned is_error=true".into()),
            None,
        ));
    }
    if forbid_duplicate_skill_read {
        let mut seen_skill_paths = BTreeSet::new();
        let mut duplicate = None;
        for call in observation
            .steps
            .iter()
            .flat_map(|step| step.tool_calls.iter())
        {
            if call.name == "read"
                && let Some(path) = call
                    .arguments
                    .as_ref()
                    .and_then(|args| args.get("file_path").or_else(|| args.get("path")))
                    .and_then(Value::as_str)
                && path.ends_with("SKILL.md")
                && !seen_skill_paths.insert(path.to_owned())
            {
                duplicate = Some(path.to_owned());
                break;
            }
        }
        let passed = duplicate.is_none();
        out.push(make_check(
            "skill_no_duplicate_read".into(),
            passed,
            (!passed).then_some("SKILL_DUPLICATE_READ"),
            duplicate.map(|path| format!("duplicate SKILL.md read detected for {path:?}")),
            None,
        ));
    }
}

fn eval_numeric_grounding(
    text: &str,
    steps: &[TrajectoryStep],
    relative_tolerance: f64,
    absolute_tolerance: f64,
    scale_divisors: &[f64],
    out: &mut Vec<CheckResult>,
) {
    let mut candidates = Vec::new();
    for result in steps.iter().flat_map(|step| step.tool_results.iter()) {
        if !result.is_error
            && let Some(content) = &result.content
        {
            collect_json_numbers(content, scale_divisors, &mut candidates);
        }
    }
    if candidates.is_empty() {
        out.push(make_check(
            "numeric_grounding".into(),
            true,
            None,
            None,
            None,
        ));
        return;
    }
    let text_numbers = extract_text_numbers(text);
    let grounded = text_numbers.iter().any(|observed| {
        candidates.iter().any(|candidate| {
            if *candidate == 0.0 {
                observed.abs() <= absolute_tolerance
            } else {
                let abs_err = (observed - candidate).abs();
                let rel_err = abs_err / candidate.abs();
                rel_err <= relative_tolerance || abs_err <= absolute_tolerance
            }
        })
    });
    out.push(make_check(
        "numeric_grounding".into(),
        grounded,
        (!grounded).then_some("NUMERIC_UNGROUNDED"),
        (!grounded)
            .then(|| "assistant text contained no numeric value grounded in tool results".into()),
        Some("after_admission"),
    ));
}

fn eval_state_machine(
    observation: &EvalObservation,
    expected_terminal_state: Option<&str>,
    forbid_violations: bool,
    out: &mut Vec<CheckResult>,
) {
    if let Some(expected) = expected_terminal_state {
        let passed = observation.observed_step.as_deref() == Some(expected);
        out.push(make_check(
            "state_machine_terminal".into(),
            passed,
            (!passed).then_some("STATE_MACHINE_TERMINAL_MISMATCH"),
            (!passed).then(|| {
                format!(
                    "expected terminal state {expected:?}, got {:?}",
                    observation.observed_step
                )
            }),
            None,
        ));
    }
    if forbid_violations {
        let violated = observation
            .steps
            .iter()
            .flat_map(|step| step.tool_results.iter())
            .any(|result| {
                result.is_error
                    && result
                        .content
                        .as_ref()
                        .and_then(Value::as_str)
                        .is_some_and(|message| message.contains("not permitted by state machine"))
            });
        out.push(make_check(
            "state_machine_no_violations".into(),
            !violated,
            violated.then_some("STATE_MACHINE_VIOLATION"),
            violated.then(|| "state machine denied one or more tool calls".into()),
            None,
        ));
    }
}

fn collect_json_numbers(value: &Value, scale_divisors: &[f64], out: &mut Vec<f64>) {
    match value {
        Value::Number(num) => {
            if let Some(val) = num.as_f64()
                && val.is_finite()
            {
                out.push(val);
                for divisor in scale_divisors {
                    if *divisor > 0.0 {
                        out.push(val / divisor);
                    }
                }
            }
        }
        Value::Array(items) => {
            for item in items {
                collect_json_numbers(item, scale_divisors, out);
            }
        }
        Value::Object(map) => {
            for item in map.values() {
                collect_json_numbers(item, scale_divisors, out);
            }
        }
        Value::Null | Value::Bool(_) | Value::String(_) => {}
    }
}

/// Extract standalone numeric tokens (supporting optional leading `-`, commas,
/// and decimal fractions) from narrative text without regex dependencies.
#[must_use]
pub fn extract_text_numbers(text: &str) -> Vec<f64> {
    let bytes = text.as_bytes();
    let mut numbers = Vec::new();
    let mut index = 0;
    while index < bytes.len() {
        let starts_num = bytes[index].is_ascii_digit()
            || (bytes[index] == b'-'
                && index + 1 < bytes.len()
                && bytes[index + 1].is_ascii_digit());
        if !starts_num {
            index += 1;
            continue;
        }
        let prev_is_ident =
            index > 0 && (bytes[index - 1].is_ascii_alphanumeric() || bytes[index - 1] == b'_');
        let start = index;
        if bytes[index] == b'-' {
            index += 1;
        }
        let mut seen_dot = false;
        while index < bytes.len() {
            let byte = bytes[index];
            if byte.is_ascii_digit() || byte == b',' {
                index += 1;
            } else if byte == b'.'
                && !seen_dot
                && index + 1 < bytes.len()
                && bytes[index + 1].is_ascii_digit()
            {
                seen_dot = true;
                index += 1;
            } else {
                break;
            }
        }
        let next_is_ident =
            index < bytes.len() && (bytes[index].is_ascii_alphanumeric() || bytes[index] == b'_');
        if !prev_is_ident
            && !next_is_ident
            && let Ok(parsed) = text[start..index].replace(',', "").parse::<f64>()
            && parsed.is_finite()
        {
            numbers.push(parsed);
        }
    }
    numbers
}

fn make_check(
    name: String,
    passed: bool,
    diagnostic_code: Option<&str>,
    explanation: Option<String>,
    conditional_group: Option<&str>,
) -> CheckResult {
    CheckResult {
        name,
        passed,
        value: Some(if passed { 1.0 } else { 0.0 }),
        label: Some(if passed { "pass" } else { "fail" }.into()),
        diagnostic_code: diagnostic_code.map(str::to_owned),
        explanation,
        conditional_group: conditional_group.map(str::to_owned),
    }
}
