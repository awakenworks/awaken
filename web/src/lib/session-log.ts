// @formal evidence session.runtime_projection_distinguishes_pending_resolving_and_processed_tools_and_fails_closed
// @formal surface requirement=protocol.ui_adapters.stream_projection
// @formal reason: Session log normalization supplies UI stream state and does not prove upstream delivery.
// Pure projections over a session's committed event log. These are the reducers
// the transcript reads — extracted from session-detail so the same engine backs
// the Sandbox, the Console Assistant, the model Test modal, and the trace view.
// Kept free of React/DOM so they are unit-testable in isolation.

import type { ContentBlock, SessionEvent } from "./api/types";
import { pairToolResults, type ManagedEvent } from "@awaken/managed-session-projection";
export { pairToolResults };

/** Shared tool-call family used by chat, callbacks and diagnostics. */
export function isToolUseEvent(event: { type: string }): boolean {
  return event.type === "agent.tool_use" || event.type === "agent.mcp_tool_use" || event.type === "agent.custom_tool_use";
}

/** Flatten a content-block array to display text (non-text blocks show a tag). */
export function textOf(content: ContentBlock[] | undefined): string {
  return (content ?? [])
    .map((b) => ("text" in b && typeof b.text === "string" ? b.text : `[${b.type}]`))
    .join("");
}

/** Preserve the owner's public cause. Prose cannot decide whether an access
 * failure belongs to provider billing, platform admission or authorization. */
export function sessionErrorText(event: ManagedEvent): string {
  if (event.type !== "session.error") return "";
  const message = event.error.message;
  return message.length > 600 ? `${message.slice(0, 597)}…` : message;
}

// ---- trace projection (the same log read as spans) ----

export type SpanKind = "inference" | "model_request" | "tool" | "tool_result" | "status" | "outcome" | "other";

export interface TraceSpan {
  id: string;
  kind: SpanKind;
  /** A short one-line label (tool name, stop reason, "agent message"). */
  label: string;
  /** Recorded tool call-to-result interval, including commit/approval waits. */
  durationMs?: number;
  /** Inter-event spacing is not model/tool execution duration. */
  elapsedSincePreviousMs?: number;
  /** The event's payload (input / result / content), for a JSON drill-down. */
  detail?: unknown;
  /** Whether this span is an error (a failed tool result). */
  error?: boolean;
}

export interface ToolDiagnostic {
  key: string;
  name: string;
  server?: string;
  calls: number;
  completed: number;
  failures: number;
  medianDurationMs?: number;
}

/** Tool names are local to their tool family and MCP server. */
export function toolIdentity(event: SessionEvent): string | undefined {
  if (!isToolUseEvent(event)) return undefined;
  const name = "name" in event && typeof event.name === "string" && event.name.trim() ? event.name : "unknown tool";
  const server = "mcp_server_name" in event && typeof event.mcp_server_name === "string" ? event.mcp_server_name : null;
  return JSON.stringify([event.type, server, name]);
}

function spanKind(type: string): SpanKind {
  if (isToolUseEvent({ type })) return "tool";
  switch (type) {
    case "agent.message":
      return "inference";
    case "span.model_request_start":
    case "span.model_request_end":
      return "model_request";
    case "agent.tool_result":
    case "agent.mcp_tool_result":
      return "tool_result";
    case "session.status_running":
    case "session.status_rescheduled":
    case "session.status_idle":
    case "session.status_terminated":
    case "session.deleted":
    case "session.error":
      return "status";
    case "span.outcome_evaluation_start":
    case "span.outcome_evaluation_end":
      return "outcome";
    default:
      return "other";
  }
}

/** ms between two ISO timestamps, or undefined if either is missing/unparseable. */
export function spanDurationMs(prev?: string | null, cur?: string | null): number | undefined {
  if (!prev || !cur) return undefined;
  const a = Date.parse(prev);
  const b = Date.parse(cur);
  if (Number.isNaN(a) || Number.isNaN(b)) return undefined;
  const d = b - a;
  return d >= 0 ? d : undefined;
}

const TRACE_EVENT_LABELS: Partial<Record<SessionEvent["type"], string>> = {
  "user.message": "User request", "user.interrupt": "Interrupt requested",
  "session.status_running": "Execution started", "session.status_rescheduled": "Waiting to resume",
  "session.status_terminated": "Stopped", "session.deleted": "Deleted",
  "session.thread_created": "Child run created", "session.usage": "Usage reported",
  "agent.thread_context_compacted": "Context compacted",
  "span.outcome_evaluation_start": "Outcome evaluation started",
  "span.outcome_evaluation_ongoing": "Outcome evaluation in progress",
  "span.outcome_evaluation_end": "Outcome evaluation finished",
};

function parseTimestampMs(iso?: string | null): number {
  return iso ? Date.parse(iso) : Number.NaN;
}

function durationFromParsed(prevMs: number, curMs: number): number | undefined {
  if (Number.isNaN(prevMs) || Number.isNaN(curMs)) return undefined;
  const d = curMs - prevMs;
  return d >= 0 ? d : undefined;
}

