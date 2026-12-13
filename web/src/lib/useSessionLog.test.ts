import { QueryClient } from "@tanstack/react-query";
import { describe, expect, it, vi } from "vitest";
import {
  ManagedProjectionConflictError,
  managedSessionAdmission,
  projectManagedSessionRuntime,
} from "@awaken/managed-session-projection";
import type { InboundEvent, SessionEvent } from "./api/types";
import { ApiClientError, IdempotencyScope } from "./api/client";
import { captureSessionSend, executeSessionSend, retainedToolResponseScope, retrySessionSend, submitSessionSend, type SessionSendOwner } from "./useSessionLog/send";
import {
  isInitialManagedSessionPreparation,
  mergeCommittedSessionCache,
  projectSessionLogPresentation,
  reconcileSessionSendResponse,
  sessionHistoryRefetchInterval,
  sessionProjectionErrorKey,
} from "./useSessionLog";

const event = (value: Record<string, unknown>): SessionEvent => value as unknown as SessionEvent;
const idle = event({
  id: "idle",
  type: "session.status_idle",
  processed_at: "t0",
  stop_reason: { type: "end_turn" },
});

describe("idle Session history followup", () => {
  it("polls an accepted unprocessed input until its committed settlement, then stops", () => {
    // Causes: C1 the aggregate is live/idle/terminated; C2 a committed input
    // is absent/unprocessed/processed; C3 Event phase is idle/terminal.
    // Effects: E1 active Sessions poll; E2 an idle unprocessed input polls via
    // the same history authority; E3 processed, absent or terminal stops.
    // | Rule | Aggregate | Input | Event phase | Interval |
    // | R1 | live | absent | idle | 5s |
    // | R2 | idle | unprocessed | idle | 5s |
    // | R3 | idle | processed/absent | idle | off |
    // | R4 | terminated | unprocessed | idle | off |
    // | R5 | idle | unprocessed | terminal | off |
    const pending = event({ id: "current", type: "user.message", content: [{ type: "text", text: "task" }], processed_at: null });
    const processed = event({ ...pending, processed_at: "t1" });
    const terminal = event({ id: "done", type: "session.status_terminated", processed_at: "t2" });
    expect(sessionHistoryRefetchInterval(true, "idle", [idle])).toBe(5_000);
    expect(sessionHistoryRefetchInterval(false, "idle", [idle, pending])).toBe(5_000);
    expect(sessionHistoryRefetchInterval(false, "idle", [idle, processed])).toBe(false);
    expect(sessionHistoryRefetchInterval(false, "idle", [idle])).toBe(false);
    expect(sessionHistoryRefetchInterval(false, "terminated", [idle, pending])).toBe(false);
    expect(sessionHistoryRefetchInterval(false, "idle", [idle, pending, terminal])).toBe(false);
  });
});

