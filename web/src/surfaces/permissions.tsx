// @formal surface requirement=runtime.permission.authority_never_widens
// @formal reason: Workspace permission authoring surface edits /v1/config/permission via optimistic CAS
// @formal reason: revision; runtime enforcement and fail-closed guarantees stay exclusively in the backend.
import { useEffect, useMemo, useState } from "react";
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { CheckCircle2, RotateCcw, Save, ShieldCheck, TriangleAlert } from "@awaken/ui/icons";
import { Button, Card, InlineNotice, LoadingState, Switch } from "@awaken/ui/core";
import { text as uiText, useTranslationUpdates } from "../i18n";
import { api, ws } from "../lib/api/client";
import { useApp } from "../lib/app-state";
import { useModels } from "../lib/useModels";
import ApiProblemNotice from "../components/app/ApiProblemNotice";
import { Pill, TextAreaField, TextField } from "../components/ui";
import { useToast } from "../components/ui/Toast";
import PermissionAdvancedTuning from "../components/permissions/PermissionAdvancedTuning";
import PermissionGuardrailsEditor from "../components/permissions/PermissionGuardrailsEditor";
import PermissionHistogramPanel from "../components/permissions/PermissionHistogramPanel";
import PermissionTestPlayground from "../components/permissions/PermissionTestPlayground";
import {
  DEFAULT_AUTO_EVALUATION_CONFIG,
  DEFAULT_SYSTEM_ONE_THRESHOLDS,
  PERMISSION_MODE_TIERS,
  applyTwoStagePreset,
  evaluatorKindForOption,
  modelRefForOption,
  needsEvaluatorModel,
  sanitizePermissionConfigForWire,
  validatePermissionConfig,
  type AutoErrorFallback,
  type AutoEvaluationConfig,
  type AutoEvaluationMode,
  type EvaluatorBackendConfig,
  type EvaluatorBackendKind,
  type PermissionConfiguration,
  type PermissionConfigurationView,
} from "../lib/permission-config";

const ALL_MODES: readonly AutoEvaluationMode[] = [
  "observing_only",
  "hybrid",
  "llm",
  "system_one",
  "disabled",
];

function capabilityTone(mode: string | undefined): "ok" | "warn" | "info" | "neutral" {
  if (mode === "model_backed") return "ok";
  if (mode === "observing_only") return "info";
  if (mode === "unavailable") return "warn";
  return "neutral";
}

function capabilityLabel(mode: string | undefined): string {
  if (mode === "model_backed") return uiText("Model-backed auto active");
  if (mode === "observing_only") return uiText("Read-only auto (safe default)");
  if (mode === "unavailable") return uiText("Auto unavailable");
  return uiText("Unknown");
}

