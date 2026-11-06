// @formal surface requirement=product.admin_console.console_workflows
// @formal reason: Global Workspace, route, storage, and capability state is a central console workflow
// @formal reason: boundary.
// App-level presentation state. Workspace is a route/credential scope, not a
// client-authored aggregate: without a server registry the local console exposes
// exactly the configured scope and never invents a parallel roster.

import { createContext, useContext, useMemo, useState } from "react";
import type { ReactNode } from "react";
import { workspaceFromPath } from "./api/client";
import { AgentsI18nProvider, textForLocale, useAgentsI18n, type AgentsLocale } from "../i18n";

export type Locale = AgentsLocale;

/** The default scope: addresses the flat `/v1/…` surface (DEFAULT_SCOPE). */
export const DEFAULT_WS = "default";

/** Human presentation for an opaque Workspace coordinate. Hosted personal
 * scopes must not leak account-length identifiers into product chrome. */
export function workspaceLabel(id: string, locale: AgentsLocale = "en"): string {
  if (!id || id === DEFAULT_WS) return textForLocale(locale, "Default Workspace");
  if (id.startsWith("awaken:personal:")) return textForLocale(locale, "Personal Workspace");
  if (/^(workspace|wrkspc)_local_/i.test(id)) return textForLocale(locale, "Local Workspace");
  const value = id.replace(/^(workspace|wrkspc|ws)[_:-]/i, "");
  if (value.length > 32 || (/^[a-f\d-]+$/i.test(value) && value.length >= 20)) return textForLocale(locale, "Workspace");
  const name = value.split(/[-_:]+/).filter(Boolean)
    .map((part) => part.charAt(0).toUpperCase() + part.slice(1)).join(" ");
  if (!name) return textForLocale(locale, "Default Workspace");
  return /workspace/i.test(name) ? name : textForLocale(locale, "{value0} Workspace", { values: { value0: name } });
}

interface AppState {
  /** The active workspace (tenancy scope). `DEFAULT_WS` = the flat default scope. */
  workspaceId: string;
  workspaceName: string;
  organizationName: string;
  userName: string;
  principalScopeKey?: string;
  setWorkspaceId: (id: string) => void;
  setIdentityPresentation: (value: { workspaceName?: string; organizationName?: string; userName?: string; principalScopeKey?: string }) => void;
  locale: Locale;
  setLocale: (locale: Locale) => void;
}

const Ctx = createContext<AppState | null>(null);

export function useApp(): AppState {
  const v = useContext(Ctx);
  if (!v) throw new Error("useApp outside provider");
  return v;
}

export function AppProvider({ children }: { children: ReactNode }) {
  return <AgentsI18nProvider><AppStateProvider>{children}</AppStateProvider></AgentsI18nProvider>;
}

function AppStateProvider({ children }: { children: ReactNode }) {
  const i18n = useAgentsI18n();
  const [workspaceId, setWorkspaceIdState] = useState(
    () => workspaceFromPath(globalThis.location?.pathname ?? "") || DEFAULT_WS,
  );
  const [identityPresentation, setIdentityPresentation] = useState({
    workspaceName: "",
    organizationName: "",
    userName: "",
    principalScopeKey: undefined as string | undefined,
  });
  const value: AppState = useMemo(
    () => ({
      workspaceId,
      workspaceName: identityPresentation.workspaceName || workspaceLabel(workspaceId, i18n.locale),
      organizationName: identityPresentation.organizationName || textForLocale(i18n.locale, "Local Organization"),
      userName: identityPresentation.userName || textForLocale(i18n.locale, "Local operator"),
      principalScopeKey: identityPresentation.principalScopeKey,
      setWorkspaceId: setWorkspaceIdState,
      setIdentityPresentation: (next) => setIdentityPresentation((current) => ({ ...current, ...next })),
      locale: i18n.locale,
      setLocale: i18n.setLocale,
    }),
    // eslint-disable-next-line react-hooks/exhaustive-deps
    [workspaceId, i18n.locale, i18n.setLocale, identityPresentation],
  );
  return <Ctx.Provider value={value}>{children}</Ctx.Provider>;
}
