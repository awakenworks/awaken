import { beforeEach, describe, expect, it, vi } from "vitest";
import { BLANK_AGENT_CONFIG } from "../components/agent/AgentEditorChrome";
import type { Session } from "./api/types";
import { comparisonSignature, disposeAgentComparison, executeAgentComparison, selectComparisonAttempt, type AgentComparisonInput } from "./agent-comparison";

const mocks = vi.hoisted(() => ({ create: vi.fn(), register: vi.fn(), release: vi.fn() }));
vi.mock("./api/client", async (original) => ({ ...(await original()), createManagedSession: mocks.create }));
vi.mock("./draft-preview", async (original) => ({ ...(await original()), registerDraftPreview: mocks.register, releaseDraftPreview: mocks.release }));
const input = (): AgentComparisonInput => ({
  draft: { ...BLANK_AGENT_CONFIG, id: "reviewer", system: "Draft rules." }, resources: [],
  published: { id: "reviewer", version: 2 }, environmentId: "env_test", task: "Review the same order.",
  titles: { draft: "Draft", published: "Published v2" },
});
const session = (id: string) => ({ id, agent: { id, version: 2 }, status: "idle" }) as Session;

describe("paired test creation decision table", () => {
  beforeEach(() => { vi.clearAllMocks(); mocks.register.mockResolvedValue(undefined); mocks.release.mockResolvedValue(undefined); });
  it("freezes one task and Environment and creates actual Draft/published targets without authoring writes", async () => {
    // C1 complete candidate+exact publication -> two independent canonical
    // Session creates; E1 identical first-task batch/Environment; E2 publication
    // remains exact and Draft stays temporary. C2 edit after launch -> neither
    // request changes. No save/publish/validation test writer is introduced.
    mocks.create.mockImplementation(async (request) => session(typeof request.agent === "string" ? request.agent : request.agent.id));
    const selected = input();
    const attempt = selectComparisonAttempt(undefined, selected);
    selected.draft.system = "Later edit.";
    selected.task = "Different order.";
    const result = await executeAgentComparison(attempt);
    expect(result.draft.session).toBeDefined(); expect(result.published.session).toBeDefined();
    expect(mocks.register).toHaveBeenCalledWith(attempt.previewId, expect.objectContaining({ system: "Draft rules." }), []);
    const requests = mocks.create.mock.calls.map(([request]) => request);
    expect(requests.map(({ initial_events }) => initial_events)).toEqual([
      [{ type: "user.message", content: [{ type: "text", text: "Review the same order." }] }],
      [{ type: "user.message", content: [{ type: "text", text: "Review the same order." }] }],
    ]);
    expect(requests.every(({ environment_id }) => environment_id === "env_test")).toBe(true);
    expect(requests.find(({ agent }) => typeof agent !== "string")?.agent).toEqual({ id: "reviewer", type: "agent", version: 2 });
    expect(requests.find(({ agent }) => typeof agent === "string")?.agent).toBe(attempt.previewId);
  });
  it("retains unknown create identity, retries only the failed side and preserves a committed side", async () => {
    // C3 one side ACKed + other acknowledgement lost -> partial receipts;
    // C4 retry same intent -> same idempotency key/body and no successful-side
    // re-execution. C5 changed intent -> fresh identity, never reuse old input.
    const calls: Array<{ agent: string; key: string; request: unknown }> = [];
    let lost = true;
    mocks.create.mockImplementation(async (request, identity) => {
      const agent = typeof request.agent === "string" ? request.agent : request.agent.id;
      calls.push({ agent, key: identity.headersFor(request)["idempotency-key"], request });
      if (agent === "reviewer" && lost) { lost = false; throw new Error("acknowledgement unknown"); }
      return session(agent);
    });
    const selected = input();
    const attempt = selectComparisonAttempt(undefined, selected);
    const first = await executeAgentComparison(attempt);
    expect(first.draft.session).toBeDefined(); expect(first.published.error?.message).toBe("acknowledgement unknown");
    const repeated = await executeAgentComparison(attempt);
    expect(repeated.published.session).toBeDefined(); expect(repeated.draft.session).toBe(first.draft.session);
    expect(calls.filter(({ agent }) => agent === attempt.previewId)).toHaveLength(1);
    const publication = calls.filter(({ agent }) => agent === "reviewer");
    expect(publication[0].key).toBe(publication[1].key); expect(publication[0].request).toEqual(publication[1].request);
    expect(mocks.register).toHaveBeenCalledTimes(1);
    expect(selectComparisonAttempt(attempt, selected)).toBe(attempt);
    expect(selectComparisonAttempt(attempt, { ...selected, task: "New task." }).previewId).not.toBe(attempt.previewId);
  });
  it("coalesces concurrent setup and defers projection cleanup until creation settles", async () => {
    // C6 double intent while pending -> one create per side. C7 leave view
    // while setup pending -> no premature projection deletion, no Session
    // cancellation; only the private Preview retires after both outcomes.
    let complete!: () => void;
    const held = new Promise<void>((resolve) => { complete = resolve; });
    mocks.create.mockImplementation(async (request) => { await held; return session(typeof request.agent === "string" ? request.agent : request.agent.id); });
    const attempt = selectComparisonAttempt(undefined, input());
    const first = executeAgentComparison(attempt);
    const second = executeAgentComparison(attempt);
    await Promise.resolve(); await Promise.resolve();
    disposeAgentComparison(attempt);
    expect(mocks.release).not.toHaveBeenCalled();
    complete(); await Promise.all([first, second]);
    expect(mocks.create).toHaveBeenCalledTimes(2); expect(mocks.register).toHaveBeenCalledTimes(1);
    expect(mocks.release).toHaveBeenCalledWith(attempt.previewId);
  });
  it("rejects unrepresentable versions and binds every execution condition in its signature", () => {
    // C8 unsafe publication -> zero effects; C9 task/environment/revision or
    // candidate/resource changes -> new operation. Locale-only display titles
    // do not duplicate a previously accepted business task.
    expect(() => selectComparisonAttempt(undefined, { ...input(), published: { id: "reviewer", version: Number.MAX_SAFE_INTEGER + 1 } })).toThrow();
    const source = input(); const signature = comparisonSignature(source);
    expect(comparisonSignature({ ...source, titles: { draft: "草稿", published: "版本" } })).toBe(signature);
    for (const next of [ { ...source, task: "New" }, { ...source, environmentId: "other" },
      { ...source, published: { id: "reviewer", version: 3 } }, { ...source, draft: { ...source.draft, system: "changed" } },
    ]) expect(comparisonSignature(next)).not.toBe(signature);
    expect(mocks.create).not.toHaveBeenCalled();
  });
});
