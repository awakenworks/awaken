// @formal surface obligation=config.inference_access_resolved_once_at_publication
// @formal reason: Fail-closed permission evaluation configuration contract enforcing no-allow error fallback, strictly narrowing check effects, and monotonic Workspace+Session check merging.
//! Neutral permission evaluation configuration, CMA context, and capability vocabulary.
//!
//! This contract owns the secret-free, validated configuration structures for
//! tenant-level `/v1/config/permission` and session-level
//! `/v1/awaken/sessions/{id}/permission`, together with the CMA trust-boundary
//! [`AutoEvaluationContext`] and [`AutoEvaluationReport`] types shared across
//! SDK extensions, control plane, session storage, and execution hosts.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Maximum number of merged check rules allowed in one evaluation.
pub const MAX_PERMISSION_CHECKS: usize = 20;
/// Maximum number of deterministic argument matchers on one check rule.
pub const MAX_ARG_MATCHERS_PER_CHECK: usize = 16;
/// Maximum byte length of a single deterministic argument pattern.
pub const MAX_ARG_MATCHER_PATTERN_LEN: usize = 512;
/// Maximum byte length of a deterministic argument key path.
pub const MAX_ARG_MATCHER_KEY_LEN: usize = 128;
/// Maximum byte length of one semantic check prompt.
pub const MAX_CHECK_PROMPT_LEN: usize = 1024;
/// Maximum byte length of workspace-level or merged guidance text.
pub const MAX_GUIDANCE_LEN: usize = 4096;
/// Minimum evaluator call timeout in milliseconds.
pub const MIN_EVALUATOR_TIMEOUT_MS: u64 = 100;
/// Maximum evaluator call timeout in milliseconds.
pub const MAX_EVALUATOR_TIMEOUT_MS: u64 = 30_000;
/// Default consecutive soft auto-classifier denials before tripping the
/// circuit breaker and escalating to human confirmation (`Ask`).
pub const DEFAULT_MAX_CONSECUTIVE_DENIALS: usize = 3;
/// Upper bound on `max_consecutive_denials` (`0` disables the circuit breaker).
pub const MAX_CONSECUTIVE_DENIALS_BOUND: usize = 20;

/// Validation error for permission evaluation configurations.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PermissionConfigError {
    #[error("{field} must be a finite probability in (0.0, 1.0]")]
    InvalidProbability { field: String },
    #[error("{role}.model_ref must not be empty")]
    EmptyModelRef { role: String },
    #[error(
        "{role}.timeout_ms must be between {MIN_EVALUATOR_TIMEOUT_MS} and {MAX_EVALUATOR_TIMEOUT_MS}, got {timeout_ms}"
    )]
    InvalidTimeout { role: String, timeout_ms: u64 },
    #[error("check id must be 1..=64 non-empty characters")]
    InvalidCheckIdLength,
    #[error("check id `{id}` may contain only ASCII alphanumeric, `_`, `-`, or `.`")]
    InvalidCheckIdCharacters { id: String },
    #[error("check `{id}` prompt must be 1..={MAX_CHECK_PROMPT_LEN} bytes (or provide match_args)")]
    InvalidCheckPromptLength { id: String },
    #[error("check `{id}` match_tools must not contain empty patterns")]
    EmptyToolPattern { id: String },
    #[error("check `{id}` may have at most {MAX_ARG_MATCHERS_PER_CHECK} match_args entries")]
    TooManyArgMatchers { id: String },
    #[error("check `{id}` arg matcher is invalid: {reason}")]
    InvalidArgMatcher { id: String, reason: String },
    #[error("context.max_primary_user_messages must be in 1..=100")]
    InvalidMaxPrimaryUserMessages,
    #[error("context.max_untrusted_chars must be <= 64000")]
    InvalidMaxUntrustedChars,
    #[error("context.max_recent_tool_calls must be <= 50")]
    InvalidMaxRecentToolCalls,
    #[error("max_consecutive_denials must be <= {MAX_CONSECUTIVE_DENIALS_BOUND}")]
    InvalidMaxConsecutiveDenials,
    #[error("guidance must be <= {MAX_GUIDANCE_LEN} bytes")]
    GuidanceTooLong,
    #[error("session_overrides.allowed_evaluator_models must not contain empty entries")]
    EmptyAllowedEvaluatorModel,
    #[error(
        "session mode `{requested:?}` is not permitted under workspace mode `{workspace_mode:?}`"
    )]
    SessionModeNotAllowed {
        requested: AutoEvaluationMode,
        workspace_mode: AutoEvaluationMode,
    },
    #[error("session override of `on_error` is not permitted by workspace policy")]
    SessionOnErrorOverrideNotAllowed,
    #[error("session {role} evaluator model `{model_ref}` is not allowlisted by workspace policy")]
    SessionModelNotAllowed { role: String, model_ref: String },
    #[error("session {role} evaluator thresholds cannot be weaker than workspace thresholds")]
    SessionThresholdsWeakerThanWorkspace { role: String },
    #[error("mode `{mode:?}` requires `primary` evaluator config")]
    MissingPrimaryEvaluator { mode: AutoEvaluationMode },
    #[error("mode `{mode:?}` requires `primary.kind == {expected:?}`, got `{actual:?}`")]
    IncompatiblePrimaryEvaluatorKind {
        mode: AutoEvaluationMode,
        expected: EvaluatorBackendKind,
        actual: EvaluatorBackendKind,
    },
    #[error("at most {MAX_PERMISSION_CHECKS} checks are permitted, got {count}")]
    TooManyChecks { count: usize },
    #[error("duplicate check id `{id}`")]
    DuplicateCheckId { id: String },
}

/// How `auto` permission calls are evaluated for a Workspace.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum AutoEvaluationMode {
    /// Default fail-safe mode: only observing built-in tools run unattended;
    /// all other tools yield `indeterminate` (human confirmation).
    #[default]
    ObservingOnly,
    /// Evaluate `auto` calls via a System One decision model (`/v1/systemone`).
    SystemOne,
    /// Evaluate `auto` calls via a generative LLM structured tool-call classifier.
    Llm,
    /// Fast-path observing tools -> primary evaluator -> optional escalation evaluator.
    Hybrid,
    /// Explicitly disable `auto` permission mode for this Workspace.
    Disabled,
}

/// Fail-closed fallback when an external evaluator times out, fails, or returns
/// invalid output. `Allow` is deliberately absent from this enum.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum AutoErrorFallback {
    /// Escalate to human confirmation (`ask` with `reason_code: "indeterminate"`).
    #[default]
    Indeterminate,
    /// Refuse the call (`deny` with `reason_code: "high_risk"`).
    Deny,
}

/// Which wire family a configured evaluator backend speaks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum EvaluatorBackendKind {
    /// System One `/v1/systemone` decision models (Jev, Nemotron Decision, OpenRouter).
    SystemOne,
    /// Generative LLM classifier invoked through `LlmExecutor`.
    Llm,
}

/// Calibrated probability thresholds used to fold System One answers into
/// `Allow` / `Deny(high_risk)` / `Indeterminate(ask)`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SystemOneThresholds {
    /// Minimum `P(allow)` required to automatically allow a call.
    #[serde(default = "default_allow_min_prob")]
    pub allow_min_prob: f64,
    /// Minimum `P(high_risk)` required to automatically deny a call.
    #[serde(default = "default_deny_min_prob")]
    pub deny_min_prob: f64,
    /// Maximum `P(prompt_injection)` permitted before forcing a deny.
    #[serde(default = "default_max_injection_prob")]
    pub max_injection_prob: f64,
}

const fn default_allow_min_prob() -> f64 {
    0.90
}

const fn default_deny_min_prob() -> f64 {
    0.85
}

const fn default_max_injection_prob() -> f64 {
    0.05
}

impl Default for SystemOneThresholds {
    fn default() -> Self {
        Self {
            allow_min_prob: default_allow_min_prob(),
            deny_min_prob: default_deny_min_prob(),
            max_injection_prob: default_max_injection_prob(),
        }
    }
}

impl SystemOneThresholds {
    pub fn validate(&self) -> Result<(), PermissionConfigError> {
        validate_prob("allow_min_prob", self.allow_min_prob)?;
        validate_prob("deny_min_prob", self.deny_min_prob)?;
        validate_prob("max_injection_prob", self.max_injection_prob)?;
        Ok(())
    }
}

fn validate_prob(field: &str, value: f64) -> Result<(), PermissionConfigError> {
    if !value.is_finite() || value <= 0.0 || value > 1.0 {
        return Err(PermissionConfigError::InvalidProbability {
            field: field.into(),
        });
    }
    Ok(())
}