describe("Session Events tool-response transport ownership", () => {
  const reply = (): InboundEvent[] => [{ type: "user.tool_confirmation", tool_use_id: "source-A", result: "deny", deny_message: "exact multiline\noriginal note" }];

  it("freezes an uncertain A across reads, prefix advance, later B and retry refusals", async () => {
    // U1 IO failure after A submission -> retain its full body/key/base/notes;
    // U2 same Await prefix17->22 or later B/current read cannot settle A;
    // U3 retry pre-admission refusal cannot disprove an earlier commit;
    // U4 a new B intent is refused; U5 retry sends identical A, decoded ACK
    // closes it. No authority is derived from note text or cursor sorting.
    const identity = new IdempotencyScope("session-events");
    const inbound = reply();
    const send = captureSessionSend("/v1/sessions/A", ["events", "A"], inbound, identity,
      { toolUseId: "source-A", scope: "thread/run/await-7002", decision: "deny" });
    const originalBody = structuredClone(send.request), originalHeaders = { ...send.headers };
    const fault = vi.fn().mockRejectedValueOnce(new TypeError("lost ACK"))
      .mockRejectedValueOnce(new ApiClientError(403, "permission_error", "permission revoked"))
      .mockResolvedValueOnce({});
    await expect(executeSessionSend(send, fault)).rejects.toThrow("lost ACK");
    expect(send.uncertain).toBe(true);
    (inbound[0] as { deny_message?: string }).deny_message = "edited note cannot replace A";
    expect(send.request).toEqual(originalBody);
    expect(retainedToolResponseScope(send.toolResponse, "source-A")).toBe("thread/run/await-7002");
    expect(retainedToolResponseScope(send.toolResponse, "source-B")).toBeUndefined();
    expect(() => captureSessionSend("/v1/sessions/B", ["events", "B"], reply(), identity, undefined, send)).toThrow("unresolved");
    await expect(executeSessionSend(send, fault)).rejects.toThrow("revoked");
    expect(send.uncertain).toBe(true);
    await expect(executeSessionSend(send, fault)).resolves.toEqual({});
    expect(send.uncertain).toBe(false);
    for (const call of fault.mock.calls) expect(call).toEqual(["/v1/sessions/A/events", originalBody, originalHeaders]);
    expect(identity.headersFor(originalBody)).not.toEqual(originalHeaders);
  });

  it("synchronously fences two direct sends and an unknown catch before any render", async () => {
    // U9 direct A then changed B in the SAME synchronous turn -> only A is
    // captured/submitted. U10 unknown catch then immediate B (no React render)
    // -> still refused. U11 repeated explicit Retry shares A's one in-flight
    // promise, original variables/body/key and original query scope.
    const owner: SessionSendOwner = {}, identity = new IdempotencyScope("events");
    const captureA = vi.fn(() => captureSessionSend("/v1/sessions/A", ["events", "A"], reply(), identity));
    const captureB = vi.fn(() => captureSessionSend("/v1/sessions/B", ["events", "B"], reply(), identity));
    const post = vi.fn().mockRejectedValueOnce(new TypeError("lost ACK")).mockResolvedValueOnce({});
    const dispatch = vi.fn(send => executeSessionSend(send, post));
    const a = submitSessionSend(owner, captureA, dispatch);
    await expect(submitSessionSend(owner, captureB, dispatch)).rejects.toThrow("unresolved");
    expect(captureB).not.toHaveBeenCalled();
    await expect(a).rejects.toThrow("lost ACK");
    await expect(submitSessionSend(owner, captureB, dispatch)).rejects.toThrow("unresolved");
    expect(captureB).not.toHaveBeenCalled();
    const retained = owner.attempt;
    const retry = retrySessionSend(owner, dispatch);
    expect(retrySessionSend(owner, dispatch)).toBe(retry);
    await retry;
    expect(dispatch.mock.calls[1]![0]).toBe(retained);
    expect(post.mock.calls[1]).toEqual(post.mock.calls[0]);
    expect(owner.attempt).toBeUndefined();
    expect(owner.promise).toBeUndefined();
  });

  it("distinguishes proven initial refusal from an unknown outcome and an accepted ACK", async () => {
    // U6 only the exact original PEP typed 401/403 proves initial pre-admission
    // refusal. U7 generic 409/5xx/decode errors stay unknown. U8 positive ACK +
    // later reconciliation failure closes the identity, never becomes unknown;
    // original receipt/history errors still fail projection admission closed.
    for (const cause of [new ApiClientError(401, "authentication_error", "auth"), new ApiClientError(403, "permission_error", "denied"),
      new ApiClientError(409, "conflict_error", "unknown admission"), new ApiClientError(503, "api_error", "unavailable"), new SyntaxError("decode")]) {
      const send = captureSessionSend("/v1/sessions/A", ["events", "A"], reply(), new IdempotencyScope("events"));
      await expect(executeSessionSend(send, vi.fn().mockRejectedValue(cause))).rejects.toBe(cause);
      expect(send.uncertain).toBe(!(cause instanceof ApiClientError && [401,403].includes(cause.status)));
    }
    const qc = new QueryClient(), key = ["events", "A"];
    const send = captureSessionSend("/v1/sessions/A", key, reply(), new IdempotencyScope("events"));
    send.uncertain = true;
    const ack = await executeSessionSend(send, vi.fn().mockResolvedValue({}));
    await expect(reconcileSessionSendResponse(qc, send.queryKey, ack,
      vi.fn().mockRejectedValue(new Error("history unavailable")))).rejects.toThrow("history unavailable");
    expect(send.uncertain).toBe(false);
    expect(qc.getQueryData(["events", "B"])).toBeUndefined();
    // The actual hook's refetchQueries follows its original non-throwing
    // observer contract: the read error stays on A's query and cannot reject a
    // known accepted mutation (which would restore a duplicate unsent message).
    await qc.fetchQuery({ queryKey: key, retry: false, queryFn: () => Promise.reject(new Error("history unavailable")) }).catch(() => undefined);
    await expect(reconcileSessionSendResponse(qc, send.queryKey, ack,
      () => qc.refetchQueries({ queryKey: send.queryKey, exact: true }))).resolves.toBeUndefined();
    expect(qc.getQueryState(key)?.error?.message).toBe("history unavailable");
    const decodedWrong = captureSessionSend("/v1/sessions/A", key, reply(), new IdempotencyScope("events"));
    await expect(executeSessionSend(decodedWrong, vi.fn().mockResolvedValue(null))).rejects.toThrow("acknowledgement");
    expect(decodedWrong.uncertain).toBe(true);
  });
});

