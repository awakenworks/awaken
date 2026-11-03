import { describe, expect, it } from "vitest";
import {
  agentModelIsRunnable,
  agentNeedsToolBridge,
  agentPublicationReadiness,
  BLANK_AGENT_CONFIG,
  buildAgentDraftBody,
} from "./AgentEditorChrome";
import { starterAgentId } from "../../lib/agent-starters";
import { quickstartStepState } from "./QuickstartProgress";
import { STARTERS } from "../../lib/agent-starters";
import type { Capabilities, RuntimeCap } from "../../lib/api/types";
import type { ExecutableModelOption } from "../../lib/api/types";
import { executableModelSelection } from "../../lib/agent-model-selection";

it("uses exact projected source readiness and refuses ambiguous legacy names", () => {
  // C1 same model at two endpoints; C2 requested endpoint; C3 owner readiness.
  // R1 exact + ready -> runnable; R2 exact + revoked -> not runnable even when
  // another source is ready; R3 unqualified + two ready -> explicit selection;
  // R4 read/no projection rows -> no optimistic availability.
  const first: ExecutableModelOption = { model_id: "shared", provider_id: "p", endpoint_id: "one", backend_ref: "genai", dialect: "open_ai_chat", access_kind: "direct", readiness: "ready" };
  const second: ExecutableModelOption = { ...first, endpoint_id: "two" };
  const run = (model: Parameters<typeof agentModelIsRunnable>[0], options: ExecutableModelOption[]) => agentModelIsRunnable(model, ["shared"], [], false, options);
  expect(run(executableModelSelection(first), [first, second])).toBe(true);
  expect(run(executableModelSelection(first), [{ ...first, readiness: "credential_unavailable" }, second])).toBe(false);
  expect(run("shared", [first, second])).toBe(false);
  expect(run("shared", [first])).toBe(true);
  expect(run(executableModelSelection(first), [])).toBe(false);
});

it("defers named endpoints to Control without bypassing known route or ACP requirements", () => {
  // N1 a public endpoint name is absent from the DTO -> retain it for Control
  // validation, while requiring all known source coordinates. N2 wrong provider
  // or revoked source -> blocked. N3 ACP invalid cwd or unverified bridge ->
  // blocked for both exact and named Target intents, just as backend defaults.
  const row: ExecutableModelOption = { model_id: "shared", provider_id: "p", endpoint_id: "internal", backend_ref: "genai", dialect: "open_ai_chat", access_kind: "direct", readiness: "ready" };
  const named = { mode: "target" as const, backend_ref: "genai", target: { model_id: "shared", provider_id: "p", endpoint_name: "human-name" } };
  expect(agentModelIsRunnable(named, ["shared"], [], false, [row])).toBe(true);
  expect(agentModelIsRunnable(named, ["shared"], [], false, [{ ...row, provider_id: "other" }])).toBe(false);
  expect(agentModelIsRunnable(named, ["shared"], [], false, [{ ...row, readiness: "credential_unavailable" }])).toBe(false);
  const acpRow = { ...row, backend_ref: "acp:test" };
  for (const target of [named.target, { model_id: "shared", protocol_endpoint_id: "internal" }]) {
    const acp = { ...named, backend_ref: "acp:test", target };
    expect(agentModelIsRunnable({ ...acp, configuration: { working_directory: "../outside" } }, ["shared"], [], false, [acpRow])).toBe(false);
    expect(agentModelIsRunnable(acp, ["shared"], [], true, [acpRow])).toBe(false);
    const runtime: RuntimeCap = { id: "acp:test", label: "Test", description: "", kind: "acp", local: { detected: true, login_state: "available" }, features: {
      environment_session: "supported", context_projection: "supported", awaken_tool_bridge: "supported", state_machine: "unavailable", background_tools: "unavailable", working_directory: "supported", provider_server_tools: "conditional",
    } };
    expect(agentModelIsRunnable(acp, ["shared"], [runtime], true, [acpRow])).toBe(true);
  }
});

it("suggests a custom identifier through the existing blank-draft identity rule", () => {
  // DT-ID: I1 blank custom draft -> unique API-safe suggestion; I2 manually
  // chosen/suggested id -> exact unchanged identity; I3 Starter -> original
  // named identity. Suggestions are local patches, never profile publication.
  const first = starterAgentId("");
  expect(first).toMatch(/^agent-[0-9a-f-]{36}$/);
  expect(starterAgentId("")).not.toBe(first);
  expect(starterAgentId(first)).toBe(first);
  expect(starterAgentId("my-reviewed-agent")).toBe("my-reviewed-agent");
});

