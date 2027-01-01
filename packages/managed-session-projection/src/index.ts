import type {
  BetaManagedAgentsSession,
  BetaManagedAgentsSessionEvent,
  BetaManagedAgentsStreamSessionEvents,
} from "@awaken/managed-sdk-oracle/current-types";
import {
  MANAGED_SESSION_EVENT_TYPES,
  MANAGED_SESSION_PREVIEW_TYPES,
} from "@awaken/managed-sdk-oracle/current-wire";

export {
  MANAGED_SESSION_EVENT_TYPES,
  MANAGED_SESSION_PREVIEW_TYPES,
} from "@awaken/managed-sdk-oracle/current-wire";

/** Native admission receipts retain an explicit null processing stamp until their commit is processed.
 * Keep every official SDK event member and only widen this native observation field. */
type NativeProcessingStamp<Event> = Event extends { processed_at: unknown }
  ? Omit<Event, "processed_at"> & { processed_at?: string | null }
  : Event;
export type ManagedEvent = NativeProcessingStamp<BetaManagedAgentsSessionEvent>;
/** Pair every committed execution result by exact call id, shared by every transcript. */
export function pairToolResults<T extends { readonly type: string }>(log: readonly T[]): Map<string, T> {
  const results = new Map<string, T>();
  for (const event of log) {
    const result = event as T & { tool_use_id?: unknown; mcp_tool_use_id?: unknown; custom_tool_use_id?: unknown };
    const id = event.type === "agent.tool_result" || event.type === "user.tool_result" ? result.tool_use_id
      : event.type === "agent.mcp_tool_result" ? result.mcp_tool_use_id
        : event.type === "user.custom_tool_result" ? result.custom_tool_use_id : undefined;
    if (typeof id === "string" && id.length > 0) results.set(id, event);
  }
  return results;
}

export type ManagedStreamEvent = NativeProcessingStamp<BetaManagedAgentsStreamSessionEvents>;
export type ManagedSessionStatus = BetaManagedAgentsSession["status"];

type JsonObject = Record<string, unknown>;

function object(value: unknown): JsonObject | undefined {
  return typeof value === "object" && value !== null && !Array.isArray(value)
    ? value as JsonObject
    : undefined;
}

function jsonEquivalent(left: unknown, right: unknown): boolean {
  if (left === right) return true;
  if (Array.isArray(left) || Array.isArray(right)) {
    if (!Array.isArray(left) || !Array.isArray(right) || left.length !== right.length) return false;
    return left.every((value, index) => {
      const leftPresent = value !== undefined;
      const rightPresent = right[index] !== undefined;
      return leftPresent === rightPresent
        && (!leftPresent || jsonEquivalent(value, right[index]));
    });
  }
  const leftObject = object(left);
  const rightObject = object(right);
  if (!leftObject || !rightObject) return false;
  const leftKeys = Object.keys(leftObject).filter((key) => leftObject[key] !== undefined).sort();
  const rightKeys = Object.keys(rightObject).filter((key) => rightObject[key] !== undefined).sort();
  return leftKeys.length === rightKeys.length
    && leftKeys.every((key, index) => key === rightKeys[index]
      && jsonEquivalent(leftObject[key], rightObject[key]));
}

function immutableEventMaterial(event: { readonly id: string }): JsonObject {
  const { processed_at: _processedAt, ...immutable } = event as JsonObject & { processed_at?: unknown };
  return immutable;
}

function processedAt(event: { readonly id: string }): string | undefined {
  const value = (event as JsonObject).processed_at;
  return typeof value === "string" && value.length > 0 ? value : undefined;
}

export class ManagedProjectionConflictError extends Error {
  readonly eventId: string;

  constructor(eventId: string, reason: string) {
    super(`committed event ${eventId} conflicts with its immutable projection: ${reason}`);
    this.name = "ManagedProjectionConflictError";
    this.eventId = eventId;
  }
}

