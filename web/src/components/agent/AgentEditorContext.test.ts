import { createElement } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { describe, expect, it, vi } from "vitest";
import { AgentsI18nProvider } from "../../i18n";
import ContextPanel, { orderedContextRows } from "../ui/ContextPanel";
import { BLANK_AGENT_CONFIG } from "./AgentEditorChrome";
import { agentContextRows, type AgentContextFacts } from "./AgentEditorContext";

const facts = (overrides: Partial<AgentContextFacts> = {}): AgentContextFacts => ({
  config: BLANK_AGENT_CONFIG, resources: [], modelRunnable: true, toolsBlocked: false,
  mcpValid: true, resourcesFailed: false, openSection: vi.fn(), openRunDrawer: vi.fn(), ...overrides,
});

describe("Agent context panel", () => {
  it("distinguishes inherited defaults from an explicitly disabled toolset", () => {
    // DT-TOOLS: absent wire selection -> inherited Runtime policy, not zero
    // authority. Explicit disabled ToolSet -> genuinely no selected tools.
    // Merely reading this summary cannot migrate or widen the configuration.
    const defaults = agentContextRows(facts()).find(row => row.id === "tools")!;
    expect(defaults.value).toBe("Runtime defaults");
    expect(defaults.detail).toContain("inherited");
    const disabled = agentContextRows(facts({ config: { ...BLANK_AGENT_CONFIG,
      tools: [{ type: "agent_toolset_20260401", default_config: { enabled: false, permission_policy: { type: "always_ask" } }, configs: [] }],
    } })).find(row => row.id === "tools")!;
    expect(disabled.value).toBe("Not used");
    expect(BLANK_AGENT_CONFIG.tools).toEqual([]);
  });
  it("lists the canvas rows in order, with run choices only for the managed runtime", () => {
    expect(agentContextRows(facts()).map((row) => row.id)).toEqual(["model", "tools", "mcp", "skills", "knowledge"]);
    expect(agentContextRows(facts({ run: { environmentId: "env_default", vaultCount: 0 } })).map((row) => row.id))
      .toEqual(["model", "tools", "mcp", "skills", "knowledge", "environment", "secrets"]);
  });

  it("describes executable configuration without claiming provider health", () => {
    // R1 ready catalog/credential join -> neutral configuration detail, no
    // Connected badge; R2 unknown -> no claim; R3 unavailable/blocked facts ->
    // existing attention. No provider probe or successful execution is present.
    const rows = (overrides: Partial<AgentContextFacts>) => Object.fromEntries(agentContextRows(facts(overrides)).map((row) => [row.id, row.status]));
    expect(rows({}).model).toBeUndefined();
    expect(agentContextRows(facts()).find(row => row.id === "model")?.detail).toBe("Execution configured");
    expect(rows({ modelRunnable: undefined }).model).toBeUndefined();
    expect(rows({ modelRunnable: false }).model).toBe("attention");
    expect(rows({ mcpValid: false }).mcp).toBe("attention");
    expect(rows({ toolsBlocked: true }).tools).toBe("attention");
    expect(rows({ run: { environmentId: "gone", environmentAvailable: false, vaultCount: 0 } }).environment).toBe("attention");
    expect(rows({}).skills).toBeUndefined();
  });

  it("opens the owning drawer for each row", () => {
    const openSection = vi.fn(); const openRunDrawer = vi.fn();
    for (const row of agentContextRows(facts({ openSection, openRunDrawer, run: { environmentId: "e", vaultCount: 1 } }))) row.onOpen();
    expect(openSection.mock.calls).toEqual([["model"], ["tools"], ["integrations", "mcp_servers"], ["integrations", "skills"], ["knowledge"]]);
    expect(openRunDrawer.mock.calls).toEqual([["environment"], ["secrets"]]);
  });

  it("moves rows that need attention to the top and uses the shared status words", () => {
    const rows = agentContextRows(facts({ mcpValid: false }));
    expect(orderedContextRows(rows).map((row) => row.id)).toEqual(["mcp", "model", "tools", "skills", "knowledge"]);
    const html = renderToStaticMarkup(createElement(AgentsI18nProvider, { initialLocale: "en", children:
      createElement(ContextPanel, { title: "This Agent uses", rows }) }));
    expect(html.indexOf("MCP servers")).toBeLessThan(html.indexOf(">Model<"));
    expect(html).not.toContain("Connected");
    expect(html).toContain("Execution configured");
    expect(html).toContain("Needs attention · finish its setup");
    expect(html).toContain('data-status="attention"');
  });
});
