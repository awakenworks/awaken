// @formal surface requirement=protocol.ui_adapters.stream_projection
// @formal reason: Pure read projections, display-only redaction, and diagnostic prompt builders over committed Session events.
import type { SessionEvent } from "./api/types";
import {
  isToolUseEvent,
  pairToolResults,
  spanDurationMs,
  toolDiagnostics,
  toolIdentity,
  type ToolDiagnostic,
  type TraceSpan,
} from "./session-log";

export interface ModelUsageCounts {
  readonly inputTokens: number;
  readonly outputTokens: number;
  readonly cacheReadTokens: number;
  readonly cacheCreationTokens: number;
  readonly speed?: string;
}

export interface ModelRequestGroupSummary {
  readonly index: number;
  readonly usage?: ModelUsageCounts;
  readonly toolCalls: number;
  readonly toolErrors: number;
  readonly isError: boolean;
}

export interface OutcomeEvaluationSummary {
  readonly outcomeId: string;
  readonly iteration: number;
  readonly result?: string;
  readonly explanation?: string;
  readonly usage?: ModelUsageCounts;
}

export interface TraceOverviewSummary {
  readonly totalEvents: number;
  readonly modelRequests: number;
  readonly compactions: number;
  readonly toolCalls: number;
  readonly toolFailures: number;
  readonly toolPending: number;
  readonly errorCount: number;
  readonly outcomeCount: number;
  readonly latestOutcomeResult?: string;
  readonly usage?: ModelUsageCounts;
  readonly maxToolDurationMs?: number;
}

export interface EnrichedToolDiagnostic extends ToolDiagnostic {
  readonly totalDurationMs?: number;
  readonly sharePct?: number;
}

function asRecord(value: unknown): Record<string, unknown> | undefined {
  return value && typeof value === "object" && !Array.isArray(value)
    ? (value as Record<string, unknown>)
    : undefined;
}

function readModelUsage(raw: unknown): ModelUsageCounts | undefined {
  const rec = asRecord(raw);
  if (!rec) return undefined;
  const input = typeof rec.input_tokens === "number" ? rec.input_tokens : undefined;
  const output = typeof rec.output_tokens === "number" ? rec.output_tokens : undefined;
  if (input === undefined && output === undefined) return undefined;
  const cacheRead = typeof rec.cache_read_input_tokens === "number" ? rec.cache_read_input_tokens : 0;
  const cacheCreation = typeof rec.cache_creation_input_tokens === "number" ? rec.cache_creation_input_tokens : 0;
  const speed = typeof rec.speed === "string" && rec.speed.trim() ? rec.speed : undefined;
  return {
    inputTokens: input ?? 0,
    outputTokens: output ?? 0,
    cacheReadTokens: cacheRead,
    cacheCreationTokens: cacheCreation,
    ...(speed ? { speed } : {}),
  };
}

/** Extract single-request token usage, tool counts, and error state from a
 * paired `span.model_request_start..end` group without fabricating latency. */
export function summarizeModelRequestGroup(
  spans: readonly TraceSpan[],
  events: ReadonlyMap<string, SessionEvent>,
  index: number,
): ModelRequestGroupSummary {
  let usage: ModelUsageCounts | undefined;
  let isError = false;
  let toolCalls = 0;
  let toolErrors = 0;
  for (const span of spans) {
    if (span.kind === "tool") toolCalls += 1;
    if (span.kind === "tool_result" && span.error) toolErrors += 1;
    if (span.error) isError = true;
    const ev = events.get(span.id);
    if (ev?.type === "span.model_request_end") {
      const rec = asRecord(ev);
      if (rec?.is_error === true) isError = true;
      usage = readModelUsage(rec?.model_usage) ?? usage;
    }
  }
  return { index, ...(usage ? { usage } : {}), toolCalls, toolErrors, isError };
}

/** Extract structured fields from `span.outcome_evaluation_*` events. */
export function extractOutcomeEvaluation(event: SessionEvent | undefined): OutcomeEvaluationSummary | undefined {
  if (!event) return undefined;
  if (
    event.type !== "span.outcome_evaluation_start"
    && event.type !== "span.outcome_evaluation_ongoing"
    && event.type !== "span.outcome_evaluation_end"
  ) {
    return undefined;
  }
  const rec = asRecord(event);
  const outcomeId = typeof rec?.outcome_id === "string" ? rec.outcome_id : "";
  const iteration = typeof rec?.iteration === "number" ? rec.iteration : 0;
  const result = typeof rec?.result === "string" ? rec.result : undefined;
  const explanation = typeof rec?.explanation === "string" && rec.explanation.trim() ? rec.explanation.trim() : undefined;
  const usage = readModelUsage(rec?.usage);
  return {
    outcomeId,
    iteration,
    ...(result ? { result } : {}),
    ...(explanation ? { explanation } : {}),
    ...(usage ? { usage } : {}),
  };
}

