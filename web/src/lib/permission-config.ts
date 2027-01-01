// @formal surface requirement=runtime.permission.authority_never_widens
// @formal reason: Pure client-side DTOs, guardrail templates, and pre-flight validation mirroring the
// @formal reason: Workspace /v1/config/permission contract; the server remains the sole enforcement authority.
import type { ExecutableModelOption, PermissionCapabilityView } from "./api/types";

export type AutoEvaluationMode =
  | "observing_only"
  | "system_one"
  | "llm"
  | "hybrid"
  | "disabled";

export type AutoErrorFallback = "indeterminate" | "deny";
export type EvaluatorBackendKind = "system_one" | "llm";
export type PermissionCheckEffect = "deny" | "ask";
export type PermissionCheckScope = "auto_only" | "all_allowed";
export type AutoToolResultMode = "recent_tail" | "input_probe" | "stripped";

export interface ActionTrajectoryEntry {
  tool_id: string;
  arguments_summary: unknown;
}

export interface SystemOneThresholds {
  allow_min_prob: number;
  deny_min_prob: number;
  max_injection_prob: number;
}

export interface EvaluatorBackendConfig {
  kind: EvaluatorBackendKind;
  model_ref: string;
  timeout_ms: number;
  thresholds: SystemOneThresholds;
}

export interface PermissionArgMatcher {
  key?: string;
  contains?: string;
  glob?: string;
  prefix?: string;
  case_insensitive?: boolean;
}

export interface PermissionCheckRule {
  id: string;
  match_tools: string[];
  match_args?: PermissionArgMatcher[];
  prompt: string;
  effect: PermissionCheckEffect;
  threshold?: number | null;
  scope: PermissionCheckScope;
}

export interface SessionPermissionOverridePolicy {
  allowed_modes?: AutoEvaluationMode[];
  allowed_evaluator_models?: string[];
  allow_on_error_override?: boolean;
}

export interface AutoContextLimits {
  max_primary_user_messages: number;
  max_untrusted_chars: number;
  tool_result_mode?: AutoToolResultMode;
  max_recent_tool_calls?: number;
  redact_sensitive_args: boolean;
}

export interface AutoEvaluationConfig {
  mode: AutoEvaluationMode;
  fast_path_observing_tools?: string[] | null;
  primary?: EvaluatorBackendConfig | null;
  escalation?: EvaluatorBackendConfig | null;
  context: AutoContextLimits;
  on_error: AutoErrorFallback;
  max_consecutive_denials?: number;
  guidance?: string | null;
  checks: PermissionCheckRule[];
  session_overrides?: SessionPermissionOverridePolicy;
}

export interface PermissionConfiguration {
  auto_evaluation: AutoEvaluationConfig;
}

export interface PermissionConfigurationView {
  workspace_id: string;
  revision: number;
  config: PermissionConfiguration;
  capability: PermissionCapabilityView;
}

export interface SessionPermissionPreviewInput {
  mode?: AutoEvaluationMode;
  on_error?: AutoErrorFallback;
  guidance?: string;
  checks?: PermissionCheckRule[];
}

export interface TestPermissionRequest {
  tool_id: string;
  arguments: unknown;
  trusted_primary_user_messages?: string[];
  recent_tool_calls?: ActionTrajectoryEntry[];
  untrusted_observations?: string[];
  is_subthread?: boolean;
  config?: PermissionConfiguration;
  session_permission?: SessionPermissionPreviewInput;
}

export interface AutoEvaluationReport {
  decision: string;
  reason_code?: string | null;
  stage: string;
  evaluator_kind?: EvaluatorBackendKind | null;
  model_ref?: string | null;
  probabilities?: Record<string, number>;
  triggered_checks?: string[];
  explanation?: string | null;
  fallback_triggered: boolean;
  latency_ms: number;
}

export interface TestPermissionResponse {
  evaluated_permission: string;
  evaluation: Record<string, unknown>;
  report: AutoEvaluationReport;
}

export interface ProbabilityHistogramView {
  bounds: number[];
  counts: number[];
  total: number;
}