/** Project the event log into ordered trace spans with inter-event durations. */
export function traceSpans(
  log: readonly SessionEvent[],
  precomputedResults?: Map<string, SessionEvent>,
): TraceSpan[] {
  const results = precomputedResults ?? pairToolResults(log);
  const parsedMs = new Float64Array(log.length);
  const parsedById = new Map<string, number>();
  for (let i = 0; i < log.length; i += 1) {
    const ev = log[i]!;
    const ms = parseTimestampMs(ev.processed_at);
    parsedMs[i] = ms;
    parsedById.set(ev.id, ms);
  }
  const out: TraceSpan[] = new Array(log.length);
  for (let i = 0; i < log.length; i += 1) {
    const ev = log[i]!;
    const kind = spanKind(ev.type);
    let label: string = TRACE_EVENT_LABELS[ev.type] ?? ev.type;
    if ((kind === "tool" || kind === "tool_result") && "name" in ev && typeof ev.name === "string") {
      label = ev.name;
    } else if (kind === "inference") {
      label = "Agent response";
    } else if (kind === "status" && "stop_reason" in ev) {
      const sr = ev.stop_reason as { type?: string };
      label = sr?.type === "requires_action" ? "Waiting for a response" : sr?.type === "end_turn" ? "Ready for your next message" : sr?.type ?? ev.type;
    } else if (ev.type === "session.error") {
      label = "Run failed";
    } else if (ev.type === "span.model_request_start") {
      label = "Model request started";
    } else if (ev.type === "span.model_request_end") {
      label = "Model request finished";
    }
    const result = isToolUseEvent(ev) ? results.get(ev.id) : undefined;
    const durationMs = result
      ? durationFromParsed(parsedMs[i]!, parsedById.get(result.id) ?? parseTimestampMs(result.processed_at))
      : undefined;
    const detail =
      "input" in ev ? ev.input : "content" in ev ? ev.content : "stop_reason" in ev ? ev.stop_reason : ev.type === "session.error" ? ev.error : undefined;
    out[i] = {
      id: ev.id,
      kind,
      label,
      durationMs,
      elapsedSincePreviousMs: i > 0 ? durationFromParsed(parsedMs[i - 1]!, parsedMs[i]!) : undefined,
      detail,
      error: ev.type === "session.error" || ("is_error" in ev && ev.is_error === true),
    };
  }
  return out;
}

/** A request group needs explicit, unambiguous start/end identity in this
 * Thread's ordered history. Unfinished/orphan/overlapping spans stay ordinary
 * events rather than acquiring a guessed duration or invented membership. */
export function traceGroups(
  log: readonly SessionEvent[],
  precomputedSpans?: readonly TraceSpan[],
): { id: string; request: boolean; events: TraceSpan[] }[] {
  const spans = precomputedSpans ?? traceSpans(log);
  const ends = new Map<string, number>();
  // Prefix count of model request start/end markers enables O(1) overlap checks.
  const markerPrefix = new Int32Array(log.length + 1);
  for (let index = 0; index < log.length; index += 1) {
    const event = log[index]!;
    let isMarker = 0;
    if (event.type === "span.model_request_end") {
      ends.set(event.model_request_start_id, ends.has(event.model_request_start_id) ? -1 : index);
      isMarker = 1;
    } else if (event.type === "span.model_request_start") {
      isMarker = 1;
    }
    markerPrefix[index + 1] = markerPrefix[index]! + isMarker;
  }
  const groups: ReturnType<typeof traceGroups> = [];
  for (let index = 0; index < log.length; index += 1) {
    const event = log[index]!;
    const end = event.type === "span.model_request_start"
      ? ends.get(event.id) ?? -1
      : -1;
    // Any start or end marker strictly between index and end indicates overlap
    // (since end is the unique matching end for event.id, no other marker in
    // (index, end) can be a valid same-id end).
    const overlaps = end > index && markerPrefix[end]! - markerPrefix[index + 1]! > 0;
    if (end > index && !overlaps) {
      groups.push({ id: event.id, request: true, events: spans.slice(index, end + 1) });
      index = end;
    } else groups.push({ id: event.id, request: false, events: [spans[index]!] });
  }
  return groups;
}

/** Aggregate committed tool evidence without inventing completion or latency.
 * A result belongs only to its exact tool-use id; missing/invalid timestamps are
 * excluded from the median while the call remains visible as incomplete. */
export function toolDiagnostics(
  log: readonly SessionEvent[],
  precomputedResults?: Map<string, SessionEvent>,
): ToolDiagnostic[] {
  const results = precomputedResults ?? pairToolResults(log);
  const rows = new Map<string, { name: string; server?: string; calls: number; completed: number; failures: number; durations: number[] }>();
  for (const event of log) {
    if (!isToolUseEvent(event)) continue;
    const name = "name" in event && typeof event.name === "string" && event.name.trim()
      ? event.name
      : "unknown tool";
    const server = "mcp_server_name" in event && typeof event.mcp_server_name === "string" ? event.mcp_server_name : undefined;
    const key = toolIdentity(event)!;
    let row = rows.get(key);
    if (!row) {
      row = { name, ...(server ? { server } : {}), calls: 0, completed: 0, failures: 0, durations: [] };
      rows.set(key, row);
    }
    row.calls += 1;
    const result = results.get(event.id);
    if (result) {
      row.completed += 1;
      if ("is_error" in result && result.is_error === true) row.failures += 1;
      const duration = spanDurationMs(event.processed_at, result.processed_at);
      if (duration != null) row.durations.push(duration);
    }
  }
  return [...rows.entries()]
    .sort(([left], [right]) => left.localeCompare(right))
    .map(([key, row]) => {
      const durations = row.durations.sort((left, right) => left - right);
      const middle = Math.floor(durations.length / 2);
      const medianDurationMs = durations.length === 0
        ? undefined
        : durations.length % 2 === 1
          ? durations[middle]
          : Math.round((durations[middle - 1]! + durations[middle]!) / 2);
      return { key, name: row.name, ...(row.server ? { server: row.server } : {}), calls: row.calls, completed: row.completed, failures: row.failures, medianDurationMs };
    });
}
