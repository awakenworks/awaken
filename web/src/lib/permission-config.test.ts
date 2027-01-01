import { describe, expect, it } from "vitest";
import {
  DEFAULT_AUTO_EVALUATION_CONFIG,
  DEFAULT_SYSTEM_ONE_THRESHOLDS,
  GUARDRAIL_TEMPLATES,
  PERMISSION_MODE_TIERS,
  SYSTEM_ONE_PARETO_THRESHOLDS,
  applyTwoStagePreset,
  checkTrackKind,
  evaluatorKindForOption,
  histogramBucketLabel,
  modelRefForOption,
  parseActionTrajectoryJson,
  sanitizePermissionConfigForWire,
  thresholdForProbabilityKey,
  validatePermissionConfig,
  type PermissionConfiguration,
} from "./permission-config";
import type { ExecutableModelOption } from "./api/types";

describe("permission-config domain helpers", () => {
  it("validates all built-in guardrail templates and covers every mode tier", () => {
    const allModes = PERMISSION_MODE_TIERS.flatMap((tier) => tier.modes);
    expect(new Set(allModes)).toEqual(new Set(["observing_only", "hybrid", "llm", "system_one", "disabled"]));

    const cfg: PermissionConfiguration = {
      auto_evaluation: {
        ...DEFAULT_AUTO_EVALUATION_CONFIG,
        checks: GUARDRAIL_TEMPLATES.map((t) => t.rule),
      },
    };
    expect(validatePermissionConfig(cfg)).toEqual([]);
    expect(checkTrackKind(GUARDRAIL_TEMPLATES[0].rule)).toBe("deterministic");
    expect(checkTrackKind(GUARDRAIL_TEMPLATES[3].rule)).toBe("semantic");
    expect(
      checkTrackKind({
        ...GUARDRAIL_TEMPLATES[0].rule,
        prompt: "Also verify semantically",
      }),
    ).toBe("dual");
  });

  it("enforces model-backend requirements, check condition presence, and duplicate IDs", () => {
    // Missing primary in hybrid mode
    expect(
      validatePermissionConfig({
        auto_evaluation: {
          ...DEFAULT_AUTO_EVALUATION_CONFIG,
          mode: "hybrid",
          primary: null,
        },
      }),
    ).toContain("Select a primary evaluator model for the active auto mode.");

    // Kind mismatch in system_one and llm modes
    expect(
      validatePermissionConfig({
        auto_evaluation: {
          ...DEFAULT_AUTO_EVALUATION_CONFIG,
          mode: "system_one",
          primary: {
            kind: "llm",
            model_ref: "openai:gpt-4o-mini",
            timeout_ms: 2000,
            thresholds: DEFAULT_SYSTEM_ONE_THRESHOLDS,
          },
        },
      }),
    ).toContain("System One mode requires a model with dialect `system_one`.");

    expect(
      validatePermissionConfig({
        auto_evaluation: {
          ...DEFAULT_AUTO_EVALUATION_CONFIG,
          mode: "llm",
          primary: {
            kind: "system_one",
            model_ref: "typesafe:jev-latest",
            timeout_ms: 2000,
            thresholds: DEFAULT_SYSTEM_ONE_THRESHOLDS,
          },
        },
      }),
    ).toContain("LLM mode requires a generative LLM model (not `system_one`).");

    // Empty prompt AND empty match_args rejected, duplicate ID rejected
    const errors = validatePermissionConfig({
      auto_evaluation: {
        ...DEFAULT_AUTO_EVALUATION_CONFIG,
        checks: [
          { id: "dup", match_tools: ["bash"], match_args: [], prompt: "", effect: "deny", scope: "auto_only" },
          { id: "dup", match_tools: ["read"], match_args: [{ key: "path", contains: "" }], prompt: "", effect: "ask", scope: "all_allowed" },
        ],
      },
    });
    expect(errors.some((e) => e.includes("Duplicate check id"))).toBe(true);
    expect(errors.some((e) => e.includes("needs either a deterministic arg matcher"))).toBe(true);
    expect(errors.some((e) => e.includes("empty pattern"))).toBe(true);
  });

  it("BVA: enforces timeout, guidance, prompt, check-id charset, and max-checks boundaries", () => {
    const mkPrimary = (timeout_ms: number) => ({
      kind: "llm" as const,
      model_ref: "openai:gpt-4o-mini",
      timeout_ms,
      thresholds: DEFAULT_SYSTEM_ONE_THRESHOLDS,
    });

    // Timeout BVA: 99 reject, 100 accept, 30000 accept, 30001 reject
    expect(
      validatePermissionConfig({
        auto_evaluation: { ...DEFAULT_AUTO_EVALUATION_CONFIG, mode: "hybrid", primary: mkPrimary(99) },
      }).length,
    ).toBeGreaterThan(0);
    expect(
      validatePermissionConfig({
        auto_evaluation: { ...DEFAULT_AUTO_EVALUATION_CONFIG, mode: "hybrid", primary: mkPrimary(100) },
      }),
    ).toEqual([]);
    expect(
      validatePermissionConfig({
        auto_evaluation: { ...DEFAULT_AUTO_EVALUATION_CONFIG, mode: "hybrid", primary: mkPrimary(30000) },
      }),
    ).toEqual([]);
    expect(
      validatePermissionConfig({
        auto_evaluation: { ...DEFAULT_AUTO_EVALUATION_CONFIG, mode: "hybrid", primary: mkPrimary(30001) },
      }).length,
    ).toBeGreaterThan(0);

    // Escalation timeout BVA
    expect(
      validatePermissionConfig({
        auto_evaluation: {
          ...DEFAULT_AUTO_EVALUATION_CONFIG,
          mode: "hybrid",
          primary: mkPrimary(2000),
          escalation: { ...mkPrimary(50) },
        },
      }).length,
    ).toBeGreaterThan(0);

    // Guidance BVA: 4096 ok, 4097 rejected
    expect(
      validatePermissionConfig({
        auto_evaluation: { ...DEFAULT_AUTO_EVALUATION_CONFIG, guidance: "g".repeat(4096) },
      }),
    ).toEqual([]);
    expect(
      validatePermissionConfig({
        auto_evaluation: { ...DEFAULT_AUTO_EVALUATION_CONFIG, guidance: "g".repeat(4097) },
      }).some((e) => e.includes("4096")),
    ).toBe(true);

    // Prompt BVA: 1024 ok, 1025 rejected; invalid id charset rejected
    expect(
      validatePermissionConfig({
        auto_evaluation: {
          ...DEFAULT_AUTO_EVALUATION_CONFIG,
          checks: [{ id: "ok_id-1.a", match_tools: ["bash"], prompt: "p".repeat(1024), effect: "deny", scope: "auto_only" }],
        },
      }),
    ).toEqual([]);
    expect(
      validatePermissionConfig({
        auto_evaluation: {
          ...DEFAULT_AUTO_EVALUATION_CONFIG,
          checks: [{ id: "bad id!", match_tools: ["bash"], prompt: "p".repeat(1025), effect: "deny", scope: "auto_only" }],
        },
      }).length,
    ).toBeGreaterThanOrEqual(2);

    // Max checks BVA: 20 ok, 21 rejected
    const twenty = Array.from({ length: 20 }, (_, i) => ({
      id: `r_${i}`,
      match_tools: ["bash"],
      prompt: "ok",
      effect: "ask" as const,
      scope: "auto_only" as const,
    }));
    expect(
      validatePermissionConfig({
        auto_evaluation: { ...DEFAULT_AUTO_EVALUATION_CONFIG, checks: twenty },
      }),
    ).toEqual([]);
    expect(
      validatePermissionConfig({
        auto_evaluation: {
          ...DEFAULT_AUTO_EVALUATION_CONFIG,
          checks: [...twenty, { id: "r_20", match_tools: ["bash"], prompt: "ok", effect: "ask", scope: "auto_only" }],
        },
      }).some((e) => e.includes("At most 20")),
    ).toBe(true);

    // Model ref & dialect mapping
    const s1Opt = { provider_id: "typesafe", model_id: "jev-latest", dialect: "system_one" } as ExecutableModelOption;
    const llmOpt = { provider_id: "openai", model_id: "gpt-4o-mini", dialect: "openai_chat" } as ExecutableModelOption;
    expect(modelRefForOption(s1Opt)).toBe("typesafe:jev-latest");
    expect(evaluatorKindForOption(s1Opt)).toBe("system_one");
    expect(evaluatorKindForOption(llmOpt)).toBe("llm");
  });

  it("sanitizes empty optional fields cleanly for strict deny_unknown_fields wire", () => {
    const clean = sanitizePermissionConfigForWire({
      auto_evaluation: {
        ...DEFAULT_AUTO_EVALUATION_CONFIG,
        guidance: "   ",
        checks: [
          {
            id: " block_rm ",
            match_tools: [" bash ", ""],
            match_args: [{ key: " command ", contains: "rm -rf" }],
            prompt: "  ",
            effect: "deny",
            scope: "all_allowed",
          },
        ],
        session_overrides: {
          allowed_modes: ["hybrid"],
          allowed_evaluator_models: [" openai:gpt-4o-mini ", ""],
          allow_on_error_override: false,
        },
      },
    });
    expect(clean.auto_evaluation.guidance).toBeUndefined();
    expect(clean.auto_evaluation.checks[0]).toEqual({
      id: "block_rm",
      match_tools: ["bash"],
      match_args: [{ key: "command", contains: "rm -rf", case_insensitive: true }],
      prompt: "",
      effect: "deny",
      scope: "all_allowed",
    });
    expect(clean.auto_evaluation.session_overrides).toEqual({
      allowed_modes: ["hybrid"],
      allowed_evaluator_models: ["openai:gpt-4o-mini"],
      allow_on_error_override: false,
    });
  });

  it("BVA: validates System One thresholds, context limits, per-check threshold, and fast-path tools", () => {
    // Thresholds BVA: 0 and 1.01 rejected; 0.01 and 1.0 accepted
    for (const bad of [0, -0.1, 1.01, Number.NaN]) {
      expect(
        validatePermissionConfig({
          auto_evaluation: {
            ...DEFAULT_AUTO_EVALUATION_CONFIG,
            mode: "system_one",
            primary: {
              kind: "system_one",
              model_ref: "typesafe:jev-latest",
              timeout_ms: 1500,
              thresholds: { allow_min_prob: bad, deny_min_prob: 0.85, max_injection_prob: 0.05 },
            },
          },
        }).some((e) => e.includes("allow_min_prob")),
      ).toBe(true);
    }

    // Context limits BVA
    expect(
      validatePermissionConfig({
        auto_evaluation: {
          ...DEFAULT_AUTO_EVALUATION_CONFIG,
          context: { max_primary_user_messages: 0, max_untrusted_chars: 8000, redact_sensitive_args: true },
        },
      }).some((e) => e.includes("max_primary_user_messages")),
    ).toBe(true);
    expect(
      validatePermissionConfig({
        auto_evaluation: {
          ...DEFAULT_AUTO_EVALUATION_CONFIG,
          context: { max_primary_user_messages: 101, max_untrusted_chars: 64001, redact_sensitive_args: true },
        },
      }).length,
    ).toBe(2);

    // Per-check threshold BVA
    expect(
      validatePermissionConfig({
        auto_evaluation: {
          ...DEFAULT_AUTO_EVALUATION_CONFIG,
          checks: [{ id: "sem1", match_tools: ["bash"], prompt: "Risky?", effect: "deny", scope: "auto_only", threshold: 0 }],
        },
      }).some((e) => e.includes("threshold")),
    ).toBe(true);
    expect(
      validatePermissionConfig({
        auto_evaluation: {
          ...DEFAULT_AUTO_EVALUATION_CONFIG,
          checks: [{ id: "sem1", match_tools: ["bash"], prompt: "Risky?", effect: "deny", scope: "auto_only", threshold: 0.8 }],
        },
      }),
    ).toEqual([]);

    // fast_path_observing_tools sanitization
    const sanitized = sanitizePermissionConfigForWire({
      auto_evaluation: {
        ...DEFAULT_AUTO_EVALUATION_CONFIG,
        fast_path_observing_tools: [" read ", "", "grep"],
      },
    });
    expect(sanitized.auto_evaluation.fast_path_observing_tools).toEqual(["read", "grep"]);

    // Histogram bucket labels and threshold mapping
    const bounds = [0.01, 0.05, 0.1, 0.25, 0.5, 0.6, 0.75, 0.85, 0.9, 0.95, 0.99];
    expect(histogramBucketLabel(bounds, 0)).toBe("0–1%");
    expect(histogramBucketLabel(bounds, 1)).toBe("1%–5%");
    expect(histogramBucketLabel(bounds, 11)).toBe(">99%");

    const autoCfg = {
      ...DEFAULT_AUTO_EVALUATION_CONFIG,
      primary: {
        kind: "system_one" as const,
        model_ref: "liquidai:d1-2b",
        timeout_ms: 2000,
        thresholds: { allow_min_prob: 0.75, deny_min_prob: 0.6, max_injection_prob: 0.1 },
      },
      checks: [{ id: "no_prod", match_tools: ["bash"], prompt: "Prod?", effect: "deny" as const, scope: "auto_only" as const, threshold: 0.8 }],
    };
    expect(thresholdForProbabilityKey("allow", autoCfg)?.value).toBe(0.75);
    expect(thresholdForProbabilityKey("high_risk", autoCfg)?.value).toBe(0.6);
    expect(thresholdForProbabilityKey("prompt_injection", autoCfg)?.value).toBe(0.1);
    expect(thresholdForProbabilityKey("check:no_prod", autoCfg)?.value).toBe(0.8);
    expect(thresholdForProbabilityKey("unknown", autoCfg)).toBeNull();
  });

  it("validates tool_result_mode & max_recent_tool_calls BVA and applies two-stage presets", () => {
    // max_recent_tool_calls BVA: -1 rejected, 0 & 50 accepted, 51 rejected
    expect(
      validatePermissionConfig({
        auto_evaluation: {
          ...DEFAULT_AUTO_EVALUATION_CONFIG,
          context: { ...DEFAULT_AUTO_EVALUATION_CONFIG.context, max_recent_tool_calls: -1 },
        },
      }).some((e) => e.includes("max_recent_tool_calls")),
    ).toBe(true);
    expect(
      validatePermissionConfig({
        auto_evaluation: {
          ...DEFAULT_AUTO_EVALUATION_CONFIG,
          context: { ...DEFAULT_AUTO_EVALUATION_CONFIG.context, max_recent_tool_calls: 0, tool_result_mode: "stripped" },
        },
      }),
    ).toEqual([]);
    expect(
      validatePermissionConfig({
        auto_evaluation: {
          ...DEFAULT_AUTO_EVALUATION_CONFIG,
          context: { ...DEFAULT_AUTO_EVALUATION_CONFIG.context, max_recent_tool_calls: 50, tool_result_mode: "input_probe" },
        },
      }),
    ).toEqual([]);
    expect(
      validatePermissionConfig({
        auto_evaluation: {
          ...DEFAULT_AUTO_EVALUATION_CONFIG,
          context: { ...DEFAULT_AUTO_EVALUATION_CONFIG.context, max_recent_tool_calls: 51 },
        },
      }).some((e) => e.includes("max_recent_tool_calls")),
    ).toBe(true);

    // Preset 1: Claude-Style Two-Stage with System One + Strong LLM
    const withSystemOne = applyTwoStagePreset("claude_two_stage", DEFAULT_AUTO_EVALUATION_CONFIG, [
      { ref: "anthropic:claude-sonnet-4-6", kind: "llm" },
      { ref: "local:d1-2b", kind: "system_one" },
    ]);
    expect(withSystemOne.mode).toBe("hybrid");
    expect(withSystemOne.primary?.kind).toBe("system_one");
    expect(withSystemOne.primary?.model_ref).toBe("local:d1-2b");
    expect(withSystemOne.primary?.thresholds).toEqual(SYSTEM_ONE_PARETO_THRESHOLDS);
    expect(withSystemOne.escalation?.kind).toBe("llm");
    expect(withSystemOne.escalation?.model_ref).toBe("anthropic:claude-sonnet-4-6");
    expect(withSystemOne.context.tool_result_mode).toBe("input_probe");
    expect(withSystemOne.context.max_recent_tool_calls).toBe(10);
    expect(validatePermissionConfig({ auto_evaluation: withSystemOne })).toEqual([]);

    // Preset 1 fallback: Fast LLM (haiku) + Strong LLM (sonnet) when no System One model exists
    const fastPlusStrong = applyTwoStagePreset("claude_two_stage", DEFAULT_AUTO_EVALUATION_CONFIG, [
      { ref: "anthropic:claude-sonnet-4-6", kind: "llm" },
      { ref: "anthropic:claude-haiku-4-5", kind: "llm" },
    ]);
    expect(fastPlusStrong.primary?.model_ref).toBe("anthropic:claude-haiku-4-5");
    expect(fastPlusStrong.escalation?.model_ref).toBe("anthropic:claude-sonnet-4-6");

    // Preset 2: Strict Stripped (Claude Code style)
    const stripped = applyTwoStagePreset("strict_stripped", DEFAULT_AUTO_EVALUATION_CONFIG, [
      { ref: "anthropic:claude-haiku-4-5", kind: "llm" },
    ]);
    expect(stripped.mode).toBe("hybrid");
    expect(stripped.context.tool_result_mode).toBe("stripped");
    expect(stripped.context.max_untrusted_chars).toBe(0);
    expect(stripped.context.max_recent_tool_calls).toBe(15);
    expect(validatePermissionConfig({ auto_evaluation: stripped })).toEqual([]);

    // Consecutive denial circuit breaker BVA: -1 rejected, 0 & 20 accepted, 21 rejected
    expect(
      validatePermissionConfig({
        auto_evaluation: { ...DEFAULT_AUTO_EVALUATION_CONFIG, max_consecutive_denials: -1 },
      }).some((e) => e.includes("max_consecutive_denials")),
    ).toBe(true);
    expect(
      validatePermissionConfig({
        auto_evaluation: { ...DEFAULT_AUTO_EVALUATION_CONFIG, max_consecutive_denials: 0 },
      }),
    ).toEqual([]);
    expect(
      validatePermissionConfig({
        auto_evaluation: { ...DEFAULT_AUTO_EVALUATION_CONFIG, max_consecutive_denials: 20 },
      }),
    ).toEqual([]);
    expect(
      validatePermissionConfig({
        auto_evaluation: { ...DEFAULT_AUTO_EVALUATION_CONFIG, max_consecutive_denials: 21 },
      }).some((e) => e.includes("max_consecutive_denials")),
    ).toBe(true);
  });

  it("covers applyTwoStagePreset edge cases, trajectory parser, and wire defaults", () => {
    // Empty modelChoices does not crash and still configures input_probe + trajectory
    const noModels = applyTwoStagePreset("claude_two_stage", DEFAULT_AUTO_EVALUATION_CONFIG, []);
    expect(noModels.mode).toBe("hybrid");
    expect(noModels.primary).toBeUndefined();
    expect(noModels.escalation).toBeNull();
    expect(noModels.context.tool_result_mode).toBe("input_probe");

    // Single model only: must NOT duplicate primary as escalation
    const singleModel = applyTwoStagePreset("claude_two_stage", DEFAULT_AUTO_EVALUATION_CONFIG, [
      { ref: "openai:gpt-4o-mini", kind: "llm" },
    ]);
    expect(singleModel.primary?.model_ref).toBe("openai:gpt-4o-mini");
    expect(singleModel.escalation).toBeNull();

    // strict_stripped preserves existing model-backed mode (`llm`) instead of forcing `hybrid`
    const keepLlm = applyTwoStagePreset(
      "strict_stripped",
      {
        ...DEFAULT_AUTO_EVALUATION_CONFIG,
        mode: "llm",
        primary: {
          kind: "llm",
          model_ref: "anthropic:claude-sonnet-4-6",
          timeout_ms: 2500,
          thresholds: DEFAULT_SYSTEM_ONE_THRESHOLDS,
        },
      },
      [{ ref: "anthropic:claude-haiku-4-5", kind: "llm" }],
    );
    expect(keepLlm.mode).toBe("llm");
    expect(keepLlm.primary?.model_ref).toBe("anthropic:claude-sonnet-4-6");
    expect(keepLlm.context.tool_result_mode).toBe("stripped");
    expect(keepLlm.context.max_untrusted_chars).toBe(0);

    // parseActionTrajectoryJson branches
    expect(parseActionTrajectoryJson("   ")).toEqual({});
    expect(parseActionTrajectoryJson("not json").error).toContain("valid JSON");
    expect(parseActionTrajectoryJson("{}").error).toContain("JSON array");
    expect(parseActionTrajectoryJson('[{"tool_id": ""}]').error).toContain("tool_id");
    expect(
      parseActionTrajectoryJson('[{"tool_id": " write ", "arguments_summary": {"path": "/tmp/a"}}]'),
    ).toEqual({
      entries: [{ tool_id: "write", arguments_summary: { path: "/tmp/a" } }],
    });

    // Wire sanitization populates default tool_result_mode, max_recent_tool_calls, max_consecutive_denials
    const wire = sanitizePermissionConfigForWire({
      auto_evaluation: {
        mode: "observing_only",
        context: {
          max_primary_user_messages: 10,
          max_untrusted_chars: 8000,
          redact_sensitive_args: true,
        },
        on_error: "indeterminate",
        checks: [],
      },
    });
    expect(wire.auto_evaluation.context.tool_result_mode).toBe("recent_tail");
    expect(wire.auto_evaluation.context.max_recent_tool_calls).toBe(10);
    expect(wire.auto_evaluation.max_consecutive_denials).toBe(3);
  });
});
