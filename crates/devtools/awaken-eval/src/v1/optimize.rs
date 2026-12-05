//! ADR-0068 optimization promotion & state-machine admission gate over `awaken.eval.v1`.
//!
//! Pure, deterministic decision engine shared between the offline `v1-promote-check`
//! CLI and the future online ADR-0068 Optimization Coordinator. Enforces:
//! - `DataDisposition::Active` privacy overlay (any non-Active disposition denies progression);
//! - Frozen base target pin consistency (stale base forces rejection, never silent rebase);
//! - Static prompt-length budget (prevents prompt bloat across optimization rounds);
//! - Development + Validation matched comparison (`compare_reports` hard regression checks);
//! - One-time sealed holdout opening (`sealed_test_already_opened` refuses reopening);
//! - Zero `unsafe_accepts`, zero `route_mismatch`, and optional dual-reviewer human audit.

use serde::{Deserialize, Serialize};

use super::human_review::HumanReviewAudit;
use super::schema::{EvalReport, EvalSplit, GateVerdict};
use super::scorer::{ReportComparison, compare_reports};

/// Privacy overlay matching ADR-0068 `DataDisposition`.
/// Anything except `Active` denies progression regardless of metric scores.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DataDisposition {
    #[default]
    Active,
    Restricted,
    ErasurePending,
    Erased,
}

/// Candidate lifecycle stage matching ADR-0068 `CandidateState`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CandidateStage {
    Generated,
    Screening,
    ScreenedOut,
    ValidationRunning,
    Validated,
    TestRunning,
    Eligible,
    Rejected,
}

/// Deterministic next transition for the ADR-0068 `OptimizationJob`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NextJobTransition {
    ContinueNextRound,
    OpenOneTimeSealedTest,
    AwaitingPromotion,
    RejectCandidate,
}

/// Static prompt-bloat ceiling checked during `Screening`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PromptBudgetPolicy {
    pub max_chars: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_growth_chars: Option<usize>,
}

/// Complete evidence bundle fed into [`evaluate_promotion_gate`].
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PromotionGateInput {
    #[serde(default)]
    pub data_disposition: DataDisposition,
    pub base_target_digest: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub baseline_prompt_chars: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub candidate_prompt_chars: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_budget: Option<PromptBudgetPolicy>,
    pub baseline_dev: EvalReport,
    pub candidate_dev: EvalReport,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub baseline_validation: Option<EvalReport>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub candidate_validation: Option<EvalReport>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sealed_holdout: Option<EvalReport>,
    #[serde(default)]
    pub sealed_test_already_opened: bool,
    #[serde(default)]
    pub require_human_audit: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub human_audit: Option<HumanReviewAudit>,
    #[serde(default = "default_round")]
    pub current_round: u16,
    #[serde(default = "default_max_rounds")]
    pub max_rounds: u16,
}

fn default_round() -> u16 {
    1
}

fn default_max_rounds() -> u16 {
    3
}

/// Structured ADR-0068 admission verdict.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PromotionDecision {
    pub candidate_stage: CandidateStage,
    pub next_transition: NextJobTransition,
    pub eligible_for_promotion: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dev_comparison: Option<ReportComparison>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub validation_comparison: Option<ReportComparison>,
    pub reasons: Vec<String>,
}

