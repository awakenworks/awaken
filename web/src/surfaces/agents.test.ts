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
