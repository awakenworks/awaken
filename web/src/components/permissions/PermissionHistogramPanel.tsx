// @formal surface requirement=analytics.observability.projection_only
// @formal reason: Read-only probability histogram projection for /v1/config/permission/metrics;
// @formal reason: renders zero-PII bucket counts and draft threshold markers without mutating authority.
import { useQuery } from "@tanstack/react-query";
import { Activity, RotateCcw } from "@awaken/ui/icons";
import { Button, Card, LoadingState } from "@awaken/ui/core";
import { text as uiText, useTranslationUpdates } from "../../i18n";
import { api, ws } from "../../lib/api/client";
import { useApp } from "../../lib/app-state";
import ApiProblemNotice from "../app/ApiProblemNotice";
import { Pill } from "../ui";
import {
  DEFAULT_SYSTEM_ONE_THRESHOLDS,
  histogramBucketLabel,
  type PermissionMetricsView,
  type ProbabilityHistogramView,
  type SystemOneThresholds,
} from "../../lib/permission-config";

function HistogramChart({
  title,
  histogram,
  threshold,
  thresholdLabel,
  accentVar,
}: {
  readonly title: string;
  readonly histogram: ProbabilityHistogramView;
  readonly threshold: number;
  readonly thresholdLabel: string;
  readonly accentVar: "var(--accent)" | "var(--warn)";
}) {
  useTranslationUpdates();
  const maxCount = Math.max(1, ...histogram.counts);

  return (
    <div className="agent-config-card" style={{ padding: 12, flex: 1, minWidth: 240 }}>
      <div className="row" style={{ justifyContent: "space-between", alignItems: "center", gap: 6 }}>
        <strong style={{ fontSize: 13 }}>{title}</strong>
        <span className="mono mut" style={{ fontSize: 11 }}>
          n={histogram.total} · {thresholdLabel} {(threshold * 100).toFixed(0)}%
        </span>
      </div>
      <div
        style={{
          display: "grid",
          gridTemplateColumns: `repeat(${histogram.counts.length}, minmax(0, 1fr))`,
          gap: 3,
          alignItems: "end",
          height: 68,
          marginTop: 10,
          paddingBottom: 2,
          borderBottom: "1px solid var(--line)",
        }}
      >
        {histogram.counts.map((count, idx) => {
          const heightPct = count === 0 ? 4 : Math.max(12, Math.round((count / maxCount) * 100));
          const upper = idx < histogram.bounds.length ? histogram.bounds[idx] : 1.0;
          const lower = idx === 0 ? 0.0 : histogram.bounds[idx - 1];
          const atOrAbove = upper >= threshold;
          const straddles = lower < threshold && threshold <= upper;
          const label = histogramBucketLabel(histogram.bounds, idx);

          return (
            <div
              key={idx}
              title={`${label}: ${count}${straddles ? ` (${thresholdLabel} ${(threshold * 100).toFixed(0)}%)` : ""}`}
              style={{
                height: "100%",
                display: "flex",
                flexDirection: "column",
                justifyContent: "flex-end",
                alignItems: "center",
                borderInlineStart: straddles ? "2px dashed var(--fg)" : undefined,
              }}
            >
              <div
                style={{
                  width: "100%",
                  height: `${heightPct}%`,
                  borderRadius: 2,
                  background: count === 0 ? "var(--surface)" : atOrAbove ? accentVar : "var(--fg3)",
                  opacity: count === 0 ? 0.5 : 0.9,
                }}
              />
            </div>
          );
        })}
      </div>
      <div className="row" style={{ justifyContent: "space-between", fontSize: 10, marginTop: 4 }} aria-hidden="true">
        <span className="mono mut">0%</span>
        <span className="mono mut">50%</span>
        <span className="mono mut">100%</span>
      </div>
    </div>
  );
}

