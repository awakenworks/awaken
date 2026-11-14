// @formal surface requirement=product.admin_console.console_workflows
// @formal reason: Sidebar route construction is part of the console workflow boundary.
import { text as uiText, useTranslationUpdates } from "../../i18n";
import { matchPath, NavLink, useLocation, useNavigate } from "react-router";
import { navPath, railNavigation, visibleNavigation, type NavGroup, type NavItem } from "../../lib/navigation/paths";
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

function SidebarItem({ item }: { item: NavItem }) {
  useTranslationUpdates();
  const app = useApp();
  const location = useLocation();
  const concrete = navPath(item, app.workspaceId);
  return (
    <NavLink
      className="nav-item"
      data-active={Boolean(matchPath({ path: concrete, end: false }, location.pathname))}
      to={concrete}
    >
      {item.label}
    </NavLink>
  );
}

export default function Sidebar() {
  useTranslationUpdates();
  const app = useApp();
  const nav = useNavigate();
  const location = useLocation();
  const capabilities = useConfigCapabilities();
  const navigation = railNavigation(visibleNavigation(capabilities.data));
  const groups: NavGroup[] = ["workspace", ...COLLAPSED_GROUPS];
  const isActive = (item: NavItem) => Boolean(matchPath({ path: navPath(item, app.workspaceId), end: false }, location.pathname));
  const matchedPath = navigation
    .map((item) => navPath(item, app.workspaceId))
    .find((path) => matchPath({ path, end: false }, location.pathname));
  const activePath = matchedPath ?? location.pathname;
  const currentIntent = matchedPath ? undefined : pageIntentForPath(location.pathname);
  return (
    <aside className="sidebar" aria-label={uiText("Workspace navigation")}>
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
        {navigation.filter((item) => item.group === "workspace").map((item) => <SidebarItem key={item.key} item={item} />)}
      </nav>
      {COLLAPSED_GROUPS.filter((group) => navigation.some((item) => item.group === group)).map((group) => (
        <details key={group} className="nav-group" open={navigation.some((item) => item.group === group && isActive(item)) || undefined}>
          <summary className="nav-caption">{uiText(GROUP_CAPTIONS[group])}</summary>
          {navigation.filter((item) => item.group === group).map((item) => <SidebarItem key={item.key} item={item} />)}
        </details>
      ))}
    </aside>
  );
}
