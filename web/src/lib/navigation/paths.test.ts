import { describe, expect, it } from "vitest";
import { workspaceLabel } from "../app-state";
import type { ConfigCapabilitiesView } from "../api/types";
import {
  NAV,
  navPath,
  navRoutePattern,
  protocolHelpPath,
  dreamDetailPath,
  memoryReturnPath,
  memoryStorePath,
  quickstartSessionPath,
  titleForPath,
  railNavigation,
  visibleNavigation,
} from "./paths";

function capabilities(
  byokEnabled: boolean,
  managedRuntime: boolean,
  accessManagement: boolean,
): ConfigCapabilitiesView {
  return {
    identity: { mode: "test", cloud_login_enabled: false, authenticated: true },
    models: {
      local_catalog_enabled: byokEnabled,
      byok_enabled: byokEnabled,
      cloud_models_enabled: !byokEnabled,
      profile_authoring_enabled: byokEnabled,
    },
    surfaces: {
      managed_runtime: managedRuntime,
      access_management: accessManagement,
    },
  };
}

describe("console information architecture", () => {
  it("keeps Memory selection and Dream filters in the original URL across detail and return", () => {
    // DT-MEMORY-URL: U1 global Dreams + filters -> detail/return retain those
    // exact coordinates; U2 Store Dreams -> return retains Store/tab; U3 an
    // explicit output Store opens its Content without losing directory context;
    // U4 a direct Dream link defaults back to Dreams. Only these presentation
    // keys travel: a foreign return URL/other query grants no navigation or API
    // authority. Reserved identity bytes are encoded, never reinterpreted.
    const global = new URLSearchParams("view=dreams&dream_status=failed&dream_archived=1&dream_after=2026-11-12T10%3A30&return_to=https%3A%2F%2Fforeign.test");
    expect(dreamDetailPath("team space", "dream/one", global)).toBe("/w/team%20space/memory/dreams/dream%2Fone?view=dreams&dream_status=failed&dream_archived=1&dream_after=2026-11-12T10%3A30");
    expect(memoryReturnPath("team space", global)).toBe("/w/team%20space/memory?view=dreams&dream_status=failed&dream_archived=1&dream_after=2026-11-12T10%3A30");
    const store = new URLSearchParams("store=store%2Fsource&store_tab=dreams&dream_status=active");
    expect(dreamDetailPath("team", "one", store)).toBe("/w/team/memory/dreams/one?store=store%2Fsource&store_tab=dreams&dream_status=active");
    expect(memoryReturnPath("team", store)).toBe("/w/team/memory?store=store%2Fsource&store_tab=dreams&dream_status=active");
    expect(memoryStorePath("team", "store/output", store)).toBe("/w/team/memory?store=store%2Foutput&dream_status=active");
    expect(memoryReturnPath("", new URLSearchParams())).toBe("/w/default/memory?view=dreams");
  });

  it("keeps daily work on the rail while preserving every capability-derived collapsed route", () => {
    // DT-NAV: runtime available -> five daily destinations; unavailable ->
    // only overview/Agents. Rail groups partition the SAME filtered NAV
    // exactly once; off-rail pages stay routable and searchable.
    for (const runtime of [true, false]) {
      const items = visibleNavigation(capabilities(true, runtime, true));
      const rail = railNavigation(items);
      expect(rail.filter((item) => item.group === "workspace").map((item) => item.key))
        .toEqual(runtime ? ["overview", "agents", "sessions", "environments", "deployments"] : ["overview", "agents"]);
      expect(items.filter((item) => item.rail === false).map((item) => item.key))
        .toEqual(runtime ? ["quickstart", "a2a"] : ["quickstart"]);
      const groups = ["workspace", "resources", "integrations", "governance"] as const;
      const partitioned = groups.flatMap((group) => rail.filter((item) => item.group === group));
      expect(new Set(partitioned.map((item) => item.key)).size).toBe(rail.length);
      expect(partitioned).toHaveLength(rail.length);
    }
  });
  it("groups collapsed destinations into resources, integrations and governance", () => {
    const byGroup = (group: string) => NAV.filter((item) => item.group === group && !("rail" in item)).map((item) => item.key);
    expect(byGroup("workspace")).toEqual(["overview", "agents", "sessions", "environments", "deployments"]);
    expect(byGroup("resources")).toEqual(["skills", "files", "memory", "artifacts"]);
    expect(byGroup("integrations")).toEqual(["models", "mcp", "webhooks", "protocols"]);
    expect(byGroup("governance")).toEqual(["access", "vaults", "permissions", "telemetry"]);
    expect(NAV.find((item) => item.key === "deployments")?.label).toBe("Scheduled runs");
    expect(NAV.find((item) => item.key === "models")?.label).toBe("Models & credentials");
    expect(NAV.find((item) => item.key === "protocols")?.label).toBe("Developer integrations");
    expect(NAV.find((item) => item.key === "access")?.label).toBe("Access keys");
    expect(NAV.map((item) => item.key as string).includes("settings")).toBe(false);
    expect(NAV.find((item) => item.key === "deployments")?.labelZh).toBe("定时运行");
    expect(NAV.find((item) => item.key === "vaults")?.labelZh).toBe("运行时密钥");
    expect(NAV.map((item) => item.key as string).includes("credentials")).toBe(false);
  });

  it("resolves the added workspace paths and titles", () => {
    const artifacts = NAV.find((item) => item.key === "artifacts")!;
    expect(navPath(artifacts, "workspace-a")).toBe("/w/workspace-a/artifacts");
    expect(titleForPath("/w/workspace-a/mcp")).toEqual({
      scope: "workspace-a",
      title: "MCP servers",
    });
  });

  it("derives every primary React Router path from the navigation authority", () => {
    // Every rail item owns exactly one route pattern; changing a path updates
    // both the visible destination and router registration without a second
    // string registry.
    expect(NAV.map((item) => navRoutePattern(item.key)))
      .toEqual(NAV.map((item) => item.path.slice(1)));
  });

  it("routes Quickstart into the canonical durable Session with presentational provenance", () => {
    // Cause/effect decision table: R1 safe Workspace + Session -> their
    // canonical detail route plus a non-authoritative source query; R2 empty
    // Workspace -> existing default scope; R3 reserved route characters ->
    // encoded coordinates. The query changes guidance only and never creates a
    // second Session route or onboarding state machine.
    expect(quickstartSessionPath("workspace-a", "sesn_123")).toBe(
      "/w/workspace-a/sessions/sesn_123?from=quickstart",
    );
    expect(quickstartSessionPath("", "sesn_123")).toBe(
      "/w/default/sessions/sesn_123?from=quickstart",
    );
    expect(quickstartSessionPath("team space", "session/1")).toBe(
      "/w/team%20space/sessions/session%2F1?from=quickstart",
    );
  });

  it("deep-links every protocol CTA through one encoded route owner", () => {
    // Cause/effect table: R1 explicit Workspace + protocol -> the matching
    // help fragment; R2 empty Workspace -> default scope; R3 reserved
    // characters -> encoded path/hash coordinates; R4 optional Agent and
    // Environment -> presentational query before the fragment; R5 blank
    // context -> omitted. All callers reuse this helper instead of copying URL
    // construction, and the query never owns execution state.
    expect(protocolHelpPath("workspace-a", "managed")).toBe(
      "/w/workspace-a/protocols#protocol-managed",
    );
    expect(protocolHelpPath("workspace-a", "acp")).toBe(
      "/w/workspace-a/protocols#protocol-acp",
    );
    expect(protocolHelpPath("", "ai-sdk")).toBe(
      "/w/default/protocols#protocol-ai-sdk",
    );
    expect(protocolHelpPath("team space", "custom/protocol")).toBe(
      "/w/team%20space/protocols#protocol-custom%2Fprotocol",
    );
    expect(protocolHelpPath("team space", "managed", {
      agentId: "agent/one",
      environmentId: "env local",
    })).toBe(
      "/w/team%20space/protocols?agent=agent%2Fone&environment=env+local#protocol-managed",
    );
    expect(protocolHelpPath("workspace-a", "managed", {
      agentId: " ",
      environmentId: null,
    })).toBe("/w/workspace-a/protocols#protocol-managed");
  });

  /**
   * Hosted navigation cause/effect table.
   * R1 BYOK + Managed runtime + embedded IAM -> retain the full canonical IA.
   * R2 managed supply + split Control + remote IAM -> only overview, Agent,
   * model and settings surfaces, with Models relabelled for managed supply.
   * R3 Managed runtime + remote IAM -> retain runtime, omit Access.
   * R4 rolling-version skew without the surface projection -> fail closed to
   * the untagged authoring routes instead of throwing or guessing availability.
   * Constraint: all rules filter NAV; no second route registry is introduced.
   */
  it("projects model-supply posture without creating another route registry", () => {
    const local = visibleNavigation(capabilities(true, true, true));
    const hosted = visibleNavigation(capabilities(false, false, false));
    expect(local.find((item) => item.key === "models")?.label).toBe("Models & credentials");
    expect(hosted.find((item) => item.key === "models")?.label).toBe("Models");
    expect(hosted.find((item) => item.key === "models")?.group).toBe("integrations");
    expect(local.map((item) => item.path)).toEqual(NAV.map((item) => item.path));
    expect(hosted.map((item) => item.key)).toEqual(["overview", "quickstart", "agents", "models"]);
    expect(local.some((item) => item.key === "credentials")).toBe(false);
    expect(hosted.some((item) => item.key === "credentials")).toBe(false);

    const runtimeWithoutEmbeddedIam = visibleNavigation(capabilities(true, true, false));
    expect(runtimeWithoutEmbeddedIam.some((item) => item.key === "sessions")).toBe(true);
    expect(runtimeWithoutEmbeddedIam.some((item) => item.key === "access")).toBe(false);

    const { surfaces: _surfaces, ...oldResponse } = capabilities(false, false, false);
    expect(visibleNavigation(oldResponse as ConfigCapabilitiesView).map((item) => item.key))
      .toEqual(["overview", "quickstart", "agents", "models"]);
  });

  /**
   * Workspace-label partitions: default, hosted personal, short authored, and
   * long opaque coordinates cause friendly, personal, unchanged, and bounded
   * effects respectively. These four rows cover every branch of workspaceLabel.
   */
  it("bounds opaque workspace coordinates without changing short authored names", () => {
    expect(workspaceLabel("default")).toBe("Default Workspace");
    expect(workspaceLabel("awaken:personal:acct_0123456789")).toBe("Personal Workspace");
    expect(workspaceLabel("workspace_local_126cc_18cbbe83d0355538")).toBe("Local Workspace");
    expect(workspaceLabel("product-design")).toBe("Product Design Workspace");
    expect(workspaceLabel("workspace_abcdefghijklmnopqrstuvwxyz_0123456789")).toBe(
      "Workspace",
    );
  });

  it("localizes fallback Workspace labels without changing their opaque scope", () => {
    // Cause/effect table: the same default, personal, local, authored and
    // unhelpfully opaque IDs in ZH/JA/AR keep their identity unchanged while
    // only their display labels change. English remains the default row above.
    expect([
      workspaceLabel("default", "zh"),
      workspaceLabel("awaken:personal:acct_0123456789", "ja"),
      workspaceLabel("workspace_local_126cc_18cbbe83d0355538", "ar"),
      workspaceLabel("product-design", "zh"),
      workspaceLabel("workspace_abcdefghijklmnopqrstuvwxyz_0123456789", "ar"),
    ]).toEqual([
      "默认工作区",
      "個人用ワークスペース",
      "مساحة العمل المحلية",
      "Product Design 工作区",
      "مساحة العمل",
    ]);
  });
});
