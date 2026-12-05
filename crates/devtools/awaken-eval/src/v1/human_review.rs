//! Dual-reviewer blind human review templates, disagreement auditing, and
//! offline HTML review rendering for `awaken.eval.v1`.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use super::schema::{EvalObservation, EvalReport, EvalSuite};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewDecision {
    Accept,
    Revise,
    Reject,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HumanReviewEntry {
    pub reviewer: String,
    pub campaign_sha256: String,
    pub case_id: String,
    pub repetition: u16,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub overall: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decision: Option<ReviewDecision>,
    #[serde(default)]
    pub dimensions: BTreeMap<String, Option<u8>>,
    #[serde(default)]
    pub notes: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReviewDisagreement {
    pub key: String,
    pub decisions: [ReviewDecision; 2],
    pub scores: [u8; 2],
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HumanReviewAudit {
    pub campaign_sha256: String,
    pub expected_items: usize,
    pub accepted_by_both: usize,
    pub missing: Vec<String>,
    pub invalid_a: Vec<String>,
    pub invalid_b: Vec<String>,
    pub disagreements: Vec<ReviewDisagreement>,
    pub needs_revision: Vec<String>,
    pub human_quality_complete: bool,
    pub human_quality_pass: bool,
}

/// Generate blank review templates bound to the exact `campaign_sha256`.
#[must_use]
pub fn generate_review_template(
    observations: &[EvalObservation],
    reviewer: &str,
    campaign_sha256: &str,
    dimension_names: &[&str],
) -> Vec<HumanReviewEntry> {
    observations
        .iter()
        .filter(|obs| !obs.is_infra_failure())
        .map(|obs| {
            let dimensions = dimension_names
                .iter()
                .map(|name| ((*name).to_owned(), None))
                .collect();
            HumanReviewEntry {
                reviewer: reviewer.to_owned(),
                campaign_sha256: campaign_sha256.to_owned(),
                case_id: obs.case_id.clone(),
                repetition: obs.repetition,
                overall: None,
                decision: None,
                dimensions,
                notes: String::new(),
            }
        })
        .collect()
}

/// Audit two independent reviewer JSONL files against the campaign observations.
#[must_use]
pub fn audit_human_reviews(
    observations: &[EvalObservation],
    review_a: &[HumanReviewEntry],
    review_b: &[HumanReviewEntry],
    campaign_sha256: &str,
) -> HumanReviewAudit {
    let expected: BTreeSet<String> = observations
        .iter()
        .filter(|obs| !obs.is_infra_failure())
        .map(|obs| format!("{}:{}", obs.case_id, obs.repetition))
        .collect();

    let (map_a, invalid_a) = collect_reviewer(review_a, "A", campaign_sha256, &expected);
    let (map_b, invalid_b) = collect_reviewer(review_b, "B", campaign_sha256, &expected);

    let mut missing = Vec::new();
    let mut disagreements = Vec::new();
    let mut needs_revision = Vec::new();
    let mut accepted_by_both = 0usize;

    for key in &expected {
        let left = map_a.get(key).copied();
        let right = map_b.get(key).copied();
        let (Some(left), Some(right)) = (left, right) else {
            missing.push(key.clone());
            continue;
        };
        if !is_valid_completed_review(left) || !is_valid_completed_review(right) {
            missing.push(key.clone());
            continue;
        }
        let left_score = left.overall.unwrap_or(0);
        let right_score = right.overall.unwrap_or(0);
        let left_decision = left.decision.unwrap_or(ReviewDecision::Reject);
        let right_decision = right.decision.unwrap_or(ReviewDecision::Reject);

        if left_decision != right_decision || left_score.abs_diff(right_score) >= 2 {
            disagreements.push(ReviewDisagreement {
                key: key.clone(),
                decisions: [left_decision, right_decision],
                scores: [left_score, right_score],
            });
        }
        if left_decision != ReviewDecision::Accept
            || right_decision != ReviewDecision::Accept
            || left_score < 4
            || right_score < 4
        {
            needs_revision.push(key.clone());
        } else {
            accepted_by_both += 1;
        }
    }

    let all_observations_clean = observations.iter().all(|obs| !obs.is_infra_failure());
    let human_quality_complete = missing.is_empty()
        && invalid_a.is_empty()
        && invalid_b.is_empty()
        && all_observations_clean;
    let human_quality_pass =
        human_quality_complete && disagreements.is_empty() && needs_revision.is_empty();

    HumanReviewAudit {
        campaign_sha256: campaign_sha256.to_owned(),
        expected_items: expected.len(),
        accepted_by_both,
        missing,
        invalid_a,
        invalid_b,
        disagreements,
        needs_revision,
        human_quality_complete,
        human_quality_pass,
    }
}

/// Render a self-contained, HTML-escaped offline review page for human auditors.
#[must_use]
pub fn render_review_html(
    suite: &EvalSuite,
    observations: &[EvalObservation],
    report: &EvalReport,
) -> String {
    let mut by_case: BTreeMap<&str, Vec<&EvalObservation>> = BTreeMap::new();
    for obs in observations {
        by_case.entry(obs.case_id.as_str()).or_default().push(obs);
    }
    let mut sections = String::new();
    for case in suite.cases_for_split(report.manifest.split) {
        let mut cards = String::new();
        for obs in by_case.get(case.id.as_str()).into_iter().flatten() {
            let checks_html = obs
                .checks
                .iter()
                .map(|check| {
                    let mark = if check.passed { "✓" } else { "✗" };
                    let code = check
                        .diagnostic_code
                        .as_deref()
                        .map(|c| format!(" [{}]", escape_html(c)))
                        .unwrap_or_default();
                    format!("<li>{mark} {}{code}</li>", escape_html(&check.name))
                })
                .collect::<String>();
            let output_preview = obs.output_text.as_deref().unwrap_or("(no output)");
            let err_html = obs
                .infrastructure_error
                .as_deref()
                .map(|err| format!("<p class=\"error\">{}</p>", escape_html(err)))
                .unwrap_or_default();
            cards.push_str(&format!(
                "<details><summary><strong>rep {}</strong> · {:?} · {} ms</summary>\
                 <ul>{checks_html}</ul>{err_html}<pre>{}</pre></details>",
                obs.repetition,
                obs.status,
                obs.latency_ms,
                escape_html(output_preview)
            ));
        }
        sections.push_str(&format!(
            "<section><h2>{} · {}</h2>\
             <p>polarity={} · difficulty={} · category={}</p>{cards}</section>",
            escape_html(&case.id),
            escape_html(case.split.as_str()),
            escape_html(case.polarity.as_str()),
            escape_html(case.difficulty.as_str()),
            escape_html(&case.category),
        ));
    }

    format!(
        "<!doctype html><html lang=\"en\"><meta charset=\"utf-8\">\
         <meta name=\"viewport\" content=\"width=device-width,initial-scale=1\">\
         <title>Awaken Eval Review: {}</title>\
         <style>body{{font:15px/1.6 system-ui,sans-serif;max-width:1040px;margin:auto;padding:24px;background:#f7f7f5;color:#1b1f1c}}\
         section,details{{background:#fff;border:1px solid #d8ddd8;border-radius:10px;padding:12px 16px;margin:12px 0}}\
         pre{{white-space:pre-wrap;overflow-wrap:anywhere;max-height:480px;overflow:auto;font-size:12px}}\
         .error{{color:#a22}}</style>\
         <body><h1>Eval Review: {} ({})</h1>\
         <p>Verdict: {:?} · FPAR: {}/{} ({:.1}%) · Infra failures: {} · Human review complete: {}</p>\
         {sections}</body></html>",
        escape_html(&suite.suite_id),
        escape_html(&suite.suite_id),
        escape_html(report.manifest.split.as_str()),
        report.gate_verdict,
        report.overall.passed,
        report.overall.total,
        report.overall.rate * 100.0,
        report.infrastructure_failures,
        report.human_quality_complete,
    )
}

fn collect_reviewer<'a>(
    entries: &'a [HumanReviewEntry],
    expected_reviewer: &str,
    campaign_sha256: &str,
    expected_keys: &BTreeSet<String>,
) -> (BTreeMap<String, &'a HumanReviewEntry>, Vec<String>) {
    let mut records = BTreeMap::new();
    let mut invalid = Vec::new();
    for entry in entries {
        let key = format!("{}:{}", entry.case_id, entry.repetition);
        if entry.reviewer != expected_reviewer
            || entry.campaign_sha256 != campaign_sha256
            || !expected_keys.contains(&key)
            || records.contains_key(&key)
        {
            invalid.push(key);
            continue;
        }
        records.insert(key, entry);
    }
    (records, invalid)
}

fn is_valid_completed_review(entry: &HumanReviewEntry) -> bool {
    let Some(score) = entry.overall else {
        return false;
    };
    let Some(decision) = entry.decision else {
        return false;
    };
    if !(1..=5).contains(&score) {
        return false;
    }
    decision == ReviewDecision::Accept || !entry.notes.trim().is_empty()
}

fn escape_html(raw: &str) -> String {
    let mut escaped = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&#39;"),
            other => escaped.push(other),
        }
    }
    escaped
}
