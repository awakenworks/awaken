// @formal surface requirement=runtime.capabilities.capability_floor
// @formal reason: The support matrix projects Native or ACP capability expectations; browser presentation
// @formal reason: cannot attest the executable Runtime floor.
import { text as uiText, useTranslationUpdates } from "../../i18n";
import { Check, TriangleAlert } from "@awaken/ui/icons";
import { Button, InlineNotice } from "@awaken/ui/core";
import type { AgentConfig, RuntimeCap } from "../../lib/api/types";
import { isAcpModelSelection } from "../../lib/agent-model-selection";
import {
  runtimeCapabilitySupport,
  type RuntimeSupport as Support,
} from "../../lib/agent-runtime-capabilities";
import { useApp } from "../../lib/app-state";
import { formatTime } from "../../lib/format";
import { protocolHelpPath } from "../../lib/navigation/paths";
import { Link } from "react-router";
import { Pill } from "../ui";

interface SupportRow {
  capability: string;
  support: Support;
  detail: string;
}

export default function RuntimeCapabilitySummary({
  model,
  runtime,
  updatedAt,
  onRefresh,
}: {
  model: AgentConfig["model"];
  runtime?: RuntimeCap;
  updatedAt?: number;
  onRefresh?: () => void;
}) {
  useTranslationUpdates();
  const app = useApp();
  const acp = isAcpModelSelection(model);
  const support = runtimeCapabilitySupport(acp, runtime?.features);
  const rows: SupportRow[] = [
    {
      capability: uiText("Environment and durable Session"),
      support: support.environment_session,
      detail: uiText("Environment isolation, files, event history, recovery, Trace, approvals, and Deployments remain owned by Awaken."),
    },
    {
      capability: uiText("Skills, Memory, and compaction"),
      support: support.context,
      detail: acp
        ? uiText("Awaken projects prepared context into the external harness and keeps the durable source outside it.")
        : uiText("The Native runtime applies these capabilities directly inside the Session lifecycle."),
    },
    {
      capability: uiText("Tools, ToolSets, and MCP"),
      support: support.tools_mcp,
      detail: acp
        ? uiText("Awaken policies still apply. Host tool export and authenticated MCP also require support from the selected Harness and Environment.")
        : uiText("Native tools, ToolSet policies, Custom Tools, and MCP use the Runtime's direct execution path."),
    },
    {
      capability: uiText("State machine and tool concurrency"),
      support: support.state_concurrency,
      detail: acp
        ? uiText("State-machine configuration is unavailable because the external Harness owns the model/tool loop. Awaken still enforces concurrency on tools it executes.")
        : uiText("The Native runtime applies the configured transitions, guards, and concurrency limits directly."),
    },
    {
      capability: uiText("Background tool execution"),
      support: support.background_tools,
      detail: acp
        ? uiText("This currently requires the Native process so it can retain an identity-bound prepared executor.")
        : uiText("Configure an allowlist of existing tools. Their ToolSet permission, concurrency, recovery, and resource policies still apply."),
    },
  ];

  const supportLabel = (support: Support) => support === "supported"
    ? uiText("Supported")
    : support === "conditional"
      ? uiText("Conditional")
      : uiText("Unavailable");
  const supportTone = (support: Support) => support === "supported"
    ? "ok" as const
    : support === "conditional"
      ? "warn" as const
      : "neutral" as const;
  const negotiated = runtime?.local?.negotiated;
  const supportedCount = rows.filter((row) => row.support === "supported").length;
  const unavailableCount = rows.filter((row) => row.support === "unavailable").length;
  const conditionalCount = rows.filter((row) => row.support === "conditional").length;
  const bridgeReady = support.tools_mcp === "supported";

  return (
    <section className="runtime-capability-panel" aria-label={uiText("Runtime capability support")}>
      <div className={`runtime-capability-overview ${acp && !bridgeReady ? "is-warning" : "is-ready"}`}>
        <span className="runtime-capability-icon" aria-hidden="true">{(acp && !bridgeReady ? <TriangleAlert /> : <Check />)}</span>
        <span>
          <strong>{(acp ? (bridgeReady ? uiText("{value0} is ready for governed Awaken tools", { values: { value0: runtime?.label ?? "ACP" } }) : uiText("{value0} needs a verified tool bridge", { values: { value0: runtime?.label ?? "ACP" } })) : uiText("Native Awaken provides the complete execution path"))}</strong>
          <span>{uiText("{value0} supported{value1}{value2}", { values: { value0: supportedCount, value1: conditionalCount ? ` · ${conditionalCount} conditional` : "", value2: unavailableCount ? ` · ${unavailableCount} unavailable` : "" } })}</span>
        </span>
      </div>
      <details className="runtime-capability-summary">
      <summary>
        <span>
          <strong>{uiText("Capability support")}</strong>
          <span className="mut"> · {runtime?.label ?? uiText("Native Awaken")}</span>
        </span>
        <span className="mut runtime-capability-toggle">{uiText("View matrix")}</span>
      </summary>
      <div className="runtime-capability-grid">
        {rows.map((row) => (
          <div className="runtime-capability-row" key={row.capability}>
            <div>
              <strong>{row.capability}</strong>
              <p>{row.detail}</p>
            </div>
            <Pill tone={supportTone(row.support)}>{supportLabel(row.support)}</Pill>
          </div>
        ))}
      </div>
      </details>
      {acp && runtime?.local?.remediation && (
        <InlineNotice tone="warning" icon={<TriangleAlert />}>
          <span>{runtime.local.remediation}</span>
        </InlineNotice>
      )}
      {acp && !bridgeReady && (
        <InlineNotice tone="warning" icon={<TriangleAlert />} role="alert">
          <span>{(negotiated ? uiText("This Harness did not negotiate a compatible MCP transport. Awaken read, write, Memory, Skill, and host Web tools will not be available. Choose another ready Runtime or repair the Harness before publishing.") : uiText("Tool transport has not been verified yet. Refresh the Harness probe before publishing an Agent that uses Awaken tools."))}</span>
        </InlineNotice>
      )}
      {acp && (
        <div className="runtime-capability-actions">
          {(updatedAt ? <span className="mut">{uiText("Last checked")} {formatTime(updatedAt, app.locale)}</span> : null)}
          {onRefresh && <Button variant="ghost" onClick={onRefresh}>{uiText("Refresh status")}</Button>}
          <Link className="ui-button" data-variant="ghost" to={protocolHelpPath(app.workspaceId, "acp")}>{uiText("Open ACP setup")}</Link>
        </div>
      )}
    </section>
  );
}