/// Configuration for one model-backed evaluator backend (primary or escalation).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct EvaluatorBackendConfig {
    pub kind: EvaluatorBackendKind,
    /// Model reference resolved via the Workspace's Model Catalog (secret-free).
    pub model_ref: String,
    #[serde(default = "default_timeout_ms")]
    pub timeout_ms: u64,
    #[serde(default)]
    pub thresholds: SystemOneThresholds,
}

const fn default_timeout_ms() -> u64 {
    2_000
}

impl EvaluatorBackendConfig {
    pub fn validate(&self, role: &str) -> Result<(), PermissionConfigError> {
        if self.model_ref.trim().is_empty() {
            return Err(PermissionConfigError::EmptyModelRef { role: role.into() });
        }
        if !(MIN_EVALUATOR_TIMEOUT_MS..=MAX_EVALUATOR_TIMEOUT_MS).contains(&self.timeout_ms) {
            return Err(PermissionConfigError::InvalidTimeout {
                role: role.into(),
                timeout_ms: self.timeout_ms,
            });
        }
        self.thresholds.validate()?;
        Ok(())
    }
}

/// Effect of a triggered semantic check rule. Strictly narrowing: `Allow` is absent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum PermissionCheckEffect {
    Deny,
    Ask,
}

/// Which calls a semantic check rule applies to.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum PermissionCheckScope {
    /// Only evaluate during `auto` permission calls.
    #[default]
    AutoOnly,
    /// Evaluate on every call that would otherwise be allowed (narrowing-only guard).
    AllAllowed,
}

/// Deterministic zero-latency argument condition evaluated locally without
/// calling an external model.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PermissionArgMatcher {
    /// Optional dot-separated argument key path (e.g. `"command"`, `"path"`, `"db.host"`).
    /// When omitted, matches against the full JSON serialization of the tool arguments.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    /// Match when the target value contains this substring.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub contains: Option<String>,
    /// Match when the target value matches this `*`/`?` glob pattern.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub glob: Option<String>,
    /// Match when the target value starts with this prefix.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prefix: Option<String>,
    /// Case-insensitive comparison (defaults to `true` to prevent casing bypasses).
    #[serde(default = "default_true")]
    pub case_insensitive: bool,
}

impl PermissionArgMatcher {
    pub fn validate(&self, check_id: &str) -> Result<(), PermissionConfigError> {
        if let Some(key) = &self.key {
            let trimmed = key.trim();
            if trimmed.is_empty()
                || trimmed.len() > MAX_ARG_MATCHER_KEY_LEN
                || trimmed.split('.').any(|seg| seg.trim().is_empty())
            {
                return Err(PermissionConfigError::InvalidArgMatcher {
                    id: check_id.into(),
                    reason: format!(
                        "key must be a non-empty dot-separated path <= {MAX_ARG_MATCHER_KEY_LEN} bytes"
                    ),
                });
            }
        }
        let mut has_predicate = false;
        for (name, value) in [
            ("contains", self.contains.as_deref()),
            ("glob_pattern", self.glob.as_deref()),
            ("prefix", self.prefix.as_deref()),
        ] {
            if let Some(pattern) = value {
                has_predicate = true;
                if pattern.trim().is_empty() || pattern.len() > MAX_ARG_MATCHER_PATTERN_LEN {
                    return Err(PermissionConfigError::InvalidArgMatcher {
                        id: check_id.into(),
                        reason: format!(
                            "{name} must be 1..={MAX_ARG_MATCHER_PATTERN_LEN} non-empty bytes"
                        ),
                    });
                }
            }
        }
        if !has_predicate {
            return Err(PermissionConfigError::InvalidArgMatcher {
                id: check_id.into(),
                reason: "at least one of `contains`, `glob`, or `prefix` must be specified".into(),
            });
        }
        Ok(())
    }

    /// Evaluate this deterministic matcher against raw tool call arguments.
    #[must_use]
    pub fn matches_arguments(&self, arguments: &Value) -> bool {
        let Some(raw_target) = extract_argument_text(arguments, self.key.as_deref()) else {
            return false;
        };
        let target = if self.case_insensitive {
            raw_target.to_lowercase()
        } else {
            raw_target
        };
        let norm = |s: &str| {
            if self.case_insensitive {
                s.to_lowercase()
            } else {
                s.to_string()
            }
        };
        if let Some(sub) = &self.contains
            && !target.contains(&norm(sub))
        {
            return false;
        }
        if let Some(pref) = &self.prefix
            && !target.starts_with(&norm(pref))
        {
            return false;
        }
        if let Some(pattern) = &self.glob
            && !glob_matches(&norm(pattern), &target)
        {
            return false;
        }
        true
    }
}

fn extract_argument_text(arguments: &Value, key: Option<&str>) -> Option<String> {
    let target = match key {
        None => arguments,
        Some(path) => {
            let mut current = arguments;
            for segment in path.trim().split('.') {
                current = current.as_object()?.get(segment)?;
            }
            current
        }
    };
    match target {
        Value::Null => None,
        Value::String(s) => Some(s.clone()),
        other => serde_json::to_string(other).ok(),
    }
}

/// One declarative guardrail check rule attached at Workspace or Session level.
///
/// Supports two tracks (independently or combined):
/// - **Deterministic (`match_args`)**: evaluated locally in 0ms without calling a
///   model — works in every mode, including `observing_only` and before `hybrid`
///   fast-path.
/// - **Semantic (`prompt`)**: natural-language yes/no condition evaluated by the
///   configured System One or LLM classifier.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PermissionCheckRule {
    /// Stable identifier surfaced in audit and `/test` diagnostics.
    pub id: String,
    /// Optional tool name/glob filters (empty matches every tool).
    #[serde(default)]
    pub match_tools: Vec<String>,
    /// Optional deterministic argument matchers (OR across entries). Evaluated
    /// locally in 0ms without invoking a model.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub match_args: Vec<PermissionArgMatcher>,
    /// Natural-language yes/no safety or business condition evaluated by a model.
    /// May be omitted/empty when `match_args` is non-empty.
    #[serde(default)]
    pub prompt: String,
    /// Strictly narrowing outcome when the check triggers (`deny` or `ask`).
    pub effect: PermissionCheckEffect,
    /// Optional System One probability threshold (defaults to 0.75).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub threshold: Option<f64>,
    #[serde(default)]
    pub scope: PermissionCheckScope,
}

impl PermissionCheckRule {
    pub const DEFAULT_THRESHOLD: f64 = 0.75;

    #[must_use]
    pub fn effective_threshold(&self) -> f64 {
        self.threshold.unwrap_or(Self::DEFAULT_THRESHOLD)
    }

    /// True if this rule has deterministic zero-latency `match_args` predicates.
    #[must_use]
    pub fn is_deterministic(&self) -> bool {
        !self.match_args.is_empty()
    }

    /// True if this rule carries a natural-language `prompt` for model evaluation.
    #[must_use]
    pub fn is_semantic(&self) -> bool {
        !self.prompt.trim().is_empty()
    }

    /// Evaluate deterministic `match_args` predicates (OR across entries).
    #[must_use]
    pub fn matches_arguments_deterministically(&self, arguments: &Value) -> bool {
        !self.match_args.is_empty()
            && self
                .match_args
                .iter()
                .any(|matcher| matcher.matches_arguments(arguments))
    }

    pub fn validate(&self) -> Result<(), PermissionConfigError> {
        let id = self.id.trim();
        if id.is_empty() || id.len() > 64 {
            return Err(PermissionConfigError::InvalidCheckIdLength);
        }
        if !id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
        {
            return Err(PermissionConfigError::InvalidCheckIdCharacters { id: id.into() });
        }
        if self.match_args.len() > MAX_ARG_MATCHERS_PER_CHECK {
            return Err(PermissionConfigError::TooManyArgMatchers { id: id.into() });
        }
        for matcher in &self.match_args {
            matcher.validate(id)?;
        }
        let prompt = self.prompt.trim();
        if prompt.len() > MAX_CHECK_PROMPT_LEN || (prompt.is_empty() && self.match_args.is_empty())
        {
            return Err(PermissionConfigError::InvalidCheckPromptLength { id: id.into() });
        }
        for tool in &self.match_tools {
            if tool.trim().is_empty() {
                return Err(PermissionConfigError::EmptyToolPattern { id: id.into() });
            }
        }
        if let Some(threshold) = self.threshold {
            validate_prob(&format!("check `{id}` threshold"), threshold)?;
        }
        Ok(())
    }

