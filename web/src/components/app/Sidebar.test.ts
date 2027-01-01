import { createElement } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { MemoryRouter } from "react-router";
import { beforeEach, expect, test, vi } from "vitest";
import { AgentsI18nProvider } from "../../i18n";
import Sidebar from "./Sidebar";

const facts = vi.hoisted(() => ({ runtime: true }));
vi.mock("../../lib/app-state", () => ({ useApp: () => ({ workspaceId: "default" }) }));
vi.mock("../../lib/useConfigCapabilities", () => ({ useConfigCapabilities: () => ({ data: { surfaces: { managed_runtime: facts.runtime, access_management: true }, models: { byok_enabled: true } } }) }));
const render = (path: string) => renderToStaticMarkup(createElement(AgentsI18nProvider, { initialLocale: "en",
  children: createElement(MemoryRouter, { initialEntries: [path], children: createElement(Sidebar) }),
}));
beforeEach(() => { facts.runtime = true; });

test("uses real links and exposes the current secondary page without losing mobile destinations", () => {
  // S1 daily work -> real anchors allow normal keyboard/new-tab navigation;
  // S2 Files detail -> exact parent disclosure open and one active link;
  // S3 mobile select retains every route, including collapsed desktop tools.
  const html = render("/w/default/files/file-one");
  const primary = html.slice(html.indexOf('<nav class="nav-group"'), html.indexOf("</nav>"));
  for (const path of ["overview", "agents", "sessions", "deployments"]) expect(primary).toContain(`href="/w/default/${path}"`);
  expect(primary).not.toContain("/files");
  expect(html).toContain('<details class="nav-group" open="">');
  expect(html).toMatch(/<a(?=[^>]*data-active="true")(?=[^>]*aria-current="page")(?=[^>]*href="\/w\/default\/files")[^>]*>/);
  expect(html).toContain('<option value="/w/default/files"');
});

test("does not mark an unrelated prefix or unavailable runtime route active", () => {
  // S4 similar prefix is not a descendant -> no active resource link;
  // S5 runtime false -> no Sessions/Files href or option, unchanged fail-closed
  // capability owner. Sidebar density cannot manufacture a service capability.
  expect(render("/w/default/files-unrelated")).not.toContain('data-active="true"');
  facts.runtime = false;
  const html = render("/w/default/overview");
  expect(html).not.toContain('href="/w/default/sessions"');
  expect(html).not.toContain('value="/w/default/files"');
  expect(html).toContain('href="/w/default/agents"');
});

test("renders live status badges and desktop collapse control without breaking static links", () => {
  const html = renderToStaticMarkup(createElement(AgentsI18nProvider, {
    initialLocale: "en",
    children: createElement(MemoryRouter, {
      initialEntries: ["/w/default/overview"],
      children: createElement(Sidebar, { badges: { sessions: 3, agents: 2 } }),
    }),
  }));
  expect(html).toContain('class="nav-badge"');
  expect(html).toContain(">3</span>");
  expect(html).toContain(">2</span>");
  expect(html).toContain('class="sidebar-collapse-btn"');
  expect(html).toContain('aria-expanded="true"');
});
