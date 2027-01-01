// @formal surface requirement=runtime.capabilities.capability_floor
// @formal reason: Settings projects the existing host runtime capability source.
import { Button, Card, Skeleton } from "@awaken/ui/core";
import { ArrowRight } from "@awaken/ui/icons";
import { text as uiText, textForLocale, useTranslationUpdates } from "../i18n";
import { useApp } from "../lib/app-state";
import { useCapabilities } from "../lib/useCapabilities";
import { runtimeStatus } from "../lib/readiness";
import { formatTime } from "../lib/format";
import type { RuntimeCap } from "../lib/api/types";
import { Pill } from "../components/ui";

export default function RuntimeConnections() {
  useTranslationUpdates();
  const app = useApp();
  const runtimeCapabilities = useCapabilities();
  const runtimeFeatureLabel = (value: "supported" | "conditional" | "unavailable", locale: typeof app.locale) =>
    textForLocale(locale, value === "supported" ? "Supported" : value === "conditional" ? "Conditional" : "Unavailable");
  return (
      <Card>
        <div className="row" style={{ justifyContent: "space-between", alignItems: "baseline", flexWrap: "wrap" }}>
          <h2>{uiText("Agent runtimes & harnesses")}</h2>
          <div className="row">
            {runtimeCapabilities.dataUpdatedAt > 0 && <span className="mut" style={{ fontSize: 11 }}>{uiText("Last checked")} {formatTime(runtimeCapabilities.dataUpdatedAt, app.locale)}</span>}
            <Button variant="ghost" disabled={runtimeCapabilities.isFetching} onClick={() => void runtimeCapabilities.refetch()}>
              {(runtimeCapabilities.isFetching ? uiText("Checking…") : uiText("Refresh status"))}
            </Button>
          </div>
        </div>
        <p className="hint">{uiText("Runtime capability is separate from model API compatibility. ACP rows report installation, login, version, executable state, and Awaken feature support.")}</p>
        {(runtimeCapabilities.isPending ? (
          <div aria-label={uiText("Loading Agent runtimes")}><Skeleton height={96} /></div>
        ) : (runtimeCapabilities.isError ? (
          <div className="runtime-status-empty">
            <div className="empty-state error-text" role="alert">{uiText("Runtime status could not load. Agent execution compatibility cannot be verified yet.")}</div>
            <Button variant="ghost" onClick={() => void runtimeCapabilities.refetch()}>{uiText("Retry status check")}</Button>
          </div>
        ) : ((runtimeCapabilities.data?.runtimes ?? []).length === 0 ? (
          <div className="empty-state">{uiText("No Agent runtimes were reported by this deployment.")}</div>
        ) : (
        <div className="runtime-status-list">
          {(runtimeCapabilities.data?.runtimes ?? []).map((runtime: RuntimeCap) => {
            const status = runtime.kind === "native" ? "ready" : runtimeStatus(runtime);
            return (
              <article className="runtime-status-card" key={runtime.id}>
                <div className="runtime-status-main">
                  <div className="runtime-status-title">
                    <span className={`runtime-status-dot is-${status}`} aria-hidden="true" />
                    <strong>{runtime.label}</strong>
                    <Pill tone={runtime.kind === "native" ? "neutral" : "ok"}>{(runtime.kind === "native" ? uiText("Native Awaken") : uiText("ACP"))}</Pill>
                  </div>
                  <div className="mut mono">{runtime.id}{(runtime.local?.version ? uiText(" · {value0}", { values: { value0: runtime.local.version } }) : "")}</div>
                  {runtime.local?.remediation && status !== "ready" && (
                    <div className="runtime-remediation"><ArrowRight /><small>{runtime.local.remediation}</small></div>
                  )}
                </div>
                <div className="runtime-status-badges" aria-label={uiText("{value0} status", { values: { value0: runtime.label } })}>
                  <Pill tone={status === "ready" ? "ok" : "warn"}>
                    {(status === "ready" ? uiText("Executable") : (status === "login_required" ? uiText("Login required") : uiText("Not available")))}
                  </Pill>
                  {runtime.kind === "acp" && runtime.features?.awaken_tool_bridge && (
                    <Pill tone={runtime.features.awaken_tool_bridge === "supported" ? "ok" : "warn"}>
                      {(runtime.features.awaken_tool_bridge === "supported" ? uiText("Awaken tools ready") : (runtime.features.awaken_tool_bridge === "conditional" ? uiText("Tool bridge unverified") : uiText("Awaken tools unavailable")))}
                    </Pill>
                  )}
                </div>
                {runtime.features && (
                  <div className="runtime-feature-strip">
                    {([
                      [uiText("Session"), runtime.features.environment_session],
                      [uiText("Working directory"), runtime.features.working_directory],
                      [uiText("State machine"), runtime.features.state_machine],
                      [uiText("Provider tools"), runtime.features.provider_server_tools],
                    ] as const).map(([label, value]) => (
                      <span key={label}>{label} <Pill tone={value === "supported" ? "ok" : value === "conditional" ? "warn" : "neutral"}>{runtimeFeatureLabel(value, app.locale)}</Pill></span>
                    ))}
                  </div>
                )}
              </article>
            );
          })}
        </div>
        ))))}
      </Card>
  );
}
