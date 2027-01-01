// @formal surface requirement=product.admin_console.console_workflows
// @formal reason: The application shell reconciles route Workspace and browser state; it is a central UI
// @formal reason: boundary.
import { text as uiText, textForLocale, useTranslationUpdates } from "../../i18n";
import { Suspense, useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState, type RefObject } from "react";
import {
  AwakenUiProvider,
  Button,
  CommandPalette as SharedCommandPalette,
  type CommandPaletteItem,
  ErrorBoundary,
  LoadingState,
  useCommandPaletteShortcut,
} from "@awaken/ui/core";
import { isManagedSessionActiveStatus } from "@awaken/managed-session-projection";
import { useQueryClient } from "@tanstack/react-query";
import { Outlet, useLocation, useNavigate } from "react-router";
import { DEFAULT_WS, useApp } from "../../lib/app-state";
import { workspaceFromPath } from "../../lib/api/client";
import type { AgentConfigItem, AgentConfigList, ConfigCapabilitiesView, ListSessionsResponse, Session } from "../../lib/api/types";
import { entityDisplayName, identifierLabel } from "../../lib/presentation";
import { hasSurface, navPath, visibleNavigation, type NavItem } from "../../lib/navigation/paths";
import { useConfigCapabilities } from "../../lib/useConfigCapabilities";
import { authoredAgents } from "../../lib/visible-agents";
import { buildUiLabels } from "../../lib/ui-labels";

import { ToastBridge } from "../ui/Toast";
import AssistantFab from "./AssistantFab";
import ConsoleReturnBar from "./ConsoleReturnBar";
import PageIntentHeader from "./PageIntentHeader";
import Sidebar, { GROUP_CAPTIONS, type SidebarBadgeCounts } from "./Sidebar";
import TopChrome from "./TopChrome";

export function navItemMatchesQuery(
  item: ReturnType<typeof visibleNavigation>[number],
  query: string,
): boolean {
  const needle = query.trim().toLowerCase();
  if (!needle) return true;
  return item.label.toLowerCase().includes(needle)
    || item.labelZh.toLowerCase().includes(needle)
    || textForLocale("en", item.labelKey).toLowerCase().includes(needle)
    || item.searchTerms?.some(term => term.toLowerCase().includes(needle)) === true
    || [uiText(GROUP_CAPTIONS[item.group]), textForLocale("en", GROUP_CAPTIONS[item.group]), textForLocale("zh", GROUP_CAPTIONS[item.group])]
      .some((caption) => caption.toLowerCase().includes(needle));
}

export type WorkspacePaletteEntry = CommandPaletteItem & (
  | { readonly kind: "nav"; readonly navItem: NavItem }
  | { readonly kind: "agent"; readonly agentId: string }
  | { readonly kind: "session"; readonly sessionId: string }
);

const MAX_CACHED_AGENTS = 6;
const MAX_CACHED_SESSIONS = 6;

/** Assemble grouped navigation and read-only cached workspace entities for the L2 palette. */
export function buildCommandPaletteItems(options: {
  readonly capabilities: ConfigCapabilitiesView | undefined;
  readonly cachedAgents?: readonly AgentConfigItem[];
  readonly cachedSessions?: readonly Session[];
}): WorkspacePaletteEntry[] {
  const navEntries: WorkspacePaletteEntry[] = visibleNavigation(options.capabilities).map((item) => ({
    id: `nav:${item.key}`,
    kind: "nav",
    navItem: item,
    label: item.label,
    group: uiText(GROUP_CAPTIONS[item.group]),
    keywords: [
      item.labelZh,
      textForLocale("en", item.labelKey),
      uiText(GROUP_CAPTIONS[item.group]),
      textForLocale("en", GROUP_CAPTIONS[item.group]),
      textForLocale("zh", GROUP_CAPTIONS[item.group]),
      ...(item.searchTerms ?? []),
    ],
  }));

  const agentEntries: WorkspacePaletteEntry[] = authoredAgents(options.cachedAgents ? [...options.cachedAgents] : undefined)
    .filter((agent) => !agent.archived_at && !agent.id.startsWith("__"))
    .slice(0, MAX_CACHED_AGENTS)
    .map((agent) => ({
      id: `agent:${agent.id}`,
      kind: "agent",
      agentId: agent.id,
      label: entityDisplayName(agent.name, identifierLabel(agent.id)),
      description: agent.id,
      group: uiText("Agents"),
      meta: agent.published ? uiText("published") : uiText("draft"),
      keywords: [agent.id, agent.name ?? "", "agent", "Agent", uiText("Agents")],
    }));

  const sessionEntries: WorkspacePaletteEntry[] = hasSurface(options.capabilities, "managed_runtime")
    ? (options.cachedSessions ?? [])
      .filter((session) => !session.archived_at)
      .slice(0, MAX_CACHED_SESSIONS)
      .map((session) => ({
        id: `session:${session.id}`,
        kind: "session",
        sessionId: session.id,
        label: session.title?.trim() || session.id,
        description: session.id,
        group: uiText("Sessions"),
        meta: uiText(session.status),
        keywords: [session.id, session.title ?? "", "session", uiText("Sessions")],
      }))
    : [];

  return [...navEntries, ...agentEntries, ...sessionEntries];
}

