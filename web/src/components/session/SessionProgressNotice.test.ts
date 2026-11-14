import { EMPTY_LIVE_PREVIEW, projectManagedSessionRuntime } from "@awaken/managed-session-projection";
import { describe, expect, it, vi } from "vitest";
import type { SessionEvent } from "../../lib/api/types";
import { projectSessionLogPresentation, type SessionLog } from "../../lib/useSessionLog";
import { hasQuietSessionActivity, sessionActivityCoordinate } from "./SessionProgressNotice";

function observed(): SessionLog {
  const log = [{ id: "active", type: "session.status_running", processed_at: "original-time" }] as SessionEvent[];
  const runtime = projectManagedSessionRuntime(log);
  return { log, runtime, preview: EMPTY_LIVE_PREVIEW, results: new Map(), freshCount: 0,
    applyPending: vi.fn(), send: vi.fn(), refetch: vi.fn(), loadError: null, projectionError: null, sendError: null,
    presentation: projectSessionLogPresentation({ runtime, sessionStatus: "running", projectionHealthy: true, initialPreparation: false, sendPending: false }) };
}

describe("observation-age notice", () => {
  it("shows the 30-second observation boundary without changing Run admission", () => {
    // Cause/effect DT-QUIET: C1 active owner projection; C2 no human wait/error;
    // C3 locally observed age >=30s. R1 C1+C2+C3 -> notice only; R2 earlier,
    // invalid or negative age -> none. No Worker or terminal fact is inferred,
    // no send/interrupt/read happens while deriving presentation.
    const observation = observed();
    for (const age of [-1, 0, 29_999, NaN, Infinity]) expect(hasQuietSessionActivity(observation, age)).toBe(false);
    for (const age of [30_000, 90_000]) expect(hasQuietSessionActivity(observation, age)).toBe(true);
    expect(observation.presentation.admission.canSendMessage).toBe(false);
    expect(observation.send).not.toHaveBeenCalled();
    expect(observation.refetch).not.toHaveBeenCalled();
  });

  it("defers to human waits, failure recovery and terminal states", () => {
    // R3 pending tools -> existing approval; R4 read/projection/send failure or
    // committed error -> original diagnostic; R5 idle/terminated/deleted -> no
    // active timer notice. Priority prevents a stale 'working' claim over any
    // of those facts; there is no timeout-to-Run-state transition.
    const base = observed();
    expect(hasQuietSessionActivity({ ...base, presentation: { ...base.presentation, pendingToolIds: new Set(["approval"]) } }, 60_000)).toBe(false);
    for (const key of ["loadError", "projectionError", "sendError"] as const) {
      expect(hasQuietSessionActivity({ ...base, [key]: new Error("original error") }, 60_000)).toBe(false);
    }
    expect(hasQuietSessionActivity({ ...base, runtime: { ...base.runtime, latestError: { id: "error", type: "session.error", error: { type: "internal_error", message: "original error" } } as unknown as SessionEvent } }, 60_000)).toBe(false);
    for (const phase of ["idle", "terminated", "deleted"] as const) {
      expect(hasQuietSessionActivity({ ...base, presentation: { ...base.presentation, active: false, phase } }, 60_000)).toBe(false);
    }
  });

  it("resets for new observations but not duplicate history reads", () => {
    // R6 equal committed coordinates across new array objects -> same age;
    // R7 new committed event, processed enrichment or live preview -> new age.
    // Observation ordering stays with the canonical log; no wall-clock sort.
    const base = observed();
    const coordinate = sessionActivityCoordinate(base);
    expect(sessionActivityCoordinate({ ...base, log: [...base.log] })).toBe(coordinate);
    expect(sessionActivityCoordinate({ ...base, log: [...base.log, { ...base.log[0]!, id: "new" }] })).not.toBe(coordinate);
    expect(sessionActivityCoordinate({ ...base, log: [{ ...base.log[0]!, processed_at: "new-time" }] })).not.toBe(coordinate);
    expect(sessionActivityCoordinate({ ...base, preview: { eventId: "answer", text: "in progress", thinking: false } })).not.toBe(coordinate);
  });
});