describe("Session receipt-to-query projection decision table", () => {
  /**
   * Cause/effect rules: C1 POST receipt is user.message/user.interrupt; C2 its
   * processed_at is U/P while aggregate is stale idle. Effects: E1 the shared
   * query changes synchronously; E2 U immediately records resolving input,
   * denies another message, and permits interrupt; E3 the same immutable receipt
   * enriched to P keeps its position and lets lifecycle+aggregate decide.
   */
  it("projects accepted message and interrupt receipts before refetch", () => {
    const receipts = [
      { id: "message", type: "user.message", content: [] },
      { id: "interrupt", type: "user.interrupt" },
    ];
    for (const receipt of receipts) {
      const qc = new QueryClient();
      const key = ["session-events", receipt.id] as const;
      qc.setQueryData<SessionEvent[]>(key, [idle]);

      mergeCommittedSessionCache(qc, key, [event({ ...receipt, processed_at: null })]);
      const unprocessed = projectManagedSessionRuntime(qc.getQueryData<SessionEvent[]>(key) ?? []);
      expect([...unprocessed.resolvingInputIds], receipt.type).toEqual([receipt.id]);
      expect(managedSessionAdmission(unprocessed, "idle"), receipt.type).toMatchObject({
        canSendMessage: false,
        canInterrupt: true,
      });

      mergeCommittedSessionCache(qc, key, [event({ ...receipt, processed_at: "t1" })]);
      const committed = qc.getQueryData<SessionEvent[]>(key) ?? [];
      const processed = projectManagedSessionRuntime(committed);
      expect(committed.map(({ id }) => id), receipt.type).toEqual(["idle", receipt.id]);
      expect(processed.resolvingInputIds.size, receipt.type).toBe(0);
      expect(managedSessionAdmission(processed, "idle").canSendMessage, receipt.type).toBe(true);
    }
  });

  /**
   * Cause/effect rule: C1 a POST/SSE receipt reuses a committed id but changes
   * immutable material -> E1 keep the first fact, E2 publish the typed projection
   * conflict on the shared health key, and E3 deny admission even if stale
   * aggregate/event lifecycle would otherwise allow input.
   */
  it("publishes a conflicting receipt and fails admission closed", () => {
    const qc = new QueryClient();
    const key = ["session-events", "conflict"] as const;
    const first = event({
      id: "message",
      type: "user.message",
      content: [{ type: "text", text: "first" }],
      processed_at: "t1",
    });
    qc.setQueryData<SessionEvent[]>(key, [idle, first]);

    expect(() => mergeCommittedSessionCache(qc, key, [event({
      ...first,
      content: [{ type: "text", text: "changed" }],
    })])).toThrow(ManagedProjectionConflictError);

    expect(qc.getQueryData<SessionEvent[]>(key)).toEqual([idle, first]);
    const projectionError = qc.getQueryData<Error>(sessionProjectionErrorKey(key));
    expect(projectionError).toBeInstanceOf(ManagedProjectionConflictError);
    const runtime = projectManagedSessionRuntime(qc.getQueryData<SessionEvent[]>(key) ?? []);
    expect(managedSessionAdmission(runtime, "idle", projectionError == null).canSendMessage)
      .toBe(false);
    // H3 a later valid full read cannot silently clear an immutable conflict.
    mergeCommittedSessionCache(qc, key, [idle, first], "authoritative-history");
    expect(qc.getQueryData(sessionProjectionErrorKey(key))).toBe(projectionError);
  });

  /**
   * Cause/effect rule: C1 the official send response omits optional `data`;
   * C2 the cached aggregate/events can still be stale idle. Effect: the shared
   * mutation remains pending until its authoritative events refetch settles,
   * so no transport-complete window can reopen admission from stale state.
   */
  it("waits for authoritative reconciliation when a send response omits data", async () => {
    const qc = new QueryClient();
    const key = ["session-events", "optional-receipt"] as const;
    let resolveRefetch!: () => void;
    const refetch = vi.fn(() => new Promise<void>((resolve) => {
      resolveRefetch = resolve;
    }));
    let settled = false;

    const reconciliation = reconcileSessionSendResponse(qc, key, {}, refetch)
      .then(() => { settled = true; });
    await Promise.resolve();

    expect(refetch).toHaveBeenCalledOnce();
    expect(settled).toBe(false);

    resolveRefetch();
    await reconciliation;
    expect(settled).toBe(true);
  });

  /**
   * Cause/effect rule: C1 an SSE observation for t2 arrives before the in-flight
   * official ascending history [t1,t2]; C2 t2 overlaps by immutable identity.
   * Effects: E1 reconcile through the same identity/maturity merge, E2 rebuild
   * distinct-id order from authoritative history, and E3 project the actual
   * latest idle state instead of the arrival-order running inversion.
   */
  it("restores authoritative history order after an SSE-before-list race", () => {
    const qc = new QueryClient();
    const key = ["session-events", "ordering-race"] as const;
    const running = event({
      id: "running",
      type: "session.status_running",
      processed_at: "t1",
    });

    mergeCommittedSessionCache(qc, key, [idle]);
    // H1 SSE-before-history -> unread health, even when a frame seeds the
    // Query cache. H2 complete history -> the SAME health coordinate becomes
    // healthy; subsequent observations retain it without another state owner.
    expect(qc.getQueryData(sessionProjectionErrorKey(key))).toBeUndefined();
    mergeCommittedSessionCache(
      qc,
      key,
      [running, event({ ...idle })],
      "authoritative-history",
    );

    const ordered = qc.getQueryData<SessionEvent[]>(key) ?? [];
    expect(ordered.map(({ id }) => id)).toEqual(["running", "idle"]);
    expect(ordered[1]).toBe(idle);
    expect(qc.getQueryData(sessionProjectionErrorKey(key))).toBeNull();
    const runtime = projectManagedSessionRuntime(ordered);
    expect(runtime.phase).toBe("idle");
    expect(managedSessionAdmission(runtime, "idle").canSendMessage).toBe(true);
  });

  /**
   * Cause/effect graph: C1 committed phase is idle/terminal; C2 the one Events
   * POST is pending/settled; C3 projection is healthy/damaged. Effects: E1 one
   * presentation drives phase, activity, and every input control; E2 sending
   * overlays submitting and denies concurrent input; E3 terminal truth is
   * absorbing; E4 damaged nonterminal projection exposes only recovery.
   *
   * | Rule | Durable | Send | Projection | Effects |
   * |---|---|---|---|---|
   * | S1 | idle | settled | healthy | idle/inactive/message |
   * | S2 | idle | pending | healthy | submitting/active/deny all |
   * | S3 | terminal | pending | damaged | terminal/inactive/deny all |
   * | S4 | idle | settled | Events GET error | recovery-only |
   * | S5 | idle | pending | Events GET error | submitting/active/deny all |
   */
  it("projects one presentation for status, Transcript, and every input control", () => {
    const runtime = projectManagedSessionRuntime([idle]);
    expect(projectSessionLogPresentation({
      runtime,
      sessionStatus: "idle",
      projectionHealthy: true,
      initialPreparation: false,
      sendPending: false,
    })).toMatchObject({
      phase: "idle",
      active: false,
      sending: false,
      needsRecovery: false,
      admission: { canSendMessage: true, canResolveTools: false, canInterrupt: false },
    });
    expect(projectSessionLogPresentation({
      runtime,
      sessionStatus: "idle",
      projectionHealthy: true,
      initialPreparation: false,
      sendPending: true,
    })).toMatchObject({
      phase: "submitting",
      active: true,
      sending: true,
      needsRecovery: false,
      admission: { canSendMessage: false, canResolveTools: false, canInterrupt: false },
    });
    const terminal = projectManagedSessionRuntime([event({
      id: "terminated",
      type: "session.status_terminated",
      processed_at: "t1",
    })]);
    expect(projectSessionLogPresentation({
      runtime: terminal,
      sessionStatus: "terminated",
      projectionHealthy: false,
      initialPreparation: false,
      sendPending: true,
    })).toMatchObject({
      phase: "terminated",
      active: false,
      sending: true,
      needsRecovery: false,
      admission: { canSendMessage: false, canResolveTools: false, canInterrupt: false },
    });
    expect(projectSessionLogPresentation({
      runtime,
      sessionStatus: "idle",
      projectionHealthy: false,
      initialPreparation: false,
      sendPending: false,
    })).toMatchObject({
      phase: "idle",
      active: false,
      needsRecovery: true,
      admission: { canSendMessage: false, canResolveTools: false, canInterrupt: true },
    });
    expect(projectSessionLogPresentation({
      runtime,
      sessionStatus: "idle",
      projectionHealthy: false,
      initialPreparation: false,
      sendPending: true,
    })).toMatchObject({
      phase: "submitting",
      active: true,
      sending: true,
      needsRecovery: true,
      admission: { canSendMessage: false, canResolveTools: false, canInterrupt: false },
    });
  });

  /**
   * Cause/effect table for the one public-state ambiguity: both an initial
   * worker preparation and recovery are projected as `rescheduling`. Only a
   * healthy, authoritatively loaded, empty history with an unknown Event phase
   * proves the former. Every missing or contradictory fact stays denied.
   */
  it("opens only a proven-empty initial worker preparation", () => {
    const unknown = projectManagedSessionRuntime([]);
    const running = { ...unknown, phase: "running" as const };

    expect(isInitialManagedSessionPreparation(true, 0, unknown, "rescheduling"))
      .toBe(true);
    expect(isInitialManagedSessionPreparation(false, 0, unknown, "rescheduling"))
      .toBe(false);
    expect(isInitialManagedSessionPreparation(true, 1, unknown, "rescheduling"))
      .toBe(false);
    expect(isInitialManagedSessionPreparation(true, 0, running, "rescheduling"))
      .toBe(false);
    expect(isInitialManagedSessionPreparation(true, 0, unknown, "idle"))
      .toBe(false);
    expect(isInitialManagedSessionPreparation(true, 0, unknown, undefined))
      .toBe(false);
  });
});