function EvaluatorSelector({
  title,
  hint,
  value,
  required,
  modelOptions,
  onChange,
}: {
  readonly title: string;
  readonly hint: string;
  readonly value: EvaluatorBackendConfig | null | undefined;
  readonly required?: boolean;
  readonly modelOptions: ReadonlyArray<{ ref: string; label: string; kind: EvaluatorBackendKind }>;
  readonly onChange: (next: EvaluatorBackendConfig | null) => void;
}) {
  useTranslationUpdates();
  const currentRef = value?.model_ref ?? "";
  const inOptions = modelOptions.some((opt) => opt.ref === currentRef);

  const selectRef = (nextRef: string) => {
    if (!nextRef) {
      onChange(null);
      return;
    }
    const found = modelOptions.find((opt) => opt.ref === nextRef);
    onChange({
      kind: found?.kind ?? value?.kind ?? "llm",
      model_ref: nextRef,
      timeout_ms: value?.timeout_ms ?? 2500,
      thresholds: value?.thresholds ?? { ...DEFAULT_SYSTEM_ONE_THRESHOLDS },
    });
  };

  return (
    <div className="agent-config-card" style={{ padding: 14, marginTop: 10 }}>
      <div className="row" style={{ justifyContent: "space-between", alignItems: "center" }}>
        <strong>{title}</strong>
        {!required && value ? (
          <Button variant="ghost" style={{ height: 24, fontSize: 12 }} onClick={() => onChange(null)}>
            {uiText("Clear")}
          </Button>
        ) : null}
      </div>
      <p className="hint" style={{ marginTop: 4 }}>{hint}</p>
      <div className="row" style={{ gap: 10, alignItems: "flex-end", flexWrap: "wrap", marginTop: 8 }}>
        <label className="ui-field" style={{ flex: 1, minWidth: 220 }}>
          <span>{uiText("Connected model")}</span>
          <select
            className="ui-input"
            value={inOptions ? currentRef : ""}
            onChange={(event) => selectRef(event.target.value)}
          >
            <option value="">{required ? uiText("Choose a model…") : uiText("None (disabled)")}</option>
            {modelOptions.map((opt) => (
              <option key={opt.ref} value={opt.ref}>
                {opt.label} ({opt.kind})
              </option>
            ))}
          </select>
        </label>
        <TextField
          label={uiText("Model ref")}
          mono
          placeholder="provider:model-id"
          value={currentRef}
          onChange={(event) => {
            const raw = event.target.value;
            if (!raw.trim() && !required) {
              onChange(null);
              return;
            }
            onChange({
              kind: value?.kind ?? "llm",
              model_ref: raw,
              timeout_ms: value?.timeout_ms ?? 2500,
              thresholds: value?.thresholds ?? { ...DEFAULT_SYSTEM_ONE_THRESHOLDS },
            });
          }}
        />
        <label className="ui-field">
          <span>{uiText("Backend kind")}</span>
          <select
            className="ui-input"
            value={value?.kind ?? "llm"}
            onChange={(event) =>
              onChange({
                kind: event.target.value as EvaluatorBackendKind,
                model_ref: currentRef,
                timeout_ms: value?.timeout_ms ?? 2500,
                thresholds: value?.thresholds ?? { ...DEFAULT_SYSTEM_ONE_THRESHOLDS },
              })
            }
          >
            <option value="llm">{uiText("LLM classifier")}</option>
            <option value="system_one">{uiText("System One decision model")}</option>
          </select>
        </label>
        <TextField
          label={uiText("Timeout (ms)")}
          type="number"
          min={100}
          max={30000}
          value={String(value?.timeout_ms ?? 2500)}
          onChange={(event) =>
            onChange({
              kind: value?.kind ?? "llm",
              model_ref: currentRef,
              timeout_ms: Math.max(100, Math.min(30000, Number(event.target.value) || 2500)),
              thresholds: value?.thresholds ?? { ...DEFAULT_SYSTEM_ONE_THRESHOLDS },
            })
          }
        />
      </div>
    </div>
  );
}

