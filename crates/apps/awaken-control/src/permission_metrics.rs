// @formal surface requirement=analytics.observability.projection_only
// @formal reason: Zero-PII in-process probability histogram and decision counter store for Workspace
// @formal reason: /v1/config/permission/metrics; observational only and never alters authorization.
//! Zero-PII probability histogram and decision counter telemetry for `auto`
//! permission evaluation (`GET /v1/config/permission/metrics`).
//!
//! Records only fixed-bucket probability counts, latency totals, and stage /
//! decision counters per Workspace — never prompts, tool arguments, or secrets.

use std::collections::BTreeMap;
use std::sync::{Arc, OnceLock};

use awaken_runtime_contract::permission_evaluation::AutoEvaluationReport;
use awaken_sync::LeafRwLock;
use serde::Serialize;

/// Explicit upper-bound boundaries for `[0.0, 1.0]` probability histograms.
/// Produces 12 fixed buckets: `[0, 0.01]`, `(0.01, 0.05]`, …, `(0.95, 0.99]`, `(0.99, 1.00]`.
pub const PERMISSION_PROB_BUCKETS: [f64; 11] = [
    0.01, 0.05, 0.10, 0.25, 0.50, 0.60, 0.75, 0.85, 0.90, 0.95, 0.99,
];

const BUCKET_COUNT: usize = PERMISSION_PROB_BUCKETS.len() + 1;
const MAX_TRACKED_WORKSPACES: usize = 1024;

#[derive(Clone, Debug)]
struct FixedProbabilityHistogram {
    counts: [u64; BUCKET_COUNT],
    total: u64,
}

impl Default for FixedProbabilityHistogram {
    fn default() -> Self {
        Self {
            counts: [0; BUCKET_COUNT],
            total: 0,
        }
    }
}

impl FixedProbabilityHistogram {
    fn observe(&mut self, value: f64) {
        if !value.is_finite() || !(0.0..=1.0).contains(&value) {
            return;
        }
        let idx = bucket_index(value);
        self.counts[idx] = self.counts[idx].saturating_add(1);
        self.total = self.total.saturating_add(1);
    }

    fn view(&self) -> ProbabilityHistogramView {
        ProbabilityHistogramView {
            bounds: PERMISSION_PROB_BUCKETS.to_vec(),
            counts: self.counts.to_vec(),
            total: self.total,
        }
    }
}

/// Map a unit-interval probability in `[0.0, 1.0]` to its explicit bucket index (`0..12`).
#[must_use]
pub fn bucket_index(value: f64) -> usize {
    for (idx, bound) in PERMISSION_PROB_BUCKETS.iter().enumerate() {
        if value <= *bound {
            return idx;
        }
    }
    PERMISSION_PROB_BUCKETS.len()
}

/// JSON-serializable fixed-bucket probability histogram returned by
/// `GET /v1/config/permission/metrics`.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct ProbabilityHistogramView {
    /// 11 explicit upper bounds (`[0.01, 0.05, ..., 0.99]`).
    pub bounds: Vec<f64>,
    /// 12 bucket counts corresponding to `<= bounds[0]`, `(bounds[0], bounds[1]]`, …, `> bounds[10]`.
    pub counts: Vec<u64>,
    pub total: u64,
}

/// Workspace-scoped zero-PII permission evaluation metrics snapshot.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct PermissionMetricsView {
    pub workspace_id: String,
    pub total_evaluations: u64,
    pub live_evaluations: u64,
    pub dry_run_evaluations: u64,
    pub fallback_count: u64,
    pub avg_latency_ms: f64,
    pub decisions: BTreeMap<String, u64>,
    pub stages: BTreeMap<String, u64>,
    pub allow_prob: ProbabilityHistogramView,
    pub deny_prob: ProbabilityHistogramView,
    pub injection_prob: ProbabilityHistogramView,
}

#[derive(Clone, Debug, Default)]
struct WorkspacePermissionMetrics {
    total_evaluations: u64,
    live_evaluations: u64,
    dry_run_evaluations: u64,
    fallback_count: u64,
    latency_ms_sum: u64,
    decisions: BTreeMap<String, u64>,
    stages: BTreeMap<String, u64>,
    allow_prob: FixedProbabilityHistogram,
    deny_prob: FixedProbabilityHistogram,
    injection_prob: FixedProbabilityHistogram,
}

impl WorkspacePermissionMetrics {
    fn record(&mut self, report: &AutoEvaluationReport, is_dry_run: bool) {
        self.total_evaluations = self.total_evaluations.saturating_add(1);
        if is_dry_run {
            self.dry_run_evaluations = self.dry_run_evaluations.saturating_add(1);
        } else {
            self.live_evaluations = self.live_evaluations.saturating_add(1);
        }
        if report.fallback_triggered {
            self.fallback_count = self.fallback_count.saturating_add(1);
        }
        self.latency_ms_sum = self.latency_ms_sum.saturating_add(report.latency_ms);
        *self.decisions.entry(report.decision.clone()).or_insert(0) += 1;
        *self.stages.entry(report.stage.clone()).or_insert(0) += 1;

        if let Some(&p_allow) = report.probabilities.get("allow") {
            self.allow_prob.observe(p_allow);
        }
        if let Some(&p_deny) = report.probabilities.get("high_risk") {
            self.deny_prob.observe(p_deny);
        }
        if let Some(&p_inj) = report.probabilities.get("prompt_injection") {
            self.injection_prob.observe(p_inj);
        }
    }

