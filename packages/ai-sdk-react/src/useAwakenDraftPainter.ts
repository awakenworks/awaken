import { useEffect, useLayoutEffect, useRef } from "react";

const DONE_STATES = new Set(["output-available", "output-error", "output-denied"]);

/** The latest matched tool call on a thread, normalized for canvas/form painting. */
export interface DraftToolMatch {
  readonly toolCallId: string;
  readonly toolName: string;
  readonly input: Record<string, unknown>;
  readonly output?: unknown;
  readonly done: boolean;
}

export type DraftToolMatcher =
  | ((toolName: string) => boolean)
  | readonly string[]
  | ReadonlySet<string>;

export interface DraftPainterMeta {
  readonly done: boolean;
  readonly toolCallId: string;
  readonly toolName: string;
  readonly output?: unknown;
}

export interface UseAwakenDraftPainterOptions {
  /** Temporarily pause painting without losing subscription (default: `true`). */
  readonly enabled?: boolean;
  /** Changing `resetKey` clears the deduplication cache (e.g. on thread switch). */
  readonly resetKey?: string;
}

type PartLike = Record<string, unknown>;
type MessageLike = { readonly parts?: unknown };

function objectValue(value: unknown): Record<string, unknown> | null {
  return value !== null && typeof value === "object" && !Array.isArray(value)
    ? (value as Record<string, unknown>)
    : null;
}

function parsedValue(value: unknown): unknown {
  if (typeof value !== "string") return value;
  try {
    return JSON.parse(value) as unknown;
  } catch {
    return value;
  }
}

function toPredicate(matcher: DraftToolMatcher): (toolName: string) => boolean {
  if (typeof matcher === "function") return matcher;
  if (matcher instanceof Set) return (name) => matcher.has(name);
  const set = new Set(matcher);
  return (name) => set.has(name);
}

/**
 * Unwrap transport-only Native or MCP/ACP call envelopes from a tool input.
 * Handles `{ server, tool, arguments: { arguments: <input> } }`,
 * `{ server, tool, arguments: <input> }`, JSON strings, and direct objects.
 */
export function unwrapDraftToolInput(
  value: unknown,
): Record<string, unknown> | null {
  const record = objectValue(parsedValue(value));
  if (!record) return null;
  const isMcpEnvelope =
    typeof record["server"] === "string" || typeof record["tool"] === "string";
  if (!isMcpEnvelope) return record;
  const first = objectValue(parsedValue(record["arguments"]));
  if (!first) return record;
  const second = objectValue(parsedValue(first["arguments"]));
  return second && Object.keys(first).length === 1 ? second : first;
}

/**
 * Unwrap typed MCP/ACP completion envelopes (`{ data: { structuredContent } }`,
 * `{ data }`, `{ result }`, or JSON strings) without interpreting prose.
 */
export function unwrapDraftToolOutput(value: unknown): unknown {
  const parsed = parsedValue(value);
  const record = objectValue(parsed);
  if (!record) return parsed;
  if (record["structuredContent"] !== undefined) {
    return unwrapDraftToolOutput(record["structuredContent"]);
  }
  if (record["data"] !== undefined) {
    return unwrapDraftToolOutput(record["data"]);
  }
  if (record["result"] !== undefined) {
    return unwrapDraftToolOutput(record["result"]);
  }
  return record;
}

function partToolName(part: PartLike): string {
  if (typeof part["toolName"] === "string") return part["toolName"];
  const type = typeof part["type"] === "string" ? part["type"] : "";
  return type.startsWith("tool-") ? type.slice("tool-".length) : "";
}

function isToolPart(part: PartLike): boolean {
  const type = part["type"];
  return (
    type === "dynamic-tool" ||
    (typeof type === "string" && type.startsWith("tool-"))
  );
}

/**
 * Find the newest matching tool part in `parts` with a structured object input.
 */
export function latestDraftPart(
  parts: readonly PartLike[] | undefined,
  matcher: DraftToolMatcher,
): DraftToolMatch | null {
  if (!parts) return null;
  const matches = toPredicate(matcher);
  for (let i = parts.length - 1; i >= 0; i -= 1) {
    const part = parts[i];
    if (!part || !isToolPart(part)) continue;
    const toolName = partToolName(part);
    if (!matches(toolName)) continue;
    const input = unwrapDraftToolInput(part["input"]);
    if (!input) continue;
    const state = typeof part["state"] === "string" ? part["state"] : "";
    const toolCallId =
      typeof part["toolCallId"] === "string" && part["toolCallId"].length > 0
        ? part["toolCallId"]
        : `${String(part["type"] ?? "tool")}-${i}`;
    const hasOutput = part["output"] !== undefined;
    return {
      toolCallId,
      toolName,
      input,
      ...(hasOutput ? { output: unwrapDraftToolOutput(part["output"]) } : {}),
      done: DONE_STATES.has(state) || hasOutput,
    };
  }
  return null;
}

/**
 * Find the newest matching tool draft across an entire thread (newest message first).
 */
export function latestToolDraft(
  messages: readonly MessageLike[],
  matcher: DraftToolMatcher,
): DraftToolMatch | null {
  const matches = toPredicate(matcher);
  for (let i = messages.length - 1; i >= 0; i -= 1) {
    const message = messages[i];
    if (!message || !Array.isArray(message.parts)) continue;
    const match = latestDraftPart(message.parts as PartLike[], matches);
    if (match) return match;
  }
  return null;
}

/**
 * Subscribe to streaming and completed matching `tool-*` / `dynamic-tool` parts
 * in `UIMessage[]`, unwrap Native/MCP envelopes, deduplicate by
 * `(toolCallId, done, payload)`, and invoke `onDraft`.
 */
export function useAwakenDraftPainter(
  messages: readonly MessageLike[],
  matcher: DraftToolMatcher,
  onDraft: (input: Record<string, unknown>, meta: DraftPainterMeta) => void,
  options: UseAwakenDraftPainterOptions = {},
): void {
  const { enabled = true, resetKey = "" } = options;

  const matcherRef = useRef(matcher);
  const onDraftRef = useRef(onDraft);
  useLayoutEffect(() => {
    matcherRef.current = matcher;
    onDraftRef.current = onDraft;
  });

  const stateRef = useRef<{ resetKey: string; signature: string }>({
    resetKey,
    signature: "",
  });

  useEffect(() => {
    if (stateRef.current.resetKey !== resetKey) {
      stateRef.current = { resetKey, signature: "" };
    }
    if (!enabled) return;

    const match = latestToolDraft(messages, matcherRef.current);
    if (!match) return;

    let signature: string;
    try {
      signature = `${match.toolCallId}:${match.done}:${JSON.stringify(match.input)}:${JSON.stringify(match.output)}`;
    } catch {
      signature = `${match.toolCallId}:${match.done}`;
    }
    if (signature === stateRef.current.signature) return;

    stateRef.current.signature = signature;
    onDraftRef.current(match.input, {
      done: match.done,
      toolCallId: match.toolCallId,
      toolName: match.toolName,
      ...(match.output === undefined ? {} : { output: match.output }),
    });
  }, [enabled, messages, resetKey]);
}
