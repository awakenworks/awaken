// @formal surface requirement=analytics.observability.projection_only
// @formal reason: Workspace /v1/config/telemetry narrowing authoring surface enforcing optimistic CAS
// @formal reason: revision and deployment ceiling display; backend enforces monotonic narrowing fail-closed.
import { useEffect, useState } from "react";
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { ArrowRight, CheckCircle2, EyeOff, Lock, RotateCcw, Save } from "@awaken/ui/icons";
import { Button, Card, InlineNotice, LoadingState } from "@awaken/ui/core";
import { text as uiText, useTranslationUpdates } from "../i18n";
import { api, ws } from "../lib/api/client";
import { useApp } from "../lib/app-state";
import ApiProblemNotice from "../components/app/ApiProblemNotice";
import { Pill, useToast } from "../components/ui";
import {
  CONTENT_CAPTURE_OPTIONS,
  effectiveCaptureLevel,
  isCaptureAllowedUnderCeiling,
  type ContentCapture,
  type TelemetryConfigurationView,
} from "../lib/telemetry-policy";

function captureTone(level: ContentCapture): "ok" | "info" | "warn" {
  if (level === "off") return "ok";
  if (level === "structured") return "info";
  return "warn";
}

function captureLabel(level: ContentCapture): string {
  if (level === "off") return uiText("Off");
  if (level === "structured") return uiText("Structured");
  return uiText("Full (Redacted)");
}

