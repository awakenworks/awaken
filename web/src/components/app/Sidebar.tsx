// @formal surface requirement=product.admin_console.console_workflows
// @formal reason: Sidebar route construction is part of the console workflow boundary.
import { useEffect, useState } from "react";
import { Tooltip } from "@awaken/ui/core";
import {
  BellRing,
  Bot,
  Box,
  CalendarClock,
  Cpu,
  EyeOff,
  FileText,
  KeyRound,
  LayoutGrid,
  Library,
  LockKeyhole,
  MessageSquareText,
  Network,
  Package,
  PanelLeftClose,
  PanelLeftOpen,
  ShieldCheck,
  WandSparkles,
  Waypoints,
  type IconComponent,
} from "@awaken/ui/icons";
import { text as uiText, useTranslationUpdates } from "../../i18n";
import { matchPath, NavLink, useLocation, useNavigate } from "react-router";
import { navPath, railNavigation, visibleNavigation, type NavGroup, type NavItem, type NavKey } from "../../lib/navigation/paths";
import { useApp } from "../../lib/app-state";
import { useConfigCapabilities } from "../../lib/useConfigCapabilities";
import { pageIntentForPath } from "../../lib/page-intents";

export const GROUP_CAPTIONS: Record<NavGroup, string> = {
  workspace: "Common",
  resources: "Resources",
  integrations: "Integrations",
  governance: "Governance",
};

const COLLAPSED_GROUPS: NavGroup[] = ["resources", "integrations", "governance"];
const SIDEBAR_COLLAPSED_KEY = "awaken.console.sidebarCollapsed";

const NAV_ICONS: Partial<Record<NavKey, IconComponent>> = {
  overview: LayoutGrid,
  agents: Bot,
  sessions: MessageSquareText,
  environments: Box,
  deployments: CalendarClock,
  skills: WandSparkles,
  files: FileText,
  memory: Library,
  artifacts: Package,
  models: Cpu,
  mcp: Network,
  webhooks: BellRing,
  protocols: Waypoints,
  access: KeyRound,
  vaults: LockKeyhole,
  permissions: ShieldCheck,
  telemetry: EyeOff,
};

export type SidebarBadgeCounts = Partial<Record<NavKey, number>>;

function readInitialCollapsed(): boolean {
  try {
    return typeof localStorage !== "undefined" && localStorage.getItem(SIDEBAR_COLLAPSED_KEY) === "1";
  } catch {
    return false;
  }
}

function SidebarItem({ item, badge, collapsed }: { item: NavItem; badge?: number; collapsed: boolean }) {
  useTranslationUpdates();
  const app = useApp();
  const location = useLocation();
  const concrete = navPath(item, app.workspaceId);
  const Icon = NAV_ICONS[item.key as NavKey];
  const link = (
    <NavLink
      className="nav-item"
      data-active={Boolean(matchPath({ path: concrete, end: false }, location.pathname))}
      to={concrete}
      title={collapsed ? item.label : undefined}
    >
      {Icon ? <Icon className="nav-item__icon" aria-hidden="true" /> : null}
      <span className="nav-item__label">{item.label}</span>
      {badge != null && badge > 0 ? (
        <span className="nav-badge" aria-label={String(badge)}>
          {badge > 99 ? "99+" : badge}
        </span>
      ) : null}
    </NavLink>
  );
  if (!collapsed) return link;
  return (
    <Tooltip content={item.label} side="right">
      {link}
    </Tooltip>
  );
}

export default function Sidebar({ badges }: { readonly badges?: SidebarBadgeCounts }) {
  useTranslationUpdates();
  const app = useApp();
  const nav = useNavigate();
  const location = useLocation();
  const capabilities = useConfigCapabilities();
  const [collapsed, setCollapsed] = useState(readInitialCollapsed);
  useEffect(() => {
    try {
      localStorage.setItem(SIDEBAR_COLLAPSED_KEY, collapsed ? "1" : "0");
    } catch {
      /* best effort */
    }
  }, [collapsed]);

  const navigation = railNavigation(visibleNavigation(capabilities.data));
  const groups: NavGroup[] = ["workspace", ...COLLAPSED_GROUPS];
  const isActive = (item: NavItem) => Boolean(matchPath({ path: navPath(item, app.workspaceId), end: false }, location.pathname));
  const matchedPath = navigation
    .map((item) => navPath(item, app.workspaceId))
    .find((path) => matchPath({ path, end: false }, location.pathname));
  const activePath = matchedPath ?? location.pathname;
  const currentIntent = matchedPath ? undefined : pageIntentForPath(location.pathname);
  const toggleLabel = uiText(collapsed ? "Expand sidebar" : "Collapse sidebar");

  return (
    <aside className="sidebar" data-collapsed={collapsed ? "true" : undefined} aria-label={uiText("Workspace navigation")}>
      <div className="mobile-nav">
        <span>{uiText("Page")}</span>
        <select
          aria-label={uiText("Page")}
          value={activePath}
          onChange={(event) => nav(event.target.value)}
        >
          {currentIntent && (
            <option value={location.pathname}>{currentIntent.title}</option>
          )}
          {groups.filter((group) => navigation.some((item) => item.group === group)).map((group) => (
            <optgroup key={group} label={uiText(GROUP_CAPTIONS[group])}>
              {navigation.filter((item) => item.group === group).map((item) => {
                const path = navPath(item, app.workspaceId);
                return <option key={item.key} value={path}>{item.label}</option>;
              })}
            </optgroup>
          ))}
        </select>
      </div>
      <nav className="nav-group" aria-label={uiText("Workspace")}>
        {navigation.filter((item) => item.group === "workspace").map((item) => (
          <SidebarItem key={item.key} item={item} badge={badges?.[item.key as NavKey]} collapsed={collapsed} />
        ))}
      </nav>
      {COLLAPSED_GROUPS.filter((group) => navigation.some((item) => item.group === group)).map((group) => (
        <details
          key={group}
          className="nav-group"
          open={collapsed || navigation.some((item) => item.group === group && isActive(item)) || undefined}
        >
          <summary className="nav-caption">{uiText(GROUP_CAPTIONS[group])}</summary>
          {navigation.filter((item) => item.group === group).map((item) => (
            <SidebarItem key={item.key} item={item} badge={badges?.[item.key as NavKey]} collapsed={collapsed} />
          ))}
        </details>
      ))}
      <div className="sidebar-footer">
        <Tooltip content={toggleLabel} side="right" disabled={!collapsed}>
          <button
            type="button"
            className="sidebar-collapse-btn"
            aria-expanded={!collapsed}
            aria-label={toggleLabel}
            onClick={() => setCollapsed((value) => !value)}
          >
            {collapsed ? <PanelLeftOpen aria-hidden="true" /> : <PanelLeftClose aria-hidden="true" />}
            <span className="nav-item__label">{toggleLabel}</span>
          </button>
        </Tooltip>
      </div>
    </aside>
  );
}
