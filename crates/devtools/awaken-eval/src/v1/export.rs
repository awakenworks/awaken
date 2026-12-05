//! Industry-standard exporters for `awaken.eval.v1`:
//! - OpenTelemetry GenAI `gen_ai.evaluation.result` event payloads;
//! - Inspect AI `EvalLog` (version 2) JSON logs for `inspect view` auditing.

use std::collections::BTreeMap;

use serde_json::{Value, json};

use super::schema::{EvalObservation, EvalReport, EvalRunManifest, EvalSuite, GateVerdict};

/// Export OpenTelemetry GenAI semantic-convention `gen_ai.evaluation.result`
/// event records suitable for OTLP ingestion or offline log bridges.
#[must_use]
pub fn export_otel_events(
    manifest: &EvalRunManifest,
    observations: &[EvalObservation],
    report: &EvalReport,
) -> Value {
    let mut events = Vec::new();
    for obs in observations {
        let response_model = obs
            .response_model
            .as_deref()
            .or(manifest.model_route.response_model.as_deref());
        if obs.is_infra_failure() {
            events.push(json!({
                "event.name": "gen_ai.evaluation.result",
                "attributes": {
                    "gen_ai.provider.name": manifest.model_route.provider_name,
                    "gen_ai.request.model": manifest.model_route.request_model,
                    "gen_ai.response.model": response_model,
                    "gen_ai.usage.input_tokens": obs.input_tokens,
                    "gen_ai.usage.output_tokens": obs.output_tokens,
                    "gen_ai.evaluation.name": manifest.suite_id,
                    "gen_ai.evaluation.score.label": "infra_failed",
                    "error.type": obs.error_type.as_deref().unwrap_or("infra_failure"),
                    "awaken.eval.run_id": manifest.run_id,
                    "awaken.eval.case_id": obs.case_id,
                    "awaken.eval.repetition": obs.repetition,
                    "awaken.eval.split": obs.split.as_str(),
                    "awaken.eval.suite_digest": manifest.suite_digest,
                }
            }));
            continue;
        }
        let passed = obs.quality_passed();
        events.push(json!({
            "event.name": "gen_ai.evaluation.result",
            "attributes": {
                "gen_ai.provider.name": manifest.model_route.provider_name,
                "gen_ai.request.model": manifest.model_route.request_model,
                "gen_ai.response.model": response_model,
                "gen_ai.usage.input_tokens": obs.input_tokens,
                "gen_ai.usage.output_tokens": obs.output_tokens,
                "gen_ai.evaluation.name": format!("{}:fpar", manifest.suite_id),
                "gen_ai.evaluation.score.value": if passed { 1.0 } else { 0.0 },
                "gen_ai.evaluation.score.label": if passed { "pass" } else { "fail" },
                "awaken.eval.run_id": manifest.run_id,
                "awaken.eval.case_id": obs.case_id,
                "awaken.eval.repetition": obs.repetition,
                "awaken.eval.split": obs.split.as_str(),
                "awaken.eval.suite_digest": manifest.suite_digest,
                "awaken.eval.latency_ms": obs.latency_ms,
            }
        }));
        for check in &obs.checks {
            events.push(json!({
                "event.name": "gen_ai.evaluation.result",
                "attributes": {
                    "gen_ai.provider.name": manifest.model_route.provider_name,
                    "gen_ai.request.model": manifest.model_route.request_model,
                    "gen_ai.response.model": response_model,
                    "gen_ai.evaluation.name": check.name,
                    "gen_ai.evaluation.score.value": check.value.unwrap_or(if check.passed { 1.0 } else { 0.0 }),
                    "gen_ai.evaluation.score.label": check.label.as_deref().unwrap_or(if check.passed { "pass" } else { "fail" }),
                    "gen_ai.evaluation.explanation": check.explanation,
                    "awaken.eval.diagnostic_code": check.diagnostic_code,
                    "awaken.eval.run_id": manifest.run_id,
                    "awaken.eval.case_id": obs.case_id,
                    "awaken.eval.repetition": obs.repetition,
                }
            }));
        }
    }
    json!({
        "schema": "opentelemetry.gen_ai.evaluation.v1",
        "run_id": manifest.run_id,
        "suite_id": manifest.suite_id,
        "gate_verdict": report.gate_verdict,
        "events": events,
    })
}

