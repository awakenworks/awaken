import type { ReactNode } from "react";
import type { AgentUIMessage } from "../schemas.js";
import {
  unwrapDraftToolInput,
  unwrapDraftToolOutput,
} from "../useAwakenDraftPainter.js";

export type ToolRenderMode = "inline" | "canvas" | "both";

export interface AwakenToolApprovalInfo {
  readonly id: string;
  readonly approved?: boolean;
  readonly reason?: string;
}

export interface AwakenToolPartView {
  readonly toolCallId: string;
  readonly toolName: string;
  readonly state: string;
  readonly input: unknown;
  readonly unwrappedInput: Record<string, unknown> | null;
  readonly output?: unknown;
  readonly unwrappedOutput?: unknown;
  readonly errorText?: string;
  readonly providerExecuted?: boolean;
  readonly approval?: AwakenToolApprovalInfo;
  readonly done: boolean;
}

export interface AwakenCanvasNotification {
  readonly toolCallId: string;
  readonly toolName: string;
  readonly input: unknown;
  readonly unwrappedInput: Record<string, unknown> | null;
  readonly output?: unknown;
  readonly unwrappedOutput?: unknown;
  readonly done: boolean;
  readonly messageId: string;
}

export interface AwakenToolApprovalDecision {
  readonly id: string;
  readonly approved: boolean;
  readonly reason?: string;
}

export interface AwakenToolOutputSubmission {
  readonly tool: string;
  readonly toolCallId: string;
  readonly output: unknown;
}

export interface AwakenToolRenderContext {
  readonly part: AwakenToolPartView;
  readonly message: AgentUIMessage;
  readonly onToolApprovalResponse?: (
    decision: AwakenToolApprovalDecision,
  ) => void | Promise<void>;
  readonly onToolOutput?: (
    submission: AwakenToolOutputSubmission,
  ) => void | Promise<void>;
  readonly onOpenCanvas?: (notification: AwakenCanvasNotification) => void;
}

export interface AwakenToolRenderer {
  /** Target presentation surface: inline card, canvas notification, or both. */
  readonly mode?: ToolRenderMode;
  /** Optional display title used in fallback tool call summaries. */
  readonly label?: string;
  /** Inline component renderer inside the message stream. */
  readonly renderInline?: (context: AwakenToolRenderContext) => ReactNode;
  /** Canvas notification callback triggered when the tool streams or completes. */
  readonly onCanvasUpdate?: (notification: AwakenCanvasNotification) => void;
}

export interface ToolUiMatcherEntry {
  readonly match: (toolName: string) => boolean;
  readonly renderer: AwakenToolRenderer;
}

export interface ToolUiRegistry {
  /** Exact tool name -> renderer lookup map. */
  readonly tools: Readonly<Record<string, AwakenToolRenderer>>;
  /** Optional ordered pattern matchers evaluated after exact lookups. */
  readonly matchers?: readonly ToolUiMatcherEntry[];
  /** Optional fallback renderer used when no exact or pattern entry matches. */
  readonly fallback?: AwakenToolRenderer;
}

const DONE_TOOL_STATES = new Set([
  "output-available",
  "output-error",
  "output-denied",
]);

/** Create an immutable `ToolUiRegistry` from exact tool entries and optional matchers/fallback. */
export function createToolUiRegistry(
  tools: Readonly<Record<string, AwakenToolRenderer>>,
  options?: {
    readonly matchers?: readonly ToolUiMatcherEntry[];
    readonly fallback?: AwakenToolRenderer;
  },
): ToolUiRegistry {
  return {
    tools: { ...tools },
    ...(options?.matchers !== undefined ? { matchers: [...options.matchers] } : {}),
    ...(options?.fallback !== undefined ? { fallback: options.fallback } : {}),
  };
}

/** Resolve the renderer for `toolName` (exact match -> matcher list -> fallback). */
export function resolveToolRenderer(
  registry: ToolUiRegistry | undefined,
  toolName: string,
): AwakenToolRenderer | undefined {
  if (!registry) return undefined;
  const exact = registry.tools[toolName];
  if (exact) return exact;
  if (registry.matchers) {
    for (const entry of registry.matchers) {
      if (entry.match(toolName)) {
        return entry.renderer;
      }
    }
  }
  return registry.fallback;
}

/** Extract a normalized `AwakenToolPartView` from any AI SDK `tool-*` or `dynamic-tool` part. */
export function extractToolPartView(
  part: unknown,
  fallbackIndex = 0,
): AwakenToolPartView | undefined {
  if (typeof part !== "object" || part === null) return undefined;
  const record = part as Record<string, unknown>;
  const type = typeof record["type"] === "string" ? record["type"] : "";
  if (type !== "dynamic-tool" && !type.startsWith("tool-")) {
    return undefined;
  }

  const toolName =
    typeof record["toolName"] === "string" && record["toolName"].length > 0
      ? record["toolName"]
      : type.startsWith("tool-")
        ? type.slice("tool-".length)
        : "tool";

  const toolCallId =
    typeof record["toolCallId"] === "string" && record["toolCallId"].length > 0
      ? record["toolCallId"]
      : `${type}-${fallbackIndex}`;

  const state = typeof record["state"] === "string" ? record["state"] : "";
  const input = record["input"];
  const output = record["output"];
  const hasOutput = output !== undefined;

  let approval: AwakenToolApprovalInfo | undefined;
  if (typeof record["approval"] === "object" && record["approval"] !== null) {
    const rawApproval = record["approval"] as Record<string, unknown>;
    if (typeof rawApproval["id"] === "string" && rawApproval["id"].length > 0) {
      approval = {
        id: rawApproval["id"],
        ...(typeof rawApproval["approved"] === "boolean"
          ? { approved: rawApproval["approved"] }
          : {}),
        ...(typeof rawApproval["reason"] === "string"
          ? { reason: rawApproval["reason"] }
          : {}),
      };
    }
  }

  return {
    toolCallId,
    toolName,
    state,
    input,
    unwrappedInput: unwrapDraftToolInput(input),
    ...(hasOutput
      ? {
          output,
          unwrappedOutput: unwrapDraftToolOutput(output),
        }
      : {}),
    ...(typeof record["errorText"] === "string"
      ? { errorText: record["errorText"] }
      : {}),
    ...(typeof record["providerExecuted"] === "boolean"
      ? { providerExecuted: record["providerExecuted"] }
      : {}),
    ...(approval !== undefined ? { approval } : {}),
    done: DONE_TOOL_STATES.has(state) || hasOutput,
  };
}
