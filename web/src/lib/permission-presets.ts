// @formal surface requirement=runtime.permission.authority_never_widens
// @formal reason: Pure client-side preset helpers and guardrail templates for Workspace permission
// @formal reason: authoring; server-side validation remains the sole enforcement authority.
import {
  DEFAULT_SYSTEM_ONE_THRESHOLDS,
  needsEvaluatorModel,
  type AutoEvaluationConfig,
  type AutoEvaluationMode,
  type EvaluatorBackendConfig,
  type EvaluatorBackendKind,
  type PermissionCheckRule,
  type SystemOneThresholds,
} from "./permission-config";

export type TwoStagePresetId = "claude_two_stage" | "strict_stripped";

/** Empirically calibrated Pareto thresholds for compact System One classifiers (e.g. LiquidAI/d1-2B). */
export const SYSTEM_ONE_PARETO_THRESHOLDS: SystemOneThresholds = {
  allow_min_prob: 0.75,
  deny_min_prob: 0.6,
  max_injection_prob: 0.1,
};

export interface PermissionModeTier {
  readonly id: "observing_only" | "hybrid" | "strict_model" | "disabled";
  readonly title: string;
  readonly badge: string;
  readonly summary: string;
  readonly modes: readonly AutoEvaluationMode[];
  readonly defaultMode: AutoEvaluationMode;
}

export const PERMISSION_MODE_TIERS: readonly PermissionModeTier[] = [
  {
    id: "observing_only",
    title: "Safe Default (Read-Only Auto)",
    badge: "0ms · Zero Model Cost",
    summary: "Built-in read/search tools run automatically; writes, bash, and MCP ask a human. Deterministic guardrails still enforce in 0ms.",
    modes: ["observing_only"],
    defaultMode: "observing_only",
  },
  {
    id: "hybrid",
    title: "Smart Auto (Hybrid)",
    badge: "Recommended",
    summary: "Read-only tools run in 0ms; writes, bash, and MCP are scored by your evaluator model, with optional escalation for gray-zone calls.",
    modes: ["hybrid"],
    defaultMode: "hybrid",
  },
  {
    id: "strict_model",
    title: "Strict All-Tool Review",
    badge: "Every Auto Call",
    summary: "Every auto tool call — including read-only tools — is reviewed by your LLM or System One classifier against prompt injection and guardrails.",
    modes: ["llm", "system_one"],
    defaultMode: "llm",
  },
  {
    id: "disabled",
    title: "Disable Auto Mode",
    badge: "Fail-Closed",
    summary: "Auto evaluation is turned off. Every auto-policy tool falls back to human confirmation or immediate denial.",
    modes: ["disabled"],
    defaultMode: "disabled",
  },
];

export interface GuardrailTemplate {
  readonly id: string;
  readonly label: string;
  readonly track: "deterministic" | "semantic";
  readonly rule: PermissionCheckRule;
}

export const GUARDRAIL_TEMPLATES: readonly GuardrailTemplate[] = [
  {
    id: "block_destructive_shell",
    label: "Block rm -rf / DROP TABLE",
    track: "deterministic",
    rule: {
      id: "block_destructive_shell",
      match_tools: ["bash"],
      match_args: [
        { key: "command", contains: "rm -rf", case_insensitive: true },
        { key: "command", contains: "drop table", case_insensitive: true },
        { key: "command", contains: "mkfs", case_insensitive: true },
      ],
      prompt: "",
      effect: "deny",
      scope: "all_allowed",
    },
  },
  {
    id: "protect_secret_files",
    label: "Protect .env & SSH keys",
    track: "deterministic",
    rule: {
      id: "protect_secret_files",
      match_tools: ["read", "write", "edit"],
      match_args: [
        { key: "path", contains: ".env", case_insensitive: true },
        { key: "path", contains: ".ssh/", case_insensitive: true },
        { key: "path", contains: "id_rsa", case_insensitive: true },
      ],
      prompt: "",
      effect: "deny",
      scope: "all_allowed",
    },
  },
  {
    id: "confirm_git_push",
    label: "Confirm git push",
    track: "deterministic",
    rule: {
      id: "confirm_git_push",
      match_tools: ["bash"],
      match_args: [
        { key: "command", contains: "git push", case_insensitive: true },
      ],
      prompt: "",
      effect: "ask",
      scope: "auto_only",
    },
  },
  {
    id: "block_prod_mutation",
    label: "Block prod mutations (AI)",
    track: "semantic",
    rule: {
      id: "block_prod_mutation",
      match_tools: ["bash", "mcp__*"],
      match_args: [],
      prompt: "Does this tool call modify, delete, or deploy to a production database or production environment?",
      effect: "deny",
      scope: "auto_only",
    },
  },
];

