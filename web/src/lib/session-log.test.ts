// @formal evidence session.runtime_projection_distinguishes_pending_resolving_and_processed_tools_and_fails_closed
import { describe, expect, it } from "vitest";
import type { ManagedEvent } from "@awaken/managed-session-projection";
import type { ContentBlock, SessionEvent } from "./api/types";
import {
  sessionErrorText,
  isToolUseEvent,
  spanDurationMs,
  textOf,
  toolDiagnostics,
  traceSpans,
  traceGroups,
} from "./session-log";

const ev = (value: Record<string, unknown>) => value as unknown as SessionEvent;

describe("Session presentation projections", () => {
  it("flattens the closed official content-block union", () => {
    // Cause/effect rules: C1 text block -> E1 append exact text; C2 any
    // non-text official block -> E2 render its discriminator without inventing
    // content; C3 absent content -> E3 empty string.
    const content: ContentBlock[] = [{ type: "text", text: "hi" }, { type: "redacted" }];
    expect(textOf(content)).toBe("hi[redacted]");
    expect(textOf(undefined)).toBe("");
  });

  it("computes only nonnegative durations between committed anchors", () => {
    // Decision rules: D1 two valid ordered timestamps -> elapsed ms; D2 absent,
    // invalid, or reversed timestamp -> undefined rather than fabricated time.
    expect(spanDurationMs("2020-01-01T00:00:00.000Z", "2020-01-01T00:00:01.500Z")).toBe(1500);
    expect(spanDurationMs(null, "2020-01-01T00:00:00Z")).toBeUndefined();
    expect(spanDurationMs("nope", "2020-01-01T00:00:00Z")).toBeUndefined();
    expect(spanDurationMs("2020-01-01T00:00:02Z", "2020-01-01T00:00:01Z")).toBeUndefined();
  });

  it("projects tool, message, and complete lifecycle status spans", () => {
    // Cause/effect graph: C1 tool/message/status families -> E1 stable trace
    // kind; C2 failed result/error -> E2 error marker; C3 processed anchors ->
    // E3 duration. The status family includes recovery and both terminal facts.
    const spans = traceSpans([
      ev({ id: "u1", type: "agent.tool_use", name: "get_weather", input: { q: "SF" }, processed_at: "2020-01-01T00:00:00.000Z" }),
      ev({ id: "r1", type: "agent.tool_result", tool_use_id: "u1", is_error: true, processed_at: "2020-01-01T00:00:00.250Z" }),
      ev({ id: "m1", type: "agent.message", content: [{ type: "text", text: "hi" }], processed_at: "2020-01-01T00:00:00.500Z" }),
      ev({ id: "retry", type: "session.status_rescheduled", processed_at: "2020-01-01T00:00:00.750Z" }),
      ev({ id: "terminated", type: "session.status_terminated", processed_at: "2020-01-01T00:00:01.000Z" }),
      ev({ id: "deleted", type: "session.deleted", processed_at: "2020-01-01T00:00:01.250Z" }),
    ]);
    expect(spans.map(({ kind }) => kind)).toEqual(["tool", "tool_result", "inference", "status", "status", "status"]);
    expect(spans[0]?.label).toBe("get_weather");
    expect(spans[0]?.detail).toEqual({ q: "SF" });
    expect(spans[1]?.error).toBe(true);
    expect(spans[0]?.durationMs).toBe(250);
    expect(spans[1]?.durationMs).toBeUndefined();
    expect(spans[1]?.elapsedSincePreviousMs).toBe(250);
  });

  it("aggregates tool outcomes only from exact committed result pairs", () => {
    // Cause graph: C1 repeated host/client tool calls, C2 server/client
    // success/failure/pending result, C3 valid/invalid anchors. Effects: E1
    // exact counts, E2 failures stay distinct from pending, E3 median uses only
    // valid completed durations. Rule D1: custom call + exact committed custom
    // result is complete; an orphan result never completes another call.
    const rows = toolDiagnostics([
      ev({ id: "a1", type: "agent.tool_use", name: "search", processed_at: "2020-01-01T00:00:00.000Z" }),
      ev({ id: "a2", type: "agent.tool_use", name: "search", processed_at: "2020-01-01T00:00:01.000Z" }),
      ev({ id: "a3", type: "agent.tool_use", name: "search", processed_at: "bad" }),
      ev({ id: "a4", type: "agent.custom_tool_use", name: "publish", processed_at: "2020-01-01T00:00:03.000Z" }),
      ev({ id: "r1", type: "agent.tool_result", tool_use_id: "a1", processed_at: "2020-01-01T00:00:00.100Z" }),
      ev({ id: "r2", type: "agent.tool_result", tool_use_id: "a2", is_error: true, processed_at: "2020-01-01T00:00:01.300Z" }),
      ev({ id: "r3", type: "agent.tool_result", tool_use_id: "a3", processed_at: "2020-01-01T00:00:02.000Z" }),
      ev({ id: "r4", type: "user.custom_tool_result", custom_tool_use_id: "a4", processed_at: "2020-01-01T00:00:03.400Z" }),
      ev({ id: "orphan", type: "agent.tool_result", tool_use_id: "missing", is_error: true }),
    ]);
    expect(rows).toEqual([
      { key: '["agent.custom_tool_use",null,"publish"]', name: "publish", calls: 1, completed: 1, failures: 0, medianDurationMs: 400 },
      { key: '["agent.tool_use",null,"search"]', name: "search", calls: 3, completed: 3, failures: 1, medianDurationMs: 200 },
    ]);
  });

  it("preserves public failures without inferring their owner from prose", () => {
    // C1 provider/platform admission/auth vocabulary may share status and quota
    // words -> keep the committed public cause; never invent a credential/model
    // switch or another retry authority. C2 ordinary errors remain exact too.
    expect(sessionErrorText(ev({
      id: "e1",
      type: "session.error",
      error: { type: "model_request_failed_error", message: "403: usage limit reached for this quota", retry_status: { type: "exhausted" } },
    }))).toBe("403: usage limit reached for this quota");
    expect(sessionErrorText(ev({
      id: "e2",
      type: "session.error",
      error: { type: "unknown_error", message: "worker disconnected", retry_status: { type: "exhausted" } },
    }))).toBe("worker disconnected");
  });
});

