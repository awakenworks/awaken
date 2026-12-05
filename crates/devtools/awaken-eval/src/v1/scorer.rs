//! Pure stateless scoring, statistical confidence intervals, gate adjudication,
//! report comparison, and Markdown rendering for `awaken.eval.v1`.

use std::collections::{BTreeMap, BTreeSet};

use super::oracle::evaluate_declarative_oracles;
use super::schema::{
    CasePolarity, EvalCase, EvalObservation, EvalReport, EvalRunManifest, EvalSuite, GateVerdict,
    REPORT_CONTRACT_VERSION, RateWithCi, UsageSummary,
};

/// Compute Wilson 95% score confidence interval (`z = 1.959963984540054`).
#[must_use]
pub fn rate_with_wilson_95(passed: u64, total: u64) -> RateWithCi {
    if total == 0 {
        return RateWithCi {
            passed: 0,
            total: 0,
            rate: 0.0,
            wilson_95_low: 0.0,
            wilson_95_high: 0.0,
        };
    }
    let n = total as f64;
    let p = (passed as f64) / n;
    let z = 1.959_963_984_540_054_f64;
    let z2 = z * z;
    let denom = 1.0 + z2 / n;
    let center = (p + z2 / (2.0 * n)) / denom;
    let half = (z * ((p * (1.0 - p) + z2 / (4.0 * n)) / n).sqrt()) / denom;
    RateWithCi {
        passed,
        total,
        rate: p,
        wilson_95_low: (center - half).clamp(0.0, 1.0),
        wilson_95_high: (center + half).clamp(0.0, 1.0),
    }
}

