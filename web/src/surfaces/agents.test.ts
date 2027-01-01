import { createElement } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { MemoryRouter } from "react-router";
import { expect, test, vi } from "vitest";
import { AgentsI18nProvider } from "../i18n";
import type { AgentConfigItem } from "../lib/api/types";
import AgentsSurface from "./agents";

const facts = vi.hoisted(() => ({ agents: [] as AgentConfigItem[] }));
vi.mock("../lib/app-state", () => ({ useApp: () => ({ workspaceId: "default", locale: "en" }) }));
vi.mock("@tanstack/react-query", () => ({ useQuery: () => ({ data: { data: facts.agents }, isLoading: false }) }));

test("inventory renders the explicitly selected catalog model instead of automatic selection", () => {
  // DT-INVENTORY: an authored exact Target + a successful config-list read
  // must render that model id. Missing a Target branch previously fell through
  // to `auto`, contradicting the saved configuration. This exercises the real
  // inventory/DataGrid rendering, independently of the shared label's tests.
  const model: AgentConfigItem["model"] = { mode: "target", backend_ref: "genai", target: {
    model_id: "deepseek-flash", provider_id: "own-account", protocol_endpoint_id: "chat", api_dialect: "open_ai_chat",
  } };
  const reviewer: AgentConfigItem = { id: "release-reviewer", name: "Release reviewer", model, tools: [], mcp_servers: [], skills: [],
    max_steps: 6, plugins: [], plugin_config: {}, context_policy: { kind: "keep_last", keep_last: 24 }, published: true };
  facts.agents = [reviewer, { ...reviewer, id: "automatic-helper", name: "Unselected helper", model: { mode: "auto" } }];
  const before = structuredClone(facts.agents);
  const render = (query = "") => renderToStaticMarkup(createElement(AgentsI18nProvider, { initialLocale: "en", children:
    createElement(MemoryRouter, { initialEntries: [`/w/default/agents${query}`], children: createElement(AgentsSurface) }),
  }));
  const html = render();
  expect(html).toContain("Release reviewer");
  expect(html).toContain("deepseek-flash");
  expect(html).not.toContain('class="mut">Auto</span>');
  // R2 query by the actual selected model -> the exact Target row, not the
  // automatic row. R3 sorting by Model -> two distinct labels, rather than
  // falling back to `auto` for both and retaining the wrong input order.
  expect(render("?q=deepseek-flash")).toContain("Release reviewer");
  expect(render("?q=deepseek-flash")).not.toContain("Unselected helper");
  const sorted = render("?sort=model");
  expect(sorted.indexOf("Unselected helper")).toBeLessThan(sorted.indexOf("Release reviewer"));
  expect(facts.agents).toEqual(before);
});

test("filters inventory by Published and Drafts status buckets with live counts", () => {
  const pub: AgentConfigItem = { id: "pub-one", name: "Published One", model: { mode: "auto" }, tools: [], mcp_servers: [], skills: [],
    max_steps: 4, plugins: [], plugin_config: {}, context_policy: { kind: "keep_all" }, published: true };
  const draft: AgentConfigItem = { ...pub, id: "draft-one", name: "Draft One", published: false };
  facts.agents = [pub, draft];
  const render = (query = "") => renderToStaticMarkup(createElement(AgentsI18nProvider, { initialLocale: "en", children:
    createElement(MemoryRouter, { initialEntries: [`/w/default/agents${query}`], children: createElement(AgentsSurface) }),
  }));

  const allHtml = render();
  expect(allHtml).toContain("All (2)");
  expect(allHtml).toContain("Published (1)");
  expect(allHtml).toContain("Drafts (1)");
  expect(allHtml).toContain("Published One");
  expect(allHtml).toContain("Draft One");

  const pubHtml = render("?status=published");
  expect(pubHtml).toContain("Published One");
  expect(pubHtml).not.toContain("Draft One");

  const draftHtml = render("?status=draft");
  expect(draftHtml).toContain("Draft One");
  expect(draftHtml).not.toContain("Published One");
});