export default function PermissionsSurface() {
  useTranslationUpdates();
  const app = useApp();
  const qc = useQueryClient();
  const toast = useToast();
  const models = useModels();

  const permQuery = useQuery({
    queryKey: ["permission-config", app.workspaceId],
    queryFn: () => api.get<PermissionConfigurationView>(ws("/v1/config/permission")),
  });

  const [draft, setDraft] = useState<PermissionConfiguration>({
    auto_evaluation: DEFAULT_AUTO_EVALUATION_CONFIG,
  });
  const [hydratedRevision, setHydratedRevision] = useState<number | null>(null);

  useEffect(() => {
    if (permQuery.data && hydratedRevision !== permQuery.data.revision) {
      setDraft(permQuery.data.config);
      setHydratedRevision(permQuery.data.revision);
    }
  }, [permQuery.data, hydratedRevision]);

  const modelChoices = useMemo(() => {
    const seen = new Set<string>();
    const list: Array<{ ref: string; label: string; kind: EvaluatorBackendKind }> = [];
    for (const opt of models.options) {
      const ref = modelRefForOption(opt);
      if (seen.has(ref)) continue;
      seen.add(ref);
      list.push({
        ref,
        label: opt.readiness === "ready" ? ref : `${ref} (${opt.readiness})`,
        kind: evaluatorKindForOption(opt),
      });
    }
    return list;
  }, [models.options]);

  const updateAuto = (patch: Partial<AutoEvaluationConfig>) => {
    setDraft((prev) => ({
      ...prev,
      auto_evaluation: {
        ...prev.auto_evaluation,
        ...patch,
      },
    }));
  };

  const validationErrors = useMemo(() => validatePermissionConfig(draft), [draft]);
  const isDirty = useMemo(() => {
    if (!permQuery.data) return false;
    return (
      JSON.stringify(sanitizePermissionConfigForWire(draft)) !==
      JSON.stringify(sanitizePermissionConfigForWire(permQuery.data.config))
    );
  }, [draft, permQuery.data]);

  const save = useMutation({
    mutationFn: () =>
      api.put<PermissionConfigurationView>(ws("/v1/config/permission"), {
        expected_revision: permQuery.data?.revision ?? 0,
        config: sanitizePermissionConfigForWire(draft),
      }),
    onSuccess: (saved) => {
      setDraft(saved.config);
      setHydratedRevision(saved.revision);
      toast.ok(uiText("Permission policy saved (revision {value0}).", { values: { value0: saved.revision } }));
      void qc.invalidateQueries({ queryKey: ["permission-config", app.workspaceId] });
      void qc.invalidateQueries({ queryKey: ["config-capabilities", app.workspaceId] });
    },
    onError: (err) => toast.err(err instanceof Error ? err : "error"),
  });

  if (permQuery.isLoading) {
    return <LoadingState label={uiText("Loading permission policy…")} />;
  }

  if (permQuery.error) {
    return <ApiProblemNotice error={permQuery.error} />;
  }

  const auto = draft.auto_evaluation;
  const capability = permQuery.data?.capability;
  const overrides = auto.session_overrides ?? {
    allowed_modes: [],
    allowed_evaluator_models: [],
    allow_on_error_override: true,
  };

  const selectTier = (mode: AutoEvaluationMode) => {
    const patch: Partial<AutoEvaluationConfig> = { mode };
    if (needsEvaluatorModel(mode) && !auto.primary && modelChoices.length > 0) {
      const preferred =
        mode === "system_one"
          ? modelChoices.find((c) => c.kind === "system_one")
          : modelChoices.find((c) => c.kind === "llm") ?? modelChoices[0];
      if (preferred) {
        patch.primary = {
          kind: mode === "system_one" ? "system_one" : mode === "llm" ? "llm" : preferred.kind,
          model_ref: preferred.ref,
          timeout_ms: 2500,
          thresholds: { ...DEFAULT_SYSTEM_ONE_THRESHOLDS },
        };
      }
    }
    updateAuto(patch);
  };

  return (
    <div style={{ paddingBottom: 40 }}>
      {/* Live Glass-Box Status Strip */}
      <Card>
        <div className="row" style={{ justifyContent: "space-between", alignItems: "center", gap: 12, flexWrap: "wrap" }}>
          <div className="row" style={{ gap: 8, alignItems: "center", flexWrap: "wrap" }}>
            <ShieldCheck size={18} aria-hidden="true" />
            <Pill tone={capabilityTone(capability?.auto_mode)}>
              {capabilityLabel(capability?.auto_mode)}
            </Pill>
            <Pill tone="neutral">
              {uiText("Revision {value0}", { values: { value0: permQuery.data?.revision ?? 0 } })}
            </Pill>
            <Pill tone="neutral">
              {uiText("{value0} guardrails", { values: { value0: auto.checks.length } })}
            </Pill>
            {isDirty ? <Pill tone="warn">{uiText("Unsaved changes")}</Pill> : null}
          </div>
          <div className="row" style={{ gap: 8 }}>
            <Button
              variant="ghost"
              disabled={!isDirty || save.isPending}
              onClick={() => {
                if (permQuery.data) setDraft(permQuery.data.config);
              }}
            >
              <RotateCcw size={14} aria-hidden="true" /> {uiText("Reset")}
            </Button>
            <Button
              variant="primary"
              disabled={!isDirty || validationErrors.length > 0 || save.isPending}
              onClick={() => save.mutate()}
            >
              <Save size={14} aria-hidden="true" />
              {save.isPending ? uiText("Saving…") : uiText("Save policy")}
            </Button>
          </div>
        </div>
        {capability?.reason ? (
          <InlineNotice tone="warning" icon={<TriangleAlert />} style={{ marginTop: 10 }}>
            <span>{capability.reason}</span>
          </InlineNotice>
        ) : null}
        {validationErrors.length > 0 ? (
          <InlineNotice tone="warning" icon={<TriangleAlert />} style={{ marginTop: 10 }}>
            <span>{validationErrors[0]}</span>
          </InlineNotice>
        ) : null}
        {save.error ? (
          <div style={{ marginTop: 10 }}>
            <ApiProblemNotice error={save.error} />
          </div>
        ) : null}
      </Card>

      {/* Evaluation Mode Tiers */}
      <Card style={{ marginTop: 16 }}>
        <h2 className="section-title">{uiText("Auto permission evaluation mode")}</h2>
        <p className="hint">
          {uiText("Applies to Agent tools whose permission policy is set to Auto. Explicit Allow and Ask policies stay respected, while hard guardrails can still narrow any allowed call.")}
        </p>

        <div
          style={{
            display: "grid",
            gridTemplateColumns: "repeat(auto-fit, minmax(220px, 1fr))",
            gap: 10,
            marginTop: 12,
          }}
        >
          {PERMISSION_MODE_TIERS.map((tier) => {
            const active = tier.modes.includes(auto.mode);
            return (
              <button
                key={tier.id}
                type="button"
                className="agent-config-card"
                onClick={() => selectTier(tier.defaultMode)}
                aria-pressed={active}
                style={{
                  textAlign: "left",
                  padding: 14,
                  cursor: "pointer",
                  borderColor: active ? "var(--accent)" : undefined,
                  display: "flex",
                  flexDirection: "column",
                  gap: 6,
                }}
              >
                <div className="row" style={{ justifyContent: "space-between", alignItems: "center", gap: 6 }}>
                  <strong style={{ fontSize: 14 }}>{uiText(tier.title)}</strong>
                  {active ? <CheckCircle2 size={15} aria-hidden="true" /> : null}
                </div>
                <div>
                  <Pill tone={active ? "ok" : "neutral"}>{uiText(tier.badge)}</Pill>
                </div>
                <span className="mut" style={{ fontSize: 12, lineHeight: 1.45 }}>
                  {uiText(tier.summary)}
                </span>
              </button>
            );
          })}
        </div>

        <div className="row" style={{ gap: 8, marginTop: 12, alignItems: "center", flexWrap: "wrap" }}>
          <span className="mut" style={{ fontSize: 12 }}>{uiText("Two-stage presets:")}</span>
          <Button
            variant="ghost"
            style={{ height: 26, fontSize: 12 }}
            onClick={() => {
              updateAuto(applyTwoStagePreset("claude_two_stage", auto, modelChoices));
              toast.ok(uiText("Applied Claude-Style Two-Stage preset (Hybrid + Input Probe + Action Trajectory)."));
            }}
          >
            {uiText("Claude-Style Two-Stage (Input Probe)")}
          </Button>
          <Button
            variant="ghost"
            style={{ height: 26, fontSize: 12 }}
            onClick={() => {
              updateAuto(applyTwoStagePreset("strict_stripped", auto, modelChoices));
              toast.ok(uiText("Applied Strict Stripped preset (Claude Code tool-output-stripped)."));
            }}
          >
            {uiText("Strict Stripped (Claude Code Style)")}
          </Button>
        </div>

        {(auto.mode === "llm" || auto.mode === "system_one") ? (
          <div className="row" style={{ gap: 10, marginTop: 12, alignItems: "center" }}>
            <span className="mut" style={{ fontSize: 12 }}>{uiText("Strict evaluator wire:")}</span>
            <Button
              variant={auto.mode === "llm" ? "primary" : "ghost"}
              style={{ height: 26, fontSize: 12 }}
              onClick={() => selectTier("llm")}
            >
              {uiText("Generative LLM (llm)")}
            </Button>
            <Button
              variant={auto.mode === "system_one" ? "primary" : "ghost"}
              style={{ height: 26, fontSize: 12 }}
              onClick={() => selectTier("system_one")}
            >
              {uiText("System One Classifier (system_one)")}
            </Button>
          </div>
        ) : null}

        {needsEvaluatorModel(auto.mode) ? (
          <>
            <EvaluatorSelector
              title={uiText("Primary evaluator model")}
              hint={uiText("Reviews non-fast-path tool calls with trust-separated context (primary user messages vs untrusted observations).")}
              value={auto.primary}
              required
              modelOptions={modelChoices}
              onChange={(next) => updateAuto({ primary: next })}
            />
            {auto.mode === "hybrid" ? (
              <EvaluatorSelector
                title={uiText("Escalation evaluator model (optional)")}
                hint={uiText("Called only when the primary evaluator lands in the uncertain gray zone without triggering an error or guardrail.")}
                value={auto.escalation}
                modelOptions={modelChoices}
                onChange={(next) => updateAuto({ escalation: next })}
              />
            ) : null}
          </>
        ) : null}

        <div className="row" style={{ gap: 12, marginTop: 14, flexWrap: "wrap", alignItems: "flex-end" }}>
          <label className="ui-field">
            <span>{uiText("Error fallback (fail-closed)")}</span>
            <select
              className="ui-input"
              value={auto.on_error}
              onChange={(event) => updateAuto({ on_error: event.target.value as AutoErrorFallback })}
            >
              <option value="indeterminate">{uiText("Ask human (indeterminate)")}</option>
              <option value="deny">{uiText("Deny immediately (strict)")}</option>
            </select>
          </label>
          <label className="ui-field">
            <span>{uiText("Redact sensitive arguments before model evaluation")}</span>
            <Switch
              checked={auto.context.redact_sensitive_args}
              onChange={(event) =>
                updateAuto({
                  context: { ...auto.context, redact_sensitive_args: event.target.checked },
                })
              }
            />
          </label>
        </div>

        <TextAreaField
          label={uiText("Organization guidance (optional)")}
          hint={uiText("Domain boundaries injected into every evaluator call (e.g. staging vs prod rules). Session guidance can only append after this.")}
          rows={3}
          placeholder={uiText("e.g. Never modify production databases or send external emails without explicit human approval.")}
          value={auto.guidance ?? ""}
          onChange={(event) => updateAuto({ guidance: event.target.value })}
        />

        <PermissionAdvancedTuning auto={auto} onPatch={updateAuto} />

        {/* Workspace Ceiling for Session Overrides */}
        <details className="advanced-tool-settings" style={{ marginTop: 12 }}>
          <summary>{uiText("Session-level override ceiling (PATCH /v1/awaken/sessions/{id}/permission)")}</summary>
          <p className="hint" style={{ marginTop: 6 }}>
            {uiText("Sessions can always narrow permissions (stricter mode, deny fallback, extra checks, appended guidance). Allowlist additional modes or evaluator models below if individual Sessions may select them.")}
          </p>
          <div className="ui-field" style={{ marginTop: 8 }}>
            <label>{uiText("Additional allowlisted Session modes")}</label>
            <div className="row" style={{ gap: 10, flexWrap: "wrap", marginTop: 4 }}>
              {ALL_MODES.map((m) => {
                const checked = (overrides.allowed_modes ?? []).includes(m);
                return (
                  <label key={m} className="row" style={{ gap: 6, alignItems: "center", fontSize: 13 }}>
                    <input
                      type="checkbox"
                      checked={checked}
                      onChange={(event) => {
                        const prev = overrides.allowed_modes ?? [];
                        const next = event.target.checked
                          ? [...prev, m]
                          : prev.filter((item) => item !== m);
                        updateAuto({ session_overrides: { ...overrides, allowed_modes: next } });
                      }}
                    />
                    <span className="mono">{m}</span>
                  </label>
                );
              })}
            </div>
          </div>

          <TextField
            label={uiText("Allowlisted Session evaluator models (comma-separated model_refs)")}
            hint={uiText("Catalog model_refs that Sessions may choose for primary/escalation overrides.")}
            mono
            placeholder="openai:gpt-4o-mini, anthropic:claude-haiku-4-5"
            value={(overrides.allowed_evaluator_models ?? []).join(", ")}
            onChange={(event) =>
              updateAuto({
                session_overrides: {
                  ...overrides,
                  allowed_evaluator_models: event.target.value
                    .split(",")
                    .map((v) => v.trim())
                    .filter(Boolean),
                },
              })
            }
          />

          <label className="ui-field" style={{ marginTop: 8 }}>
            <span>{uiText("Allow Sessions to switch fail-closed error fallback (indeterminate <-> deny)")}</span>
            <Switch
              checked={overrides.allow_on_error_override !== false}
              onChange={(event) =>
                updateAuto({
                  session_overrides: {
                    ...overrides,
                    allow_on_error_override: event.target.checked,
                  },
                })
              }
            />
          </label>
        </details>
      </Card>

      {/* Dual-Track Guardrail Checks */}
      <PermissionGuardrailsEditor
        checks={auto.checks}
        onChange={(checks) => updateAuto({ checks })}
      />

      {/* Zero-PII Probability Histograms */}
      <PermissionHistogramPanel thresholds={auto.primary?.thresholds} />

      {/* Live Dry-Run Policy Simulator */}
      <PermissionTestPlayground draft={draft} />
    </div>
  );
}
