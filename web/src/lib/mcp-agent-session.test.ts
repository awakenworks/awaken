import { beforeEach, describe, expect, it, vi } from "vitest";
import type { McpInspection, McpPreparedBinding } from "./api/mcp-types";
import { mcpAgentBinding } from "./api/mcp-types";
import { mcpSessionModel, newMcpAgentSessionAttempt, objectTypeAuthoringAvailable, prepareMcpSessionBinding, startMcpAgentSession } from "./mcp-agent-session";

const calls = vi.hoisted(() => ({ put: vi.fn(), post: vi.fn(), create: vi.fn(), scope: "" }));
vi.mock("./api/client", async (original) => ({ ...(await original()), api: { put: calls.put, post: calls.post }, createManagedSession: calls.create, ws: (path: string) => `${calls.scope}${path}` }));
const names = ["resource.type.history", "resource.type.check", "resource.type.save"];

it.each([
  { ready: [], requested: "", selected: "" },
  { ready: ["only"], requested: "", selected: "only" },
  { ready: ["first", "second"], requested: "", selected: "" },
  { ready: ["first", "second"], requested: "second", selected: "second" },
  { ready: ["other"], requested: "removed", selected: "removed" },
])("keeps model intent exact ($selected)", ({ ready, requested, selected }) => {
  // DT-MCP-M: zero candidates -> no executable choice; sole -> offer it;
  // multiple -> explicit operator choice; valid explicit -> preserve it;
  // removed explicit -> retain visible intent (UI disables a new start), never
  // substitute the sole other model. No config, publication or Session writes.
  expect(mcpSessionModel(ready, requested)).toBe(selected);
});
function inspection(status = "valid", tools = names): McpInspection {
  return { checked_at: "2026-09-28T00:00:00Z", location: "control", status, tools: tools.map((name) => ({ name, description: name, input_schema: { type: "object" } })) };
}
function binding(): McpPreparedBinding {
  return { revision: 1, binding: { name: "objects", url: "https://objects.example.test/api/workspaces/objects-a/mcp", prompts_as_skills: false, credential: { id: "credential-one", revision: 2 } } };
}