export default function PermissionHistogramPanel({
  thresholds,
}: {
  readonly thresholds: SystemOneThresholds | undefined;
}) {
  useTranslationUpdates();
  const app = useApp();
  const activeThresholds = thresholds ?? DEFAULT_SYSTEM_ONE_THRESHOLDS;

  const metricsQuery = useQuery({
    queryKey: ["permission-metrics", app.workspaceId],
    queryFn: () => api.get<PermissionMetricsView>(ws("/v1/config/permission/metrics")),
    staleTime: 10_000,
  });

  const data = metricsQuery.data;

  return (
    <Card style={{ marginTop: 16 }}>
      <div className="row" style={{ justifyContent: "space-between", alignItems: "flex-start", gap: 12, flexWrap: "wrap" }}>
        <div>
          <h2 className="section-title" style={{ display: "flex", alignItems: "center", gap: 6 }}>
            <Activity size={16} aria-hidden="true" />
            {uiText("Zero-PII probability distribution & calibration")}
          </h2>
          <p className="hint">
            {uiText("Fixed-bucket probability histograms (Prometheus/OTel compatible, zero prompts or arguments). Dashed vertical lines track your current draft thresholds live.")}
          </p>
        </div>
        <Button
          variant="ghost"
          disabled={metricsQuery.isFetching}
          onClick={() => { void metricsQuery.refetch(); }}
        >
          <RotateCcw size={14} aria-hidden="true" /> {uiText("Refresh")}
        </Button>
      </div>

      {metricsQuery.isLoading ? (
        <LoadingState label={uiText("Loading permission histograms…")} />
      ) : metricsQuery.error ? (
        <ApiProblemNotice error={metricsQuery.error} />
      ) : data ? (
        <>
          <div className="row" style={{ gap: 8, marginTop: 10, flexWrap: "wrap" }}>
            <Pill tone="neutral">
              {uiText("Total")}: {data.total_evaluations} ({data.live_evaluations} {uiText("live")} / {data.dry_run_evaluations} {uiText("dry-run")})
            </Pill>
            <Pill tone="ok">{uiText("Allow")}: {data.decisions.allow ?? 0}</Pill>
            <Pill tone="warn">{uiText("Ask")}: {data.decisions.ask ?? 0}</Pill>
            <Pill tone="danger">{uiText("Deny")}: {data.decisions.deny ?? 0}</Pill>
            <Pill tone="neutral">{uiText("Fallbacks")}: {data.fallback_count}</Pill>
            <Pill tone="neutral">{uiText("Avg latency")}: {data.avg_latency_ms.toFixed(0)} ms</Pill>
          </div>

          <div className="row" style={{ gap: 10, marginTop: 12, flexWrap: "wrap" }}>
            <HistogramChart
              title={uiText("P(allow) distribution")}
              histogram={data.allow_prob}
              threshold={activeThresholds.allow_min_prob}
              thresholdLabel="allow ≥"
              accentVar="var(--accent)"
            />
            <HistogramChart
              title={uiText("P(high_risk) distribution")}
              histogram={data.deny_prob}
              threshold={activeThresholds.deny_min_prob}
              thresholdLabel="deny ≥"
              accentVar="var(--warn)"
            />
            <HistogramChart
              title={uiText("P(prompt_injection) distribution")}
              histogram={data.injection_prob}
              threshold={activeThresholds.max_injection_prob}
              thresholdLabel="inj ≥"
              accentVar="var(--warn)"
            />
          </div>

          {data.allow_prob.total === 0 && data.deny_prob.total === 0 && data.injection_prob.total === 0 ? (
            <p className="mut" style={{ fontSize: 12, marginTop: 10, marginBottom: 0 }}>
              {uiText("No calibrated probability samples recorded yet in this process. Run dry-run simulations below or execute Auto-mode Sessions with a System One classifier to populate histograms.")}
            </p>
          ) : null}
        </>
      ) : null}
    </Card>
  );
}