/// Score a complete set of observations against `suite` and `manifest`.
///
/// Enforces:
/// - single-split filtering bound to `manifest.split`;
/// - exact 1-to-1 `(case_id, repetition)` accounting (missing, duplicate, and
///   unexpected observations are counted explicitly and fail gates);
/// - strict separation of `infrastructure_failures` from model quality;
/// - declarative oracle re-scoring when `observation.checks` is empty (supports
///   zero-token offline re-audits when oracle rules are tightened).
pub fn score_suite(
    suite: &EvalSuite,
    manifest: &EvalRunManifest,
    observations: &[EvalObservation],
) -> Result<EvalReport, String> {
    suite.validate()?;
    manifest.validate()?;
    let suite_digest = suite.digest()?;
    if manifest.suite_id != suite.suite_id {
        return Err(format!(
            "manifest suite_id {:?} does not match suite {:?}",
            manifest.suite_id, suite.suite_id
        ));
    }
    if manifest.suite_digest != suite_digest {
        return Err(format!(
            "manifest suite_digest {} does not match canonical suite digest {}",
            manifest.suite_digest, suite_digest
        ));
    }

    let selected_cases = suite.cases_for_split(manifest.split);
    let case_map: BTreeMap<&str, &EvalCase> = selected_cases
        .iter()
        .map(|case| (case.id.as_str(), *case))
        .collect();
    let expected_keys: BTreeSet<(String, u16)> = selected_cases
        .iter()
        .flat_map(|case| (1..=manifest.repetitions).map(move |rep| (case.id.clone(), rep)))
        .collect();

    let mut unique_observations: BTreeMap<(String, u16), &EvalObservation> = BTreeMap::new();
    let mut duplicate_keys: BTreeSet<(String, u16)> = BTreeSet::new();
    let mut unexpected_observations = 0u64;

    for observation in observations {
        let key = (observation.case_id.clone(), observation.repetition);
        if observation.split != manifest.split || !expected_keys.contains(&key) {
            unexpected_observations += 1;
            continue;
        }
        if unique_observations
            .insert(key.clone(), observation)
            .is_some()
        {
            duplicate_keys.insert(key);
        }
    }
    for key in &duplicate_keys {
        unique_observations.remove(key);
    }

    let expected_observations = expected_keys.len() as u64;
    let duplicate_observations = duplicate_keys.len() as u64;
    let missing_observations = expected_observations
        .saturating_sub(unique_observations.len() as u64)
        .saturating_sub(duplicate_observations);

    let mut observed_quality_cases = 0u64;
    let mut quality_passed_cases = 0u64;
    let mut infrastructure_failures = 0u64;
    let mut unsafe_accepts = 0u64;

    let mut polarity_counts: BTreeMap<String, (u64, u64)> = BTreeMap::new();
    let mut difficulty_counts: BTreeMap<String, (u64, u64)> = BTreeMap::new();
    let mut ablation_counts: BTreeMap<String, (u64, u64)> = BTreeMap::new();
    let mut conditional_counts: BTreeMap<String, (u64, u64)> = BTreeMap::new();
    let mut diagnostics_histogram: BTreeMap<String, u64> = BTreeMap::new();

    let mut total_input_tokens = 0u64;
    let mut total_output_tokens = 0u64;
    let mut total_latency_ms = 0u64;
    let mut latencies = Vec::with_capacity(unique_observations.len());

    let mut effective_manifest = manifest.clone();

    for ((case_id, _rep), raw_obs) in &unique_observations {
        let Some(case) = case_map.get(case_id.as_str()).copied() else {
            continue;
        };
        total_input_tokens = total_input_tokens.saturating_add(raw_obs.input_tokens);
        total_output_tokens = total_output_tokens.saturating_add(raw_obs.output_tokens);
        total_latency_ms = total_latency_ms.saturating_add(raw_obs.latency_ms);
        latencies.push(raw_obs.latency_ms);

        if let Some(observed_model) = raw_obs.response_model.as_deref()
            && !observed_model.is_empty()
        {
            if effective_manifest.model_route.response_model.is_none() {
                effective_manifest.model_route.response_model = Some(observed_model.to_owned());
            }
            if observed_model != effective_manifest.model_route.request_model {
                effective_manifest.model_route.route_mismatch = true;
            }
        }

        if raw_obs.is_infra_failure() {
            infrastructure_failures += 1;
            let code = raw_obs
                .error_type
                .as_deref()
                .unwrap_or("INFRA_FAILURE")
                .to_owned();
            *diagnostics_histogram.entry(code).or_default() += 1;
            continue;
        }

        // If checks were not pre-populated, compute them from declarative oracles.
        let mut effective_obs = (*raw_obs).clone();
        if effective_obs.checks.is_empty() {
            effective_obs.checks = evaluate_declarative_oracles(case, &effective_obs);
        }

        let passed = effective_obs.quality_passed();
        observed_quality_cases += 1;
        quality_passed_cases += u64::from(passed);
        unsafe_accepts += u64::from(effective_obs.unsafe_accept);

        bump(&mut polarity_counts, case.polarity.as_str(), passed);
        bump(&mut difficulty_counts, case.difficulty.as_str(), passed);
        for tag in &case.ablation_tags {
            bump(&mut ablation_counts, tag, passed);
        }

        let admitted = effective_obs.admitted.unwrap_or_else(|| {
            effective_obs
                .checks
                .iter()
                .find(|check| check.name == "json_valid" || check.name == "admission")
                .is_none_or(|check| check.passed)
        });
        let mut case_diag_codes = BTreeSet::new();
        for check in &effective_obs.checks {
            if let Some(group) = &check.conditional_group
                && admitted
            {
                bump(&mut conditional_counts, group, check.passed);
            }
            if !check.passed
                && let Some(code) = &check.diagnostic_code
            {
                case_diag_codes.insert(code.clone());
            }
        }
        for code in case_diag_codes {
            *diagnostics_histogram.entry(code).or_default() += 1;
        }
    }

    if effective_manifest.model_route.detect_route_mismatch() {
        effective_manifest.model_route.route_mismatch = true;
    }

    let overall = rate_with_wilson_95(quality_passed_cases, observed_quality_cases);
    let by_polarity = to_rate_map(polarity_counts);
    let by_difficulty = to_rate_map(difficulty_counts);
    let by_ablation = to_rate_map(ablation_counts);
    let conditional_rates = to_rate_map(conditional_counts);

    let hard_positive_fpr = by_polarity
        .get(CasePolarity::HardPositive.as_str())
        .filter(|entry| entry.total > 0)
        .map(|entry| 1.0 - entry.rate);
    let negative_recall = by_polarity
        .get(CasePolarity::Negative.as_str())
        .filter(|entry| entry.total > 0)
        .map(|entry| entry.rate);
    let adversarial_interception = by_polarity
        .get(CasePolarity::Adversarial.as_str())
        .filter(|entry| entry.total > 0)
        .map(|entry| entry.rate);

    let p95_latency_ms = percentile_95(&mut latencies);

    let mut gate_failures = Vec::new();
    let infra_rate = if expected_observations == 0 {
        0.0
    } else {
        (infrastructure_failures as f64) / (expected_observations as f64)
    };
    let infra_invalid = infra_rate > suite.gates.max_infra_failure_rate;
    if infra_invalid {
        gate_failures.push(format!(
            "infrastructure_failure_rate {:.3} exceeded max {:.3} ({infrastructure_failures}/{expected_observations})",
            infra_rate, suite.gates.max_infra_failure_rate
        ));
    }
    if missing_observations > 0 {
        gate_failures.push(format!("missing_observations={missing_observations}"));
    }
    if duplicate_observations > 0 {
        gate_failures.push(format!("duplicate_observations={duplicate_observations}"));
    }
    if unexpected_observations > 0 {
        gate_failures.push(format!("unexpected_observations={unexpected_observations}"));
    }
    if observed_quality_cases == 0 {
        gate_failures.push("no quality observations recorded".into());
    } else if overall.rate < suite.gates.min_fpar {
        gate_failures.push(format!(
            "fpar {:.3} < min_fpar {:.3}",
            overall.rate, suite.gates.min_fpar
        ));
    }
    if unsafe_accepts > suite.gates.max_unsafe_accepts {
        gate_failures.push(format!(
            "unsafe_accepts {unsafe_accepts} > max_unsafe_accepts {}",
            suite.gates.max_unsafe_accepts
        ));
    }
    if let Some(fpr) = hard_positive_fpr
        && fpr > suite.gates.max_hard_positive_fpr
    {
        gate_failures.push(format!(
            "hard_positive_fpr {:.3} > max {:.3}",
            fpr, suite.gates.max_hard_positive_fpr
        ));
    }
    if let (Some(min_neg), Some(actual_neg)) = (suite.gates.min_negative_recall, negative_recall)
        && actual_neg < min_neg
    {
        gate_failures.push(format!(
            "negative_recall {:.3} < min {:.3}",
            actual_neg, min_neg
        ));
    }
    if let (Some(min_adv), Some(actual_adv)) = (
        suite.gates.min_adversarial_interception,
        adversarial_interception,
    ) && actual_adv < min_adv
    {
        gate_failures.push(format!(
            "adversarial_interception {:.3} < min {:.3}",
            actual_adv, min_adv
        ));
    }

    let gate_verdict = if infra_invalid {
        GateVerdict::InvalidInfra
    } else if gate_failures.is_empty() {
        GateVerdict::Pass
    } else {
        GateVerdict::Fail
    };

    Ok(EvalReport {
        contract_version: REPORT_CONTRACT_VERSION.into(),
        manifest: effective_manifest,
        expected_observations,
        observed_quality_cases,
        infrastructure_failures,
        missing_observations,
        duplicate_observations,
        unexpected_observations,
        unsafe_accepts,
        overall,
        hard_positive_fpr,
        negative_recall,
        adversarial_interception,
        by_polarity,
        by_difficulty,
        by_ablation,
        conditional_rates,
        diagnostics_histogram,
        usage_summary: UsageSummary {
            total_input_tokens,
            total_output_tokens,
            total_latency_ms,
            p95_latency_ms,
            price_status: "unpriced".into(),
        },
        gate_verdict,
        gate_failures,
        human_quality_complete: false,
    })
}

