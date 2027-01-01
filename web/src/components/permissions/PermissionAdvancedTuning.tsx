// @formal surface requirement=runtime.permission.authority_never_widens
// @formal reason: Advanced classifier threshold, trust-boundary context, and fast-path tuning controls
// @formal reason: for Workspace /v1/config/permission; backend validates every numeric bound fail-closed.
import { RotateCcw, SlidersHorizontal } from "@awaken/ui/icons";
import { Button, Switch } from "@awaken/ui/core";
import { text as uiText, useTranslationUpdates } from "../../i18n";
import { TextField } from "../ui";
import {
  DEFAULT_SYSTEM_ONE_THRESHOLDS,
  type AutoEvaluationConfig,
  type AutoToolResultMode,
  type EvaluatorBackendConfig,
  type SystemOneThresholds,
} from "../../lib/permission-config";

function ThresholdRow({
  label,
  backend,
  onChange,
}: {
  readonly label: string;
  readonly backend: EvaluatorBackendConfig;
  readonly onChange: (next: EvaluatorBackendConfig) => void;
}) {
  useTranslationUpdates();
  const thresholds = backend.thresholds ?? DEFAULT_SYSTEM_ONE_THRESHOLDS;
  const patchThresholds = (patch: Partial<SystemOneThresholds>) =>
    onChange({ ...backend, thresholds: { ...thresholds, ...patch } });

  return (
    <div className="agent-config-card" style={{ padding: 12, marginTop: 8 }}>
      <div className="row" style={{ justifyContent: "space-between", alignItems: "center", gap: 8 }}>
        <strong style={{ fontSize: 13 }}>{label}</strong>
        <Button
          variant="ghost"
          style={{ height: 24, fontSize: 12 }}
          onClick={() => onChange({ ...backend, thresholds: { ...DEFAULT_SYSTEM_ONE_THRESHOLDS } })}
        >
          <RotateCcw size={12} aria-hidden="true" /> {uiText("Reset defaults")}
        </Button>
      </div>
      <div className="row" style={{ gap: 10, marginTop: 8, flexWrap: "wrap" }}>
        <TextField
          label={uiText("Allow min prob")}
          hint={uiText("Default 0.90")}
          type="number"
          step="0.01"
          min="0.01"
          max="1"
          mono
          value={String(thresholds.allow_min_prob)}
          onChange={(event) => patchThresholds({ allow_min_prob: Number(event.target.value) })}
        />
        <TextField
          label={uiText("Deny min prob")}
          hint={uiText("Default 0.85")}
          type="number"
          step="0.01"
          min="0.01"
          max="1"
          mono
          value={String(thresholds.deny_min_prob)}
          onChange={(event) => patchThresholds({ deny_min_prob: Number(event.target.value) })}
        />
        <TextField
          label={uiText("Max prompt-injection prob")}
          hint={uiText("Default 0.05")}
          type="number"
          step="0.01"
          min="0.01"
          max="1"
          mono
          value={String(thresholds.max_injection_prob)}
          onChange={(event) => patchThresholds({ max_injection_prob: Number(event.target.value) })}
        />
      </div>
    </div>
  );
}