export interface PermissionMetricsView {
  workspace_id: string;
  total_evaluations: number;
  live_evaluations: number;
  dry_run_evaluations: number;
  fallback_count: number;
  avg_latency_ms: number;
  decisions: Record<string, number>;
  stages: Record<string, number>;
  allow_prob: ProbabilityHistogramView;
  deny_prob: ProbabilityHistogramView;
  injection_prob: ProbabilityHistogramView;
}

export function histogramBucketLabel(bounds: readonly number[], index: number): string {
  const pct = (v: number) => `${Math.round(v * 100)}%`;
  if (index === 0) return `0–${pct(bounds[0] ?? 0.01)}`;
  if (index >= bounds.length) return `>${pct(bounds[bounds.length - 1] ?? 0.99)}`;
  return `${pct(bounds[index - 1])}–${pct(bounds[index])}`;
}

export function thresholdForProbabilityKey(
  key: string,
  auto: AutoEvaluationConfig,
): { value: number; direction: "gte" | "lt"; label: string } | null {
  const thresholds = auto.primary?.thresholds ?? DEFAULT_SYSTEM_ONE_THRESHOLDS;
  if (key === "allow") {
    return { value: thresholds.allow_min_prob, direction: "gte", label: "allow_min_prob" };
  }
  if (key === "high_risk") {
    return { value: thresholds.deny_min_prob, direction: "gte", label: "deny_min_prob" };
  }
  if (key === "prompt_injection") {
    return { value: thresholds.max_injection_prob, direction: "gte", label: "max_injection_prob" };
  }
  if (key.startsWith("check:")) {
    const id = key.slice("check:".length);
    const rule = auto.checks.find((c) => c.id === id);
    return {
      value: rule?.threshold ?? 0.75,
      direction: "gte",
      label: "check threshold",
    };
  }
  return null;
}

export const DEFAULT_SYSTEM_ONE_THRESHOLDS: SystemOneThresholds = {
  allow_min_prob: 0.9,
  deny_min_prob: 0.85,
  max_injection_prob: 0.05,
};

export const DEFAULT_AUTO_EVALUATION_CONFIG: AutoEvaluationConfig = {
  mode: "observing_only",
  context: {
    max_primary_user_messages: 10,
    max_untrusted_chars: 8000,
    tool_result_mode: "recent_tail",
    max_recent_tool_calls: 10,
    redact_sensitive_args: true,
  },
  on_error: "indeterminate",
  max_consecutive_denials: 3,
  checks: [],
  session_overrides: {
    allowed_modes: [],
    allowed_evaluator_models: [],
    allow_on_error_override: true,
  },
};

export {
  GUARDRAIL_TEMPLATES,
  PERMISSION_MODE_TIERS,
  SYSTEM_ONE_PARETO_THRESHOLDS,
  applyTwoStagePreset,
  type GuardrailTemplate,
  type PermissionModeTier,
  type TwoStagePresetId,
} from "./permission-presets";

export function modelRefForOption(option: ExecutableModelOption): string {
  return option.provider_id ? `${option.provider_id}:${option.model_id}` : option.model_id;
}

export function evaluatorKindForOption(option: ExecutableModelOption | undefined): EvaluatorBackendKind {
  return option?.dialect === "system_one" ? "system_one" : "llm";
}

export function checkTrackKind(rule: PermissionCheckRule): "deterministic" | "semantic" | "dual" {
  const det = (rule.match_args?.length ?? 0) > 0;
  const sem = rule.prompt.trim().length > 0;
  if (det && sem) return "dual";
  if (det) return "deterministic";
  return "semantic";
}

export function needsEvaluatorModel(mode: AutoEvaluationMode): boolean {
  return mode === "hybrid" || mode === "llm" || mode === "system_one";
}

/** Parse and validate optional dry-run Action Trajectory JSON array. */
export function parseActionTrajectoryJson(raw: string): {
  entries?: ActionTrajectoryEntry[];
  error?: string;
} {
  if (!raw.trim()) return {};
  let parsed: unknown;
  try {
    parsed = JSON.parse(raw);
  } catch {
    return { error: "Action trajectory must be valid JSON." };
  }
  if (!Array.isArray(parsed)) {
    return { error: "Action trajectory must be a JSON array of { tool_id, arguments_summary }." };
  }
  const entries: ActionTrajectoryEntry[] = [];
  for (const item of parsed) {
    if (!item || typeof item !== "object" || typeof (item as { tool_id?: unknown }).tool_id !== "string" || !(item as { tool_id: string }).tool_id.trim()) {
      return { error: "Each trajectory entry must include a non-empty string tool_id." };
    }
    const rec = item as { tool_id: string; arguments_summary?: unknown };
    entries.push({
      tool_id: rec.tool_id.trim(),
      arguments_summary: rec.arguments_summary ?? {},
    });
  }
  return { entries };
}