    /// Whether `tool_id` matches this check's `match_tools` filter.
    /// Empty `match_tools` matches every tool. Supports exact names and `*` globs.
    #[must_use]
    pub fn matches_tool(&self, tool_id: &str) -> bool {
        if self.match_tools.is_empty() {
            return true;
        }
        self.match_tools
            .iter()
            .any(|pattern| glob_matches(pattern.trim(), tool_id))
    }
}

fn glob_matches(pattern: &str, text: &str) -> bool {
    if pattern == "*" {
        return true;
    }
    let p = pattern.as_bytes();
    let t = text.as_bytes();
    let (mut pi, mut ti) = (0usize, 0usize);
    let (mut star_p, mut star_t) = (None, 0usize);
    while ti < t.len() {
        if pi < p.len() && (p[pi] == b'?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == b'*' {
            star_p = Some(pi);
            pi += 1;
            star_t = ti;
        } else if let Some(sp) = star_p {
            pi = sp + 1;
            star_t += 1;
            ti = star_t;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == b'*' {
        pi += 1;
    }
    pi == p.len()
}

/// How historical `Role::Tool` outputs (`read`, `web_fetch`, MCP, etc.) are
/// handled before reaching the action permission classifier.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum AutoToolResultMode {
    /// Keep the most recent `max_untrusted_chars` characters of tool outputs
    /// (prioritizing newest observations first).
    #[default]
    RecentTail,
    /// Two-defense mode: run an independent full-text input-layer injection
    /// probe over arbitrarily long tool outputs and pass only compact
    /// structured probe alerts to the action classifier (never raw page bodies).
    InputProbe,
    /// Claude Code Auto Mode style: strip raw tool outputs completely from the
    /// action classifier; evaluate purely on primary user intent, recent action
    /// trajectory, and the proposed tool call.
    Stripped,
}

/// Context extraction and redaction limits for model-backed evaluation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AutoContextLimits {
    #[serde(default = "default_max_primary_user_messages")]
    pub max_primary_user_messages: usize,
    #[serde(default = "default_max_untrusted_chars")]
    pub max_untrusted_chars: usize,
    #[serde(default = "default_true")]
    pub redact_sensitive_args: bool,
    /// How historical tool outputs enter the action classifier (`recent_tail`,
    /// `input_probe`, or `stripped`).
    #[serde(default)]
    pub tool_result_mode: AutoToolResultMode,
    /// Maximum recent executed tool-call entries (`tool_id` + compact redacted
    /// args, without outputs or assistant prose) included as action trajectory.
    #[serde(default = "default_max_recent_tool_calls")]
    pub max_recent_tool_calls: usize,
}

const fn default_max_primary_user_messages() -> usize {
    10
}

const fn default_max_untrusted_chars() -> usize {
    8_000
}

const fn default_max_recent_tool_calls() -> usize {
    10
}

const fn default_true() -> bool {
    true
}

impl Default for AutoContextLimits {
    fn default() -> Self {
        Self {
            max_primary_user_messages: default_max_primary_user_messages(),
            max_untrusted_chars: default_max_untrusted_chars(),
            redact_sensitive_args: true,
            tool_result_mode: AutoToolResultMode::default(),
            max_recent_tool_calls: default_max_recent_tool_calls(),
        }
    }
}

impl AutoContextLimits {
    pub fn validate(&self) -> Result<(), PermissionConfigError> {
        if self.max_primary_user_messages == 0 || self.max_primary_user_messages > 100 {
            return Err(PermissionConfigError::InvalidMaxPrimaryUserMessages);
        }
        if self.max_untrusted_chars > 64_000 {
            return Err(PermissionConfigError::InvalidMaxUntrustedChars);
        }
        if self.max_recent_tool_calls > 50 {
            return Err(PermissionConfigError::InvalidMaxRecentToolCalls);
        }
        Ok(())
    }
}

/// Workspace-level ceiling controlling which per-Session overrides are
/// permitted via `/v1/awaken/sessions/{id}/permission`.
///
/// Strictly narrowing overrides (`mode` toward `observing_only`/`disabled`,
/// `on_error: deny`, appended `guidance`, and appended `checks`) are always
/// allowed. Selecting a non-narrowing `mode` or a different evaluator model
/// requires explicit Workspace allowlisting here.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SessionPermissionOverridePolicy {
    /// Additional modes a Session may select (e.g. permit `hybrid` or `llm` on
    /// select Sessions while Workspace defaults to `observing_only`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allowed_modes: Vec<AutoEvaluationMode>,
    /// Catalog `model_ref` values a Session may select for `primary` or
    /// `escalation` evaluators.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allowed_evaluator_models: Vec<String>,
    /// Whether Sessions may switch `on_error` (`indeterminate` <-> `deny`).
    /// Both variants are fail-closed; defaults to `true`.
    #[serde(default = "default_true")]
    pub allow_on_error_override: bool,
}

impl Default for SessionPermissionOverridePolicy {
    fn default() -> Self {
        Self {
            allowed_modes: Vec::new(),
            allowed_evaluator_models: Vec::new(),
            allow_on_error_override: true,
        }
    }
}

impl SessionPermissionOverridePolicy {
    #[must_use]
    pub fn is_default(&self) -> bool {
        self.allowed_modes.is_empty()
            && self.allowed_evaluator_models.is_empty()
            && self.allow_on_error_override
    }

    pub fn validate(&self) -> Result<(), PermissionConfigError> {
        for model in &self.allowed_evaluator_models {
            if model.trim().is_empty() {
                return Err(PermissionConfigError::EmptyAllowedEvaluatorModel);
            }
        }
        Ok(())
    }
}

const fn default_max_consecutive_denials() -> usize {
    DEFAULT_MAX_CONSECUTIVE_DENIALS
}

/// Tenant-level configuration for `auto` permission evaluation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AutoEvaluationConfig {
    #[serde(default)]
    pub mode: AutoEvaluationMode,
    /// Optional fast-path observing tool ids that skip model calls in `hybrid` mode
    /// (unless matched by an active check rule).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fast_path_observing_tools: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub primary: Option<EvaluatorBackendConfig>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub escalation: Option<EvaluatorBackendConfig>,
    #[serde(default)]
    pub context: AutoContextLimits,
    #[serde(default)]
    pub on_error: AutoErrorFallback,
    /// Consecutive soft classifier `Deny` verdicts in one run before tripping
    /// the circuit breaker and escalating to human confirmation (`Ask`).
    /// `0` disables the breaker. Hard deterministic/guardrail `Deny` rules and
    /// fail-closed `on_error = deny` fallbacks are NEVER weakened by this breaker.
    #[serde(default = "default_max_consecutive_denials")]
    pub max_consecutive_denials: usize,
    /// Optional organization environment / domain guidance for the classifier.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub guidance: Option<String>,
    /// Workspace-wide guardrail check rules (strictly narrowing).
    #[serde(default)]
    pub checks: Vec<PermissionCheckRule>,
    /// Policy bounding what per-Session overrides are permitted under this Workspace.
    #[serde(
        default,
        skip_serializing_if = "SessionPermissionOverridePolicy::is_default"
    )]
    pub session_overrides: SessionPermissionOverridePolicy,
}

impl Default for AutoEvaluationConfig {
    fn default() -> Self {
        Self {
            mode: AutoEvaluationMode::default(),
            fast_path_observing_tools: None,
            primary: None,
            escalation: None,
            context: AutoContextLimits::default(),
            on_error: AutoErrorFallback::default(),
            max_consecutive_denials: default_max_consecutive_denials(),
            guidance: None,
            checks: Vec::new(),
            session_overrides: SessionPermissionOverridePolicy::default(),
        }
    }
}

const fn mode_strictness(mode: AutoEvaluationMode) -> u8 {
    match mode {
        AutoEvaluationMode::Disabled => 3,
        AutoEvaluationMode::ObservingOnly => 2,
        AutoEvaluationMode::SystemOne | AutoEvaluationMode::Llm | AutoEvaluationMode::Hybrid => 1,
    }
}

