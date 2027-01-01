import { createElement } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import type { SuiteSwitcherProps } from "@awaken/ui/suite";
import { AgentsI18nProvider } from "../../i18n";
import TopChrome from "./TopChrome";

const probe = vi.hoisted(() => ({ hub: null as string | null, failed: false, props: undefined as SuiteSwitcherProps | undefined }));
vi.mock("../../lib/app-state", () => ({ useApp: () => ({ workspaceName: "Engineering", workspaceId: "exact-workspace", userName: "Developer", organizationName: "Team" }) }));
vi.mock("../../lib/useConfigCapabilities", () => ({ useConfigCapabilities: () => ({ data: undefined }) }));
vi.mock("../../lib/suite-navigation", async (original) => ({ ...(await original()),
  useSuiteNavigation: () => ({ data: { hub_url: probe.hub }, isError: probe.failed }),
}));
vi.mock("@awaken/ui/suite", async (original) => ({ ...(await original()), SuiteSwitcher: (props: SuiteSwitcherProps) => {
  probe.props = props; return createElement("span", null, "Suite switcher");
} }));

beforeEach(() => {
  probe.hub = null; probe.failed = false; probe.props = undefined;
  vi.stubGlobal("location", { href: "https://agents.example/w/exact-workspace/sessions/session-1?tab=files#result" });
});
afterEach(() => vi.unstubAllGlobals());
function render() { return renderToStaticMarkup(createElement(AgentsI18nProvider, { initialLocale: "en", children: createElement(TopChrome) })); }

it("keeps the developer product distinct and makes business data a Workforce destination", () => {
  // DT-SUITE1 exact Cloud hub -> exactly two product identities, Agents
  // current. Data module chooses its authorized Workspace through the original
  // finite intent; no third ProductKind, credential, or sibling origin appears.
  probe.hub = "https://cloud.example/entry"; render();
  expect(probe.props?.products.map(({ id }) => id)).toEqual(["awaken", "flow"]);
  expect(probe.props?.products[0]?.isCurrent).toBe(true);
  expect(probe.props?.products[1]?.href).toBe("https://cloud.example/entry?product=flow");
  expect(probe.props?.products[1]?.subItems?.find(({ id }) => id === "business-data")).toMatchObject({
    label: "Business Data & Actions", description: "Workforce module",
    href: "https://cloud.example/products?filter=flow&destination=objects",
  });
  expect(probe.props?.destinations?.find(({ id }) => id === "business-data")).toBeUndefined();
  // S3 visiting account pages -> current page is an untrusted continuation,
  // reusing the existing encoder. Product switching and logout transport none.
  for (const id of ["home", "billing", "settings"]) {
    const target = new URL(probe.props!.destinations!.find((item) => item.id === id)!.href!);
    expect(target.origin).toBe("https://cloud.example");
    expect(target.searchParams.get("continue")).toBe(globalThis.location.href);
    expect(target.searchParams.has("product")).toBe(false);
  }
});

it.each([false, true])("keeps standalone execution free of invented Cloud links (failed=%s)", (failed) => {
  // DT-SUITE2 absent hub / failed projection -> local Agents brand, no product
  // or module handoff. Presentation failure never invents hosting authority.
  probe.failed = failed; probe.hub = failed ? "https://cloud.example/entry" : null;
  expect(render()).toContain("Agents");
  expect(probe.props).toBeUndefined();
});