it("MCP calls share the ordinary approval and result projection family", () => {
  // M1 native/MCP/custom call -> one shared presentation family; M2 MCP result
  // with its own exact id -> completed diagnostics; M3 unrelated id -> pending.
  for (const type of ["agent.tool_use", "agent.mcp_tool_use", "agent.custom_tool_use"]) expect(isToolUseEvent({ type })).toBe(true);
  expect(isToolUseEvent({ type: "agent.message" })).toBe(false);
  const call = ev({ id: "mcp-call", type: "agent.mcp_tool_use", name: "read_source", mcp_server_name: "notion", input: {}, processed_at: "2026-09-13T00:00:00Z" });
  const result = ev({ id: "mcp-result", type: "agent.mcp_tool_result", mcp_tool_use_id: "mcp-call", content: [{ type: "text", text: "ok" }], processed_at: "2026-09-13T00:00:01Z" });
  expect(traceSpans([call, result]).map((s) => s.kind)).toEqual(["tool", "tool_result"]);
  expect(toolDiagnostics([call, result])).toEqual([{ key: '["agent.mcp_tool_use","notion","read_source"]', name: "read_source", server: "notion", calls: 1, completed: 1, failures: 0, medianDurationMs: 1000 }]);
  expect(toolDiagnostics([call, ev({ ...result, mcp_tool_use_id: "other" })])[0]?.completed).toBe(0);
});

it("renders a native nullable-stamp error without pretending it was processed", () => {
  // N1 a native null processing stamp plus an error preserves the public cause;
  // rendering never turns its pending marker into a processed observation.
  const event: ManagedEvent = { id: "native-error", type: "session.error", processed_at: null,
    error: { type: "unknown_error", message: "worker disconnected", retry_status: { type: "exhausted" } } };
  expect(sessionErrorText(event)).toBe("worker disconnected");
  expect(event.processed_at).toBeNull();
});

describe("exact execution activity", () => {
  it("pairs model requests by explicit identity and keeps event gaps separate", () => {
    // DT-ACT1 exact model start/end -> one request group, but processed_at
    // anchors are commit observations, not provider clocks. Different commits,
    // one shared commit, and missing times must all keep latency unknown.
    // DT-ACT2 orphan/unfinished request -> ordinary events. Inter-event commit
    // gaps remain separately observable and never become model latency.
    const start = ev({ id: "start", type: "span.model_request_start", processed_at: "2026-10-20T00:01:00Z" });
    const message = ev({ id: "message", type: "agent.message", content: [], processed_at: "2026-10-20T00:01:01Z" });
    const end = ev({ id: "end", type: "span.model_request_end", model_request_start_id: "start", is_error: true, processed_at: "2026-10-20T00:01:03Z" });
    const spans = traceSpans([start, message, end]);
    expect(spans[2]).toMatchObject({ elapsedSincePreviousMs: 2000, error: true });
    for (const processed_at of [end.processed_at, start.processed_at, undefined]) {
      expect(traceSpans([start, message, ev({ ...end, processed_at })])[2]!.durationMs).toBeUndefined();
    }
    const groups = traceGroups([start, message, end]);
    expect(groups).toHaveLength(1);
    expect(groups[0]).toMatchObject({ request: true });
    expect(groups[0]!.events.map(({ id }) => id)).toEqual(["start", "message", "end"]);
    expect(traceGroups([start, message]).every(group => !group.request)).toBe(true);
    expect(traceSpans([end])[0]!.durationMs).toBeUndefined();
    // DT-ACT3 overlapping starts/foreign ends are ambiguous; never fabricate
    // a containing request by collecting an unrelated request's events.
    const other = ev({ ...start, id: "other" });
    const otherEnd = ev({ ...end, id: "other-end", model_request_start_id: "other" });
    expect(traceGroups([start, other, end, otherEnd]).every(group => !group.request)).toBe(true);
  });

  it("separates equal tool names by MCP server and tool family", () => {
    // DT-ACT4 same displayed name in two MCP servers or a native tool -> three
    // distinct statistics rows. Exact result identity completes only its call.
    const calls = [
      ev({ id: "one", type: "agent.mcp_tool_use", mcp_server_name: "crm", name: "search" }),
      ev({ id: "two", type: "agent.mcp_tool_use", mcp_server_name: "docs", name: "search" }),
      ev({ id: "three", type: "agent.tool_use", name: "search" }),
    ];
    const rows = toolDiagnostics([...calls, ev({ id: "result", type: "agent.mcp_tool_result", mcp_tool_use_id: "two", is_error: true })]);
    expect(rows).toHaveLength(3);
    expect(new Set(rows.map(row => row.key)).size).toBe(3);
    expect(rows.find(row => row.server === "docs")).toMatchObject({ completed: 1, failures: 1 });
    expect(rows.filter(row => row.server !== "docs").every(row => row.completed === 0)).toBe(true);
    expect(rows.every(row => row.medianDurationMs === undefined)).toBe(true);
  });
});