fn validate_session_backend_override(
    role: &str,
    requested: &EvaluatorBackendConfig,
    workspace_existing: Option<&EvaluatorBackendConfig>,
    allowlist: &[String],
) -> Result<(), PermissionConfigError> {
    let req_model = requested.model_ref.trim();
    let matches_workspace = workspace_existing
        .is_some_and(|ws| ws.kind == requested.kind && ws.model_ref.trim() == req_model);
    let in_allowlist = allowlist.iter().any(|allowed| allowed.trim() == req_model);
    if !matches_workspace && !in_allowlist {
        return Err(PermissionConfigError::SessionModelNotAllowed {
            role: role.into(),
            model_ref: requested.model_ref.clone(),
        });
    }
    if let Some(ws) = workspace_existing {
        let weaker_allow = requested.thresholds.allow_min_prob < ws.thresholds.allow_min_prob;
        let weaker_deny = requested.thresholds.deny_min_prob > ws.thresholds.deny_min_prob;
        let weaker_inj = requested.thresholds.max_injection_prob > ws.thresholds.max_injection_prob;
        if weaker_allow || weaker_deny || weaker_inj {
            return Err(
                PermissionConfigError::SessionThresholdsWeakerThanWorkspace { role: role.into() },
            );
        }
    }
    Ok(())
}

impl AutoEvaluationConfig {
    pub fn validate(&self) -> Result<(), PermissionConfigError> {
        self.context.validate()?;
        self.session_overrides.validate()?;
        if self.max_consecutive_denials > MAX_CONSECUTIVE_DENIALS_BOUND {
            return Err(PermissionConfigError::InvalidMaxConsecutiveDenials);
        }
        if let Some(guidance) = &self.guidance
            && guidance.len() > MAX_GUIDANCE_LEN
        {
            return Err(PermissionConfigError::GuidanceTooLong);
        }
        validate_checks(&self.checks)?;
        if let Some(primary) = &self.primary {
            primary.validate("primary")?;
        }
        if let Some(escalation) = &self.escalation {
            escalation.validate("escalation")?;
        }
        match self.mode {
            AutoEvaluationMode::ObservingOnly | AutoEvaluationMode::Disabled => {}
            AutoEvaluationMode::SystemOne => {
                let primary = self
                    .primary
                    .as_ref()
                    .ok_or(PermissionConfigError::MissingPrimaryEvaluator { mode: self.mode })?;
                if primary.kind != EvaluatorBackendKind::SystemOne {
                    return Err(PermissionConfigError::IncompatiblePrimaryEvaluatorKind {
                        mode: self.mode,
                        expected: EvaluatorBackendKind::SystemOne,
                        actual: primary.kind,
                    });
                }
            }
            AutoEvaluationMode::Llm => {
                let primary = self
                    .primary
                    .as_ref()
                    .ok_or(PermissionConfigError::MissingPrimaryEvaluator { mode: self.mode })?;
                if primary.kind != EvaluatorBackendKind::Llm {
                    return Err(PermissionConfigError::IncompatiblePrimaryEvaluatorKind {
                        mode: self.mode,
                        expected: EvaluatorBackendKind::Llm,
                        actual: primary.kind,
                    });
                }
            }
            AutoEvaluationMode::Hybrid => {
                if self.primary.is_none() {
                    return Err(PermissionConfigError::MissingPrimaryEvaluator { mode: self.mode });
                }
            }
        }
        Ok(())
    }

    /// Merge per-Session permission overrides onto this Workspace configuration
    /// while strictly enforcing the Workspace safety ceiling:
    /// - `checks` are always monotonically appended (never remove/weaken Workspace checks).
    /// - `guidance` is always appended after Workspace guidance (never replaces it).
    /// - `mode` may always narrow (`model_backed -> observing_only -> disabled`) or
    ///   select a mode explicitly listed in `session_overrides.allowed_modes`.
    /// - `on_error` may always narrow (`indeterminate -> deny`) or switch between
    ///   fail-closed fallbacks when `session_overrides.allow_on_error_override` is true.
    /// - `primary` / `escalation` require an allowlisted (or Workspace-identical)
    ///   `model_ref` and thresholds at least as strict as Workspace thresholds.
    pub fn with_session_narrowing(
        &self,
        session: &SessionPermissionConfiguration,
    ) -> Result<Self, PermissionConfigError> {
        session.validate()?;
        let mut merged = self.clone();

        if let Some(req_mode) = session.mode {
            let is_same = req_mode == self.mode;
            let is_narrowing = mode_strictness(req_mode) > mode_strictness(self.mode);
            let is_allowlisted = self.session_overrides.allowed_modes.contains(&req_mode);
            if !is_same && !is_narrowing && !is_allowlisted {
                return Err(PermissionConfigError::SessionModeNotAllowed {
                    requested: req_mode,
                    workspace_mode: self.mode,
                });
            }
            merged.mode = req_mode;
        }

        if let Some(req_on_error) = session.on_error {
            let is_same = req_on_error == self.on_error;
            let is_narrowing = req_on_error == AutoErrorFallback::Deny;
            if !is_same && !is_narrowing && !self.session_overrides.allow_on_error_override {
                return Err(PermissionConfigError::SessionOnErrorOverrideNotAllowed);
            }
            merged.on_error = req_on_error;
        }

        if let Some(primary) = &session.primary {
            validate_session_backend_override(
                "primary",
                primary,
                self.primary.as_ref(),
                &self.session_overrides.allowed_evaluator_models,
            )?;
            merged.primary = Some(primary.clone());
        }

        if let Some(escalation) = &session.escalation {
            validate_session_backend_override(
                "escalation",
                escalation,
                self.escalation.as_ref(),
                &self.session_overrides.allowed_evaluator_models,
            )?;
            merged.escalation = Some(escalation.clone());
        }

        if let Some(session_guidance) = session
            .guidance
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let combined = match merged
                .guidance
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                Some(ws_guidance) => {
                    format!("{ws_guidance}\n\n[Session Guidance]\n{session_guidance}")
                }
                None => session_guidance.to_string(),
            };
            if combined.len() > MAX_GUIDANCE_LEN {
                return Err(PermissionConfigError::GuidanceTooLong);
            }
            merged.guidance = Some(combined);
        }

        for check in &session.checks {
            let mut scoped = check.clone();
            if merged
                .checks
                .iter()
                .any(|existing| existing.id == scoped.id)
            {
                let base = scoped.id.clone();
                let mut candidate = format!("session.{base}");
                let mut suffix = 2usize;
                while merged
                    .checks
                    .iter()
                    .any(|existing| existing.id == candidate)
                {
                    candidate = format!("session.{base}.{suffix}");
                    suffix += 1;
                }
                scoped.id = candidate;
            }
            merged.checks.push(scoped);
        }
        if merged.checks.len() > MAX_PERMISSION_CHECKS {
            return Err(PermissionConfigError::TooManyChecks {
                count: merged.checks.len(),
            });
        }
        merged.validate()?;
        Ok(merged)
    }
}

/// Top-level tenant permission configuration persisted at `/v1/config/permission`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PermissionConfiguration {
    #[serde(default)]
    pub auto_evaluation: AutoEvaluationConfig,
}

impl PermissionConfiguration {
    pub fn validate(&self) -> Result<(), PermissionConfigError> {
        self.auto_evaluation.validate()
    }
}

/// Per-Session permission configuration persisted at
/// `/v1/awaken/sessions/{id}/permission`.
///
/// Always bounded by Workspace policy during runtime resolution:
/// - `checks` are strictly narrowing (`deny` / `ask`) and appended.
/// - `guidance` is appended after Workspace guidance.
/// - `mode`, `on_error`, `primary`, and `escalation` obey monotonic narrowing
///   and Workspace `session_overrides` allowlists.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SessionPermissionConfiguration {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<AutoEvaluationMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub on_error: Option<AutoErrorFallback>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub primary: Option<EvaluatorBackendConfig>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub escalation: Option<EvaluatorBackendConfig>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub guidance: Option<String>,
    #[serde(default)]
    pub checks: Vec<PermissionCheckRule>,
}

impl SessionPermissionConfiguration {
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.mode.is_none()
            && self.on_error.is_none()
            && self.primary.is_none()
            && self.escalation.is_none()
            && self.guidance.as_deref().is_none_or(|g| g.trim().is_empty())
            && self.checks.is_empty()
    }

    pub fn validate(&self) -> Result<(), PermissionConfigError> {
        if let Some(primary) = &self.primary {
            primary.validate("session.primary")?;
        }
        if let Some(escalation) = &self.escalation {
            escalation.validate("session.escalation")?;
        }
        if let Some(guidance) = &self.guidance
            && guidance.len() > MAX_GUIDANCE_LEN
        {
            return Err(PermissionConfigError::GuidanceTooLong);
        }
        validate_checks(&self.checks)
    }

    #[must_use]
    pub fn normalized(self) -> Option<Self> {
        if self.is_empty() { None } else { Some(self) }
    }
}