    fn view(&self, workspace_id: &str) -> PermissionMetricsView {
        let avg_latency_ms = if self.total_evaluations == 0 {
            0.0
        } else {
            (self.latency_ms_sum as f64) / (self.total_evaluations as f64)
        };
        PermissionMetricsView {
            workspace_id: workspace_id.to_owned(),
            total_evaluations: self.total_evaluations,
            live_evaluations: self.live_evaluations,
            dry_run_evaluations: self.dry_run_evaluations,
            fallback_count: self.fallback_count,
            avg_latency_ms,
            decisions: self.decisions.clone(),
            stages: self.stages.clone(),
            allow_prob: self.allow_prob.view(),
            deny_prob: self.deny_prob.view(),
            injection_prob: self.injection_prob.view(),
        }
    }
}

/// Thread-safe, bounded, Workspace-isolated probability histogram store.
#[derive(Debug, Default)]
pub struct PermissionMetricsStore {
    workspaces: LeafRwLock<BTreeMap<String, WorkspacePermissionMetrics>>,
}

impl PermissionMetricsStore {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub fn record(&self, workspace_id: &str, report: &AutoEvaluationReport, is_dry_run: bool) {
        let mut guard = self.workspaces.write();
        if !guard.contains_key(workspace_id) && guard.len() >= MAX_TRACKED_WORKSPACES {
            return;
        }
        guard
            .entry(workspace_id.to_owned())
            .or_default()
            .record(report, is_dry_run);
    }

    #[must_use]
    pub fn snapshot(&self, workspace_id: &str) -> PermissionMetricsView {
        let guard = self.workspaces.read();
        guard
            .get(workspace_id)
            .map(|entry| entry.view(workspace_id))
            .unwrap_or_else(|| WorkspacePermissionMetrics::default().view(workspace_id))
    }
}

/// Process-global metrics store shared between `PermissionConfigService`
/// (`/v1/config/permission/metrics`) and live runtime evaluators.
pub fn shared_permission_metrics() -> Arc<PermissionMetricsStore> {
    static SHARED: OnceLock<Arc<PermissionMetricsStore>> = OnceLock::new();
    SHARED
        .get_or_init(|| Arc::new(PermissionMetricsStore::new()))
        .clone()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_report(
        decision: &str,
        stage: &str,
        latency_ms: u64,
        fallback: bool,
        probs: &[(&str, f64)],
    ) -> AutoEvaluationReport {
        AutoEvaluationReport {
            decision: decision.into(),
            reason_code: None,
            stage: stage.into(),
            evaluator_kind: None,
            model_ref: None,
            probabilities: probs.iter().map(|(k, v)| ((*k).into(), *v)).collect(),
            triggered_checks: Vec::new(),
            explanation: None,
            fallback_triggered: fallback,
            latency_ms,
        }
    }

    #[test]
    fn probability_bucket_boundaries_are_exact_and_ignore_out_of_range() {
        assert_eq!(bucket_index(0.0), 0);
        assert_eq!(bucket_index(0.01), 0);
        assert_eq!(bucket_index(0.011), 1);
        assert_eq!(bucket_index(0.05), 1);
        assert_eq!(bucket_index(0.90), 8);
        assert_eq!(bucket_index(0.99), 10);
        assert_eq!(bucket_index(0.995), 11);
        assert_eq!(bucket_index(1.0), 11);

        let store = PermissionMetricsStore::new();
        store.record(
            "ws_a",
            &sample_report(
                "allow",
                "primary",
                100,
                false,
                &[
                    ("allow", 0.96),
                    ("high_risk", 0.005),
                    ("prompt_injection", 0.002),
                ],
            ),
            false,
        );
        store.record(
            "ws_a",
            &sample_report(
                "deny",
                "primary",
                300,
                true,
                &[
                    ("allow", f64::NAN),
                    ("high_risk", 1.5),
                    ("prompt_injection", 0.88),
                ],
            ),
            true,
        );

        let snap_a = store.snapshot("ws_a");
        assert_eq!(snap_a.total_evaluations, 2);
        assert_eq!(snap_a.live_evaluations, 1);
        assert_eq!(snap_a.dry_run_evaluations, 1);
        assert_eq!(snap_a.fallback_count, 1);
        assert_eq!(snap_a.avg_latency_ms, 200.0);
        assert_eq!(snap_a.allow_prob.total, 1);
        assert_eq!(snap_a.allow_prob.counts[10], 1); // (0.95, 0.99]
        assert_eq!(snap_a.deny_prob.total, 1);
        assert_eq!(snap_a.deny_prob.counts[0], 1); // [0.0, 0.01]
        assert_eq!(snap_a.injection_prob.total, 2);
        assert_eq!(snap_a.injection_prob.counts[0], 1); // 0.002 -> <= 0.01
        assert_eq!(snap_a.injection_prob.counts[8], 1); // 0.88 -> (0.85, 0.90]

        // Cross-workspace isolation
        let snap_b = store.snapshot("ws_b");
        assert_eq!(snap_b.total_evaluations, 0);
        assert_eq!(snap_b.allow_prob.total, 0);
    }
}