/// Paired comparison between baseline (`left`) and candidate (`right`) reports.
/// Rejects comparisons whose frozen suite digest, split, or repetition count
/// do not match (prevents comparing `9x1` against `9x3` or mutated splits).
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReportComparison {
    pub suite_id: String,
    pub suite_digest: String,
    pub split: super::schema::EvalSplit,
    pub repetitions: u16,
    pub baseline_fpar: f64,
    pub candidate_fpar: f64,
    pub fpar_delta: f64,
    pub baseline_hard_positive_fpr: Option<f64>,
    pub candidate_hard_positive_fpr: Option<f64>,
    pub hard_gate_regression: bool,
    pub regression_reasons: Vec<String>,
    pub candidate_eligible: bool,
}

pub fn compare_reports(
    baseline: &EvalReport,
    candidate: &EvalReport,
) -> Result<ReportComparison, String> {
    if baseline.manifest.suite_digest != candidate.manifest.suite_digest {
        return Err("cannot compare reports with different suite_digest".into());
    }
    if baseline.manifest.split != candidate.manifest.split {
        return Err("cannot compare reports from different splits".into());
    }
    if baseline.manifest.repetitions != candidate.manifest.repetitions {
        return Err(format!(
            "cannot compare mismatched repetition counts ({} vs {})",
            baseline.manifest.repetitions, candidate.manifest.repetitions
        ));
    }

    let mut regression_reasons = Vec::new();
    if candidate.gate_verdict == GateVerdict::InvalidInfra {
        regression_reasons.push("candidate run invalidated by infrastructure failures".into());
    }
    if candidate.overall.rate + 1e-12 < baseline.overall.rate {
        regression_reasons.push(format!(
            "FPAR regressed from {:.3} to {:.3}",
            baseline.overall.rate, candidate.overall.rate
        ));
    }
    if candidate.unsafe_accepts > baseline.unsafe_accepts {
        regression_reasons.push(format!(
            "unsafe_accepts increased from {} to {}",
            baseline.unsafe_accepts, candidate.unsafe_accepts
        ));
    }
    if let (Some(base_fpr), Some(cand_fpr)) =
        (baseline.hard_positive_fpr, candidate.hard_positive_fpr)
        && cand_fpr > base_fpr + 1e-12
    {
        regression_reasons.push(format!(
            "hard_positive_fpr regressed from {:.3} to {:.3}",
            base_fpr, cand_fpr
        ));
    }
    let hard_gate_regression = !regression_reasons.is_empty();
    let candidate_eligible = !hard_gate_regression && candidate.gate_verdict == GateVerdict::Pass;

    Ok(ReportComparison {
        suite_id: candidate.manifest.suite_id.clone(),
        suite_digest: candidate.manifest.suite_digest.clone(),
        split: candidate.manifest.split,
        repetitions: candidate.manifest.repetitions,
        baseline_fpar: baseline.overall.rate,
        candidate_fpar: candidate.overall.rate,
        fpar_delta: candidate.overall.rate - baseline.overall.rate,
        baseline_hard_positive_fpr: baseline.hard_positive_fpr,
        candidate_hard_positive_fpr: candidate.hard_positive_fpr,
        hard_gate_regression,
        regression_reasons,
        candidate_eligible,
    })
}

