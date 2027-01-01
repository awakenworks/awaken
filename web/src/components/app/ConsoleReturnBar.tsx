// @formal surface requirement=product.admin_console.console_workflows
// @formal reason: Projects validated same-workspace return links from URL search params; no server authority.
import { ContextReturnBar } from "@awaken/ui/workbench";
import { Link, useLocation } from "react-router";
import { text as uiText, useTranslationUpdates } from "../../i18n";
import { DEFAULT_WS, useApp } from "../../lib/app-state";

export interface ReturnOrigin {
  readonly href: string;
  readonly label: string;
}

/**
 * Resolve a safe, workspace-scoped return destination from the `?from=` query param.
 * Unknown or malformed values return null so arbitrary/external URLs can never be injected.
 */
export function resolveReturnOrigin(
  fromParam: string | null | undefined,
  workspaceId: string,
  pathname: string,
): ReturnOrigin | null {
  const raw = fromParam?.trim();
  if (!raw) return null;
  // Session detail already owns its dedicated QuickstartIntegrateNotice for ?from=quickstart.
  if (raw === "quickstart" && /^\/w\/[^/]+\/sessions\/[^/]+$/.test(pathname)) return null;

  const ws = encodeURIComponent(workspaceId || DEFAULT_WS);
  if (raw === "overview") return { href: `/w/${ws}/overview`, label: uiText("Overview") };
  if (raw === "agents") return { href: `/w/${ws}/agents`, label: "Agents" };
  if (raw === "sessions") return { href: `/w/${ws}/sessions`, label: uiText("Sessions") };
  if (raw === "models") return { href: `/w/${ws}/models`, label: uiText("Models") };
  if (raw === "protocols") return { href: `/w/${ws}/protocols`, label: uiText("Developer integrations") };

  if (raw.startsWith("session:")) {
    const sid = raw.slice("session:".length).trim();
    if (!sid || sid.includes("/") || sid.includes("..")) return null;
    return { href: `/w/${ws}/sessions/${encodeURIComponent(sid)}`, label: uiText("Session") };
  }
  if (raw.startsWith("agent:")) {
    const agentId = raw.slice("agent:".length).trim();
    if (!agentId || agentId.includes("/") || agentId.includes("..")) return null;
    return { href: `/w/${ws}/agents/${encodeURIComponent(agentId)}`, label: "Agent" };
  }
  return null;
}

export default function ConsoleReturnBar() {
  useTranslationUpdates();
  const app = useApp();
  const location = useLocation();
  const params = new URLSearchParams(location.search);
  const origin = resolveReturnOrigin(params.get("from"), app.workspaceId, location.pathname);
  if (!origin) return null;

  return (
    <ContextReturnBar
      className="console-return-bar"
      returnHref={origin.href}
      returnLabel={uiText("Return to {value0}", { values: { value0: origin.label } })}
      renderLink={({ href, className, children }) => (
        <Link to={href} className={className} data-size="sm" data-variant="ghost">
          {children}
        </Link>
      )}
      labels={{
        regionLabel: uiText("Active context"),
        backAction: uiText("Back"),
        clearAction: uiText("Clear filter"),
      }}
    />
  );
}