describe("Quickstart progress truth", () => {
  it("separates route position from server-confirmed completion", () => {
    // Causes: C1 step is before/current/after the route-selected stage;
    // C2 a published Agent receipt explicitly confirms one earlier step.
    // Effects: R1 previous+no receipt -> previous, never done; R2 previous+
    // receipt -> done; R3 current -> current; R4 future -> upcoming, even if
    // a stale completion hint exists. The browser never persists this rail and
    // it does not claim that a filled draft or task is published/executed.
    expect(quickstartStepState("agent", "run")).toBe("previous");
    expect(quickstartStepState("model", "run")).toBe("previous");
    expect(quickstartStepState("agent", "run", ["agent"])).toBe("done");
    expect(quickstartStepState("model", "run", ["agent"])).toBe("previous");
    expect(quickstartStepState("run", "run", ["run"])).toBe("current");
    expect(quickstartStepState("integrate", "run", ["integrate"])).toBe("upcoming");
  });
});

describe("starterAgentId", () => {
  it("fills only a blank draft id and preserves an authored identity", () => {
    // Cause/effect decision table: R1 blank/whitespace draft id + Starter ->
    // use the Starter's stable id; R2 authored draft id + Starter -> preserve
    // the exact authored id. A template removes one setup chore without
    // becoming a second identity owner after the operator has made a choice.
    expect(starterAgentId("", "repository-change")).toBe("repository-change");
    expect(starterAgentId("   ", "repository-change")).toBe("repository-change");
    expect(starterAgentId("release-reviewer", "repository-change")).toBe("release-reviewer");
  });
});