describe("MCP Agent Session purpose and recovery", () => {
  beforeEach(() => {
    vi.clearAllMocks();
    calls.scope = "";
    calls.put.mockResolvedValue({ generation: 7 });
    calls.post.mockResolvedValue({ source_revision: 7 });
    calls.create.mockResolvedValue({ id: "session-one" });
  });

  it("admits authoring only after exact successful discovery", () => {
    // Graph C1 successful inspection AND C2 each exact tool appears once ->
    // E1 authoring entry; anything else -> E2 no entry. Decision table covers
    // absent, failed, incomplete, alias-only, duplicate and successful-with-extra.
    expect(objectTypeAuthoringAvailable()).toBe(false);
    expect(objectTypeAuthoringAvailable(inspection("invalid"))).toBe(false);
    expect(objectTypeAuthoringAvailable(inspection("unknown"))).toBe(false);
    for (const omitted of names) expect(objectTypeAuthoringAvailable(inspection("valid", names.filter((name) => name !== omitted)))).toBe(false);
    expect(objectTypeAuthoringAvailable(inspection("valid", ["resource_type_save", "resource.type.history", "resource.type.check"]))).toBe(false);
    expect(objectTypeAuthoringAvailable(inspection("valid", [...names, names[0]]))).toBe(false);
    expect(objectTypeAuthoringAvailable(inspection("valid", [...names, "resource.action", "resource.type.select"]))).toBe(true);
  });

  it("uses one prepared binding and disables every non-authoring or later-discovered tool", async () => {
    // P1 authoring -> sole prepared credential reference, disabled default,
    // exactly history/check/save overrides with approval. Selection, Action,
    // migration, arbitrary new tools and Agent builtin families are absent.
    // P2 mutation of the caller's DTO cannot change the frozen request.
    const prepared = binding();
    const attempt = newMcpAgentSessionAttempt("object_authoring", "model-a", "environment-a", "Object author");
    await startMcpAgentSession(attempt, async () => prepared);
    prepared.binding.name = "changed";
    const config = calls.put.mock.calls[0][1];
    expect(config.mcp_servers).toEqual([{ ...binding().binding, type: "url" }]);
    expect(config.tools).toEqual([{
      type: "mcp_toolset", mcp_server_name: "objects",
      default_config: { enabled: false, permission_policy: { type: "always_ask" } },
      configs: names.map((name) => ({ name, enabled: true, permission_policy: { type: "always_ask" } })),
    }]);
    expect(config.metadata).toEqual({ purpose: "mcp-object-authoring" });
    expect(calls.create).toHaveBeenCalledWith({ agent: { type: "agent", id: attempt.id, version: 7 }, environment_id: "environment-a", vault_ids: [], title: "Object author" }, attempt.identity);
  });

  it.each(["valid", "invalid", "missing", "outage"])("prepares authoring in one checked path (%s)", async (state) => {
    // A1 exact valid discovery -> one original prepare, then ordinary publish
    // and Session create. A2 invalid/incomplete discovery, A3 transport refusal
    // -> zero binding, Agent, publication or Session writes. Inspection never
    // authorizes save/selection; the original three-tool/approval policy remains.
    const inspect = state === "outage" ? vi.fn().mockRejectedValue(new Error("unavailable"))
      : vi.fn().mockResolvedValue(inspection(state === "invalid" ? "invalid" : "valid", state === "missing" ? names.slice(0, 2) : names));
    const prepare = vi.fn(async () => binding());
    const attempt = newMcpAgentSessionAttempt("object_authoring", "model-a", "local", "Object author");
    const action = startMcpAgentSession(attempt, () => prepareMcpSessionBinding("object_authoring", inspect, prepare));
    if (state === "valid") {
      await expect(action).resolves.toEqual({ id: "session-one" });
      expect(prepare).toHaveBeenCalledTimes(1);
      expect(calls.create).toHaveBeenCalledTimes(1);
    } else {
      await expect(action).rejects.toThrow(state === "outage" ? "unavailable" : "does not provide Object type authoring");
      expect(prepare).not.toHaveBeenCalled();
      expect(calls.put).not.toHaveBeenCalled();
      expect(calls.post).not.toHaveBeenCalled();
      expect(calls.create).not.toHaveBeenCalled();
    }
    expect(inspect).toHaveBeenCalledTimes(1);
  });

  it.each(["valid", "invalid", "missing", "outage"])("retains unprobed debugging through the same preparation owner (%s)", async (state) => {
    // DT-PREP D1-D4: debugging x all discovery states => no inspection,
    // exactly one original binding preparation, then ordinary Agent/Session
    // admission. Authoring's A1-A3 rules above must not narrow the original
    // debug tool inventory or make a Control probe a new debug prerequisite.
    const inspect = state === "outage" ? vi.fn().mockRejectedValue(new Error("unavailable"))
      : vi.fn().mockResolvedValue(inspection(state === "invalid" ? "invalid" : "valid", state === "missing" ? [] : names));
    const prepare = vi.fn(async () => binding());
    const attempt = newMcpAgentSessionAttempt("debug", "model-a", "local", "MCP debug");
    await expect(startMcpAgentSession(attempt, () => prepareMcpSessionBinding("debug", inspect, prepare)))
      .resolves.toEqual({ id: "session-one" });
    expect(inspect).not.toHaveBeenCalled();
    expect(prepare).toHaveBeenCalledTimes(1);
    expect(calls.create).toHaveBeenCalledTimes(1);
  });

  it("retains the original debug inventory and approval behavior", async () => {
    // P3 debug -> enabled dynamic MCP family with original always-ask policy;
    // adding authoring cannot remove old server tests or enable unattended tools.
    await startMcpAgentSession(newMcpAgentSessionAttempt("debug", "model-a", "local", "MCP debug"), async () => binding());
    expect(calls.put.mock.calls[0][1].tools).toEqual([{ type: "mcp_toolset", mcp_server_name: "objects", default_config: { enabled: true, permission_policy: { type: "always_ask" } } }]);
    expect(calls.put.mock.calls[0][1].metadata).toEqual({ purpose: "mcp-debug" });
  });

  it("uses the generated transport fields in both existing consumers", () => {
    // B1 legacy HTTP + nullable credential -> normalized editor tag, null kept;
    // B2 Sandbox stdio + arguments -> same generated bytes, no invented env;
    // B3 caller mutation -> frozen copy; B4 no transport -> fail before save.
    const http = { ...binding().binding, credential: null };
    expect(mcpAgentBinding(http)).toEqual({ ...http, type: "url" });
    const stdio = { name: "sandbox", type: "sandbox_stdio" as const, command: "mcp-tool", args: ["--flag"], prompts_as_skills: true };
    const frozen = mcpAgentBinding(stdio);
    expect(frozen).toEqual(stdio);
    stdio.args.push("changed");
    expect(frozen.args).toEqual(["--flag"]);
    expect(() => mcpAgentBinding({ name: "invalid" } as McpPreparedBinding["binding"])).toThrow("no supported transport");
  });

  it("retries a lost publication response at its original revision without resaving", async () => {
    // R1 prepare/save succeed + publication response lost -> retain binding
    // and source=7; R2 retry -> same publish body/id, ONE save/prepare; then
    // create exact publication. A later config observation never changes intent.
    const prepare = vi.fn(async () => binding());
    calls.post.mockRejectedValueOnce(new Error("response lost"));
    const attempt = newMcpAgentSessionAttempt("object_authoring", "model-a", "local", "Object author");
    await expect(startMcpAgentSession(attempt, prepare)).rejects.toThrow("response lost");
    expect(calls.create).not.toHaveBeenCalled();
    await startMcpAgentSession(attempt, prepare);
    expect(prepare).toHaveBeenCalledTimes(1);
    expect(calls.put).toHaveBeenCalledTimes(1);
    expect(calls.post.mock.calls[0]).toEqual(calls.post.mock.calls[1]);
    expect(attempt.version).toBe(7);
  });

  it("retries only the original Session create after an unknown create response", async () => {
    // R3 exact source published + create response lost -> same body and
    // IdempotencyScope on retry; no new preparation, save or publication.
    calls.create.mockRejectedValueOnce(new Error("create response lost"));
    const prepare = vi.fn(async () => binding());
    const attempt = newMcpAgentSessionAttempt("debug", "model-a", "local", "MCP debug");
    await expect(startMcpAgentSession(attempt, prepare)).rejects.toThrow("create response lost");
    await startMcpAgentSession(attempt, prepare);
    expect(calls.create.mock.calls[0]).toEqual(calls.create.mock.calls[1]);
    expect(calls.put).toHaveBeenCalledTimes(1);
    expect(calls.post).toHaveBeenCalledTimes(1);
    expect(prepare).toHaveBeenCalledTimes(1);
  });

  it("does not create a Session from missing or mismatched publication evidence", async () => {
    // R4 missing/unsafe saved generation -> no publish/create; R5 mismatched
    // publication -> no create, original source remains available for retry.
    for (const generation of [undefined, 0, -1, Number.MAX_SAFE_INTEGER + 1]) {
      calls.put.mockResolvedValueOnce({ generation });
      await expect(startMcpAgentSession(newMcpAgentSessionAttempt("debug", "model-a", "local", "MCP debug"), async () => binding())).rejects.toThrow("source revision");
    }
    expect(calls.post).not.toHaveBeenCalled();
    calls.post.mockResolvedValueOnce({ source_revision: 8 });
    const attempt = newMcpAgentSessionAttempt("debug", "model-a", "local", "MCP debug");
    await expect(startMcpAgentSession(attempt, async () => binding())).rejects.toThrow("does not match");
    expect(attempt.sourceRevision).toBe(7);
    expect(calls.create).not.toHaveBeenCalled();
  });

  it.each(["before", "prepare", "save", "publish"] as const)("stops a Workspace handoff at the %s boundary and resumes only the original scope", async (stage) => {
    // C1 original scope frozen; C2 scope switches before/during a stage.
    // | switch after | prepare | save | publish | create |
    // | before       | 0       | 0    | 0       | 0      |
    // | prepare      | 1       | 0    | 0       | 0      |
    // | save         | 1       | 1    | 0       | 0      |
    // | publish      | 1       | 1    | 1       | 0      |
    // All completed calls belong to the original path. Returning to that
    // scope resumes confirmed stages without duplicate save/publication or a
    // new create identity. A new Workspace can never inherit this operation.
    const attempt = newMcpAgentSessionAttempt("object_authoring", "model-a", "local", "Object author");
    const prepare = vi.fn(async () => { if (stage === "prepare") calls.scope = "/foreign"; return binding(); });
    if (stage === "before") calls.scope = "/foreign";
    if (stage === "save") calls.put.mockImplementationOnce(async () => { calls.scope = "/foreign"; return { generation: 7 }; });
    if (stage === "publish") calls.post.mockImplementationOnce(async () => { calls.scope = "/foreign"; return { source_revision: 7 }; });
    await expect(startMcpAgentSession(attempt, prepare)).rejects.toThrow("Workspace changed");
    expect(prepare).toHaveBeenCalledTimes(stage === "before" ? 0 : 1);
    expect(calls.put).toHaveBeenCalledTimes(stage === "save" || stage === "publish" ? 1 : 0);
    expect(calls.post).toHaveBeenCalledTimes(stage === "publish" ? 1 : 0);
    expect(calls.create).not.toHaveBeenCalled();
    calls.scope = "";
    await startMcpAgentSession(attempt, async () => binding());
    expect(calls.put).toHaveBeenCalledTimes(1);
    expect(calls.post).toHaveBeenCalledTimes(1);
    expect(calls.create.mock.calls[0][1]).toBe(attempt.identity);
    expect(calls.put.mock.calls[0][0]).not.toContain("foreign");
    expect(calls.post.mock.calls[0][0]).not.toContain("foreign");
  });
});