/** Aggregate high-level trace KPIs strictly from committed event records.
 * Returns `usage: undefined` when no usage records exist (never fabricates 0). */
export function summarizeTrace(log: readonly SessionEvent[], spans: readonly TraceSpan[]): TraceOverviewSummary {
  const diags = toolDiagnostics([...log]);
  let modelRequests = 0;
  let compactions = 0;
  let outcomeCount = 0;
  let latestOutcomeResult: string | undefined;
  let spanInput = 0;
  let spanOutput = 0;
  let spanCacheRead = 0;
  let spanCacheCreation = 0;
  let sawSpanUsage = false;
  let sessionUsage: ModelUsageCounts | undefined;

  for (const event of log) {
    if (event.type === "span.model_request_end") {
      modelRequests += 1;
      const usage = readModelUsage(asRecord(event)?.model_usage);
      if (usage) {
        sawSpanUsage = true;
        spanInput += usage.inputTokens;
        spanOutput += usage.outputTokens;
        spanCacheRead += usage.cacheReadTokens;
        spanCacheCreation += usage.cacheCreationTokens;
      }
    } else if (event.type === "agent.thread_context_compacted") {
      compactions += 1;
    } else if (event.type === "span.outcome_evaluation_end") {
      outcomeCount += 1;
      const result = asRecord(event)?.result;
      if (typeof result === "string" && result.trim()) latestOutcomeResult = result;
    } else if ((event as { type: string }).type === "session.usage") {
      const usage = readModelUsage(asRecord(event)?.usage ?? event);
      if (usage) sessionUsage = usage;
    }
  }
  if (modelRequests === 0) {
    modelRequests = log.filter((event) => event.type === "span.model_request_start").length;
  }

  const usage: ModelUsageCounts | undefined = sawSpanUsage
    ? {
        inputTokens: spanInput,
        outputTokens: spanOutput,
        cacheReadTokens: spanCacheRead,
        cacheCreationTokens: spanCacheCreation,
      }
    : sessionUsage;

  const toolCalls = diags.reduce((sum, item) => sum + item.calls, 0);
  const toolFailures = diags.reduce((sum, item) => sum + item.failures, 0);
  const toolPending = diags.reduce((sum, item) => sum + Math.max(0, item.calls - item.completed), 0);
  const errorCount = spans.filter((span) => span.error).length;
  const maxToolDurationMs = spans.reduce<number | undefined>((max, span) => {
    if (span.kind !== "tool" || span.durationMs == null) return max;
    return max == null || span.durationMs > max ? span.durationMs : max;
  }, undefined);

  return {
    totalEvents: log.length,
    modelRequests,
    compactions,
    toolCalls,
    toolFailures,
    toolPending,
    errorCount,
    outcomeCount,
    ...(latestOutcomeResult ? { latestOutcomeResult } : {}),
    ...(usage ? { usage } : {}),
    ...(maxToolDurationMs != null ? { maxToolDurationMs } : {}),
  };
}

/** Enrich canonical tool diagnostics with total duration and share percentage,
 * sorted so failing and slowest tools surface first. */
export function enrichToolDiagnostics(log: readonly SessionEvent[]): EnrichedToolDiagnostic[] {
  const base = toolDiagnostics([...log]);
  if (base.length === 0) return [];
  const results = pairToolResults([...log]);
  const totals = new Map<string, number>();
  for (const event of log) {
    if (!isToolUseEvent(event)) continue;
    const key = toolIdentity(event);
    const result = results.get(event.id);
    if (!key || !result) continue;
    const duration = spanDurationMs(event.processed_at, result.processed_at);
    if (duration != null) totals.set(key, (totals.get(key) ?? 0) + duration);
  }
  const grandTotal = [...totals.values()].reduce((sum, ms) => sum + ms, 0);
  return base
    .map((item) => {
      const totalDurationMs = totals.get(item.key);
      const sharePct = totalDurationMs != null && grandTotal > 0
        ? Math.round((totalDurationMs / grandTotal) * 100)
        : undefined;
      return {
        ...item,
        ...(totalDurationMs != null ? { totalDurationMs } : {}),
        ...(sharePct != null ? { sharePct } : {}),
      };
    })
    .sort((left, right) => {
      if (right.failures !== left.failures) return right.failures - left.failures;
      const rightTotal = right.totalDurationMs ?? -1;
      const leftTotal = left.totalDurationMs ?? -1;
      if (rightTotal !== leftTotal) return rightTotal - leftTotal;
      return left.name.localeCompare(right.name);
    });
}