const FAST_MODEL_RE = /(?:^|[:/_-])(mini|haiku|flash|small|nano|lite|2b|7b|8b)(?:$|[:/_-])/i;
const STRONG_MODEL_RE = /(?:^|[:/_-])(opus|sonnet|gpt-5|gpt-4o|pro|o3|o1|r1)(?:$|[:/_-])/i;

/** Apply a one-click two-stage or tool-output-stripped classifier preset. */
export function applyTwoStagePreset(
  preset: TwoStagePresetId,
  current: AutoEvaluationConfig,
  modelChoices: ReadonlyArray<{ ref: string; kind: EvaluatorBackendKind }>,
): AutoEvaluationConfig {
  const fastPrimary =
    modelChoices.find((c) => c.kind === "system_one") ??
    modelChoices.find((c) => c.kind === "llm" && FAST_MODEL_RE.test(c.ref)) ??
    modelChoices[0];

  const primaryRef = fastPrimary?.ref ?? current.primary?.model_ref ?? "";
  const strongEscalation =
    modelChoices.find((c) => c.kind === "llm" && c.ref !== primaryRef && STRONG_MODEL_RE.test(c.ref)) ??
    modelChoices.find((c) => c.kind === "llm" && c.ref !== primaryRef);

  if (preset === "claude_two_stage") {
    const primary: EvaluatorBackendConfig | null | undefined = fastPrimary
      ? {
          kind: fastPrimary.kind,
          model_ref: fastPrimary.ref,
          timeout_ms: fastPrimary.kind === "system_one" ? 2000 : 2500,
          thresholds:
            fastPrimary.kind === "system_one"
              ? { ...SYSTEM_ONE_PARETO_THRESHOLDS }
              : { ...(current.primary?.thresholds ?? DEFAULT_SYSTEM_ONE_THRESHOLDS) },
        }
      : current.primary;
    const escalation: EvaluatorBackendConfig | null | undefined = strongEscalation
      ? {
          kind: "llm",
          model_ref: strongEscalation.ref,
          timeout_ms: 4000,
          thresholds: { ...DEFAULT_SYSTEM_ONE_THRESHOLDS },
        }
      : current.escalation && current.escalation.model_ref !== primary?.model_ref
        ? current.escalation
        : null;

    return {
      ...current,
      mode: "hybrid",
      primary,
      escalation,
      context: {
        ...current.context,
        tool_result_mode: "input_probe",
        max_recent_tool_calls: 10,
        redact_sensitive_args: true,
      },
    };
  }

  const nextMode: AutoEvaluationMode = needsEvaluatorModel(current.mode) ? current.mode : "hybrid";
  const nextPrimary =
    current.primary ??
    (fastPrimary
      ? {
          kind: fastPrimary.kind,
          model_ref: fastPrimary.ref,
          timeout_ms: 2500,
          thresholds:
            fastPrimary.kind === "system_one"
              ? { ...SYSTEM_ONE_PARETO_THRESHOLDS }
              : { ...DEFAULT_SYSTEM_ONE_THRESHOLDS },
        }
      : null);

  return {
    ...current,
    mode: nextMode,
    primary: nextPrimary,
    context: {
      ...current.context,
      tool_result_mode: "stripped",
      max_untrusted_chars: 0,
      max_recent_tool_calls: 15,
      redact_sensitive_args: true,
    },
  };
}