export default function PermissionAdvancedTuning({
  auto,
  onPatch,
}: {
  readonly auto: AutoEvaluationConfig;
  readonly onPatch: (patch: Partial<AutoEvaluationConfig>) => void;
}) {
  useTranslationUpdates();
  const customFastPathEnabled = auto.fast_path_observing_tools != null;

  return (
    <details className="advanced-tool-settings" style={{ marginTop: 12 }}>
      <summary style={{ display: "flex", alignItems: "center", gap: 6 }}>
        <SlidersHorizontal size={14} aria-hidden="true" />
        {uiText("Advanced classifier tuning (thresholds, context window, fast-path tools)")}
      </summary>
      <p className="hint" style={{ marginTop: 6 }}>
        {uiText("Fine-tune System One probability calibration, trust-separated context budgets sent to classifiers, and Hybrid 0ms fast-path observing tools.")}
      </p>

      {auto.primary ? (
        <ThresholdRow
          label={uiText("Primary evaluator thresholds ({value0})", { values: { value0: auto.primary.model_ref || auto.primary.kind } })}
          backend={auto.primary}
          onChange={(next) => onPatch({ primary: next })}
        />
      ) : null}

      {auto.escalation ? (
        <ThresholdRow
          label={uiText("Escalation evaluator thresholds ({value0})", { values: { value0: auto.escalation.model_ref || auto.escalation.kind } })}
          backend={auto.escalation}
          onChange={(next) => onPatch({ escalation: next })}
        />
      ) : null}

      <div className="row" style={{ gap: 12, marginTop: 12, flexWrap: "wrap", alignItems: "flex-end" }}>
        <label className="ui-field" style={{ minWidth: 260, flex: 1 }}>
          <span>{uiText("Tool output handling (long read / web_fetch)")}</span>
          <select
            className="ui-input"
            value={auto.context.tool_result_mode ?? "recent_tail"}
            onChange={(event) =>
              onPatch({
                context: {
                  ...auto.context,
                  tool_result_mode: event.target.value as AutoToolResultMode,
                },
              })
            }
          >
            <option value="input_probe">
              {uiText("Input-layer probe (recommended — full-text scan, compact alerts)")}
            </option>
            <option value="stripped">
              {uiText("Stripped (Claude Code style — zero tool output text)")}
            </option>
            <option value="recent_tail">
              {uiText("Recent tail (newest N chars)")}
            </option>
          </select>
          <span className="mut">
            {uiText("Prevents tail blind spots on large web_fetch/read outputs and keeps classifier prompts compact.")}
          </span>
        </label>
        <TextField
          label={uiText("Recent action trajectory window")}
          hint={uiText("0..50 executed tool calls (reasoning-blind, default 10)")}
          type="number"
          min={0}
          max={50}
          mono
          value={String(auto.context.max_recent_tool_calls ?? 10)}
          onChange={(event) =>
            onPatch({
              context: {
                ...auto.context,
                max_recent_tool_calls: Number(event.target.value),
              },
            })
          }
        />
      </div>

      <div className="row" style={{ gap: 12, marginTop: 12, flexWrap: "wrap" }}>
        <TextField
          label={uiText("Trusted user messages window")}
          hint={uiText("1..100 recent primary-thread messages (default 10)")}
          type="number"
          min={1}
          max={100}
          mono
          value={String(auto.context.max_primary_user_messages)}
          onChange={(event) =>
            onPatch({
              context: {
                ...auto.context,
                max_primary_user_messages: Number(event.target.value),
              },
            })
          }
        />
        <TextField
          label={uiText("Untrusted observations char budget")}
          hint={uiText("0..64000 chars used in recent_tail mode (default 8000)")}
          type="number"
          min={0}
          max={64000}
          mono
          value={String(auto.context.max_untrusted_chars)}
          onChange={(event) =>
            onPatch({
              context: {
                ...auto.context,
                max_untrusted_chars: Number(event.target.value),
              },
            })
          }
        />
        <TextField
          label={uiText("Consecutive denial circuit breaker")}
          hint={uiText("0..20 soft denials before escalating to Ask (default 3; 0 = off; hard Deny rules unaffected)")}
          type="number"
          min={0}
          max={20}
          mono
          value={String(auto.max_consecutive_denials ?? 3)}
          onChange={(event) =>
            onPatch({
              max_consecutive_denials: Number(event.target.value),
            })
          }
        />
      </div>

      <div className="ui-field" style={{ marginTop: 12 }}>
        <label className="row" style={{ gap: 8, alignItems: "center" }}>
          <span>{uiText("Override Hybrid 0ms fast-path observing tool allowlist")}</span>
          <Switch
            checked={customFastPathEnabled}
            onChange={(event) =>
              onPatch({
                fast_path_observing_tools: event.target.checked ? ["read", "glob", "grep"] : null,
              })
            }
          />
        </label>
        <span className="mut">
          {uiText("When off, Hybrid uses all built-in read-only observing tools. Matching guardrail checks still always run before fast-path.")}
        </span>
        {customFastPathEnabled ? (
          <TextField
            label={uiText("Fast-path observing tool IDs (comma-separated)")}
            mono
            placeholder="read, glob, grep"
            value={(auto.fast_path_observing_tools ?? []).join(", ")}
            onChange={(event) =>
              onPatch({
                fast_path_observing_tools: event.target.value
                  .split(",")
                  .map((item) => item.trim())
                  .filter(Boolean),
              })
            }
          />
        ) : null}
      </div>
    </details>
  );
}
