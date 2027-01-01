import { describe, expect, it, vi } from "vitest";
import type { AgentConfig } from "../../lib/api/types";
import {
  DraftRevisionCoordinator,
  buildPublishPayload,
  mintValidatedPublishTicket,
  reconcileDraftBeforePublish,
} from "./publishRevisionSync";

function draft(overrides: Partial<AgentConfig> = {}): AgentConfig {
  return {
    id: "ticket-triage-assistant",
    name: "客户工单分级助手",
    description: "初始描述",
    generation: 1,
    model: { mode: "auto" },
    system: "你是客户工单分级助手。",
    tools: [],
    tool_overrides: [],
    mcp_servers: [],
    skills: [],
    plugins: [],
    plugin_config: {},
    context_policy: { kind: "keep_all" },
    max_steps: 8,
    ...overrides,
  } as AgentConfig;
}

describe("reconcileDraftBeforePublish (DT-PUBLISH-SYNC)", () => {
  it("R1: keeps current clean draft when server generation has not advanced", async () => {
    const local = draft({ generation: 1 });
    const applySyncedConfig = vi.fn();
    const saveDirty = vi.fn();
    const fetchSaved = vi.fn().mockResolvedValue(draft({ generation: 1 }));

    const outcome = await reconcileDraftBeforePublish({
      agentId: local.id,
      dirty: false,
      savedDraftAvailable: true,
      config: local,
      getLatestConfig: () => local,
      isCurrent: () => true,
      saveDirty,
      fetchSaved,
      applySyncedConfig,
    });

    expect(outcome).toEqual({
      status: "ready",
      body: local,
      sourceRevision: 1,
      refreshedFromServer: false,
    });
    expect(saveDirty).not.toHaveBeenCalled();
    expect(applySyncedConfig).not.toHaveBeenCalled();
  });

  it("R2: hydrates newer server generation when Assistant patched draft before UI event settled", async () => {
    const local = draft({ generation: 1, description: "旧描述" });
    const serverPatched = draft({
      generation: 2,
      description: "支持 P0-P3 四级工单自动分级，只读自动放行、写入人工审批。",
    });
    const applySyncedConfig = vi.fn();

    const outcome = await reconcileDraftBeforePublish({
      agentId: local.id,
      dirty: false,
      savedDraftAvailable: true,
      config: local,
      getLatestConfig: () => local,
      isCurrent: () => true,
      saveDirty: vi.fn(),
      fetchSaved: vi.fn().mockResolvedValue(serverPatched),
      applySyncedConfig,
    });

    expect(outcome.status).toBe("ready");
    if (outcome.status === "ready") {
      expect(outcome.sourceRevision).toBe(2);
      expect(outcome.refreshedFromServer).toBe(true);
      expect(outcome.body.description).toBe(serverPatched.description);
    }
    expect(applySyncedConfig).toHaveBeenCalledTimes(1);
    expect(applySyncedConfig).toHaveBeenCalledWith(serverPatched);
  });

  it("R3: awaits an in-flight Assistant draft refresh before reading and publishing", async () => {
    let latest = draft({ generation: 1, description: "旧描述" });
    const order: string[] = [];
    let finishRefresh!: () => void;
    const refreshPromise = new Promise<void>((resolve) => {
      finishRefresh = () => {
        order.push("refresh-done");
        latest = draft({ generation: 2, description: "助手更新后的描述" });
        resolve();
      };
    });

    const applySyncedConfig = vi.fn();
    const fetchSaved = vi.fn(async () => {
      order.push("fetch-saved");
      return latest;
    });

    const pending = reconcileDraftBeforePublish({
      agentId: latest.id,
      dirty: false,
      savedDraftAvailable: true,
      config: latest,
      awaitInFlightRefresh: () => refreshPromise,
      getLatestConfig: () => latest,
      isCurrent: () => true,
      saveDirty: vi.fn(),
      fetchSaved,
      applySyncedConfig,
    });

    await Promise.resolve();
    expect(fetchSaved).not.toHaveBeenCalled();
    finishRefresh();

    const outcome = await pending;
    expect(order).toEqual(["refresh-done", "fetch-saved"]);
    expect(outcome.status).toBe("ready");
    if (outcome.status === "ready") {
      expect(outcome.sourceRevision).toBe(2);
      expect(outcome.refreshedFromServer).toBe(false);
    }
    expect(applySyncedConfig).not.toHaveBeenCalled();
  });

  it("R4: persists dirty local edits and returns the new server generation synchronously without overwriting UI", async () => {
    const local = draft({ generation: 1, description: "人工手动修改的描述" });
    const saveDirty = vi.fn().mockResolvedValue(3);
    const fetchSaved = vi.fn();
    const applySyncedConfig = vi.fn();

    const outcome = await reconcileDraftBeforePublish({
      agentId: local.id,
      dirty: true,
      savedDraftAvailable: true,
      config: local,
      getLatestConfig: () => local,
      isCurrent: () => true,
      saveDirty,
      fetchSaved,
      applySyncedConfig,
    });

    expect(saveDirty).toHaveBeenCalledTimes(1);
    expect(fetchSaved).not.toHaveBeenCalled();
    expect(applySyncedConfig).not.toHaveBeenCalled();
    expect(outcome.status).toBe("ready");
    if (outcome.status === "ready") {
      expect(outcome.sourceRevision).toBe(3);
      expect(outcome.body.generation).toBe(3);
      expect(outcome.body.description).toBe("人工手动修改的描述");
    }
  });

  it("R5: skips fetchSaved for a new unsaved Agent", async () => {
    const local = draft({ id: "", generation: undefined });
    const fetchSaved = vi.fn();
    const outcome = await reconcileDraftBeforePublish({
      agentId: "new-agent",
      dirty: false,
      savedDraftAvailable: false,
      config: local,
      getLatestConfig: () => local,
      isCurrent: () => true,
      saveDirty: vi.fn(),
      fetchSaved,
      applySyncedConfig: vi.fn(),
    });

    expect(fetchSaved).not.toHaveBeenCalled();
    expect(outcome).toEqual({
      status: "ready",
      body: { ...local, id: "new-agent" },
      sourceRevision: undefined,
      refreshedFromServer: false,
    });
  });

  it("R6: aborts cleanly as superseded when context changes across async boundaries", async () => {
    const local = draft({ generation: 1 });
    const applySyncedConfig = vi.fn();

    let current = true;
    const r6a = await reconcileDraftBeforePublish({
      agentId: local.id,
      dirty: false,
      savedDraftAvailable: true,
      config: local,
      awaitInFlightRefresh: async () => { current = false; },
      getLatestConfig: () => local,
      isCurrent: () => current,
      saveDirty: vi.fn(),
      fetchSaved: vi.fn(),
      applySyncedConfig,
    });
    expect(r6a).toEqual({ status: "superseded" });

    current = true;
    const r6b = await reconcileDraftBeforePublish({
      agentId: local.id,
      dirty: false,
      savedDraftAvailable: true,
      config: local,
      getLatestConfig: () => local,
      isCurrent: () => current,
      saveDirty: vi.fn(),
      fetchSaved: async () => {
        current = false;
        return draft({ generation: 2 });
      },
      applySyncedConfig,
    });
    expect(r6b).toEqual({ status: "superseded" });

    current = true;
    const r6c = await reconcileDraftBeforePublish({
      agentId: local.id,
      dirty: true,
      savedDraftAvailable: true,
      config: local,
      getLatestConfig: () => local,
      isCurrent: () => current,
      saveDirty: async () => {
        current = false;
        return 2;
      },
      fetchSaved: vi.fn(),
      applySyncedConfig,
    });
    expect(r6c).toEqual({ status: "superseded" });
    expect(applySyncedConfig).not.toHaveBeenCalled();
  });

  it("R7: monotonic revision guard prevents out-of-order stale server reads from downgrading local revision", async () => {
    const local = draft({ generation: 4, description: "最新描述" });
    const stale = draft({ generation: 2, description: "乱序旧回包" });
    const applySyncedConfig = vi.fn();

    const outcome = await reconcileDraftBeforePublish({
      agentId: local.id,
      dirty: false,
      savedDraftAvailable: true,
      config: local,
      getLatestConfig: () => local,
      isCurrent: () => true,
      saveDirty: vi.fn(),
      fetchSaved: vi.fn().mockResolvedValue(stale),
      applySyncedConfig,
    });

    expect(outcome).toEqual({
      status: "ready",
      body: local,
      sourceRevision: 4,
      refreshedFromServer: false,
    });
    expect(applySyncedConfig).not.toHaveBeenCalled();
  });
});

