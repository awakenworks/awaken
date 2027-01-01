import { describe, expect, it } from "vitest";
import type { SessionEvent } from "./api/types";
import { traceSpans } from "./session-log";
import {
  buildTraceDiagnosePrompt,
  enrichToolDiagnostics,
  extractOutcomeEvaluation,
  firstUserMessageText,
  redactForTraceDisplay,
  summarizeModelRequestGroup,
  summarizeTrace,
} from "./trace-presentation";

const ev = (value: Record<string, unknown>) => value as unknown as SessionEvent;

describe("trace-presentation projections", () => {
  it("extracts real model request usage, tool counts, and outcome evaluations without fabricating timing", () => {
    const log = [
      ev({ id: "u0", type: "user.message", content: [{ type: "text", text: "Check release readiness" }], processed_at: "2026-10-20T00:00:00Z" }),
      ev({ id: "s1", type: "span.model_request_start", processed_at: "2026-10-20T00:00:01Z" }),
      ev({ id: "t1", type: "agent.tool_use", name: "run_checks", input: { target: "ci" }, processed_at: "2026-10-20T00:00:02.000Z" }),
      ev({ id: "r1", type: "agent.tool_result", tool_use_id: "t1", is_error: true, content: [{ type: "text", text: "timeout" }], processed_at: "2026-10-20T00:00:03.500Z" }),
      ev({
        id: "e1",
        type: "span.model_request_end",
        model_request_start_id: "s1",
        is_error: false,
        model_usage: { input_tokens: 1200, output_tokens: 340, cache_read_input_tokens: 800, cache_creation_input_tokens: 0 },
        processed_at: "2026-10-20T00:00:04Z",
      }),
      ev({ id: "c1", type: "agent.thread_context_compacted", processed_at: "2026-10-20T00:00:05Z" }),
      ev({
        id: "o1",
        type: "span.outcome_evaluation_end",
        outcome_id: "out_1",
        outcome_evaluation_start_id: "os_1",
        iteration: 1,
        result: "needs_revision",
        explanation: "Missing rollback check.",
        usage: { input_tokens: 400, output_tokens: 80, cache_read_input_tokens: 0, cache_creation_input_tokens: 0 },
        processed_at: "2026-10-20T00:00:06Z",
      }),
    ];
    const spans = traceSpans(log);
    const map = new Map(log.map((item) => [item.id, item]));

    const req = summarizeModelRequestGroup(spans.slice(1, 5), map, 1);
    expect(req).toEqual({
      index: 1,
      usage: { inputTokens: 1200, outputTokens: 340, cacheReadTokens: 800, cacheCreationTokens: 0 },
      toolCalls: 1,
      toolErrors: 1,
      isError: true,
    });

    expect(extractOutcomeEvaluation(log[6])).toEqual({
      outcomeId: "out_1",
      iteration: 1,
      result: "needs_revision",
      explanation: "Missing rollback check.",
      usage: { inputTokens: 400, outputTokens: 80, cacheReadTokens: 0, cacheCreationTokens: 0 },
    });

    const summary = summarizeTrace(log, spans);
    expect(summary).toEqual({
      totalEvents: 7,
      modelRequests: 1,
      compactions: 1,
      toolCalls: 1,
      toolFailures: 1,
      toolPending: 0,
      errorCount: 1,
      outcomeCount: 1,
      latestOutcomeResult: "needs_revision",
      usage: { inputTokens: 1200, outputTokens: 340, cacheReadTokens: 800, cacheCreationTokens: 0 },
      maxToolDurationMs: 1500,
    });

    expect(firstUserMessageText(log)).toBe("Check release readiness");
    expect(spans[5]?.label).toBe("Context compacted");
  });

  it("keeps usage undefined when no usage events are recorded", () => {
    const log = [ev({ id: "idle", type: "session.status_idle", processed_at: null })];
    const summary = summarizeTrace(log, traceSpans(log));
    expect(summary.usage).toBeUndefined();
    expect(summary.maxToolDurationMs).toBeUndefined();
  });

  it("enriches and sorts tool diagnostics by failures then total duration", () => {
    const log = [
      ev({ id: "a1", type: "agent.tool_use", name: "fast_ok", processed_at: "2026-10-20T00:00:00.000Z" }),
      ev({ id: "ra1", type: "agent.tool_result", tool_use_id: "a1", processed_at: "2026-10-20T00:00:00.200Z" }),
      ev({ id: "b1", type: "agent.tool_use", name: "slow_ok", processed_at: "2026-10-20T00:00:01.000Z" }),
      ev({ id: "rb1", type: "agent.tool_result", tool_use_id: "b1", processed_at: "2026-10-20T00:00:01.800Z" }),
      ev({ id: "c1", type: "agent.tool_use", name: "failing_tool", processed_at: "2026-10-20T00:00:02.000Z" }),
      ev({ id: "rc1", type: "agent.tool_result", tool_use_id: "c1", is_error: true, processed_at: "2026-10-20T00:00:02.100Z" }),
    ];
    const enriched = enrichToolDiagnostics(log);
    expect(enriched.map((item) => item.name)).toEqual(["failing_tool", "slow_ok", "fast_ok"]);
    expect(enriched[1]?.totalDurationMs).toBe(800);
    expect(enriched[1]?.sharePct).toBe(73);
  });

  it("redacts sensitive credential keys and inline Bearer tokens while preserving token counters", () => {
    const original = {
      authorization: "Bearer sk-secret",
      nested: { api_key: "sk-123", input_tokens: 100, output_tokens: 50, cache_read_input_tokens: 20 },
      message: "401 unauthorized using Bearer tok-inline-999",
      note: "keep me",
    };
    const redacted = redactForTraceDisplay(original);
    expect(redacted.authorization).toBe("[redacted]");
    expect(redacted.nested.api_key).toBe("[redacted]");
    expect(redacted.nested.input_tokens).toBe(100);
    expect(redacted.nested.output_tokens).toBe(50);
    expect(redacted.nested.cache_read_input_tokens).toBe(20);
    expect(redacted.message).toBe("401 unauthorized using Bearer [redacted]");
    expect(redacted.note).toBe("keep me");
    // Original object must never be mutated.
    expect(original.authorization).toBe("Bearer sk-secret");
    expect(original.message).toBe("401 unauthorized using Bearer tok-inline-999");
  });

  it("builds a redacted diagnose prompt referencing session and focused event", () => {
    const event = ev({
      id: "err-1",
      type: "agent.tool_result",
      tool_use_id: "call-1",
      is_error: true,
      headers: { authorization: "Bearer top-secret" },
      content: [{ type: "text", text: "502 bad gateway" }],
    });
    const prompt = buildTraceDiagnosePrompt({
      sessionId: "sess_1",
      agentId: "release-bot",
      selectedEvent: event,
      selectedCall: ev({ id: "call-1", type: "agent.tool_use", name: "deploy_check" }),
      selectedResult: event,
    });
    expect(prompt).toContain("sess_1");
    expect(prompt).toContain("release-bot");
    expect(prompt).toContain("deploy_check");
    expect(prompt).toContain("[redacted]");
    expect(prompt).not.toContain("top-secret");
  });
});