function reconcileCommittedEvent<T extends { readonly id: string }>(current: T, incoming: T): T {
  if (!jsonEquivalent(immutableEventMaterial(current), immutableEventMaterial(incoming))) {
    throw new ManagedProjectionConflictError(current.id, "payload changed");
  }
  const currentProcessedAt = processedAt(current);
  const incomingProcessedAt = processedAt(incoming);
  if (currentProcessedAt && incomingProcessedAt && currentProcessedAt !== incomingProcessedAt) {
    throw new ManagedProjectionConflictError(current.id, "processed_at changed after commit");
  }
  if (!currentProcessedAt && incomingProcessedAt) {
    return { ...current, processed_at: incomingProcessedAt };
  }
  return current;
}

/**
 * Reconcile committed history/SSE overlap by immutable Event identity. The only
 * legal enrichment is `processed_at: absent|null -> non-empty string`; delayed
 * frames can never erase it or rewrite committed material. A complete ascending
 * history additionally owns ordering; observations retain their arrival order.
 * Unseen concurrent observations remain after the supplied history.
 */
const validatedHistoryLen = new WeakMap<readonly unknown[], number>();

export function mergeCommittedEvents<T extends { readonly id: string }>(
  current: readonly T[],
  incoming: readonly T[],
  source: "observation" | "authoritative-history" = "observation",
): T[] {
  if (incoming.length === 0) {
    if (validatedHistoryLen.get(current) !== current.length) {
      const seen = new Set<string>();
      for (const event of current) {
        if (seen.has(event.id)) {
          throw new ManagedProjectionConflictError(event.id, "duplicate id in current history");
        }
        seen.add(event.id);
      }
      validatedHistoryLen.set(current, current.length);
    }
    return current as T[];
  }

  // Fast path: single-event incremental observation over an already-validated
  // immutable history avoids constructing a full O(N) hash table and avoids
  // copying `current` when the event is a no-op.
  if (
    source === "observation"
    && incoming.length === 1
    && validatedHistoryLen.get(current) === current.length
  ) {
    const event = incoming[0]!;
    let existingIndex = -1;
    for (let i = 0; i < current.length; i += 1) {
      if (current[i]!.id === event.id) {
        existingIndex = i;
        break;
      }
    }
    if (existingIndex < 0) {
      const result = [...current, event];
      validatedHistoryLen.set(result, result.length);
      return result;
    }
    const existing = current[existingIndex]!;
    const reconciled = reconcileCommittedEvent(existing, event);
    if (reconciled === existing) {
      return current as T[];
    }
    const result = [...current];
    result[existingIndex] = reconciled;
    validatedHistoryLen.set(result, result.length);
    return result;
  }

  const byId = new Map<string, number>();
  for (let index = 0; index < current.length; index += 1) {
    const id = current[index]!.id;
    if (byId.has(id)) {
      throw new ManagedProjectionConflictError(id, "duplicate id in current history");
    }
    byId.set(id, index);
  }
  validatedHistoryLen.set(current, current.length);

  let result: T[] | null = null;
  for (const event of incoming) {
    const existingIndex = byId.get(event.id);
    if (existingIndex === undefined) {
      if (result === null) result = [...current];
      const index = result.length;
      result.push(event);
      byId.set(event.id, index);
      continue;
    }
    const currentEvent = (result ?? current)[existingIndex]!;
    const reconciled = reconcileCommittedEvent(currentEvent, event);
    if (reconciled !== currentEvent) {
      if (result === null) result = [...current];
      result[existingIndex] = reconciled;
    }
  }
  const merged = result ?? (current as T[]);
  if (result !== null) validatedHistoryLen.set(merged, merged.length);
  if (source !== "authoritative-history") return merged;
  const ordered = orderByAuthoritativeHistory(merged, incoming, byId);
  validatedHistoryLen.set(ordered, ordered.length);
  return ordered;
}