describe("agent editor draft derivation", () => {
  it("requires the governed bridge exactly when the draft selects bridge-owned capabilities", () => {
    // Cause/effect decision table: R1 no tool/skill/MCP/memory configuration ->
    // direct model execution needs no bridge; R2 any one of those four sources
    // -> require a runtime that advertises the Awaken tool bridge. Testing each
    // source independently prevents an authoring surface from silently making
    // one capability runnable through a weaker execution path.
    const blank = { ...BLANK_AGENT_CONFIG };
    expect(agentNeedsToolBridge(blank), "R1").toBe(false);
    expect(agentNeedsToolBridge({
      ...blank,
      tools: [{ type: "custom", name: "review", description: "test", input_schema: {} }],
    }), "R2 tool").toBe(true);
    expect(agentNeedsToolBridge({ ...blank, skills: ["review"] }), "R2 skill").toBe(true);
    expect(agentNeedsToolBridge({
      ...blank,
      mcp_servers: [{ name: "repo", url: "https://mcp.example.test" }],
    }), "R2 MCP").toBe(true);
    expect(agentNeedsToolBridge({ ...blank, plugin_config: { memory: {} } }), "R2 memory")
      .toBe(true);
    expect(agentNeedsToolBridge({ ...blank, tools: ["web_search"] }, ["web_search"]), "R3 provider server")
      .toBe(false);
  });

  it("combines provider execution ownership and approval into one publish decision", () => {
    // Cause/effect decision table: C1 the selected Web tool/provider is
    // provider-executed; C2 its effective policy is always_ask/always_allow.
    // R1 C1+C2=ask keeps the model route runnable but blocks publication because
    // Awaken cannot pause that remote call; R2 C1+C2=allow remains runnable and
    // unblocked. One reducer owns both editor timing paths.
    const capabilities: Capabilities = {
      runtime_version: "test",
      tools: [],
      plugins: [{
        id: "web_search",
        config_sections: [],
        config_schema: {
          oneOf: [{
            "x-awaken-realization": "provider_server",
            properties: { provider_id: { const: "hosted" } },
          }],
        },
      }],
      toolsets: [{
        type: "agent_toolset_20260401",
        source_kind: "agent",
        dynamic_members: false,
        default_config: { enabled: true, permission_policy: { type: "always_ask" } },
        members: [{
          name: "web_search",
          available: true,
          controlled_modification: false,
          configurable_fields: [],
        }],
      }],
    };
    const draft = {
      ...BLANK_AGENT_CONFIG,
      model: "ready-model",
      tools: ["web_search"],
      plugin_config: { web_search: { provider_id: "hosted" } },
    };
    expect(agentPublicationReadiness(draft, ["ready-model"], capabilities), "R1")
      .toEqual({ modelIsRunnable: true, providerApprovalConflict: true });
    capabilities.toolsets![0].default_config.permission_policy = { type: "always_allow" };
    expect(agentPublicationReadiness(draft, ["ready-model"], capabilities), "R2")
      .toEqual({ modelIsRunnable: true, providerApprovalConflict: false });
  });

  it("adds the transient permission preset only to the requested authoring body", () => {
    // Cause/effect decision table: R1 no preset -> replace the route-owned id
    // without adding permission_preset; R2 controlled preset -> add that exact
    // transient request field. Neither rule mutates the persisted draft input.
    const draft = { ...BLANK_AGENT_CONFIG, id: "draft-id" };
    expect(buildAgentDraftBody(draft, "route-id", null)).toEqual({
      ...draft,
      id: "route-id",
    });
    expect(buildAgentDraftBody(draft, "route-id", "controlled_modifications"))
      .toEqual({ ...draft, id: "route-id", permission_preset: "controlled_modifications" });
    expect(draft).not.toHaveProperty("permission_preset");
  });

  it("derives runnable state from the selected model authority", () => {
    // Cause/effect decision table: R1 string/id + ready model -> runnable;
    // R2 string/id + absent model -> blocked; R3 backend + matching runtime
    // not explicitly undetected -> runnable; R4 absent/undetected backend ->
    // blocked; R5 automatic selection -> runnable iff any model is ready.
    const supportedFeatures: NonNullable<RuntimeCap["features"]> = {
      environment_session: "supported",
      context_projection: "supported",
      awaken_tool_bridge: "supported",
      state_machine: "unavailable",
      background_tools: "unavailable",
      working_directory: "supported",
      provider_server_tools: "conditional",
    };
    const runtimes: RuntimeCap[] = [{
      id: "acp:ready",
      label: "Ready ACP",
      kind: "acp" as const,
      description: "test",
      local: { detected: true, login_state: "available" },
      features: supportedFeatures,
    }, {
      id: "acp:undetected",
      label: "Undetected ACP",
      kind: "acp" as const,
      description: "test",
      local: { detected: false },
    }];
    expect(agentModelIsRunnable("ready-model", ["ready-model"], runtimes), "R1 string").toBe(true);
    expect(agentModelIsRunnable({ id: "ready-model" }, ["ready-model"], runtimes), "R1 id").toBe(true);
    expect(agentModelIsRunnable("missing-model", ["ready-model"], runtimes), "R2").toBe(false);
    expect(agentModelIsRunnable({ mode: "backend_default", backend_ref: "acp:ready" }, [], runtimes), "R3").toBe(true);
    expect(agentModelIsRunnable({
      mode: "backend_default",
      backend_ref: "acp:ready",
      configuration: { working_directory: "../outside" },
    }, [], runtimes), "R3 invalid cwd").toBe(false);
    expect(agentModelIsRunnable({ mode: "backend_default", backend_ref: "acp:ready" }, [], [{
      ...runtimes[0],
      features: { ...supportedFeatures, awaken_tool_bridge: "conditional" },
    }], true), "R3 unverified tool bridge").toBe(false);
    expect(agentModelIsRunnable({ mode: "backend_exact", backend_ref: "acp:undetected", model_ref: "m" }, [], runtimes), "R4").toBe(false);
    expect(agentModelIsRunnable({ mode: "backend_default", backend_ref: "acp:missing" }, [], runtimes), "R4 absent").toBe(false);
    expect(agentModelIsRunnable({ mode: "auto" }, ["ready-model"], runtimes), "R5 ready").toBe(true);
    expect(agentModelIsRunnable({ mode: "auto" }, [], runtimes), "R5 absent").toBe(false);
  });
});

it("does not seed a hidden step ceiling in blank Agents or Starters", () => {
  // D1 blank authoring -> explicit no-ceiling value; D2 any Starter -> no
  // competing default, so selecting a template preserves an authored limit.
  expect(BLANK_AGENT_CONFIG.max_steps).toBeNull();
  for (const starter of STARTERS) expect(starter).not.toHaveProperty("maxSteps");
});

it("offers a self-contained illustrative first result without granting tools", () => {
  // DT-SAMPLE: explicit Task assistant selection -> supplied inputs and an
  // inspectable expected result; missing owner/receipt -> request information;
  // matching supplied amounts -> sufficient only for the amount check. The
  // catalog is illustrative and grants no tools, external access or Outcome.
  const template = STARTERS.find((starter) => starter.id === "task-assistant")!;
  for (const token of ["R1", "R2", "R3", "120", "Do not invent", "external systems"]) {
    expect(template.firstTask).toContain(token);
  }
  expect(template.exampleResult).toContain("R3 has sufficient information for the amount check");
  expect(template.suggestedTools).toEqual([]);
  expect(template.outcome).toBeUndefined();
});
