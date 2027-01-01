// @formal surface requirement=runtime.permission.authority_never_widens
// @formal reason: Read-only capability banner surfacing the Workspace's live auto-permission mode
// @formal reason: alongside Agent tool selectors; does not alter runtime authority.
import { Link } from "react-router";
import { Info, ShieldCheck, TriangleAlert } from "@awaken/ui/icons";
import { InlineNotice } from "@awaken/ui/core";
import { text as uiText, useTranslationUpdates } from "../../i18n";
import { useApp } from "../../lib/app-state";
import type { PermissionCapabilityView } from "../../lib/api/types";

export default function AutoPermissionPostureNotice({
  capability,
  hasAutoTool,
}: {
  readonly capability: PermissionCapabilityView | undefined;
  readonly hasAutoTool: boolean;
}) {
  useTranslationUpdates();
  const app = useApp();
  if (!hasAutoTool || !capability) return null;

  const permissionsHref = `/w/${encodeURIComponent(app.workspaceId || "default")}/permissions`;

  if (capability.auto_mode === "model_backed") {
    return (
      <InlineNotice
        tone="info"
        icon={<ShieldCheck />}
        actions={<Link className="btn btn-ghost" to={permissionsHref}>{uiText("Configure Permissions")}</Link>}
        style={{ marginTop: 8 }}
      >
        <span>
          {uiText("Auto tools are evaluated by this Workspace's {value0} classifier.", {
            values: { value0: capability.evaluator_kind === "system_one" ? "System One" : "LLM" },
          })}
        </span>
      </InlineNotice>
    );
  }

  if (capability.auto_mode === "observing_only") {
    return (
      <InlineNotice
        tone="info"
        icon={<Info />}
        actions={<Link className="btn btn-ghost" to={permissionsHref}>{uiText("Enable Smart Auto")}</Link>}
        style={{ marginTop: 8 }}
      >
        <span>
          {uiText("Workspace Auto mode is currently Read-Only Safe Default (observing_only): read/search tools run automatically, while write/bash/MCP tools still ask for human confirmation.")}
        </span>
      </InlineNotice>
    );
  }

  return (
    <InlineNotice
      tone="warning"
      icon={<TriangleAlert />}
      actions={<Link className="btn btn-ghost" to={permissionsHref}>{uiText("Review Permissions")}</Link>}
      style={{ marginTop: 8 }}
    >
      <span>
        {capability.reason ?? uiText("Auto permission evaluation is currently unavailable for this Workspace; calls fall back fail-closed.")}
      </span>
    </InlineNotice>
  );
}