function orderByAuthoritativeHistory<T extends { readonly id: string }>(
  merged: T[],
  history: readonly T[],
  byIdIndex?: Map<string, number>,
): T[] {
  const byId = byIdIndex ?? new Map(merged.map((event, index) => [event.id, index]));
  const ordered: T[] = [];
  const seen = new Set<string>();
  for (const event of history) {
    if (seen.has(event.id)) continue;
    const idx = byId.get(event.id);
    if (idx !== undefined) ordered.push(merged[idx]!);
    seen.add(event.id);
  }
  for (const event of merged) {
    if (!seen.has(event.id)) ordered.push(event);
  }
  return ordered.length === merged.length
    && ordered.every((event, index) => event === merged[index])
    ? merged
    : ordered;
}

/** Count new identities and legal `processed_at` enrichments without a second merge policy. */
export function countCommittedEventUpdates<T extends { readonly id: string }>(
  current: readonly T[],
  incoming: readonly T[],
): number {
  const byId = new Map<string, T>();
  for (const event of current) {
    if (byId.has(event.id)) {
      throw new ManagedProjectionConflictError(event.id, "duplicate id in current history");
    }
    byId.set(event.id, event);
  }
  validatedHistoryLen.set(current, current.length);
  let count = 0;
  for (const event of incoming) {
    const existing = byId.get(event.id);
    if (existing === undefined) {
      byId.set(event.id, event);
      count += 1;
      continue;
    }
    const reconciled = reconcileCommittedEvent(existing, event);
    if (reconciled !== existing) {
      byId.set(event.id, reconciled);
      count += 1;
    }
  }
  return count;
}

export type ManagedSessionRuntimePhase =
  | "unknown"
  | "running"
  | "rescheduling"
  | "idle"
  | "error"
  | "terminated"
  | "deleted";

export interface ManagedSessionRuntimeProjection {
  phase: ManagedSessionRuntimePhase;
  pendingToolIds: Set<string>;
  resolvingToolIds: Set<string>;
  /** Accepted inbound Event ids that lack their processed commit anchor. */
  resolvingInputIds: Set<string>;
  latestError?: ManagedEvent;
  /** Error in the current activity; idle is not evidence that it was resolved. */
  currentError?: ManagedEvent;
}

function closeTool(
  event: ManagedEvent,
  id: string,
  pending: Set<string>,
  resolving: Set<string>,
): void {
  pending.delete(id);
  if (processedAt(event)) resolving.delete(id);
  else resolving.add(id);
}

function updateResolvingInput(event: ManagedEvent, resolving: Set<string>): void {
  if (!event.type.startsWith("user.") && event.type !== "system.message") return;
  if (processedAt(event)) resolving.delete(event.id);
  else resolving.add(event.id);
}

