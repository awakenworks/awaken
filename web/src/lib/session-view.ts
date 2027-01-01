// @formal surface requirement=product.admin_console.console_workflows
// @formal reason: URL selection projects Session views without granting commands.
import { isManagedSessionActiveStatus } from "@awaken/managed-session-projection";
import type { Session } from "./api/types";

export const SESSION_VIEWS = ["chat", "activity", "artifacts", "inputs", "integrations", "configuration", "usage", "controls"] as const;
export type SessionView = typeof SESSION_VIEWS[number];

export interface SessionStreamPolicy {
  readonly subscribeSse: boolean;
  readonly summaryRefetchMs: (hasActiveOutcome: boolean) => number;
}

/**
 * Exhaustive compile-time policy table keyed by every known `Session["status"]`.
 * Adding a new protocol status forces a compile error here until both its SSE
 * liveness policy and summary polling cadence are explicitly decided.
 */
export const SESSION_STREAM_POLICY = {
  running: { subscribeSse: true, summaryRefetchMs: () => 2_000 },
  rescheduling: { subscribeSse: true, summaryRefetchMs: () => 2_000 },
  idle: { subscribeSse: true, summaryRefetchMs: (hasActiveOutcome) => (hasActiveOutcome ? 2_000 : 15_000) },
  terminated: { subscribeSse: false, summaryRefetchMs: () => 15_000 },
} as const satisfies Record<Session["status"], SessionStreamPolicy>;

const FALLBACK_UNKNOWN_STATUS_POLICY: SessionStreamPolicy = {
  subscribeSse: true,
  summaryRefetchMs: () => 2_000,
};

export type RemoteSessionStatus =
  | { readonly kind: "loading" }
  | { readonly kind: "ready"; readonly status: Session["status"] };

export function remoteSessionStatus(status?: Session["status"]): RemoteSessionStatus {
  return status == null ? { kind: "loading" } : { kind: "ready", status };
}

export function policyForSessionStatus(status: Session["status"]): SessionStreamPolicy {
  if (Object.prototype.hasOwnProperty.call(SESSION_STREAM_POLICY, status)) {
    return SESSION_STREAM_POLICY[status];
  }
  return isManagedSessionActiveStatus(status)
    ? FALLBACK_UNKNOWN_STATUS_POLICY
    : SESSION_STREAM_POLICY.idle;
}

export type SessionLivePhase = "loading" | "subscribed" | "closed";
export type SessionLiveEffect = "none" | "open_sse" | "close_sse";
export type SessionLiveEvent =
  | { readonly type: "snapshot_loaded"; readonly status: Session["status"] }
  | { readonly type: "status_changed"; readonly status: Session["status"] }
  | { readonly type: "reset" };

/**
 * Explicit finite state machine for Session Detail SSE subscription lifecycle.
 *
 * Invariants:
 * 1. `loading` never opens SSE (eliminates mount-time abort churn on settled sessions).
 * 2. Every non-terminated ready status stays `subscribed` (liveness for Outcome / external SDK).
 * 3. Entering `terminated` or resetting an active stream always emits `close_sse`.
 */
export function transitionSessionLivePhase(
  current: SessionLivePhase,
  event: SessionLiveEvent,
): { readonly phase: SessionLivePhase; readonly effect: SessionLiveEffect } {
  if (event.type === "reset") {
    return { phase: "loading", effect: current === "subscribed" ? "close_sse" : "none" };
  }
  const wantStream = policyForSessionStatus(event.status).subscribeSse;
  const nextPhase: SessionLivePhase = wantStream ? "subscribed" : "closed";
  if (current === "subscribed" && nextPhase !== "subscribed") {
    return { phase: nextPhase, effect: "close_sse" };
  }
  if (current !== "subscribed" && nextPhase === "subscribed") {
    return { phase: nextPhase, effect: "open_sse" };
  }
  return { phase: nextPhase, effect: "none" };
}

/** Refresh the authoritative aggregate promptly while it can still change. */
export function sessionSummaryRefetchInterval(
  status?: Session["status"],
  hasActiveOutcome = false,
): number {
  const remote = remoteSessionStatus(status);
  if (remote.kind === "loading") return hasActiveOutcome ? 2_000 : 15_000;
  return policyForSessionStatus(remote.status).summaryRefetchMs(hasActiveOutcome);
}

/** Keep SSE subscribed for every loaded non-terminated Session so Outcome
 * revisions, external SDK sends, and post-restart continuations stream live
 * without mount-time abort churn on settled Sessions. */
export function sessionDetailLiveStream(status?: Session["status"]): boolean {
  const remote = remoteSessionStatus(status);
  if (remote.kind === "loading") return false;
  return policyForSessionStatus(remote.status).subscribeSse;
}

/** Existing saved Trace/child links resolve into the one activity surface. */
export function sessionViewFromSearch(view: string | null, event: string | null): SessionView {
  if (event || view === "trace" || view === "collaboration") return "activity";
  return SESSION_VIEWS.includes(view as SessionView) ? view as SessionView : "chat";
}

/** Three tabs: Conversation (chat and inputs), Artifacts (outputs) and Trace
 * (activity, frozen configuration and integrations). Usage is the one side view. */
export function sessionPrimaryView(view: SessionView): "chat" | "activity" | "artifacts" {
  if (view === "artifacts") return "artifacts";
  if (view === "activity" || view === "configuration" || view === "integrations") return "activity";
  return "chat";
}

export function sessionViewSearch(search: URLSearchParams, next: SessionView): URLSearchParams {
  const params = new URLSearchParams(search);
  if (next === "chat") params.delete("view"); else params.set("view", next);
  if (next !== "activity") { params.delete("event"); params.delete("thread"); }
  return params;
}

export function sessionEventSearch(search: URLSearchParams, event: string | null): URLSearchParams {
  const params = sessionViewSearch(search, "activity");
  if (event) params.set("event", event); else params.delete("event");
  return params;
}

export function sessionThreadSearch(search: URLSearchParams, thread: string | null): URLSearchParams {
  const params = sessionViewSearch(search, "activity");
  params.delete("event");
  if (thread) params.set("thread", thread); else params.delete("thread");
  return params;
}