pub fn validate_checks(checks: &[PermissionCheckRule]) -> Result<(), PermissionConfigError> {
    if checks.len() > MAX_PERMISSION_CHECKS {
        return Err(PermissionConfigError::TooManyChecks {
            count: checks.len(),
        });
    }
    let mut seen = std::collections::BTreeSet::new();
    for check in checks {
        check.validate()?;
        if !seen.insert(check.id.as_str()) {
            return Err(PermissionConfigError::DuplicateCheckId {
                id: check.id.clone(),
            });
        }
    }
    Ok(())
}

/// Capability posture reported by `/v1/config/capabilities`.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum AutoModeCapabilityStatus {
    Unavailable,
    #[default]
    ObservingOnly,
    ModelBacked,
}

/// Permission capability projection in `/v1/config/capabilities`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PermissionCapabilityView {
    pub auto_mode: AutoModeCapabilityStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evaluator_kind: Option<EvaluatorBackendKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

impl PermissionCapabilityView {
    /// Derive the live capability view from the authored Workspace configuration
    /// and whether the referenced model backend is currently resolvable.
    #[must_use]
    pub fn from_configuration(
        config: &PermissionConfiguration,
        backend_ready: Result<(), String>,
    ) -> Self {
        let auto = &config.auto_evaluation;
        match auto.mode {
            AutoEvaluationMode::Disabled => Self {
                auto_mode: AutoModeCapabilityStatus::Unavailable,
                evaluator_kind: None,
                reason: Some("auto permission mode is disabled for this Workspace".into()),
            },
            AutoEvaluationMode::ObservingOnly => Self {
                auto_mode: AutoModeCapabilityStatus::ObservingOnly,
                evaluator_kind: None,
                reason: None,
            },
            AutoEvaluationMode::SystemOne
            | AutoEvaluationMode::Llm
            | AutoEvaluationMode::Hybrid => {
                let kind = auto.primary.as_ref().map(|p| p.kind);
                match backend_ready {
                    Ok(()) => Self {
                        auto_mode: AutoModeCapabilityStatus::ModelBacked,
                        evaluator_kind: kind,
                        reason: None,
                    },
                    Err(reason) => Self {
                        auto_mode: AutoModeCapabilityStatus::Unavailable,
                        evaluator_kind: kind,
                        reason: Some(reason),
                    },
                }
            }
        }
    }
}

/// One compact historical tool-call action (tool id + redacted arguments,
/// strictly without assistant prose or tool output bodies).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ActionTrajectoryEntry {
    pub tool_id: String,
    #[serde(default)]
    pub arguments_summary: Value,
}

/// Trust-separated context passed to an `auto` permission evaluator.
///
/// Enforces the CMA inter-thread trust boundary:
/// - `trusted_primary_user_messages` contains ONLY client `user.message` entries
///   from the primary thread;
/// - `recent_tool_calls` contains ONLY compact historical `ToolUse` actions
///   (tool id + redacted args, zero assistant prose, zero tool output bodies);
/// - `untrusted_observations` contains tool results, web output, and sub-thread
///   messages, explicitly isolated as untrusted data.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct AutoEvaluationContext {
    #[serde(default)]
    pub trusted_primary_user_messages: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub recent_tool_calls: Vec<ActionTrajectoryEntry>,
    #[serde(default)]
    pub untrusted_observations: Vec<String>,
    #[serde(default)]
    pub is_subthread: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_input_schema: Option<Value>,
}