/** Fold official committed events into the single browser Runtime projection. */
export function projectManagedSessionRuntime(
  log: readonly ManagedEvent[],
): ManagedSessionRuntimeProjection {
  let phase: ManagedSessionRuntimePhase = "unknown";
  let pending = new Set<string>();
  let resolving = new Set<string>();
  let resolvingInputs = new Set<string>();
  let latestError: ManagedEvent | undefined;
  let currentError: ManagedEvent | undefined;
  for (const event of log) {
    if (phase === "deleted") continue;
    if (phase === "terminated") {
      // Deletion is the only stronger terminal fact; stale work cannot revive
      // a terminated Session, but a later durable delete must remain visible.
      if (event.type === "session.deleted") phase = "deleted";
      continue;
    }
    updateResolvingInput(event, resolvingInputs);
    switch (event.type) {
      case "session.status_running":
        phase = "running";
        currentError = undefined;
        pending = new Set();
        resolving = new Set();
        resolvingInputs = new Set();
        break;
      case "session.status_rescheduled":
        phase = "rescheduling";
        currentError = undefined;
        pending = new Set();
        resolving = new Set();
        resolvingInputs = new Set();
        break;
      case "session.status_idle":
        phase = "idle";
        pending = new Set(event.stop_reason.type === "requires_action"
          ? event.stop_reason.event_ids
          : []);
        resolving = new Set();
        resolvingInputs = new Set();
        break;
      case "session.error":
        phase = "error";
        pending = new Set();
        resolving = new Set();
        resolvingInputs = new Set();
        latestError = event;
        currentError = event;
        break;
      case "session.status_terminated":
        phase = "terminated";
        pending = new Set();
        resolving = new Set();
        resolvingInputs = new Set();
        break;
      case "session.deleted":
        phase = "deleted";
        pending = new Set();
        resolving = new Set();
        resolvingInputs = new Set();
        break;
      case "user.tool_confirmation":
      case "user.tool_result":
        closeTool(event, event.tool_use_id, pending, resolving);
        break;
      case "user.custom_tool_result":
        closeTool(event, event.custom_tool_use_id, pending, resolving);
        break;
      case "agent.tool_result":
        pending.delete(event.tool_use_id);
        resolving.delete(event.tool_use_id);
        break;
      case "agent.mcp_tool_result":
        pending.delete(event.mcp_tool_use_id);
        resolving.delete(event.mcp_tool_use_id);
        break;
      default:
        break;
    }
  }
  return {
    phase,
    pendingToolIds: pending,
    resolvingToolIds: resolving,
    resolvingInputIds: resolvingInputs,
    ...(latestError ? { latestError } : {}),
    ...(currentError ? { currentError } : {}),
  };
}

export type ManagedSessionStatusPresentation =
  | "running"
  | "idle"
  | "rescheduling"
  | "terminated"
  | "unknown";

/** Closed aggregate predicate shared by every active-work consumer. */
export function isManagedSessionActiveStatus(
  status?: string,
): boolean {
  switch (status) {
    case "running":
    case "rescheduling":
      return true;
    case "idle":
    case "terminated":
      return false;
    case undefined:
      return false;
    default:
      // A supplied but unrecognized status is unavailable evidence. Treat it
      // as active so filters, polling, and eligibility all fail closed.
      return true;
  }
}

/** Closed presentation of the official aggregate status. */
export function managedSessionStatusPresentation(
  status?: ManagedSessionStatus,
): ManagedSessionStatusPresentation {
  switch (status) {
    case "running":
      return "running";
    case "idle":
      return "idle";
    case "rescheduling":
      return "rescheduling";
    case "terminated":
      return "terminated";
    default:
      return "unknown";
  }
}

/**
 * Conservative status presentation for a detail view that has both sources.
 * Terminal facts win; active work from either source wins over a stale idle
 * peer. A current committed error remains visible even while the aggregate
 * retains physical work; presentation never authorizes input or cleanup.
 */
export function managedSessionPresentationPhase(
  runtime: ManagedSessionRuntimeProjection,
  aggregateStatus?: ManagedSessionStatus,
): ManagedSessionRuntimePhase {
  if (runtime.phase === "deleted" || runtime.phase === "terminated") return runtime.phase;
  if (aggregateStatus === "terminated") return "terminated";
  if (runtime.currentError || runtime.phase === "error") return "error";
  if (runtime.phase === "running" || runtime.phase === "rescheduling") return runtime.phase;
  if (aggregateStatus === "running" || aggregateStatus === "rescheduling") return aggregateStatus;
  if (aggregateStatus === "idle") return "idle";
  return "unknown";
}

export interface ManagedSessionAdmission {
  canSendMessage: boolean;
  canResolveTools: boolean;
  canInterrupt: boolean;
}

/**
 * Conservatively join aggregate status with committed Event truth. An idle Event
 * cannot overrule a running, rescheduling, terminated, or unavailable aggregate.
 */