describe("DraftRevisionCoordinator & ValidatedPublishTicket", () => {
  it("serializes concurrent assistant refresh and publish commands in strict FIFO order without interleaving", async () => {
    const coordinator = new DraftRevisionCoordinator();
    const trace: string[] = [];
    let releaseRefresh!: () => void;

    const refresh = coordinator.enqueue(async () => {
      trace.push("refresh:start");
      await new Promise<void>((resolve) => { releaseRefresh = resolve; });
      coordinator.observeRevision(2);
      trace.push("refresh:end");
      return 2;
    });

    const publish = coordinator.enqueue(async () => {
      trace.push(`publish:start@rev${coordinator.watermark()}`);
      trace.push("publish:end");
      return coordinator.watermark();
    });

    await Promise.resolve();
    expect(trace).toEqual(["refresh:start"]);
    releaseRefresh();

    expect(await refresh).toBe(2);
    expect(await publish).toBe(2);
    expect(trace).toEqual(["refresh:start", "refresh:end", "publish:start@rev2", "publish:end"]);
  });

  it("enforces monotonic OCC revision watermark and rejects stale out-of-order revisions", () => {
    const coordinator = new DraftRevisionCoordinator();
    expect(coordinator.watermark()).toBeUndefined();
    expect(coordinator.observeRevision(3)).toBe(3);
    expect(coordinator.isStaleRevision(2)).toBe(true);
    expect(coordinator.isStaleRevision(3)).toBe(false);
    expect(coordinator.observeRevision(2)).toBe(3);
    expect(coordinator.observeRevision(5)).toBe(5);
    coordinator.reset();
    expect(coordinator.watermark()).toBeUndefined();
    expect(coordinator.isStaleRevision(1)).toBe(false);
  });

  it("builds publish request payloads exclusively from a minted ValidatedPublishTicket", () => {
    const ticket = mintValidatedPublishTicket({
      workspaceId: "default",
      agentId: "ticket-triage-assistant",
      body: draft({ generation: 7 }),
      sourceRevision: 7,
      refreshedFromServer: true,
      editEpoch: 2,
      refreshEpoch: 4,
    });
    expect(buildPublishPayload(ticket, 11)).toEqual({
      source_revision: 7,
      resource_revision: 11,
    });
  });
});