/// Export an Inspect AI `EvalLog` (version 2) JSON document so runs can be
/// inspected with standard Inspect tooling without a second logging pipeline.
#[must_use]
pub fn export_inspect_eval_log(
    suite: &EvalSuite,
    manifest: &EvalRunManifest,
    observations: &[EvalObservation],
    report: &EvalReport,
) -> Value {
    let case_inputs: BTreeMap<&str, &Value> = suite
        .cases
        .iter()
        .map(|case| (case.id.as_str(), &case.input))
        .collect();

    let samples = observations
        .iter()
        .map(|obs| {
            let scores: BTreeMap<String, Value> = obs
                .checks
                .iter()
                .map(|check| {
                    (
                        check.name.clone(),
                        json!({
                            "value": if check.passed { "C" } else { "I" },
                            "answer": obs.output_digest,
                            "explanation": check.explanation,
                            "metadata": {
                                "diagnostic_code": check.diagnostic_code,
                                "conditional_group": check.conditional_group,
                            }
                        }),
                    )
                })
                .collect();
            let messages = obs
                .steps
                .iter()
                .map(|step| {
                    json!({
                        "role": step.role,
                        "content": step.content.as_deref().unwrap_or(""),
                        "tool_calls": step.tool_calls,
                    })
                })
                .collect::<Vec<_>>();
            json!({
                "id": obs.case_id,
                "epoch": obs.repetition,
                "input": case_inputs.get(obs.case_id.as_str()).copied().unwrap_or(&Value::Null),
                "messages": messages,
                "output": {
                    "model": obs.response_model.as_deref().unwrap_or(&manifest.model_route.request_model),
                    "completion": obs.output_text.as_deref().unwrap_or(""),
                    "usage": {
                        "input_tokens": obs.input_tokens,
                        "output_tokens": obs.output_tokens,
                        "total_tokens": obs.input_tokens.saturating_add(obs.output_tokens),
                    }
                },
                "scores": scores,
                "error": obs.infrastructure_error.as_ref().map(|msg| json!({ "message": msg })),
                "metadata": {
                    "split": obs.split.as_str(),
                    "status": obs.status,
                    "latency_ms": obs.latency_ms,
                    "repair_rounds": obs.repair_rounds,
                }
            })
        })
        .collect::<Vec<_>>();

    let status = match report.gate_verdict {
        GateVerdict::InvalidInfra => "error",
        GateVerdict::Pass | GateVerdict::Fail => "success",
    };

    json!({
        "version": 2,
        "status": status,
        "eval": {
            "run_id": manifest.run_id,
            "task": manifest.suite_id,
            "task_id": manifest.suite_digest,
            "dataset": {
                "name": manifest.suite_id,
                "samples": report.expected_observations,
                "shuffled": false,
            },
            "model": format!("{}/{}", manifest.model_route.provider_name, manifest.model_route.request_model),
            "model_args": {
                "response_model": manifest.model_route.response_model,
                "route_mismatch": manifest.model_route.route_mismatch,
            },
            "config": {
                "epochs": manifest.repetitions,
                "temperature": manifest.model_route.temperature,
            },
            "metadata": {
                "split": manifest.split.as_str(),
                "target_digest": manifest.target_digest,
                "evaluator_digest": manifest.evaluator_digest,
                "runner_mode": manifest.runner_mode,
            }
        },
        "plan": {
            "name": "awaken.eval.v1",
            "steps": [],
        },
        "results": {
            "total_samples": report.expected_observations,
            "completed_samples": report.observed_quality_cases,
            "scores": [
                {
                    "name": "fpar",
                    "scorer": "awaken.eval.v1",
                    "metrics": {
                        "accuracy": { "name": "accuracy", "value": report.overall.rate },
                        "wilson_95_low": { "name": "wilson_95_low", "value": report.overall.wilson_95_low },
                        "wilson_95_high": { "name": "wilson_95_high", "value": report.overall.wilson_95_high },
                    }
                }
            ]
        },
        "stats": {
            "model_usage": {
                format!("{}/{}", manifest.model_route.provider_name, manifest.model_route.request_model): {
                    "input_tokens": report.usage_summary.total_input_tokens,
                    "output_tokens": report.usage_summary.total_output_tokens,
                    "total_tokens": report.usage_summary.total_input_tokens.saturating_add(report.usage_summary.total_output_tokens),
                }
            }
        },
        "samples": samples,
    })
}