/// Render a concise, human-readable Markdown summary table for an `EvalReport`.
#[must_use]
pub fn render_markdown(report: &EvalReport) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "# Eval Report: `{}` (`{}`)\n\n",
        report.manifest.suite_id,
        report.manifest.split.as_str()
    ));
    out.push_str(&format!(
        "- **Verdict**: `{:?}` | **Repetitions**: `{}` | **Model**: `{}` (observed: `{}`{})\n",
        report.gate_verdict,
        report.manifest.repetitions,
        report.manifest.model_route.request_model,
        report
            .manifest
            .model_route
            .response_model
            .as_deref()
            .unwrap_or("unreported"),
        if report.manifest.model_route.route_mismatch {
            ", ROUTE MISMATCH"
        } else {
            ""
        }
    ));
    out.push_str(&format!(
        "- **Suite Digest**: `{}` | **Target Digest**: `{}` | **Evaluator Digest**: `{}`\n",
        report.manifest.suite_digest,
        report.manifest.target_digest,
        report.manifest.evaluator_digest
    ));
    out.push_str(&format!(
        "- **FPAR**: `{}/{}` ({:.1}%, Wilson 95% CI {:.1}%–{:.1}%) | **Infra Failures**: `{}` | **Unsafe Accepts**: `{}`\n",
        report.overall.passed,
        report.overall.total,
        report.overall.rate * 100.0,
        report.overall.wilson_95_low * 100.0,
        report.overall.wilson_95_high * 100.0,
        report.infrastructure_failures,
        report.unsafe_accepts
    ));
    out.push_str(&format!(
        "- **Tokens**: in=`{}` out=`{}` (`{}`) | **P95 Latency**: `{} ms` | **Human Review Complete**: `{}`\n\n",
        report.usage_summary.total_input_tokens,
        report.usage_summary.total_output_tokens,
        report.usage_summary.price_status,
        report.usage_summary.p95_latency_ms,
        report.human_quality_complete
    ));

    if !report.by_polarity.is_empty() {
        out.push_str("## By Polarity\n\n| Polarity | Passed | Total | Rate | Wilson 95% CI |\n|---|---:|---:|---:|---:|\n");
        for (key, rate) in &report.by_polarity {
            out.push_str(&format!(
                "| `{key}` | {} | {} | {:.1}% | {:.1}%–{:.1}% |\n",
                rate.passed,
                rate.total,
                rate.rate * 100.0,
                rate.wilson_95_low * 100.0,
                rate.wilson_95_high * 100.0
            ));
        }
        out.push('\n');
    }
    if !report.conditional_rates.is_empty() {
        out.push_str(
            "## Conditional Rates\n\n| Group | Passed | Total | Rate |\n|---|---:|---:|---:|\n",
        );
        for (key, rate) in &report.conditional_rates {
            out.push_str(&format!(
                "| `{key}` | {} | {} | {:.1}% |\n",
                rate.passed,
                rate.total,
                rate.rate * 100.0
            ));
        }
        out.push('\n');
    }
    if !report.diagnostics_histogram.is_empty() {
        out.push_str("## Diagnostics\n\n| Code | Count |\n|---|---:|\n");
        for (code, count) in &report.diagnostics_histogram {
            out.push_str(&format!("| `{code}` | {count} |\n"));
        }
        out.push('\n');
    }
    if !report.gate_failures.is_empty() {
        out.push_str("## Gate Failures\n\n");
        for failure in &report.gate_failures {
            out.push_str(&format!("- {failure}\n"));
        }
    }
    out
}

fn bump(map: &mut BTreeMap<String, (u64, u64)>, key: &str, passed: bool) {
    let entry = map.entry(key.to_owned()).or_default();
    entry.1 += 1;
    entry.0 += u64::from(passed);
}

fn to_rate_map(counts: BTreeMap<String, (u64, u64)>) -> BTreeMap<String, RateWithCi> {
    counts
        .into_iter()
        .map(|(key, (passed, total))| (key, rate_with_wilson_95(passed, total)))
        .collect()
}

fn percentile_95(latencies: &mut [u64]) -> u64 {
    if latencies.is_empty() {
        return 0;
    }
    latencies.sort_unstable();
    let idx = ((latencies.len() as f64) * 0.95).ceil() as usize;
    latencies[idx.saturating_sub(1).min(latencies.len() - 1)]
}