export function managedSessionAdmission(
  runtime: ManagedSessionRuntimeProjection,
  aggregateStatus?: ManagedSessionStatus,
  projectionHealthy = true,
): ManagedSessionAdmission {
  const terminal = aggregateStatus === "terminated"
    || runtime.phase === "terminated"
    || runtime.phase === "deleted";
  const hasPending = runtime.pendingToolIds.size > 0;
  const hasResolving = runtime.resolvingToolIds.size > 0
    || runtime.resolvingInputIds.size > 0;
  const eventAllowsMessage = runtime.phase === "unknown"
    || runtime.phase === "idle"
    || runtime.phase === "error";
  const aggregateIsKnownNonterminal = aggregateStatus === "idle"
    || aggregateStatus === "running"
    || aggregateStatus === "rescheduling";
  const hasActiveOrRecoverableWork = aggregateStatus === "running"
    || aggregateStatus === "rescheduling"
    || runtime.phase === "running"
    || runtime.phase === "rescheduling"
    || hasPending
    || hasResolving;
  return {
    canSendMessage: projectionHealthy
      && aggregateStatus === "idle"
      && eventAllowsMessage
      && !hasPending
      && !hasResolving,
    canResolveTools: projectionHealthy
      && aggregateStatus === "idle"
      && runtime.phase === "idle"
      && hasPending,
    // A damaged Event projection cannot authorize message or reply input, but
    // it must not hide the protocol's control-only recovery path. The aggregate
    // must still prove a known nonterminal Session; unknown and terminal state
    // remain fail-closed.
    canInterrupt: !terminal
      && (projectionHealthy
        ? hasActiveOrRecoverableWork
        : aggregateIsKnownNonterminal),
  };
}

export interface LivePreview {
  eventId?: string;
  text: string;
  thinking: boolean;
}

export const EMPTY_LIVE_PREVIEW: LivePreview = {
  text: "",
  thinking: false,
};

const previewTypes: ReadonlySet<string> = new Set(MANAGED_SESSION_PREVIEW_TYPES);

export function isCommittedStreamEvent(
  event: ManagedStreamEvent,
): event is ManagedEvent {
  return !previewTypes.has(event.type)
    && typeof (event as unknown as JsonObject).id === "string";
}

function abortsLivePreview(type: ManagedStreamEvent["type"]): boolean {
  switch (type) {
    case "span.model_request_end":
    case "session.status_idle":
    case "session.error":
    case "session.status_terminated":
    case "session.deleted":
      return true;
    default:
      return false;
  }
}

export function reduceLivePreview(
  current: LivePreview,
  event: ManagedStreamEvent,
): LivePreview {
  const value = event as unknown as JsonObject;
  if (event.type === "event_start") {
    const started = object(value.event);
    if (typeof started?.id === "string" && started.type === "agent.message") {
      return { eventId: started.id, text: "", thinking: false };
    }
    if (typeof started?.id === "string" && started.type === "agent.thinking") {
      return { eventId: started.id, text: "", thinking: true };
    }
    // A future/malformed start still supersedes the old volatile preview. The
    // unknown new preview is ignored until its canonical committed Event.
    return EMPTY_LIVE_PREVIEW;
  }
  if (
    event.type === "event_delta"
    && !current.thinking
    && value.event_id === current.eventId
  ) {
    const delta = object(value.delta);
    const content = object(delta?.content);
    if (content?.type === "text" && typeof content.text === "string") {
      return { ...current, text: current.text + content.text };
    }
  }
  if (
    (isCommittedStreamEvent(event) && value.id === current.eventId)
    || abortsLivePreview(event.type)
  ) {
    return EMPTY_LIVE_PREVIEW;
  }
  return current;
}

// Compile-time catalog closure: every generated committed type remains part of
// the official event union consumed above. Runtime values are exported unchanged.
const _committedCatalog: ReadonlySet<ManagedEvent["type"]> = new Set(MANAGED_SESSION_EVENT_TYPES);
void _committedCatalog;
