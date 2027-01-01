import { describe, expect, it } from "vitest";
import type { AgentConfigItem, ConfigCapabilitiesView, Session } from "../../lib/api/types";
import { NAV, navPath } from "../../lib/navigation/paths";
import {
  buildCommandPaletteItems,
  capturePaletteOpener,
  filterCommandPaletteItems,
  navItemMatchesQuery,
  resetRouteScroll,
  resolvePaletteDestination,
} from "./AppShell";

const fullCapabilities: ConfigCapabilitiesView = {
  identity: { mode: "no-login", authenticated: true, cloud_login_enabled: false },
  models: { byok_enabled: true, local_catalog_enabled: true, cloud_models_enabled: false, profile_authoring_enabled: true },
  surfaces: { managed_runtime: true, access_management: true },
};

const minimalCapabilities: ConfigCapabilitiesView = {
  identity: { mode: "no-login", authenticated: true, cloud_login_enabled: false },
  models: { byok_enabled: false, local_catalog_enabled: true, cloud_models_enabled: false, profile_authoring_enabled: true },
  surfaces: { managed_runtime: false, access_management: false },
};

describe("command palette information architecture", () => {
  const sessions = NAV.find((item) => item.key === "sessions")!;
  const models = NAV.find((item) => item.key === "models")!;
  const guide = NAV.find((item) => item.key === "protocols")!;

  it.each(["API", "SDK", "AI SDK", "AG-UI", "A2A", "MCP"])("finds the one integration guide through %s", query => {
    // DT-DISCOVERY: new human page label + old API/developer protocol query ->
    // the same guide, no duplicate rail entries. An exact protocol opens that
    // method; generic API/SDK queries retain the guide's stable default.
    expect(navItemMatchesQuery(guide, query)).toBe(true);
    expect(navItemMatchesQuery(guide, "unrelated page")).toBe(false);
    const path = navPath(guide, "team", query);
    expect(path).toBe(query === "API" || query === "SDK" ? "/w/team/protocols" : `/w/team/protocols#protocol-${query.toLowerCase().replace(" ", "-")}`);
    expect(navPath(models, "team", query)).toBe("/w/team/models");
  });

  it("finds pages through localized page and group language", () => {
    expect(navItemMatchesQuery(sessions, "sessions")).toBe(true);
    expect(navItemMatchesQuery(sessions, "会话")).toBe(true);
    expect(navItemMatchesQuery(sessions, "常用")).toBe(true);
    expect(navItemMatchesQuery(models, "集成")).toBe(true);
    expect(navItemMatchesQuery(models, "凭证")).toBe(true);
    expect(navItemMatchesQuery(models, "not-a-page")).toBe(false);
  });

  it("keeps legacy English and Chinese search when another language is displayed", () => {
    // S1 translated visible label + original English/Chinese query -> same route;
    // S2 unrelated text -> no match. Search projections reuse the one label key.
    const localized = { ...sessions, label: "セッション" };
    expect(navItemMatchesQuery(localized, "セッション")).toBe(true);
    expect(navItemMatchesQuery(localized, "sessions")).toBe(true);
    expect(navItemMatchesQuery(localized, "会话")).toBe(true);
    expect(navItemMatchesQuery(localized, "not-a-page")).toBe(false);
  });

  it("organizes all visible navigation into localized groups and respects capability gates", () => {
    const fullItems = buildCommandPaletteItems({ capabilities: fullCapabilities });
    const groups = Array.from(new Set(fullItems.map((item) => item.group)));
    expect(groups).toEqual(["Common", "Resources", "Integrations", "Governance"]);
    // All 17 navigation items remain reachable (no 8-item truncation).
    expect(fullItems).toHaveLength(NAV.length);

    const minimalItems = buildCommandPaletteItems({ capabilities: minimalCapabilities });
    expect(minimalItems.map((item) => item.id)).toEqual([
      "nav:overview",
      "nav:quickstart",
      "nav:agents",
      "nav:models",
    ]);
    expect(minimalItems.find((item) => item.id === "nav:models")?.label).toBe("Models");
  });

  it("surfaces cached Agents and Sessions without hidden/archived records and respects managed_runtime gate", () => {
    const cachedAgents = [
      { id: "__admin_assistant", name: "Console Assistant", published: true } as AgentConfigItem,
      { id: "model-test-1", name: "Model test", published: false, metadata: { "awaken.internal": "model-test" } } as unknown as AgentConfigItem,
      { id: "archived-agent", name: "Old", published: true, archived_at: "2026-01-01T00:00:00Z" } as AgentConfigItem,
      { id: "pr-reviewer", name: "PR Reviewer", published: true } as AgentConfigItem,
      { id: "triage-bot", name: "", published: false } as AgentConfigItem,
    ];
    const cachedSessions = [
      { id: "sess_archived", title: "Archived run", status: "terminated", archived_at: "2026-01-01T00:00:00Z" } as unknown as Session,
      { id: "sess_live", title: "Release audit", status: "running", archived_at: null } as unknown as Session,
    ];

    const items = buildCommandPaletteItems({
      capabilities: fullCapabilities,
      cachedAgents,
      cachedSessions,
    });

    const agents = items.filter((item) => item.kind === "agent");
    expect(agents.map((item) => item.id)).toEqual(["agent:pr-reviewer", "agent:triage-bot"]);
    expect(agents[0]).toMatchObject({ label: "PR Reviewer", description: "pr-reviewer", group: "Agents", meta: "published" });
    expect(agents[1]).toMatchObject({ description: "triage-bot", group: "Agents", meta: "draft" });

    const sessionEntries = items.filter((item) => item.kind === "session");
    expect(sessionEntries.map((item) => item.id)).toEqual(["session:sess_live"]);
    expect(sessionEntries[0]).toMatchObject({ label: "Release audit", description: "sess_live", group: "Sessions", meta: "running" });

    // Without managed_runtime, cached sessions are excluded.
    const ungated = buildCommandPaletteItems({
      capabilities: minimalCapabilities,
      cachedAgents,
      cachedSessions,
    });
    expect(ungated.filter((item) => item.kind === "session")).toEqual([]);
    expect(ungated.filter((item) => item.kind === "agent")).toHaveLength(2);
  });

  it("filters grouped nav and cached entities and resolves exact workspace destinations", () => {
    const items = buildCommandPaletteItems({
      capabilities: fullCapabilities,
      cachedAgents: [{ id: "pr-reviewer", name: "PR Reviewer", published: true } as AgentConfigItem],
      cachedSessions: [{ id: "sess/alpha", title: "Alpha trace", status: "running" } as Session],
    });

    const byProtocol = filterCommandPaletteItems(items, "AG-UI");
    expect(byProtocol.map((item) => item.id)).toEqual(["nav:protocols"]);
    expect(resolvePaletteDestination(byProtocol[0]!, "team/1", "AG-UI")).toBe("/w/team/1/protocols#protocol-ag-ui");

    const byAgent = filterCommandPaletteItems(items, "pr-reviewer");
    expect(byAgent.map((item) => item.id)).toEqual(["agent:pr-reviewer"]);
    expect(resolvePaletteDestination(byAgent[0]!, "team", "pr-reviewer")).toBe("/w/team/agents/pr-reviewer");

    const bySession = filterCommandPaletteItems(items, "Alpha trace");
    expect(bySession.map((item) => item.id)).toEqual(["session:sess/alpha"]);
    expect(resolvePaletteDestination(bySession[0]!, "team", "Alpha trace")).toBe("/w/team/sessions/sess%2Falpha");

    expect(filterCommandPaletteItems(items, "no-such-match")).toEqual([]);
  });

  it("resets the shell-owned scroll container when navigation changes", () => {
    const content = { scrollTop: 720 };
    resetRouteScroll(content);
    expect(content.scrollTop).toBe(0);
    expect(() => resetRouteScroll(null)).not.toThrow();
  });

  it("caps cached Agents and Sessions at 6 items each and hides runtime routes when managed_runtime is off", () => {
    const cachedAgents = Array.from({ length: 10 }, (_, index) => ({
      id: `agent-${index}`,
      name: `Agent ${index}`,
      published: index % 2 === 0,
    })) as AgentConfigItem[];
    const cachedSessions = Array.from({ length: 9 }, (_, index) => ({
      id: `sess-${index}`,
      title: `Session ${index}`,
      status: "idle",
      archived_at: null,
    })) as unknown as Session[];

    const fullItems = buildCommandPaletteItems({
      capabilities: fullCapabilities,
      cachedAgents,
      cachedSessions,
    });
    expect(fullItems.filter((item) => item.kind === "agent")).toHaveLength(6);
    expect(fullItems.filter((item) => item.kind === "session")).toHaveLength(6);

    const gatedItems = buildCommandPaletteItems({
      capabilities: minimalCapabilities,
      cachedAgents,
      cachedSessions,
    });
    const gatedIds = new Set(gatedItems.map((item) => item.id));
    for (const hiddenRuntimeRoute of [
      "nav:sessions",
      "nav:deployments",
      "nav:environments",
      "nav:memory",
      "nav:skills",
      "nav:files",
      "nav:vaults",
      "nav:mcp",
      "nav:webhooks",
      "nav:protocols",
    ]) {
      expect(gatedIds.has(hiddenRuntimeRoute)).toBe(false);
    }
    expect(gatedItems.filter((item) => item.kind === "session")).toEqual([]);
    expect(gatedItems.filter((item) => item.kind === "agent")).toHaveLength(6);
  });

  it("encodes special characters and defaults empty workspace in cached agent and session destinations", () => {
    const items = buildCommandPaletteItems({
      capabilities: fullCapabilities,
      cachedAgents: [{ id: "agent/v2 alpha", name: "Alpha Agent", published: true } as AgentConfigItem],
      cachedSessions: [{ id: "sess:2026/01", title: "Launch run", status: "running" } as Session],
    });
    const agent = items.find((item) => item.kind === "agent")!;
    const session = items.find((item) => item.kind === "session")!;

    expect(resolvePaletteDestination(agent, "ws/team", "")).toBe("/w/ws%2Fteam/agents/agent%2Fv2%20alpha");
    expect(resolvePaletteDestination(session, "ws/team", "")).toBe("/w/ws%2Fteam/sessions/sess%3A2026%2F01");
    expect(resolvePaletteDestination(agent, "", "")).toBe("/w/default/agents/agent%2Fv2%20alpha");
    expect(resolvePaletteDestination(session, "", "")).toBe("/w/default/sessions/sess%3A2026%2F01");
  });

  it("captures only non-body interactive openers for Escape focus restoration", () => {
    const body = { tagName: "BODY" } as unknown as Element;
    const triggerButton = { tagName: "BUTTON" } as unknown as Element;

    expect(capturePaletteOpener(null, body)).toBeNull();
    expect(capturePaletteOpener(body, body)).toBeNull();
    expect(capturePaletteOpener(triggerButton, body)).toBe(triggerButton);
  });
});