export function filterCommandPaletteItems(
  items: readonly WorkspacePaletteEntry[],
  query: string,
): readonly WorkspacePaletteEntry[] {
  const needle = query.trim().toLowerCase();
  if (!needle) return items;
  return items.filter((item) => {
    if (item.kind === "nav") return navItemMatchesQuery(item.navItem, query);
    const haystack = [item.label, item.description ?? "", item.group ?? "", ...(item.keywords ?? [])]
      .join(" ")
      .toLowerCase();
    return haystack.includes(needle);
  });
}

export function resolvePaletteDestination(
  entry: WorkspacePaletteEntry,
  workspaceId: string,
  query: string,
): string {
  const ws = encodeURIComponent(workspaceId || DEFAULT_WS);
  if (entry.kind === "nav") return navPath(entry.navItem, workspaceId, query);
  if (entry.kind === "agent") return `/w/${ws}/agents/${encodeURIComponent(entry.agentId)}`;
  return `/w/${ws}/sessions/${encodeURIComponent(entry.sessionId)}`;
}

export function capturePaletteOpener(
  activeElement: Element | null,
  body?: Element | null,
): HTMLElement | null {
  if (!activeElement || activeElement === body) return null;
  if (typeof HTMLElement !== "undefined" && !(activeElement instanceof HTMLElement)) return null;
  return activeElement as HTMLElement;
}

/** ⌘K command palette. Opens on the shortcut or the topbar search box's event. */
export function WorkspaceCommandPalette({
  open,
  onOpenChange,
  items,
  onNavigate,
  restoreFocusTo,
}: {
  readonly open: boolean;
  readonly onOpenChange: (open: boolean) => void;
  readonly items: readonly WorkspacePaletteEntry[];
  readonly onNavigate: (destination: string) => void;
  readonly restoreFocusTo?: RefObject<HTMLElement | null>;
}) {
  useTranslationUpdates();
  const app = useApp();
  const [query, setQuery] = useState("");
  useEffect(() => {
    if (!open) setQuery("");
  }, [open]);
  const handleOpenChange = useCallback((nextOpen: boolean) => {
    setQuery("");
    onOpenChange(nextOpen);
  }, [onOpenChange]);
  const handleSelect = useCallback((entry: WorkspacePaletteEntry) => {
    onNavigate(resolvePaletteDestination(entry, app.workspaceId, query));
    setQuery("");
  }, [app.workspaceId, onNavigate, query]);
  return (
    <SharedCommandPalette
      open={open}
      onOpenChange={handleOpenChange}
      items={items}
      filterItems={filterCommandPaletteItems}
      query={query}
      onQueryChange={setQuery}
      onSelect={handleSelect}
      restoreFocusTo={restoreFocusTo}
      labels={{
        title: uiText("Command palette"),
        placeholder: uiText("Search pages and workflows…"),
        empty: `${uiText("No matching page")} — ${uiText("Try a page name or group such as Resources or Integrations.")}`,
        close: uiText("Close"),
        resultsLabel: uiText("Workspace navigation"),
      }}
    />
  );
}

function CommandPalette() {
  useTranslationUpdates();
  const app = useApp();
  const nav = useNavigate();
  const queryClient = useQueryClient();
  const capabilities = useConfigCapabilities();
  const [open, setOpen] = useState(false);
  const returnFocusRef = useRef<HTMLElement | null>(null);

  const handleOpenChange = useCallback((nextOpen: boolean) => {
    if (nextOpen && !open) {
      returnFocusRef.current = capturePaletteOpener(document.activeElement, document.body);
    }
    setOpen(nextOpen);
  }, [open]);

  useCommandPaletteShortcut({
    onOpenChange: handleOpenChange,
    open,
    openEventName: "awaken:open-palette",
  });

  // Read cached Agents/Sessions strictly from TanStack Query cache when open; never fire background fetches.
  const cachedAgents = open
    ? queryClient.getQueryData<AgentConfigList>(["config-agents", app.workspaceId])?.data
    : undefined;
  const cachedSessions = open
    ? queryClient.getQueryData<ListSessionsResponse>(["sessions", app.workspaceId])?.data
    : undefined;

  const items = useMemo(
    () => buildCommandPaletteItems({
      capabilities: capabilities.data,
      cachedAgents,
      cachedSessions,
    }),
    [capabilities.data, cachedAgents, cachedSessions],
  );

  return (
    <WorkspaceCommandPalette
      open={open}
      onOpenChange={handleOpenChange}
      items={items}
      onNavigate={nav}
      restoreFocusTo={returnFocusRef}
    />
  );
}