const SAFE_TOKEN_KEYS = new Set([
  "input_tokens",
  "output_tokens",
  "total_tokens",
  "cache_read_input_tokens",
  "cache_creation_input_tokens",
  "max_tokens",
  "token_count",
  "tokens",
]);

const SENSITIVE_KEY_RE = /^(?:.*[_-])?(?:api[_-]?key|secret|access[_-]?token|refresh[_-]?token|id[_-]?token|auth[_-]?token|bearer[_-]?token|token|password|passwd|authorization|cookie|private[_-]?key|client[_-]?secret|x-api-key)$/i;
const BEARER_TOKEN_RE = /\bBearer\s+[A-Za-z0-9._~+/=-]{6,}/gi;

function redactTraceString(text: string): string {
  return text.replace(BEARER_TOKEN_RE, "Bearer [redacted]");
}

/** Presentation-only defensive redaction for Trace JSON inspection and export.
 * Masks credential-like fields and inline Bearer tokens without mutating the source event object. */
export function redactForTraceDisplay<T>(value: T, depth = 0): T {
  if (depth > 12 || value == null) return value;
  if (typeof value === "string") return redactTraceString(value) as unknown as T;
  if (typeof value !== "object") return value;
  if (Array.isArray(value)) {
    return value.map((item) => redactForTraceDisplay(item, depth + 1)) as unknown as T;
  }
  const out: Record<string, unknown> = {};
  for (const [key, entry] of Object.entries(value as Record<string, unknown>)) {
    const lower = key.toLowerCase();
    if (!SAFE_TOKEN_KEYS.has(lower) && SENSITIVE_KEY_RE.test(lower) && typeof entry === "string" && entry.length > 0) {
      out[key] = "[redacted]";
    } else {
      out[key] = redactForTraceDisplay(entry, depth + 1);
    }
  }
  return out as T;
}

/** First user text message in the log, useful for reproducing a run in Agent Try Run. */
export function firstUserMessageText(log: readonly SessionEvent[]): string | undefined {
  for (const event of log) {
    if (event.type !== "user.message" || !("content" in event) || !Array.isArray(event.content)) continue;
    const text = event.content
      .flatMap((block) => ("text" in block && typeof block.text === "string" ? [block.text] : []))
      .join("\n")
      .trim();
    if (text) return text;
  }
  return undefined;
}

/** Build a concise diagnostic prompt for the Console Assistant from trace evidence. */
export function buildTraceDiagnosePrompt({
  sessionId,
  agentId,
  selectedEvent,
  selectedCall,
  selectedResult,
  errorSummaries,
}: {
  sessionId?: string;
  agentId?: string;
  selectedEvent?: SessionEvent;
  selectedCall?: SessionEvent;
  selectedResult?: SessionEvent;
  errorSummaries?: readonly string[];
}): string {
  const lines = [
    "Diagnose this Session Trace and explain the likely root cause and concrete next steps.",
    "Explain before proposing any Agent configuration changes; never publish.",
  ];
  if (sessionId) lines.push(`Session: ${sessionId}`);
  if (agentId) lines.push(`Agent: ${agentId}`);
  if (selectedEvent) {
    lines.push(`Focused event: ${selectedEvent.type} (${selectedEvent.id})`);
    if (selectedCall && "name" in selectedCall && typeof selectedCall.name === "string") {
      lines.push(`Tool: ${selectedCall.name}`);
    }
    const payload = redactForTraceDisplay(selectedResult ?? selectedEvent);
    const serialized = JSON.stringify(payload);
    lines.push(`Event payload (redacted): ${serialized.length > 900 ? `${serialized.slice(0, 900)}…` : serialized}`);
  } else if (errorSummaries && errorSummaries.length > 0) {
    lines.push("Recorded errors:");
    for (const item of errorSummaries.slice(0, 5)) {
      lines.push(`- ${redactTraceString(item).slice(0, 240)}`);
    }
  }
  return lines.join("\n");
}