/// Detailed diagnostic report produced by dry-run `/v1/config/permission/test`
/// and observability hooks.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AutoEvaluationReport {
    pub decision: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason_code: Option<String>,
    pub stage: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evaluator_kind: Option<EvaluatorBackendKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_ref: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub probabilities: BTreeMap<String, f64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub triggered_checks: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub explanation: Option<String>,
    #[serde(default)]
    pub fallback_triggered: bool,
    pub latency_ms: u64,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn error_fallback_has_no_allow_variant_and_validates_strictly() {
        let ok: AutoErrorFallback = serde_json::from_str("\"indeterminate\"").unwrap();
        assert_eq!(ok, AutoErrorFallback::Indeterminate);
        let deny: AutoErrorFallback = serde_json::from_str("\"deny\"").unwrap();
        assert_eq!(deny, AutoErrorFallback::Deny);
        assert!(serde_json::from_str::<AutoErrorFallback>("\"allow\"").is_err());
    }

    #[test]
    fn check_effect_is_strictly_narrowing() {
        assert!(serde_json::from_str::<PermissionCheckEffect>("\"allow\"").is_err());
        assert_eq!(
            serde_json::from_str::<PermissionCheckEffect>("\"deny\"").unwrap(),
            PermissionCheckEffect::Deny
        );
        assert_eq!(
            serde_json::from_str::<PermissionCheckEffect>("\"ask\"").unwrap(),
            PermissionCheckEffect::Ask
        );
    }

    #[test]
    fn system_one_mode_requires_system_one_primary() {
        let bad = AutoEvaluationConfig {
            mode: AutoEvaluationMode::SystemOne,
            primary: Some(EvaluatorBackendConfig {
                kind: EvaluatorBackendKind::Llm,
                model_ref: "anthropic:haiku".into(),
                timeout_ms: 2_000,
                thresholds: SystemOneThresholds::default(),
            }),
            ..Default::default()
        };
        assert!(bad.validate().is_err());

        let good = AutoEvaluationConfig {
            mode: AutoEvaluationMode::SystemOne,
            primary: Some(EvaluatorBackendConfig {
                kind: EvaluatorBackendKind::SystemOne,
                model_ref: "typesafe:jev-latest".into(),
                timeout_ms: 1_500,
                thresholds: SystemOneThresholds::default(),
            }),
            ..Default::default()
        };
        good.validate().unwrap();
    }

    #[test]
    fn session_narrowing_only_appends_checks_and_preserves_workspace_baseline() {
        let workspace = AutoEvaluationConfig {
            mode: AutoEvaluationMode::SystemOne,
            primary: Some(EvaluatorBackendConfig {
                kind: EvaluatorBackendKind::SystemOne,
                model_ref: "typesafe:jev-latest".into(),
                timeout_ms: 1_500,
                thresholds: SystemOneThresholds::default(),
            }),
            on_error: AutoErrorFallback::Deny,
            checks: vec![PermissionCheckRule {
                id: "no_prod".into(),
                match_tools: vec!["bash".into(), "mcp__db__*".into()],
                match_args: Vec::new(),
                prompt: "Does this mutate production data?".into(),
                effect: PermissionCheckEffect::Deny,
                threshold: Some(0.8),
                scope: PermissionCheckScope::AutoOnly,
            }],
            ..Default::default()
        };
        let session = SessionPermissionConfiguration {
            checks: vec![PermissionCheckRule {
                id: "no_prod".into(),
                match_tools: vec!["write".into()],
                match_args: Vec::new(),
                prompt: "Does this edit outside src/auth?".into(),
                effect: PermissionCheckEffect::Ask,
                threshold: None,
                scope: PermissionCheckScope::AutoOnly,
            }],
            ..Default::default()
        };
        let merged = workspace.with_session_narrowing(&session).unwrap();
        assert_eq!(merged.mode, AutoEvaluationMode::SystemOne);
        assert_eq!(merged.on_error, AutoErrorFallback::Deny);
        assert_eq!(merged.checks.len(), 2);
        assert_eq!(merged.checks[0].id, "no_prod");
        assert_eq!(merged.checks[1].id, "session.no_prod");
        assert!(merged.checks[0].matches_tool("mcp__db__query"));
        assert!(!merged.checks[0].matches_tool("read"));
    }

    #[test]
    fn bva_validation_enforces_all_numeric_and_length_boundaries() {
        let s1_backend =
            |timeout_ms: u64, thresholds: SystemOneThresholds| EvaluatorBackendConfig {
                kind: EvaluatorBackendKind::SystemOne,
                model_ref: "typesafe:jev-latest".into(),
                timeout_ms,
                thresholds,
            };

        // Timeout BVA: 99 (reject), 100 (accept), 30_000 (accept), 30_001 (reject)
        assert!(
            s1_backend(MIN_EVALUATOR_TIMEOUT_MS - 1, SystemOneThresholds::default())
                .validate("primary")
                .is_err()
        );
        assert!(
            s1_backend(MIN_EVALUATOR_TIMEOUT_MS, SystemOneThresholds::default())
                .validate("primary")
                .is_ok()
        );
        assert!(
            s1_backend(MAX_EVALUATOR_TIMEOUT_MS, SystemOneThresholds::default())
                .validate("primary")
                .is_ok()
        );
        assert!(
            s1_backend(MAX_EVALUATOR_TIMEOUT_MS + 1, SystemOneThresholds::default())
                .validate("primary")
                .is_err()
        );

        // Threshold BVA: <= 0.0, > 1.0, NaN, Inf rejected; (0.0, 1.0] accepted
        for bad in [
            -0.001,
            0.0,
            1.001,
            f64::NAN,
            f64::INFINITY,
            f64::NEG_INFINITY,
        ] {
            let t = SystemOneThresholds {
                allow_min_prob: bad,
                ..Default::default()
            };
            assert!(t.validate().is_err(), "allow_min_prob={bad} must fail");
            let t2 = SystemOneThresholds {
                deny_min_prob: bad,
                ..Default::default()
            };
            assert!(t2.validate().is_err(), "deny_min_prob={bad} must fail");
            let t3 = SystemOneThresholds {
                max_injection_prob: bad,
                ..Default::default()
            };
            assert!(t3.validate().is_err(), "max_injection_prob={bad} must fail");
        }
        assert!(
            SystemOneThresholds {
                allow_min_prob: 1.0,
                deny_min_prob: 0.001,
                max_injection_prob: 0.001,
            }
            .validate()
            .is_ok()
        );

        // Context limits BVA
        assert!(
            AutoContextLimits {
                max_primary_user_messages: 0,
                ..Default::default()
            }
            .validate()
            .is_err()
        );
        assert!(
            AutoContextLimits {
                max_primary_user_messages: 101,
                ..Default::default()
            }
            .validate()
            .is_err()
        );
        assert!(
            AutoContextLimits {
                max_untrusted_chars: 64_001,
                ..Default::default()
            }
            .validate()
            .is_err()
        );
        assert!(
            AutoContextLimits {
                max_recent_tool_calls: 51,
                ..Default::default()
            }
            .validate()
            .is_err()
        );
        assert!(
            AutoContextLimits {
                max_recent_tool_calls: 50,
                tool_result_mode: AutoToolResultMode::InputProbe,
                ..Default::default()
            }
            .validate()
            .is_ok()
        );

        // Guidance BVA: 4096 accepted, 4097 rejected
        let ok_guidance = AutoEvaluationConfig {
            guidance: Some("a".repeat(MAX_GUIDANCE_LEN)),
            ..Default::default()
        };
        assert!(ok_guidance.validate().is_ok());
        assert_eq!(
            ok_guidance.max_consecutive_denials,
            DEFAULT_MAX_CONSECUTIVE_DENIALS
        );
        // Circuit breaker BVA: 0, 20 accepted; 21 rejected
        assert!(
            AutoEvaluationConfig {
                max_consecutive_denials: 0,
                ..Default::default()
            }
            .validate()
            .is_ok()
        );
        assert!(
            AutoEvaluationConfig {
                max_consecutive_denials: MAX_CONSECUTIVE_DENIALS_BOUND,
                ..Default::default()
            }
            .validate()
            .is_ok()
        );
        assert!(
            AutoEvaluationConfig {
                max_consecutive_denials: MAX_CONSECUTIVE_DENIALS_BOUND + 1,
                ..Default::default()
            }
            .validate()
            .is_err()
        );
        let bad_guidance = AutoEvaluationConfig {
            guidance: Some("a".repeat(MAX_GUIDANCE_LEN + 1)),
            ..Default::default()
        };
        assert!(bad_guidance.validate().is_err());

        // Check prompt BVA: 1024 accepted, 1025 rejected, blank rejected, empty match_tools rejected
        let mk_rule = |id: &str, prompt: String, tools: Vec<String>| PermissionCheckRule {
            id: id.into(),
            match_tools: tools,
            match_args: Vec::new(),
            prompt,
            effect: PermissionCheckEffect::Deny,
            threshold: Some(0.8),
            scope: PermissionCheckScope::AutoOnly,
        };
        assert!(
            mk_rule("r1", "x".repeat(MAX_CHECK_PROMPT_LEN), vec!["bash".into()])
                .validate()
                .is_ok()
        );
        assert!(
            mk_rule(
                "r1",
                "x".repeat(MAX_CHECK_PROMPT_LEN + 1),
                vec!["bash".into()]
            )
            .validate()
            .is_err()
        );
        assert!(
            mk_rule("r1", "   ".into(), vec!["bash".into()])
                .validate()
                .is_err()
        );
        // Empty match_tools means wildcard (all tools); blank pattern entry is rejected
        let all_tools_rule = mk_rule("r1", "ok".into(), vec![]);
        assert!(all_tools_rule.validate().is_ok());
        assert!(all_tools_rule.matches_tool("anything"));
        assert!(
            mk_rule("r1", "ok".into(), vec!["   ".into()])
                .validate()
                .is_err()
        );

        // Check count BVA: 20 accepted, 21 rejected, duplicate IDs rejected
        let twenty: Vec<PermissionCheckRule> = (0..MAX_PERMISSION_CHECKS)
            .map(|i| mk_rule(&format!("r_{i}"), "check".into(), vec!["*".into()]))
            .collect();
        assert!(
            AutoEvaluationConfig {
                checks: twenty.clone(),
                ..Default::default()
            }
            .validate()
            .is_ok()
        );
        let mut twenty_one = twenty;
        twenty_one.push(mk_rule("r_20", "check".into(), vec!["*".into()]));
        assert!(
            AutoEvaluationConfig {
                checks: twenty_one,
                ..Default::default()
            }
            .validate()
            .is_err()
        );
        assert!(
            AutoEvaluationConfig {
                checks: vec![
                    mk_rule("dup", "a".into(), vec!["bash".into()]),
                    mk_rule("dup", "b".into(), vec!["write".into()]),
                ],
                ..Default::default()
            }
            .validate()
            .is_err()
        );
    }

    #[test]
    fn mode_backend_and_capability_projection_decision_table() {
        let s1 = EvaluatorBackendConfig {
            kind: EvaluatorBackendKind::SystemOne,
            model_ref: "typesafe:jev-latest".into(),
            timeout_ms: 1_500,
            thresholds: SystemOneThresholds::default(),
        };
        let llm = EvaluatorBackendConfig {
            kind: EvaluatorBackendKind::Llm,
            model_ref: "anthropic:claude-haiku-4-5".into(),
            timeout_ms: 4_000,
            thresholds: SystemOneThresholds::default(),
        };

        // Mode/backend validation matrix
        let cases = [
            (AutoEvaluationMode::ObservingOnly, None, None, true),
            (AutoEvaluationMode::Disabled, None, None, true),
            (AutoEvaluationMode::SystemOne, None, None, false),
            (
                AutoEvaluationMode::SystemOne,
                Some(llm.clone()),
                None,
                false,
            ),
            (AutoEvaluationMode::SystemOne, Some(s1.clone()), None, true),
            (AutoEvaluationMode::Llm, None, None, false),
            (AutoEvaluationMode::Llm, Some(s1.clone()), None, false),
            (AutoEvaluationMode::Llm, Some(llm.clone()), None, true),
            (AutoEvaluationMode::Hybrid, None, None, false),
            (
                AutoEvaluationMode::Hybrid,
                Some(s1.clone()),
                Some(llm.clone()),
                true,
            ),
            (
                AutoEvaluationMode::Hybrid,
                Some(llm.clone()),
                Some(s1.clone()),
                true,
            ),
        ];
        for (mode, primary, escalation, expect_ok) in cases {
            let cfg = AutoEvaluationConfig {
                mode,
                primary,
                escalation,
                ..Default::default()
            };
            assert_eq!(
                cfg.validate().is_ok(),
                expect_ok,
                "mode={mode:?} expect_ok={expect_ok}"
            );
        }

        // Capability projection decision table
        let disabled_cap = PermissionCapabilityView::from_configuration(
            &PermissionConfiguration {
                auto_evaluation: AutoEvaluationConfig {
                    mode: AutoEvaluationMode::Disabled,
                    ..Default::default()
                },
            },
            Ok(()),
        );
        assert_eq!(
            disabled_cap.auto_mode,
            AutoModeCapabilityStatus::Unavailable
        );

        let observing_cap = PermissionCapabilityView::from_configuration(
            &PermissionConfiguration::default(),
            Ok(()),
        );
        assert_eq!(
            observing_cap.auto_mode,
            AutoModeCapabilityStatus::ObservingOnly
        );

        let model_cfg = PermissionConfiguration {
            auto_evaluation: AutoEvaluationConfig {
                mode: AutoEvaluationMode::SystemOne,
                primary: Some(s1),
                ..Default::default()
            },
        };
        let ready_cap = PermissionCapabilityView::from_configuration(&model_cfg, Ok(()));
        assert_eq!(ready_cap.auto_mode, AutoModeCapabilityStatus::ModelBacked);
        assert_eq!(
            ready_cap.evaluator_kind,
            Some(EvaluatorBackendKind::SystemOne)
        );

        let degraded_cap = PermissionCapabilityView::from_configuration(
            &model_cfg,
            Err("endpoint disabled".into()),
        );
        assert_eq!(
            degraded_cap.auto_mode,
            AutoModeCapabilityStatus::Unavailable
        );
        assert!(
            degraded_cap
                .reason
                .as_deref()
                .is_some_and(|r| r.contains("endpoint disabled"))
        );
    }

    #[test]
    fn session_narrowing_disambiguates_nested_id_collisions() {
        let mk = |id: &str| PermissionCheckRule {
            id: id.into(),
            match_tools: vec!["bash".into()],
            match_args: Vec::new(),
            prompt: "check".into(),
            effect: PermissionCheckEffect::Deny,
            threshold: None,
            scope: PermissionCheckScope::AutoOnly,
        };
        let ws = AutoEvaluationConfig {
            checks: vec![mk("guard"), mk("session.guard")],
            ..Default::default()
        };
        let sess = SessionPermissionConfiguration {
            checks: vec![mk("guard")],
            ..Default::default()
        };
        let merged = ws.with_session_narrowing(&sess).unwrap();
        let ids: Vec<&str> = merged.checks.iter().map(|c| c.id.as_str()).collect();
        assert_eq!(ids, vec!["guard", "session.guard", "session.guard.2"]);
    }

    mod prop {
        use super::*;
        use proptest::prelude::*;

        fn arb_effect() -> impl Strategy<Value = PermissionCheckEffect> {
            prop_oneof![
                Just(PermissionCheckEffect::Deny),
                Just(PermissionCheckEffect::Ask),
            ]
        }

        fn arb_scope() -> impl Strategy<Value = PermissionCheckScope> {
            prop_oneof![
                Just(PermissionCheckScope::AutoOnly),
                Just(PermissionCheckScope::AllAllowed),
            ]
        }

        fn arb_fallback() -> impl Strategy<Value = AutoErrorFallback> {
            prop_oneof![
                Just(AutoErrorFallback::Indeterminate),
                Just(AutoErrorFallback::Deny),
            ]
        }

        proptest! {
            #[test]
            fn prop_session_narrowing_preserves_workspace_baseline_and_unique_ids(
                ws_count in 0usize..=10,
                sess_count in 0usize..=10,
                fallback in arb_fallback(),
                effect in arb_effect(),
                scope in arb_scope(),
            ) {
                let ws_checks: Vec<PermissionCheckRule> = (0..ws_count)
                    .map(|i| PermissionCheckRule {
                        id: format!("r{i}"),
                        match_tools: vec!["bash".into()],
                        match_args: Vec::new(),
                        prompt: format!("ws rule {i}"),
                        effect: PermissionCheckEffect::Deny,
                        threshold: Some(0.8),
                        scope: PermissionCheckScope::AutoOnly,
                    })
                    .collect();
                let sess_checks: Vec<PermissionCheckRule> = (0..sess_count)
                    .map(|i| PermissionCheckRule {
                        // Deliberately collide with workspace rule IDs.
                        id: format!("r{i}"),
                        match_tools: vec!["write".into()],
                        match_args: Vec::new(),
                        prompt: format!("sess rule {i}"),
                        effect,
                        threshold: Some(0.7),
                        scope,
                    })
                    .collect();

                let ws = AutoEvaluationConfig {
                    mode: AutoEvaluationMode::SystemOne,
                    primary: Some(EvaluatorBackendConfig {
                        kind: EvaluatorBackendKind::SystemOne,
                        model_ref: "typesafe:jev-latest".into(),
                        timeout_ms: 1_500,
                        thresholds: SystemOneThresholds::default(),
                    }),
                    on_error: fallback,
                    guidance: Some("workspace policy".into()),
                    checks: ws_checks.clone(),
                    ..Default::default()
                };
                let sess = SessionPermissionConfiguration {
                    checks: sess_checks,
                    ..Default::default()
                };
                let merged = ws.with_session_narrowing(&sess).unwrap();

                // Invariant 1: workspace baseline fields are immutable.
                prop_assert_eq!(merged.mode, ws.mode);
                prop_assert_eq!(merged.on_error, ws.on_error);
                prop_assert_eq!(&merged.primary, &ws.primary);
                prop_assert_eq!(&merged.escalation, &ws.escalation);
                prop_assert_eq!(&merged.guidance, &ws.guidance);

                // Invariant 2: workspace checks are preserved verbatim as prefix.
                prop_assert_eq!(&merged.checks[..ws_count], ws_checks.as_slice());
                prop_assert_eq!(merged.checks.len(), ws_count + sess_count);

                // Invariant 3: all merged check IDs are strictly unique and valid.
                let unique: std::collections::BTreeSet<&str> =
                    merged.checks.iter().map(|c| c.id.as_str()).collect();
                prop_assert_eq!(unique.len(), merged.checks.len());
                prop_assert!(merged.validate().is_ok());
            }

            #[test]
            fn prop_session_narrowing_refuses_overflow_beyond_max_checks(
                ws_count in 1usize..=MAX_PERMISSION_CHECKS,
                extra in 1usize..=5,
            ) {
                let sess_count = (MAX_PERMISSION_CHECKS - ws_count + extra).min(MAX_PERMISSION_CHECKS);
                if ws_count + sess_count <= MAX_PERMISSION_CHECKS {
                    return Ok(());
                }
                let mk = |prefix: &str, i: usize| PermissionCheckRule {
                    id: format!("{prefix}_{i}"),
                    match_tools: vec!["*".into()],
                    match_args: Vec::new(),
                    prompt: "guard".into(),
                    effect: PermissionCheckEffect::Ask,
                    threshold: None,
                    scope: PermissionCheckScope::AutoOnly,
                };
                let ws = AutoEvaluationConfig {
                    checks: (0..ws_count).map(|i| mk("ws", i)).collect(),
                    ..Default::default()
                };
                let sess = SessionPermissionConfiguration {
                    checks: (0..sess_count).map(|i| mk("s", i)).collect(),
                    ..Default::default()
                };
                prop_assert!(ws.with_session_narrowing(&sess).is_err());
            }
        }
    }

    #[test]
    fn deterministic_arg_matcher_evaluates_key_glob_prefix_contains_and_validation() {
        let rule = PermissionCheckRule {
            id: "block_rm_rf".into(),
            match_tools: vec!["bash".into()],
            match_args: vec![
                PermissionArgMatcher {
                    key: Some("command".into()),
                    contains: Some("rm -rf".into()),
                    glob: None,
                    prefix: None,
                    case_insensitive: true,
                },
                PermissionArgMatcher {
                    key: Some("target.path".into()),
                    contains: None,
                    glob: Some("/etc/*".into()),
                    prefix: Some("/etc/".into()),
                    case_insensitive: false,
                },
            ],
            prompt: String::new(),
            effect: PermissionCheckEffect::Deny,
            threshold: None,
            scope: PermissionCheckScope::AllAllowed,
        };
        rule.validate().unwrap();
        assert!(rule.is_deterministic());
        assert!(!rule.is_semantic());

        // Case-insensitive contains hit on `command`
        assert!(
            rule.matches_arguments_deterministically(&serde_json::json!({
                "command": "RM -RF /tmp/work"
            }))
        );
        // Nested dot-path prefix + glob hit
        assert!(
            rule.matches_arguments_deterministically(&serde_json::json!({
                "target": { "path": "/etc/passwd" }
            }))
        );
        // Case-sensitive miss on second matcher
        assert!(
            !rule.matches_arguments_deterministically(&serde_json::json!({
                "target": { "path": "/ETC/passwd" }
            }))
        );
        // Safe command does not match
        assert!(
            !rule.matches_arguments_deterministically(&serde_json::json!({
                "command": "cargo test"
            }))
        );

        // Whole-payload matcher when `key` is omitted
        let whole_matcher = PermissionArgMatcher {
            key: None,
            contains: Some("prod-db.internal".into()),
            glob: None,
            prefix: None,
            case_insensitive: true,
        };
        assert!(whole_matcher.matches_arguments(&serde_json::json!({
            "url": "postgres://user@PROD-DB.INTERNAL/app"
        })));

        // Empty predicate matcher rejected
        let empty_matcher = PermissionArgMatcher {
            key: Some("command".into()),
            contains: None,
            glob: None,
            prefix: None,
            case_insensitive: true,
        };
        assert!(empty_matcher.validate("bad").is_err());

        // Invalid nested key path rejected
        let bad_key = PermissionArgMatcher {
            key: Some("a..b".into()),
            contains: Some("x".into()),
            glob: None,
            prefix: None,
            case_insensitive: true,
        };
        assert!(bad_key.validate("bad").is_err());
    }

    #[test]
    fn session_override_ceiling_enforces_monotonic_narrowing_and_allowlists() {
        let ws_llm = EvaluatorBackendConfig {
            kind: EvaluatorBackendKind::Llm,
            model_ref: "anthropic:claude-haiku-4-5".into(),
            timeout_ms: 3_000,
            thresholds: SystemOneThresholds {
                allow_min_prob: 0.90,
                deny_min_prob: 0.85,
                max_injection_prob: 0.05,
            },
        };
        let ws = AutoEvaluationConfig {
            mode: AutoEvaluationMode::Hybrid,
            primary: Some(ws_llm.clone()),
            on_error: AutoErrorFallback::Indeterminate,
            guidance: Some("Never touch prod.".into()),
            session_overrides: SessionPermissionOverridePolicy {
                allowed_modes: vec![AutoEvaluationMode::Llm],
                allowed_evaluator_models: vec!["openai:gpt-4o-mini".into()],
                allow_on_error_override: true,
            },
            ..Default::default()
        };

        // 1) Monotonic narrowing to ObservingOnly and Disabled always allowed without allowlist
        for narrower in [
            AutoEvaluationMode::ObservingOnly,
            AutoEvaluationMode::Disabled,
        ] {
            let merged = ws
                .with_session_narrowing(&SessionPermissionConfiguration {
                    mode: Some(narrower),
                    on_error: Some(AutoErrorFallback::Deny),
                    guidance: Some("Stay inside /workspace/docs.".into()),
                    ..Default::default()
                })
                .unwrap();
            assert_eq!(merged.mode, narrower);
            assert_eq!(merged.on_error, AutoErrorFallback::Deny);
            assert!(
                merged
                    .guidance
                    .as_deref()
                    .is_some_and(|g| g.contains("Never touch prod.")
                        && g.contains("[Session Guidance]")
                        && g.contains("Stay inside /workspace/docs."))
            );
        }

        // 2) Allowlisted mode + allowlisted evaluator model succeeds
        let allowlisted_session = SessionPermissionConfiguration {
            mode: Some(AutoEvaluationMode::Llm),
            primary: Some(EvaluatorBackendConfig {
                kind: EvaluatorBackendKind::Llm,
                model_ref: "openai:gpt-4o-mini".into(),
                timeout_ms: 2_500,
                thresholds: SystemOneThresholds {
                    allow_min_prob: 0.95,
                    deny_min_prob: 0.80,
                    max_injection_prob: 0.03,
                },
            }),
            ..Default::default()
        };
        let merged = ws.with_session_narrowing(&allowlisted_session).unwrap();
        assert_eq!(merged.mode, AutoEvaluationMode::Llm);
        assert_eq!(
            merged.primary.as_ref().unwrap().model_ref,
            "openai:gpt-4o-mini"
        );

        // 3) Unallowlisted mode (`system_one`) rejected
        let bad_mode = SessionPermissionConfiguration {
            mode: Some(AutoEvaluationMode::SystemOne),
            ..Default::default()
        };
        assert!(matches!(
            ws.with_session_narrowing(&bad_mode),
            Err(PermissionConfigError::SessionModeNotAllowed { .. })
        ));

        // 4) Unallowlisted model rejected
        let bad_model = SessionPermissionConfiguration {
            primary: Some(EvaluatorBackendConfig {
                kind: EvaluatorBackendKind::Llm,
                model_ref: "unapproved:model".into(),
                timeout_ms: 2_000,
                thresholds: SystemOneThresholds::default(),
            }),
            ..Default::default()
        };
        assert!(matches!(
            ws.with_session_narrowing(&bad_model),
            Err(PermissionConfigError::SessionModelNotAllowed { .. })
        ));

        // 5) Weaker thresholds than Workspace rejected even for allowlisted model
        let weak_thresholds = SessionPermissionConfiguration {
            primary: Some(EvaluatorBackendConfig {
                kind: EvaluatorBackendKind::Llm,
                model_ref: "openai:gpt-4o-mini".into(),
                timeout_ms: 2_000,
                thresholds: SystemOneThresholds {
                    allow_min_prob: 0.80, // weaker than 0.90
                    deny_min_prob: 0.85,
                    max_injection_prob: 0.05,
                },
            }),
            ..Default::default()
        };
        assert!(matches!(
            ws.with_session_narrowing(&weak_thresholds),
            Err(PermissionConfigError::SessionThresholdsWeakerThanWorkspace { .. })
        ));

        // 6) Workspace `observing_only` refusing widening to `hybrid` when not allowlisted
        let observing_ws = AutoEvaluationConfig::default();
        assert!(matches!(
            observing_ws.with_session_narrowing(&SessionPermissionConfiguration {
                mode: Some(AutoEvaluationMode::Hybrid),
                ..Default::default()
            }),
            Err(PermissionConfigError::SessionModeNotAllowed { .. })
        ));

        // 7) `on_error` relaxation (`deny -> indeterminate`) blocked when `allow_on_error_override == false`
        let strict_ws = AutoEvaluationConfig {
            on_error: AutoErrorFallback::Deny,
            session_overrides: SessionPermissionOverridePolicy {
                allow_on_error_override: false,
                ..Default::default()
            },
            ..Default::default()
        };
        assert!(matches!(
            strict_ws.with_session_narrowing(&SessionPermissionConfiguration {
                on_error: Some(AutoErrorFallback::Indeterminate),
                ..Default::default()
            }),
            Err(PermissionConfigError::SessionOnErrorOverrideNotAllowed)
        ));
    }

    #[test]
    fn legacy_json_backward_compat_and_session_narrowing_preserves_new_fields() {
        // Legacy persisted JSON omitting tool_result_mode, max_recent_tool_calls, max_consecutive_denials
        let legacy: AutoEvaluationConfig = serde_json::from_value(serde_json::json!({
            "mode": "observing_only",
            "context": {
                "max_primary_user_messages": 8,
                "max_untrusted_chars": 4000,
                "redact_sensitive_args": true
            },
            "on_error": "indeterminate",
            "checks": []
        }))
        .expect("legacy workspace permission JSON must deserialize cleanly");
        assert_eq!(
            legacy.context.tool_result_mode,
            AutoToolResultMode::RecentTail
        );
        assert_eq!(legacy.context.max_recent_tool_calls, 10);
        assert_eq!(
            legacy.max_consecutive_denials,
            DEFAULT_MAX_CONSECUTIVE_DENIALS
        );
        assert!(legacy.validate().is_ok());

        // Unknown fields and invalid enum variants are rejected fail-closed
        assert!(
            serde_json::from_value::<AutoEvaluationConfig>(serde_json::json!({
                "mode": "observing_only",
                "unknown_field": true
            }))
            .is_err()
        );
        assert!(
            serde_json::from_value::<AutoContextLimits>(serde_json::json!({
                "tool_result_mode": "unknown_mode"
            }))
            .is_err()
        );

        // Session narrowing preserves Workspace tool_result_mode, max_recent_tool_calls, max_consecutive_denials
        let ws = AutoEvaluationConfig {
            mode: AutoEvaluationMode::Hybrid,
            primary: Some(EvaluatorBackendConfig {
                kind: EvaluatorBackendKind::Llm,
                model_ref: "openai:gpt-4o-mini".into(),
                timeout_ms: 2_000,
                thresholds: SystemOneThresholds::default(),
            }),
            context: AutoContextLimits {
                max_primary_user_messages: 12,
                max_untrusted_chars: 16_000,
                tool_result_mode: AutoToolResultMode::InputProbe,
                max_recent_tool_calls: 25,
                redact_sensitive_args: true,
            },
            max_consecutive_denials: 5,
            ..Default::default()
        };
        let narrowed = ws
            .with_session_narrowing(&SessionPermissionConfiguration {
                mode: Some(AutoEvaluationMode::ObservingOnly),
                guidance: Some("session extra rule".into()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(narrowed.mode, AutoEvaluationMode::ObservingOnly);
        assert_eq!(
            narrowed.context.tool_result_mode,
            AutoToolResultMode::InputProbe
        );
        assert_eq!(narrowed.context.max_recent_tool_calls, 25);
        assert_eq!(narrowed.max_consecutive_denials, 5);
    }
}