/** The route is the UI scope authority. Synchronize the one API addressing seam;
 * never maintain a second client-side Workspace roster. */
export function RouteScope() {
  const app = useApp();
  const location = useLocation();
  const workspace = workspaceFromPath(location.pathname) || DEFAULT_WS;
  useEffect(() => {
    if (workspace !== app.workspaceId) app.setWorkspaceId(workspace);
  }, [app, workspace]);
  return null;
}

export function resetRouteScroll(container: { scrollTop: number } | null): void {
  if (container) container.scrollTop = 0;
}

/** The shell, not window, owns vertical scrolling. Every new page starts at its
 * intent header instead of inheriting the previous page's reading position. */
function RouteScrollReset() {
  const { pathname } = useLocation();
  useLayoutEffect(() => {
    resetRouteScroll(document.querySelector<HTMLElement>(".content"));
  }, [pathname]);
  return null;
}

function RouteFallback() {
  useTranslationUpdates();
  return (
    <LoadingState label={uiText("Loading page…")} />
  );
}

function useSidebarBadges(): SidebarBadgeCounts {
  const app = useApp();
  const queryClient = useQueryClient();
  const capabilities = useConfigCapabilities();
  const [tick, setTick] = useState(0);

  useEffect(() => {
    const cache = queryClient.getQueryCache();
    return cache.subscribe((event) => {
      const key = event?.query?.queryKey?.[0];
      if (key === "sessions" || key === "config-agents") {
        setTick((value) => value + 1);
      }
    });
  }, [queryClient]);

  return useMemo(() => {
    void tick;
    const counts: Partial<Record<"agents" | "sessions", number>> = {};
    const cachedAgents = queryClient.getQueryData<AgentConfigList>(["config-agents", app.workspaceId])?.data;
    const draftCount = authoredAgents(cachedAgents).filter((agent) => !agent.published && !agent.archived_at).length;
    if (draftCount > 0) counts.agents = draftCount;

    if (hasSurface(capabilities.data, "managed_runtime")) {
      const cachedSessions = queryClient.getQueryData<ListSessionsResponse>(["sessions", app.workspaceId])?.data ?? [];
      const runningCount = cachedSessions.filter((session) => !session.archived_at && isManagedSessionActiveStatus(session.status)).length;
      if (runningCount > 0) counts.sessions = runningCount;
    }
    return counts;
  }, [app.workspaceId, capabilities.data, queryClient, tick]);
}

export default function AppShell() {
  const locale = useTranslationUpdates();
  const app = useApp();
  const location = useLocation();
  const navigate = useNavigate();
  const embedded = location.pathname.endsWith("/mcp") && new URLSearchParams(location.search).get("embed") === "object-authoring";
  const uiLabels = useMemo(() => buildUiLabels(locale), [locale]);
  const sidebarBadges = useSidebarBadges();
  const overviewPath = `/w/${encodeURIComponent(app.workspaceId || DEFAULT_WS)}/overview`;
  return (
    <AwakenUiProvider
      labels={uiLabels}
      tooltip={{ delay: 300 }}
      toast={{
        dismissLabel: uiText("Dismiss notification"),
        maxVisible: 5,
        placement: "bottom-end",
        regionLabel: uiText("Notifications"),
      }}
    >
      <ToastBridge>
        <div className="shell">
          <RouteScope />
          <RouteScrollReset />
          <TopChrome assistant={!embedded ? <AssistantFab /> : null} />
          <div className="shell-body">
            {!embedded && <Sidebar badges={sidebarBadges} />}
            <main className="main">
              <div className="content">
                <div className="content-inner">
                  {!embedded && <ConsoleReturnBar />}
                  {!embedded && <PageIntentHeader />}
                  <ErrorBoundary
                    resetKeys={[location.pathname, location.search]}
                    title={uiText("This page could not load")}
                    retryLabel={uiText("Try again")}
                    secondaryAction={
                      <Button size="sm" variant="ghost" onClick={() => void navigate(overviewPath)}>
                        {uiText("Return to overview")}
                      </Button>
                    }
                  >
                    <Suspense fallback={<RouteFallback />}>
                      <Outlet />
                    </Suspense>
                  </ErrorBoundary>
                </div>
              </div>
            </main>
          </div>
          {!embedded && <CommandPalette />}
        </div>
      </ToastBridge>
    </AwakenUiProvider>
  );
}