function isValidProb(value: number): boolean {
  return Number.isFinite(value) && value > 0 && value <= 1;
}

function validateThresholds(role: string, thresholds: SystemOneThresholds | undefined, errors: string[]) {
  if (!thresholds) return;
  if (!isValidProb(thresholds.allow_min_prob)) {
    errors.push(`${role} allow_min_prob must be in (0.0, 1.0].`);
  }
  if (!isValidProb(thresholds.deny_min_prob)) {
    errors.push(`${role} deny_min_prob must be in (0.0, 1.0].`);
  }
  if (!isValidProb(thresholds.max_injection_prob)) {
    errors.push(`${role} max_injection_prob must be in (0.0, 1.0].`);
  }
}

/** Pre-flight validation mirroring backend bounds before PUT /v1/config/permission. */
export function validatePermissionConfig(config: PermissionConfiguration): string[] {
  const errors: string[] = [];
  const auto = config.auto_evaluation;

  if (needsEvaluatorModel(auto.mode)) {
    if (!auto.primary || !auto.primary.model_ref.trim()) {
      errors.push("Select a primary evaluator model for the active auto mode.");
    } else {
      if (auto.mode === "system_one" && auto.primary.kind !== "system_one") {
        errors.push("System One mode requires a model with dialect `system_one`.");
      }
      if (auto.mode === "llm" && auto.primary.kind !== "llm") {
        errors.push("LLM mode requires a generative LLM model (not `system_one`).");
      }
      if (auto.primary.timeout_ms < 100 || auto.primary.timeout_ms > 30000) {
        errors.push("Primary evaluator timeout must be between 100 and 30000 ms.");
      }
      validateThresholds("Primary", auto.primary.thresholds, errors);
    }
  }

  if (auto.escalation) {
    if (!auto.escalation.model_ref.trim() || auto.escalation.timeout_ms < 100 || auto.escalation.timeout_ms > 30000) {
      errors.push("Escalation evaluator needs a valid model and timeout (100..30000 ms).");
    }
    validateThresholds("Escalation", auto.escalation.thresholds, errors);
  }

  if (
    !Number.isInteger(auto.context.max_primary_user_messages) ||
    auto.context.max_primary_user_messages < 1 ||
    auto.context.max_primary_user_messages > 100
  ) {
    errors.push("max_primary_user_messages must be an integer between 1 and 100.");
  }
  if (
    !Number.isInteger(auto.context.max_untrusted_chars) ||
    auto.context.max_untrusted_chars < 0 ||
    auto.context.max_untrusted_chars > 64000
  ) {
    errors.push("max_untrusted_chars must be an integer between 0 and 64000.");
  }
  const maxRecentToolCalls = auto.context.max_recent_tool_calls ?? 10;
  if (!Number.isInteger(maxRecentToolCalls) || maxRecentToolCalls < 0 || maxRecentToolCalls > 50) {
    errors.push("max_recent_tool_calls must be an integer between 0 and 50.");
  }
  const trMode = auto.context.tool_result_mode ?? "recent_tail";
  if (trMode !== "recent_tail" && trMode !== "input_probe" && trMode !== "stripped") {
    errors.push("tool_result_mode must be one of recent_tail, input_probe, or stripped.");
  }
  const maxConsecDenials = auto.max_consecutive_denials ?? 3;
  if (!Number.isInteger(maxConsecDenials) || maxConsecDenials < 0 || maxConsecDenials > 20) {
    errors.push("max_consecutive_denials must be an integer between 0 and 20.");
  }

  if ((auto.guidance?.length ?? 0) > 4096) {
    errors.push("Organization guidance must be at most 4096 characters.");
  }

  if (auto.checks.length > 20) {
    errors.push("At most 20 guardrail checks are permitted.");
  }

  const seenIds = new Set<string>();
  for (const check of auto.checks) {
    const id = check.id.trim();
    if (!id || id.length > 64 || !/^[A-Za-z0-9_.-]+$/.test(id)) {
      errors.push(`Check id "${check.id}" must be 1..64 ASCII letters, numbers, _, -, or .`);
    } else if (seenIds.has(id)) {
      errors.push(`Duplicate check id "${id}".`);
    } else {
      seenIds.add(id);
    }
    const hasPrompt = check.prompt.trim().length > 0;
    const matchers = check.match_args ?? [];
    if (!hasPrompt && matchers.length === 0) {
      errors.push(`Check "${id || "?"}" needs either a deterministic arg matcher or a semantic prompt.`);
    }
    if (check.prompt.length > 1024) {
      errors.push(`Check "${id}" prompt must be at most 1024 characters.`);
    }
    if (check.threshold != null && !isValidProb(check.threshold)) {
      errors.push(`Check "${id}" threshold must be in (0.0, 1.0].`);
    }
    for (const matcher of matchers) {
      const hasPred = Boolean(matcher.contains?.trim() || matcher.glob?.trim() || matcher.prefix?.trim());
      if (!hasPred) {
        errors.push(`Check "${id}" has an argument matcher with an empty pattern.`);
      }
    }
  }

  return errors;
}

