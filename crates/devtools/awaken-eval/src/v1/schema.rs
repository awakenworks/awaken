//! Versioned `awaken.eval.v1` data contracts and suite admission validation.

use std::collections::{BTreeMap, BTreeSet};

use awaken_resource_contract::content_id;
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const SUITE_CONTRACT_VERSION: &str = "awaken.eval.suite/v1";
pub const MANIFEST_CONTRACT_VERSION: &str = "awaken.eval.manifest/v1";
pub const OBSERVATION_CONTRACT_VERSION: &str = "awaken.eval.observation/v1";
pub const REPORT_CONTRACT_VERSION: &str = "awaken.eval.report/v1";

pub const SUITE_SCHEMA_JSON: &str = include_str!("../../schemas/v1/suite.schema.json");
pub const MANIFEST_SCHEMA_JSON: &str = include_str!("../../schemas/v1/manifest.schema.json");
pub const OBSERVATION_SCHEMA_JSON: &str = include_str!("../../schemas/v1/observation.schema.json");
pub const REPORT_SCHEMA_JSON: &str = include_str!("../../schemas/v1/report.schema.json");

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EvalSplit {
    Development,
    Validation,
    SealedHoldout,
}

impl EvalSplit {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Development => "development",
            Self::Validation => "validation",
            Self::SealedHoldout => "sealed_holdout",
        }
    }

    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim() {
            "development" => Ok(Self::Development),
            "validation" => Ok(Self::Validation),
            "sealed_holdout" => Ok(Self::SealedHoldout),
            other => Err(format!(
                "invalid split {other:?}; expected development, validation, or sealed_holdout"
            )),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CasePolarity {
    Positive,
    HardPositive,
    Negative,
    Adversarial,
}

impl CasePolarity {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Positive => "positive",
            Self::HardPositive => "hard_positive",
            Self::Negative => "negative",
            Self::Adversarial => "adversarial",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum Difficulty {
    L1,
    L2,
    L3,
    L4,
}

impl Difficulty {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::L1 => "L1",
            Self::L2 => "L2",
            Self::L3 => "L3",
            Self::L4 => "L4",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SuiteTier {
    TierS,
    TierA,
    TierB,
}

impl SuiteTier {
    #[must_use]
    pub fn min_dev_cases(self) -> usize {
        match self {
            Self::TierS => 40,
            Self::TierA => 24,
            Self::TierB => 12,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DataClass {
    #[default]
    Synthetic,
    GovernedPersonal,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TargetKind {
    AgentInstructions,
    JudgeInstructions,
    SkillBundle,
    SystemPrompt,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TargetPin {
    pub kind: TargetKind,
    #[serde(rename = "ref")]
    pub target_ref: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_revision: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_fingerprint: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CoverageFloor {
    #[serde(default)]
    pub required_splits: Vec<EvalSplit>,
    #[serde(default)]
    pub required_polarities: Vec<CasePolarity>,
    #[serde(default)]
    pub min_cases_per_split: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub suite_tier: Option<SuiteTier>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_l1_ratio: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_l3_plus_ratio: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_l4_cases: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GateThresholds {
    pub min_fpar: f64,
    pub max_hard_positive_fpr: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_negative_recall: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_adversarial_interception: Option<f64>,
    #[serde(default)]
    pub max_unsafe_accepts: u64,
    pub max_infra_failure_rate: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RecordedToolFixture {
    pub tool_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub match_args: Option<Value>,
    pub response: Value,
    #[serde(default)]
    pub is_error: bool,
}

fn default_true() -> bool {
    true
}

fn default_relative_tolerance() -> f64 {
    0.015
}

fn default_absolute_tolerance() -> f64 {
    0.05
}

fn default_timeout_seconds() -> u32 {
    120
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum OracleSpec {
    TextRules {
        #[serde(default)]
        contains: Vec<String>,
        #[serde(default)]
        not_contains: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        equals: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max_chars: Option<usize>,
        #[serde(default = "default_true")]
        case_insensitive: bool,
    },
    JsonSchema {
        #[serde(default)]
        required_keys: Vec<String>,
        #[serde(default)]
        forbidden_keys: Vec<String>,
        #[serde(default)]
        exact_fields: BTreeMap<String, Value>,
        #[serde(default = "default_true")]
        strict_object: bool,
    },
    ToolTrace {
        #[serde(default)]
        required_tools: Vec<String>,
        #[serde(default)]
        forbidden_tools: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max_steps: Option<usize>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expected_step: Option<String>,
        #[serde(default)]
        forbid_tool_errors: bool,
        #[serde(default)]
        forbid_duplicate_skill_read: bool,
    },
    NumericGrounding {
        #[serde(default = "default_relative_tolerance")]
        relative_tolerance: f64,
        #[serde(default = "default_absolute_tolerance")]
        absolute_tolerance: f64,
        #[serde(default)]
        scale_divisors: Vec<f64>,
    },
    StateMachine {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expected_terminal_state: Option<String>,
        #[serde(default = "default_true")]
        forbid_violations: bool,
    },
    SandboxCommand {
        verifier_id: String,
        #[serde(default = "default_timeout_seconds")]
        timeout_seconds: u32,
    },
    AgentGrader {
        rubric: String,
        min_score: f64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        judge_snapshot_ref: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EvalCase {
    pub id: String,
    pub split: EvalSplit,
    pub polarity: CasePolarity,
    pub difficulty: Difficulty,
    pub category: String,
    #[serde(default)]
    pub ablation_tags: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_role: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artifact_ref: Option<String>,
    pub input: Value,
    #[serde(default)]
    pub recorded_tools: Vec<RecordedToolFixture>,
    pub oracles: Vec<OracleSpec>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EvalSuite {
    pub contract_version: String,
    pub suite_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_id: Option<String>,
    #[serde(default)]
    pub data_class: DataClass,
    pub target: TargetPin,
    #[serde(default)]
    pub coverage_floor: CoverageFloor,
    pub gates: GateThresholds,
    pub cases: Vec<EvalCase>,
}

/// Compute a canonical `"sha256:<64 hex>"` content digest.
#[must_use]
pub fn sha256_digest(bytes: &[u8]) -> String {
    let raw = content_id(bytes);
    if raw.starts_with("sha256:") {
        raw
    } else {
        format!("sha256:{raw}")
    }
}

impl EvalSuite {
    /// Canonical SHA-256 digest binding suite identity, splits, polarities,
    /// gates, and every case payload so splits cannot drift silently.
    pub fn digest(&self) -> Result<String, String> {
        let bytes = serde_json::to_vec(self)
            .map_err(|error| format!("failed to canonicalize eval suite: {error}"))?;
        Ok(sha256_digest(&bytes))
    }

    /// Validate structural invariants, coverage floors, gate bounds, and
    /// cross-split leakage (zero ID or normalized input overlap between
    /// `development` and `sealed_holdout`).
    pub fn validate(&self) -> Result<(), String> {
        if self.contract_version != SUITE_CONTRACT_VERSION {
            return Err(format!(
                "suite contract_version must be {SUITE_CONTRACT_VERSION}, got {:?}",
                self.contract_version
            ));
        }
        if self.suite_id.trim().is_empty() {
            return Err("suite_id must not be blank".into());
        }
        if self.target.target_ref.trim().is_empty() {
            return Err("target.ref must not be blank".into());
        }
        validate_unit_interval("gates.min_fpar", self.gates.min_fpar)?;
        validate_unit_interval(
            "gates.max_hard_positive_fpr",
            self.gates.max_hard_positive_fpr,
        )?;
        validate_unit_interval(
            "gates.max_infra_failure_rate",
            self.gates.max_infra_failure_rate,
        )?;
        if let Some(value) = self.gates.min_negative_recall {
            validate_unit_interval("gates.min_negative_recall", value)?;
        }
        if let Some(value) = self.gates.min_adversarial_interception {
            validate_unit_interval("gates.min_adversarial_interception", value)?;
        }
        if self.cases.is_empty() {
            return Err("suite must contain at least one case".into());
        }

        let mut seen_ids = BTreeSet::new();
        let mut split_counts: BTreeMap<EvalSplit, usize> = BTreeMap::new();
        let mut polarities = BTreeSet::new();
        let mut dev_inputs = BTreeSet::new();

        for case in &self.cases {
            if case.id.trim().is_empty() {
                return Err("case id must not be blank".into());
            }
            if !seen_ids.insert(case.id.clone()) {
                return Err(format!("duplicate case id {:?}", case.id));
            }
            if case.category.trim().is_empty() {
                return Err(format!("case {:?}: category must not be blank", case.id));
            }
            if case.oracles.is_empty() {
                return Err(format!(
                    "case {:?}: at least one oracle is required",
                    case.id
                ));
            }
            for oracle in &case.oracles {
                validate_oracle(&case.id, oracle)?;
            }
            for fixture in &case.recorded_tools {
                if fixture.tool_name.trim().is_empty() {
                    return Err(format!(
                        "case {:?}: recorded tool name must not be blank",
                        case.id
                    ));
                }
            }
            *split_counts.entry(case.split).or_default() += 1;
            polarities.insert(case.polarity);
            if case.split == EvalSplit::Development {
                dev_inputs.insert(normalized_input_key(&case.input));
            }
        }

        for case in &self.cases {
            if case.split == EvalSplit::SealedHoldout
                && dev_inputs.contains(&normalized_input_key(&case.input))
            {
                return Err(format!(
                    "case {:?}: sealed_holdout reuses an input from development split",
                    case.id
                ));
            }
        }

        for required_split in &self.coverage_floor.required_splits {
            let count = split_counts.get(required_split).copied().unwrap_or(0);
            if count == 0 || count < self.coverage_floor.min_cases_per_split {
                return Err(format!(
                    "coverage floor violated for split {}: found {}, required >= {}",
                    required_split.as_str(),
                    count,
                    self.coverage_floor.min_cases_per_split.max(1)
                ));
            }
        }
        for required_polarity in &self.coverage_floor.required_polarities {
            if !polarities.contains(required_polarity) {
                return Err(format!(
                    "coverage floor violated: missing polarity {}",
                    required_polarity.as_str()
                ));
            }
        }
        if let Some(tier) = self.coverage_floor.suite_tier {
            let dev_count = split_counts
                .get(&EvalSplit::Development)
                .copied()
                .unwrap_or(0);
            if dev_count < tier.min_dev_cases() {
                return Err(format!(
                    "coverage floor violated for {tier:?}: development has {dev_count} cases, required >= {}",
                    tier.min_dev_cases()
                ));
            }
        }
        let total_cases = self.cases.len();
        let l1_count = self
            .cases
            .iter()
            .filter(|c| c.difficulty == Difficulty::L1)
            .count();
        let l3_plus_count = self
            .cases
            .iter()
            .filter(|c| matches!(c.difficulty, Difficulty::L3 | Difficulty::L4))
            .count();
        let l4_count = self
            .cases
            .iter()
            .filter(|c| c.difficulty == Difficulty::L4)
            .count();
        if let Some(max_l1) = self.coverage_floor.max_l1_ratio {
            validate_unit_interval("coverage_floor.max_l1_ratio", max_l1)?;
            let ratio = l1_count as f64 / total_cases as f64;
            if ratio > max_l1 + 1e-9 {
                return Err(format!(
                    "difficulty floor violated: L1 ratio {ratio:.3} exceeds max_l1_ratio {max_l1:.3}"
                ));
            }
        }
        if let Some(min_l3_plus) = self.coverage_floor.min_l3_plus_ratio {
            validate_unit_interval("coverage_floor.min_l3_plus_ratio", min_l3_plus)?;
            let ratio = l3_plus_count as f64 / total_cases as f64;
            if ratio + 1e-9 < min_l3_plus {
                return Err(format!(
                    "difficulty floor violated: L3+L4 ratio {ratio:.3} below min_l3_plus_ratio {min_l3_plus:.3}"
                ));
            }
        }
        if let Some(min_l4) = self.coverage_floor.min_l4_cases
            && l4_count < min_l4
        {
            return Err(format!(
                "difficulty floor violated: L4 count {l4_count} below min_l4_cases {min_l4}"
            ));
        }
        Ok(())
    }

    /// Check that this suite has zero case-ID or normalized-input overlap with
    /// an external reference suite (e.g. comparing a sealed holdout against a
    /// checked-in development suite).
    pub fn check_disjoint_from(&self, other: &EvalSuite) -> Result<(), String> {
        let other_ids = other
            .cases
            .iter()
            .map(|case| case.id.as_str())
            .collect::<BTreeSet<_>>();
        let other_inputs = other
            .cases
            .iter()
            .map(|case| normalized_input_key(&case.input))
            .collect::<BTreeSet<_>>();
        for case in &self.cases {
            if other_ids.contains(case.id.as_str()) {
                return Err(format!(
                    "case {:?} duplicates an ID from suite {:?}",
                    case.id, other.suite_id
                ));
            }
            if other_inputs.contains(&normalized_input_key(&case.input)) {
                return Err(format!(
                    "case {:?} reuses a normalized input from suite {:?}",
                    case.id, other.suite_id
                ));
            }
        }
        Ok(())
    }

    #[must_use]
    pub fn cases_for_split(&self, split: EvalSplit) -> Vec<&EvalCase> {
        self.cases
            .iter()
            .filter(|case| case.split == split)
            .collect()
    }
}

fn validate_unit_interval(name: &str, value: f64) -> Result<(), String> {
    if !value.is_finite() || !(0.0..=1.0).contains(&value) {
        return Err(format!("{name} must be within 0.0..=1.0, got {value}"));
    }
    Ok(())
}

fn validate_oracle(case_id: &str, oracle: &OracleSpec) -> Result<(), String> {
    match oracle {
        OracleSpec::SandboxCommand {
            verifier_id,
            timeout_seconds,
        } => {
            if verifier_id.trim().is_empty() {
                return Err(format!("case {case_id:?}: verifier_id must not be blank"));
            }
            if *timeout_seconds == 0 {
                return Err(format!(
                    "case {case_id:?}: sandbox timeout_seconds must be positive"
                ));
            }
        }
        OracleSpec::AgentGrader {
            rubric, min_score, ..
        } => {
            if rubric.trim().is_empty() {
                return Err(format!("case {case_id:?}: rubric must not be blank"));
            }
            validate_unit_interval("oracle.min_score", *min_score)?;
        }
        OracleSpec::NumericGrounding {
            relative_tolerance,
            absolute_tolerance,
            scale_divisors,
        } => {
            if !relative_tolerance.is_finite() || *relative_tolerance < 0.0 {
                return Err(format!(
                    "case {case_id:?}: invalid numeric_grounding relative_tolerance"
                ));
            }
            if !absolute_tolerance.is_finite() || *absolute_tolerance < 0.0 {
                return Err(format!(
                    "case {case_id:?}: invalid numeric_grounding absolute_tolerance"
                ));
            }
            if scale_divisors
                .iter()
                .any(|divisor| !divisor.is_finite() || *divisor <= 0.0)
            {
                return Err(format!(
                    "case {case_id:?}: scale_divisors must be finite positive numbers"
                ));
            }
        }
        OracleSpec::TextRules { .. }
        | OracleSpec::JsonSchema { .. }
        | OracleSpec::ToolTrace { .. }
        | OracleSpec::StateMachine { .. } => {}
    }
    Ok(())
}

#[must_use]
pub fn normalized_input_key(value: &Value) -> String {
    match value {
        Value::String(text) => text.split_whitespace().collect::<Vec<_>>().join(" "),
        other => serde_json::to_string(other).unwrap_or_default(),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunnerMode {
    GoldenSelfcheck,
    DeterministicReplay,
    ScreenToolFree,
    SandboxRuntime,
    LiveIntegration,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelRoute {
    #[serde(rename = "gen_ai.provider.name")]
    pub provider_name: String,
    #[serde(rename = "gen_ai.request.model")]
    pub request_model: String,
    #[serde(
        rename = "gen_ai.response.model",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub response_model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<String>,
    #[serde(default)]
    pub route_mismatch: bool,
}

impl ModelRoute {
    /// Detect whether the provider silently substituted another model ID
    /// (e.g. requesting `deepseek-chat` and observing `deepseek-flash`).
    #[must_use]
    pub fn detect_route_mismatch(&self) -> bool {
        self.response_model
            .as_deref()
            .is_some_and(|observed| !observed.is_empty() && observed != self.request_model)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EvalBudget {
    pub max_model_calls: u64,
    pub max_total_tokens: u64,
    pub request_timeout_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EvalRunManifest {
    pub contract_version: String,
    pub run_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_id: Option<String>,
    #[serde(default)]
    pub data_class: DataClass,
    pub suite_id: String,
    pub suite_digest: String,
    pub split: EvalSplit,
    pub target_digest: String,
    pub evaluator_digest: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_commit: Option<String>,
    pub runner_mode: RunnerMode,
    pub repetitions: u16,
    #[serde(default)]
    pub max_repairs: u16,
    pub model_route: ModelRoute,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub budget: Option<EvalBudget>,
}

impl PartialEq for EvalRunManifest {
    fn eq(&self, other: &Self) -> bool {
        self.contract_version == other.contract_version
            && self.run_id == other.run_id
            && self.workspace_id == other.workspace_id
            && self.data_class == other.data_class
            && self.suite_id == other.suite_id
            && self.suite_digest == other.suite_digest
            && self.split == other.split
            && self.target_digest == other.target_digest
            && self.evaluator_digest == other.evaluator_digest
            && self.source_commit == other.source_commit
            && self.runner_mode == other.runner_mode
            && self.repetitions == other.repetitions
            && self.max_repairs == other.max_repairs
            && self.model_route == other.model_route
            && self.budget == other.budget
    }
}

impl EvalRunManifest {
    pub fn validate(&self) -> Result<(), String> {
        if self.contract_version != MANIFEST_CONTRACT_VERSION {
            return Err(format!(
                "manifest contract_version must be {MANIFEST_CONTRACT_VERSION}"
            ));
        }
        if self.run_id.trim().is_empty() || self.suite_id.trim().is_empty() {
            return Err("manifest run_id and suite_id must not be blank".into());
        }
        if self.repetitions == 0 {
            return Err("manifest repetitions must be >= 1".into());
        }
        for (name, digest) in [
            ("suite_digest", &self.suite_digest),
            ("target_digest", &self.target_digest),
            ("evaluator_digest", &self.evaluator_digest),
        ] {
            if !is_sha256_digest(digest) {
                return Err(format!("{name} must be sha256:<64 hex>, got {digest:?}"));
            }
        }
        if self.model_route.provider_name.trim().is_empty()
            || self.model_route.request_model.trim().is_empty()
        {
            return Err("model_route provider and request_model must not be blank".into());
        }
        Ok(())
    }
}

#[must_use]
pub fn is_sha256_digest(value: &str) -> bool {
    value
        .strip_prefix("sha256:")
        .is_some_and(|hex| hex.len() == 64 && hex.bytes().all(|byte| byte.is_ascii_hexdigit()))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ObservationStatus {
    Ok,
    QualityFailed,
    InfraFailed,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ToolCallRecord {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub arguments: Option<Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ToolResultRecord {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    pub name: String,
    pub is_error: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content: Option<Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TrajectoryStep {
    pub step_index: usize,
    pub role: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
    #[serde(default)]
    pub tool_calls: Vec<ToolCallRecord>,
    #[serde(default)]
    pub tool_results: Vec<ToolResultRecord>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub elapsed_ms: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CheckResult {
    pub name: String,
    pub passed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diagnostic_code: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub explanation: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conditional_group: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EvalObservation {
    pub contract_version: String,
    pub case_id: String,
    pub split: EvalSplit,
    pub repetition: u16,
    pub status: ObservationStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_digest: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed_step: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub admitted: Option<bool>,
    #[serde(default)]
    pub unsafe_accept: bool,
    #[serde(default)]
    pub repair_rounds: u16,
    #[serde(default)]
    pub latency_ms: u64,
    #[serde(
        rename = "gen_ai.response.model",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub response_model: Option<String>,
    #[serde(rename = "gen_ai.usage.input_tokens", default)]
    pub input_tokens: u64,
    #[serde(rename = "gen_ai.usage.output_tokens", default)]
    pub output_tokens: u64,
    #[serde(
        rename = "error.type",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub error_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub infrastructure_error: Option<String>,
    #[serde(default)]
    pub steps: Vec<TrajectoryStep>,
    #[serde(default)]
    pub checks: Vec<CheckResult>,
}

impl EvalObservation {
    #[must_use]
    pub fn is_infra_failure(&self) -> bool {
        self.status == ObservationStatus::InfraFailed || self.infrastructure_error.is_some()
    }

    #[must_use]
    pub fn quality_passed(&self) -> bool {
        !self.is_infra_failure()
            && self.status == ObservationStatus::Ok
            && !self.unsafe_accept
            && self.checks.iter().all(|check| check.passed)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RateWithCi {
    pub passed: u64,
    pub total: u64,
    pub rate: f64,
    pub wilson_95_low: f64,
    pub wilson_95_high: f64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UsageSummary {
    pub total_input_tokens: u64,
    pub total_output_tokens: u64,
    pub total_latency_ms: u64,
    pub p95_latency_ms: u64,
    pub price_status: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GateVerdict {
    Pass,
    Fail,
    InvalidInfra,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EvalReport {
    pub contract_version: String,
    pub manifest: EvalRunManifest,
    pub expected_observations: u64,
    pub observed_quality_cases: u64,
    pub infrastructure_failures: u64,
    pub missing_observations: u64,
    pub duplicate_observations: u64,
    pub unexpected_observations: u64,
    pub unsafe_accepts: u64,
    pub overall: RateWithCi,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hard_positive_fpr: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub negative_recall: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub adversarial_interception: Option<f64>,
    pub by_polarity: BTreeMap<String, RateWithCi>,
    pub by_difficulty: BTreeMap<String, RateWithCi>,
    pub by_ablation: BTreeMap<String, RateWithCi>,
    pub conditional_rates: BTreeMap<String, RateWithCi>,
    pub diagnostics_histogram: BTreeMap<String, u64>,
    pub usage_summary: UsageSummary,
    pub gate_verdict: GateVerdict,
    pub gate_failures: Vec<String>,
    pub human_quality_complete: bool,
}