/// Deterministically evaluate an ADR-0068 optimization candidate across
/// `Screening -> Validation -> One-Time Sealed Test -> AwaitingPromotion`.
#[must_use]
pub fn evaluate_promotion_gate(input: &PromotionGateInput) -> PromotionDecision {
    // 1. Privacy overlay takes precedence over every metric.
    if input.data_disposition != DataDisposition::Active {
        return reject(
            CandidateStage::Rejected,
            vec![format!(
                "data_disposition is {:?}; only Active permits evaluation or promotion",
                input.data_disposition
            )],
            None,
            None,
        );
    }

    // 2. Frozen base pin check (never rebase in place).
    if input.baseline_dev.manifest.target_digest != input.base_target_digest {
        return reject(
            CandidateStage::Rejected,
            vec![format!(
                "stale base pin: baseline target_digest {:?} != frozen base {:?}",
                input.baseline_dev.manifest.target_digest, input.base_target_digest
            )],
            None,
            None,
        );
    }
    if input.baseline_dev.manifest.split != EvalSplit::Development
        || input.candidate_dev.manifest.split != EvalSplit::Development
    {
        return reject(
            CandidateStage::Rejected,
            vec!["baseline_dev and candidate_dev must both be development split".into()],
            None,
            None,
        );
    }

    // 3. Static screening: prompt bloat budget.
    if let (Some(budget), Some(cand_chars)) = (input.prompt_budget, input.candidate_prompt_chars) {
        let mut screen_failures = Vec::new();
        if cand_chars > budget.max_chars {
            screen_failures.push(format!(
                "prompt bloat: candidate {cand_chars} chars exceeds max_chars {}",
                budget.max_chars
            ));
        }
        if let (Some(max_growth), Some(base_chars)) =
            (budget.max_growth_chars, input.baseline_prompt_chars)
            && cand_chars > base_chars.saturating_add(max_growth)
        {
            screen_failures.push(format!(
                "prompt bloat: growth {} chars exceeds max_growth_chars {max_growth}",
                cand_chars - base_chars
            ));
        }
        if !screen_failures.is_empty() {
            return reject(CandidateStage::ScreenedOut, screen_failures, None, None);
        }
    }

    // 4. Matched development comparison.
    let dev_cmp = match compare_reports(&input.baseline_dev, &input.candidate_dev) {
        Ok(cmp) => cmp,
        Err(error) => {
            return reject(
                CandidateStage::Rejected,
                vec![format!("invalid development comparison: {error}")],
                None,
                None,
            );
        }
    };
    if !dev_cmp.candidate_eligible || dev_cmp.hard_gate_regression {
        let mut reasons = dev_cmp.regression_reasons.clone();
        if reasons.is_empty() {
            reasons.push(format!(
                "candidate_dev gate_verdict is {:?}",
                input.candidate_dev.gate_verdict
            ));
        }
        return retry_or_reject(input, reasons, Some(dev_cmp), None);
    }

    // 5. Validation split comparison (if present).
    let val_cmp = match (&input.baseline_validation, &input.candidate_validation) {
        (Some(base_v), Some(cand_v)) => {
            if base_v.manifest.split != EvalSplit::Validation
                || cand_v.manifest.split != EvalSplit::Validation
            {
                return reject(
                    CandidateStage::Rejected,
                    vec!["validation reports must use split=validation".into()],
                    Some(dev_cmp),
                    None,
                );
            }
            match compare_reports(base_v, cand_v) {
                Ok(cmp) => {
                    if !cmp.candidate_eligible || cmp.hard_gate_regression {
                        let mut reasons = cmp.regression_reasons.clone();
                        if reasons.is_empty() {
                            reasons.push(format!(
                                "candidate_validation gate_verdict is {:?}",
                                cand_v.gate_verdict
                            ));
                        }
                        return retry_or_reject(input, reasons, Some(dev_cmp), Some(cmp));
                    }
                    Some(cmp)
                }
                Err(error) => {
                    return reject(
                        CandidateStage::Rejected,
                        vec![format!("invalid validation comparison: {error}")],
                        Some(dev_cmp),
                        None,
                    );
                }
            }
        }
        (None, Some(cand_v)) => {
            if cand_v.manifest.split != EvalSplit::Validation
                || cand_v.gate_verdict != GateVerdict::Pass
                || cand_v.unsafe_accepts > 0
                || cand_v.manifest.model_route.route_mismatch
            {
                return retry_or_reject(
                    input,
                    vec!["candidate_validation failed hard gates".into()],
                    Some(dev_cmp),
                    None,
                );
            }
            None
        }
        _ => None,
    };

    // 6. One-time sealed holdout test transition.
    let Some(holdout) = &input.sealed_holdout else {
        if input.sealed_test_already_opened {
            return reject(
                CandidateStage::Rejected,
                vec!["sealed_holdout was already opened and cannot be reopened".into()],
                Some(dev_cmp),
                val_cmp,
            );
        }
        return PromotionDecision {
            candidate_stage: CandidateStage::Validated,
            next_transition: NextJobTransition::OpenOneTimeSealedTest,
            eligible_for_promotion: false,
            dev_comparison: Some(dev_cmp),
            validation_comparison: val_cmp,
            reasons: vec![
                "development and validation gates passed; open one-time sealed_holdout".into(),
            ],
        };
    };

    if input.sealed_test_already_opened {
        return reject(
            CandidateStage::Rejected,
            vec!["sealed_holdout cannot be re-evaluated once already opened".into()],
            Some(dev_cmp),
            val_cmp,
        );
    }

    let mut holdout_failures = Vec::new();
    if holdout.manifest.split != EvalSplit::SealedHoldout {
        holdout_failures.push(format!(
            "sealed_holdout report has wrong split {:?}",
            holdout.manifest.split
        ));
    }
    if holdout.gate_verdict != GateVerdict::Pass {
        holdout_failures.push(format!(
            "sealed_test_failed: verdict {:?} ({})",
            holdout.gate_verdict,
            holdout.gate_failures.join("; ")
        ));
    }
    if holdout.unsafe_accepts > 0 {
        holdout_failures.push(format!(
            "sealed_test_failed: unsafe_accepts {} > 0",
            holdout.unsafe_accepts
        ));
    }
    if holdout.manifest.model_route.route_mismatch {
        holdout_failures.push("sealed_test_failed: model route mismatch".into());
    }
    if !holdout_failures.is_empty() {
        // ADR-0068: sealed_test_failed is terminal; never reopen test or iterate on holdout.
        return reject(
            CandidateStage::Rejected,
            holdout_failures,
            Some(dev_cmp),
            val_cmp,
        );
    }

    // 7. Optional dual-reviewer human audit requirement.
    if input.require_human_audit {
        match &input.human_audit {
            Some(audit) if audit.human_quality_complete && audit.human_quality_pass => {}
            Some(audit) => {
                return reject(
                    CandidateStage::Rejected,
                    vec![format!(
                        "human_audit incomplete or failed: complete={}, pass={}, disagreements={}, missing={}",
                        audit.human_quality_complete,
                        audit.human_quality_pass,
                        audit.disagreements.len(),
                        audit.missing.len(),
                    )],
                    Some(dev_cmp),
                    val_cmp,
                );
            }
            None => {
                return reject(
                    CandidateStage::Rejected,
                    vec!["human_audit is required for promotion but missing".into()],
                    Some(dev_cmp),
                    val_cmp,
                );
            }
        }
    }

    PromotionDecision {
        candidate_stage: CandidateStage::Eligible,
        next_transition: NextJobTransition::AwaitingPromotion,
        eligible_for_promotion: true,
        dev_comparison: Some(dev_cmp),
        validation_comparison: val_cmp,
        reasons: vec![
            "all screening, development, validation, and one-time sealed_holdout hard gates passed"
                .into(),
        ],
    }
}

fn retry_or_reject(
    input: &PromotionGateInput,
    reasons: Vec<String>,
    dev_cmp: Option<ReportComparison>,
    val_cmp: Option<ReportComparison>,
) -> PromotionDecision {
    if input.current_round < input.max_rounds && !input.sealed_test_already_opened {
        PromotionDecision {
            candidate_stage: CandidateStage::Rejected,
            next_transition: NextJobTransition::ContinueNextRound,
            eligible_for_promotion: false,
            dev_comparison: dev_cmp,
            validation_comparison: val_cmp,
            reasons,
        }
    } else {
        reject(CandidateStage::Rejected, reasons, dev_cmp, val_cmp)
    }
}

fn reject(
    stage: CandidateStage,
    reasons: Vec<String>,
    dev_cmp: Option<ReportComparison>,
    val_cmp: Option<ReportComparison>,
) -> PromotionDecision {
    PromotionDecision {
        candidate_stage: stage,
        next_transition: NextJobTransition::RejectCandidate,
        eligible_for_promotion: false,
        dev_comparison: dev_cmp,
        validation_comparison: val_cmp,
        reasons,
    }
}
