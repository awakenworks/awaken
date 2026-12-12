import { beforeEach, expect, it, vi } from "vitest";
import { IdempotencyScope } from "./api/client";
import { startPreparedAgentSession, type PreparedAgentSessionAttempt } from "./agent-session-preparation";
import { modelTestAgentConfig } from "../surfaces/models";
const calls = vi.hoisted(() => ({ put: vi.fn(), post: vi.fn(), create: vi.fn(), scope: "" }));
vi.mock("./api/client", async original => ({ ...(await original()), api: { put: calls.put, post: calls.post }, createManagedSession: calls.create, ws: (path: string) => calls.scope + path }));
function attempt(): PreparedAgentSessionAttempt {
  const config = modelTestAgentConfig({ mode: "target", backend_ref: "genai", target: { model_id: "m", provider_id: "p", protocol_endpoint_id: "exact", api_dialect: "open_ai_chat" } });
  return { id: config.id, config, scope: "/v1/", environment: "env_default", title: "Model test", resourceRevision: 0, identity: new IdempotencyScope("test") };
}
beforeEach(() => {
  vi.clearAllMocks(); calls.scope = "";
  calls.put.mockResolvedValue({ generation: 7 }); calls.post.mockResolvedValue({ source_revision: 7 }); calls.create.mockResolvedValue({ id: "s" });
});
it("a model check creates the exact acknowledged publication and returns its one Session", async () => {
  // DT-P1 saved source=7 AND matching publication -> exact Agent v7; a newer
  // catalog/default cannot redirect execution. P2 repeated start after ACK ->
  // return original receipt, zero additional saves/publications/creates.
  const a = attempt(); await startPreparedAgentSession(a); await startPreparedAgentSession(a);
  expect(calls.create.mock.calls[0][0]).toMatchObject({ agent: { type: "agent", id: a.id, version: 7 }, vault_ids: [] });
  expect(calls.put).toHaveBeenCalledTimes(1); expect(calls.post).toHaveBeenCalledTimes(1); expect(calls.create).toHaveBeenCalledTimes(1);
  expect(calls.post.mock.calls[0][1]).toEqual({ source_revision: 7, resource_revision: 0 });
});
it.each(["publish", "create"])("unknown %s resumes only that stage with its original identity", async stage => {
  // DT-P3 publication loss -> replay exact source; DT-P4 Session response loss
  // -> original object/key/payload, no new publication, including after a locale
  // update. Validation is owned by publication, not a second browser validator.
  const a = attempt();
  (stage === "publish" ? calls.post : calls.create).mockRejectedValueOnce(new Error("response lost"));
  await expect(startPreparedAgentSession(a)).rejects.toThrow("response lost");
  const request = a.request; await startPreparedAgentSession(a);
  expect(calls.put).toHaveBeenCalledTimes(1); expect(calls.post).toHaveBeenCalledTimes(stage === "publish" ? 2 : 1);
  if (stage === "create") {
    expect(a.request).toBe(request); expect(calls.create.mock.calls[0]).toEqual(calls.create.mock.calls[1]);
  } else expect(calls.post.mock.calls[0]).toEqual(calls.post.mock.calls[1]);
});
it.each([0, undefined, Number.MAX_SAFE_INTEGER + 1])("missing/unsafe source %s stops before publication", async generation => {
  // DT-P5 no exact safe source -> no publish and no Session. No latest fallback.
  calls.put.mockResolvedValue({ generation }); await expect(startPreparedAgentSession(attempt())).rejects.toThrow("source revision");
  expect(calls.post).not.toHaveBeenCalled(); expect(calls.create).not.toHaveBeenCalled();
});
it("a mismatched publication and a Workspace handoff both stop before Session creation", async () => {
  // DT-P6 saved 7 but response 8 -> refuse; DT-P7 original Workspace lost
  // between publish/create -> refuse original operation in the foreign scope.
  const a = attempt(); calls.post.mockResolvedValueOnce({ source_revision: 8 });
  await expect(startPreparedAgentSession(a)).rejects.toThrow("does not match");
  calls.post.mockImplementationOnce(async () => { calls.scope = "/foreign"; return { source_revision: 7 }; });
  await expect(startPreparedAgentSession(a)).rejects.toThrow("Workspace changed");
  expect(calls.create).not.toHaveBeenCalled();
});