export default function TelemetrySurface() {
  useTranslationUpdates();
  const app = useApp();
  const qc = useQueryClient();
  const toast = useToast();

  const query = useQuery({
    queryKey: ["telemetry-policy", app.workspaceId],
    queryFn: () => api.get<TelemetryConfigurationView>(ws("/v1/config/telemetry")),
  });

  const [selected, setSelected] = useState<ContentCapture | null>(null);
  const [hydratedRev, setHydratedRev] = useState<number | null>(null);

  useEffect(() => {
    if (query.data && hydratedRev !== query.data.revision) {
      setSelected(query.data.content_capture);
      setHydratedRev(query.data.revision);
    }
  }, [query.data, hydratedRev]);

  const save = useMutation({
    mutationFn: (nextLevel: ContentCapture | null) =>
      api.put<TelemetryConfigurationView>(ws("/v1/config/telemetry"), {
        expected_revision: query.data?.revision ?? 0,
        content_capture: nextLevel,
      }),
    onSuccess: (saved) => {
      setSelected(saved.content_capture);
      setHydratedRev(saved.revision);
      toast.ok(
        uiText("Telemetry policy saved (effective: {value0}, revision {value1}).", {
          values: { value0: saved.effective, value1: saved.revision },
        }),
      );
      void qc.invalidateQueries({ queryKey: ["telemetry-policy", app.workspaceId] });
    },
    onError: (err) => toast.err(err instanceof Error ? err : "error"),
  });

  if (query.isLoading) {
    return <LoadingState label={uiText("Loading telemetry policy…")} />;
  }

  if (query.error || !query.data) {
    return <ApiProblemNotice error={query.error} />;
  }

  const ceiling = query.data.ceiling;
  const isDirty = selected !== query.data.content_capture;
  const previewEffective = effectiveCaptureLevel(selected, ceiling);
  const validSelection = selected == null || isCaptureAllowedUnderCeiling(selected, ceiling);

  return (
    <div style={{ paddingBottom: 40 }}>
      {/* Glass-Box Lattice Composition Chain */}
      <Card>
        <div className="row" style={{ justifyContent: "space-between", alignItems: "center", gap: 12, flexWrap: "wrap" }}>
          <div className="row" style={{ gap: 8, alignItems: "center", flexWrap: "wrap" }}>
            <EyeOff size={18} aria-hidden="true" />
            <Pill tone="neutral">
              {uiText("Deployment ceiling")}: {captureLabel(ceiling)}
            </Pill>
            <ArrowRight size={14} aria-hidden="true" />
            <Pill tone="neutral">
              {uiText("Workspace")}: {selected ? captureLabel(selected) : uiText("Inherit ceiling")}
            </Pill>
            <ArrowRight size={14} aria-hidden="true" />
            <Pill tone={captureTone(previewEffective)}>
              {uiText("Effective")}: {captureLabel(previewEffective)}
            </Pill>
            <Pill tone="neutral">
              {uiText("Revision {value0}", { values: { value0: query.data.revision } })}
            </Pill>
            {isDirty ? <Pill tone="warn">{uiText("Unsaved changes")}</Pill> : null}
          </div>
          <div className="row" style={{ gap: 8 }}>
            <Button
              variant="ghost"
              disabled={!isDirty || save.isPending}
              onClick={() => setSelected(query.data.content_capture)}
            >
              <RotateCcw size={14} aria-hidden="true" /> {uiText("Reset")}
            </Button>
            <Button
              variant="primary"
              disabled={!isDirty || !validSelection || save.isPending}
              onClick={() => save.mutate(selected)}
            >
              <Save size={14} aria-hidden="true" />
              {save.isPending ? uiText("Saving…") : uiText("Save policy")}
            </Button>
          </div>
        </div>
        {save.error ? (
          <div style={{ marginTop: 10 }}>
            <ApiProblemNotice error={save.error} />
          </div>
        ) : null}
      </Card>

      {/* Level Selector */}
      <Card style={{ marginTop: 16 }}>
        <div className="row" style={{ justifyContent: "space-between", alignItems: "flex-start", gap: 12, flexWrap: "wrap" }}>
          <div>
            <h2 className="section-title">{uiText("Content capture level")}</h2>
            <p className="hint">
              {uiText("Monotonic privacy lattice (Off < Structured < Full). A Workspace may tighten below the deployment ceiling, never widen above it. Agent, Session, and user consent layers may narrow further.")}
            </p>
          </div>
          <Button
            variant={selected === null ? "primary" : "ghost"}
            onClick={() => setSelected(null)}
          >
            {uiText("Inherit deployment ceiling ({value0})", { values: { value0: captureLabel(ceiling) } })}
          </Button>
        </div>

        <div
          style={{
            display: "grid",
            gridTemplateColumns: "repeat(auto-fit, minmax(240px, 1fr))",
            gap: 12,
            marginTop: 14,
          }}
        >
          {CONTENT_CAPTURE_OPTIONS.map((opt) => {
            const allowed = isCaptureAllowedUnderCeiling(opt.level, ceiling);
            const isExplicit = selected === opt.level;
            const isInheritedEffective = selected === null && ceiling === opt.level;
            const highlighted = isExplicit || isInheritedEffective;

            return (
              <button
                key={opt.level}
                type="button"
                disabled={!allowed}
                aria-pressed={highlighted}
                className="agent-config-card"
                onClick={() => setSelected(opt.level)}
                style={{
                  textAlign: "left",
                  padding: 14,
                  cursor: allowed ? "pointer" : "not-allowed",
                  opacity: allowed ? 1 : 0.55,
                  borderColor: highlighted ? "var(--accent)" : undefined,
                  display: "flex",
                  flexDirection: "column",
                  gap: 8,
                }}
              >
                <div className="row" style={{ justifyContent: "space-between", alignItems: "center", gap: 6 }}>
                  <strong style={{ fontSize: 14 }}>{uiText(opt.title)}</strong>
                  {!allowed ? (
                    <Lock size={14} aria-hidden="true" />
                  ) : highlighted ? (
                    <CheckCircle2 size={15} aria-hidden="true" />
                  ) : null}
                </div>
                <div className="row" style={{ gap: 6, flexWrap: "wrap" }}>
                  <Pill tone={allowed ? captureTone(opt.level) : "neutral"}>
                    {uiText(opt.badge)}
                  </Pill>
                  {isInheritedEffective ? <Pill tone="info">{uiText("Inherited")}</Pill> : null}
                  {!allowed ? <Pill tone="warn">{uiText("Above deployment ceiling")}</Pill> : null}
                </div>
                <div style={{ fontSize: 12, lineHeight: 1.45 }}>
                  <div>
                    <strong>{uiText("Recorded")}:</strong>{" "}
                    <span className="mut">{uiText(opt.recorded)}</span>
                  </div>
                  <div style={{ marginTop: 4 }}>
                    <strong>{uiText("Omitted")}:</strong>{" "}
                    <span className="mut">{uiText(opt.omitted)}</span>
                  </div>
                </div>
              </button>
            );
          })}
        </div>

        <InlineNotice tone="info" style={{ marginTop: 14 }}>
          <span>
            {uiText("Changes take effect on subsequent Runs via CAS revision tracking. Existing persisted spans or artifacts are not rewritten retroactively.")}
          </span>
        </InlineNotice>
      </Card>
    </div>
  );
}
