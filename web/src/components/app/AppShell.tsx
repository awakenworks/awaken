// @formal surface requirement=product.admin_console.console_workflows
// @formal reason: The application shell reconciles route Workspace and browser state; it is a central UI
// @formal reason: boundary.
import { text as uiText, textForLocale, useTranslationUpdates } from "../../i18n";
import { Suspense, useEffect, useLayoutEffect, useState } from "react";
import { Dialog, LoadingState, useCommandPalette, useCommandPaletteShortcut, ConfirmProvider } from "@awaken/ui";
import { Outlet, useLocation, useNavigate } from "react-router";
import { DEFAULT_WS, useApp } from "../../lib/app-state";
import { workspaceFromPath } from "../../lib/api/client";
import { navPath, visibleNavigation } from "../../lib/navigation/paths";
import { useConfigCapabilities } from "../../lib/useConfigCapabilities";

import { ToastProvider } from "../ui/Toast";
import AssistantFab from "./AssistantFab";
import PageIntentHeader from "./PageIntentHeader";
import Sidebar, { GROUP_CAPTIONS } from "./Sidebar";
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

/** ⌘K command palette. Opens on the shortcut or the topbar search box's event. */
function CommandPalette() {
  useTranslationUpdates();
  const app = useApp();
  const nav = useNavigate();
  const capabilities = useConfigCapabilities();
  const [open, setOpen] = useState(false);
  const palette = useCommandPalette({
    open,
    items: visibleNavigation(capabilities.data),
    filterItems: (items, query) =>
      items
        .filter((item) => navItemMatchesQuery(item, query))
        .slice(0, 8),
    onOpenChange: setOpen,
    onSelect: (item) => {
      nav(navPath(item, app.workspaceId, palette.query));
      setOpen(false);
    },
  });
  useCommandPaletteShortcut({
    onOpenChange: setOpen,
    open,
    openEventName: "awaken:open-palette",
  });
  if (!open) return null;
  return (
    <Dialog
      title={uiText("Command palette")}
      closeLabel={uiText("Close")}
      onOpenChange={setOpen}
      open={open}
    >
        <input
          ref={palette.inputRef}
          className="ui-input"
          placeholder={uiText("Search pages and workflows…")}
          value={palette.query}
          onChange={(e) => palette.setQuery(e.target.value)}
          onKeyDown={palette.onInputKeyDown}
        />
        {palette.filteredItems.map((n, index) => (
          <button
            key={n.key}
            className="nav-item"
            data-active={index === palette.selectedIndex || undefined}
            onMouseEnter={() => palette.setSelectedIndex(index)}
            onClick={() => palette.activate(n)}
          >
            {n.label}
            <span className="mut" style={{ marginLeft: "auto", fontSize: 11 }}>
              {uiText(GROUP_CAPTIONS[n.group])}
            </span>
          </button>
        ))}
        {palette.query && palette.filteredItems.length === 0 && (
          <div className="empty-inline" role="status">
            <strong>{uiText("No matching page")}</strong>
            <span className="mut">{uiText("Try a page name or group such as Resources or Integrations.")}</span>
          </div>
        )}
    </Dialog>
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

export default function AppShell() {
  useTranslationUpdates();
  const location = useLocation();
  const embedded = location.pathname.endsWith("/mcp") && new URLSearchParams(location.search).get("embed") === "object-authoring";
  return (
    <ToastProvider>
      <ConfirmProvider>
        <div className="shell">
          <RouteScope />
          <RouteScrollReset />
          <TopChrome assistant={!embedded ? <AssistantFab /> : null} />
          <div className="shell-body">
            {!embedded && <Sidebar />}
            <main className="main">
              <div className="content">
                <div className="content-inner">
                  {!embedded && <PageIntentHeader />}
                  <Suspense fallback={<RouteFallback />}>
                    <Outlet />
                  </Suspense>
                </div>
              </div>
            </main>
          </div>
          {!embedded && <CommandPalette />}
        </div>
      </ConfirmProvider>
    </ToastProvider>
  );
}