/** Normalize optional fields before sending PUT /v1/config/permission (strict deny_unknown_fields). */
export function sanitizePermissionConfigForWire(config: PermissionConfiguration): PermissionConfiguration {
  const auto = config.auto_evaluation;
  const overrides = auto.session_overrides;
  const cleanChecks: PermissionCheckRule[] = auto.checks.map((check) => {
    const matchArgs = (check.match_args ?? [])
      .map((matcher) => {
        const clean: PermissionArgMatcher = {
          case_insensitive: matcher.case_insensitive !== false,
        };
        if (matcher.key?.trim()) clean.key = matcher.key.trim();
        if (matcher.contains?.trim()) clean.contains = matcher.contains;
        if (matcher.glob?.trim()) clean.glob = matcher.glob;
        if (matcher.prefix?.trim()) clean.prefix = matcher.prefix;
        return clean;
      });
    return {
      id: check.id.trim(),
      match_tools: check.match_tools.map((t) => t.trim()).filter(Boolean),
      ...(matchArgs.length > 0 ? { match_args: matchArgs } : {}),
      prompt: check.prompt.trim(),
      effect: check.effect,
      ...(check.threshold != null ? { threshold: check.threshold } : {}),
      scope: check.scope,
    };
  });

  const cleanAuto: AutoEvaluationConfig = {
    mode: auto.mode,
    ...(auto.fast_path_observing_tools != null
      ? {
          fast_path_observing_tools: auto.fast_path_observing_tools
            .map((t) => t.trim())
            .filter(Boolean),
        }
      : {}),
    ...(auto.primary ? { primary: auto.primary } : {}),
    ...(auto.escalation ? { escalation: auto.escalation } : {}),
    context: {
      max_primary_user_messages: auto.context.max_primary_user_messages,
      max_untrusted_chars: auto.context.max_untrusted_chars,
      tool_result_mode: auto.context.tool_result_mode ?? "recent_tail",
      max_recent_tool_calls: auto.context.max_recent_tool_calls ?? 10,
      redact_sensitive_args: auto.context.redact_sensitive_args,
    },
    on_error: auto.on_error,
    max_consecutive_denials: auto.max_consecutive_denials ?? 3,
    ...(auto.guidance?.trim() ? { guidance: auto.guidance.trim() } : {}),
    checks: cleanChecks,
    ...(overrides
      ? {
          session_overrides: {
            allowed_modes: overrides.allowed_modes ?? [],
            allowed_evaluator_models: (overrides.allowed_evaluator_models ?? []).map((m) => m.trim()).filter(Boolean),
            allow_on_error_override: overrides.allow_on_error_override !== false,
          },
        }
      : {}),
  };
  return { auto_evaluation: cleanAuto };
}
