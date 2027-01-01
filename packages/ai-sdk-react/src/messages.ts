import type { ThreadAttachmentReceipt } from "@awaken/client-auth";
import {
  getToolName,
  isDeepEqualData,
  isReasoningUIPart,
  isTextUIPart,
  isToolUIPart,
  lastAssistantMessageIsCompleteWithApprovalResponses,
  lastAssistantMessageIsCompleteWithToolCalls,
} from "ai";
import {
  awakenFilePartSchema,
  type AgentUIMessage,
  type AwakenFileDataUIPart,
  type AwakenFileKind,
  type AwakenFileReference,
} from "./schemas.js";

/**
 * Verify that an authoritative history snapshot already covers a completed
 * streamed assistant reply so a lagging read can never roll back local state.
 *
 * One streamed assistant message may span several committed messages; all its
 * material parts must appear after its originating user message. SDK step
 * markers and streaming state are presentation-only.
 */
function partsCoverReply(
  history: readonly AgentUIMessage[],
  start: number,
  end: number,
  reply: AgentUIMessage,
): boolean {
  if (start >= end) return false;
  for (let i = start; i < end; i += 1) {
    if (history[i]!.role !== "assistant") return false;
  }
  let textSet: Set<string> | undefined;
  let reasoningSet: Set<string> | undefined;
  let toolsByCallId: Map<string, ReturnType<typeof Array.prototype.slice>[number][]> | undefined;
  let otherParts: AgentUIMessage["parts"][number][] | undefined;

  for (let i = start; i < end; i += 1) {
    for (const stored of history[i]!.parts) {
      if (isTextUIPart(stored)) {
        (textSet ??= new Set()).add(stored.text);
      } else if (isReasoningUIPart(stored)) {
        (reasoningSet ??= new Set()).add(stored.text);
      } else if (isToolUIPart(stored)) {
        const map = (toolsByCallId ??= new Map());
        const bucket = map.get(stored.toolCallId);
        if (bucket) bucket.push(stored);
        else map.set(stored.toolCallId, [stored]);
      } else {
        (otherParts ??= []).push(stored);
      }
    }
  }

  for (const part of reply.parts) {
    if (part.type === "step-start") continue;
    if (isTextUIPart(part)) {
      if (!textSet?.has(part.text)) return false;
      continue;
    }
    if (isReasoningUIPart(part)) {
      if (!reasoningSet?.has(part.text)) return false;
      continue;
    }
    if (isToolUIPart(part)) {
      const candidates = toolsByCallId?.get(part.toolCallId);
      if (!candidates) return false;
      const partName = getToolName(part);
      const outputState = part.state.startsWith("output-");
      let matched = false;
      for (const stored of candidates) {
        if (
          isToolUIPart(stored) &&
          getToolName(stored) === partName &&
          part.state === stored.state &&
          part.providerExecuted === stored.providerExecuted &&
          isDeepEqualData(part.input, stored.input) &&
          isDeepEqualData(part.output, stored.output) &&
          part.errorText === stored.errorText &&
          (outputState || isDeepEqualData(part.approval, stored.approval))
        ) {
          matched = true;
          break;
        }
      }
      if (!matched) return false;
      continue;
    }
    if (!otherParts?.some((stored) => isDeepEqualData(stored, part))) {
      return false;
    }
  }
  return true;
}

export function historyCoversReply(
  history: readonly AgentUIMessage[],
  reply: AgentUIMessage,
  userId?: string,
): boolean {
  let position = -1;
  for (let i = 0; i < history.length; i += 1) {
    const message = history[i]!;
    if (
      userId
        ? message.id === userId && message.role === "user"
        : message.id === reply.id && message.role === "assistant"
    ) {
      position = i;
      break;
    }
  }
  if (position < 0) return false;
  return partsCoverReply(history, position + (userId ? 1 : 0), history.length, reply);
}

/**
 * Determine whether a committed history snapshot can safely replace local
 * messages without erasing a pending user input or locally answered tool.
 */
export function committedHistoryCanReplace(
  local: readonly AgentUIMessage[],
  committed: readonly AgentUIMessage[],
): boolean {
  const userPosById = new Map<string, number>();
  const assistantPosById = new Map<string, number>();
  const nextUserFrom = new Int32Array(committed.length);
  let nextUser = committed.length;
  for (let i = committed.length - 1; i >= 0; i -= 1) {
    nextUserFrom[i] = nextUser;
    const msg = committed[i]!;
    if (msg.role === "user") {
      userPosById.set(msg.id, i);
      nextUser = i;
    } else if (msg.role === "assistant") {
      assistantPosById.set(msg.id, i);
    }
  }

  for (let i = local.length - 1; i >= 0; i -= 1) {
    const msg = local[i]!;
    if (msg.role === "user") {
      if (!userPosById.has(msg.id)) return false;
      break;
    }
  }

  let currentUserId: string | undefined;
  for (let i = 0; i < local.length; i += 1) {
    const message = local[i]!;
    if (message.role === "user") {
      currentUserId = message.id;
      continue;
    }
    if (message.role !== "assistant") continue;
    const assistantPosition = assistantPosById.get(message.id);
    const hasAssistant = assistantPosition !== undefined;
    const position = hasAssistant
      ? assistantPosition
      : currentUserId !== undefined
        ? userPosById.get(currentUserId)
        : undefined;
    if (position === undefined) return false;
    const sliceEnd = nextUserFrom[position]!;
    const start = hasAssistant ? position : position + 1;
    if (!partsCoverReply(committed, start, sliceEnd, message)) {
      return false;
    }
  }
  return true;
}

/**
 * Remove a complete trailing machine-injected context block bounded by
 * `[marker, closing]` from operator-visible text. Unclosed or non-trailing
 * blocks are preserved verbatim.
 */
export function stripBoundedContextBlock(
  text: string,
  marker: string,
  closing: string,
): string {
  if (!marker || !closing) return text;
  const trimmedEnd = text.trimEnd();
  if (!trimmedEnd.endsWith(closing)) return text;
  const index = trimmedEnd.lastIndexOf(marker);
  if (index < 0) return text;
  return trimmedEnd.slice(0, index).trimEnd();
}

/**
 * Presentation projection that hides trailing application-injected context
 * blocks from user messages while preserving operator text, attachments,
 * metadata, tools, and assistant replies.
 */
export function operatorDisplayMessages(
  messages: readonly AgentUIMessage[],
  marker: string,
  closing: string,
): AgentUIMessage[] {
  return messages
    .map((message) =>
      message.role !== "user"
        ? message
        : {
            ...message,
            parts: message.parts.map((part) => {
              if (!isTextUIPart(part)) return part;
              const stripped = stripBoundedContextBlock(part.text, marker, closing);
              return stripped === part.text ? part : { ...part, text: stripped };
            }),
          },
    )
    .filter((message) =>
      message.parts.some(
        (part) => !isTextUIPart(part) || Boolean(part.text.trim()),
      ),
    );
}

export type FormatAwakenFilePartInput =
  | ThreadAttachmentReceipt
  | Omit<AwakenFileReference, "object">
  | AwakenFileReference;

export interface FormatAwakenFilePartOptions {
  /**
   * Include `mountPath` and `filename` on `"image"` and `"document"` receipts.
   * For `"mounted"` delivery, `mountPath` and `filename` are always included.
   */
  readonly includeMountMetadata?: boolean;
}

function isReceiptInput(
  input: FormatAwakenFilePartInput,
): input is ThreadAttachmentReceipt {
  return "file_id" in input && "delivery" in input;
}

/**
 * Format a `ThreadAttachmentReceipt` or `AwakenFileReference` into a validated
 * AI SDK `data-awaken-file` UI message part.
 */
export function formatAwakenFilePart(
  input: FormatAwakenFilePartInput,
  options?: FormatAwakenFilePartOptions,
): AwakenFileDataUIPart {
  let candidate: {
    object: "awaken.file_reference";
    fileRef: string;
    kind: AwakenFileKind;
    mountPath?: string;
    filename?: string;
    mediaType?: string;
  };

  if (isReceiptInput(input)) {
    const includeMeta =
      input.delivery === "mounted" || options?.includeMountMetadata === true;
    candidate = {
      object: "awaken.file_reference",
      fileRef: input.file_id,
      kind: input.delivery,
      ...(includeMeta && input.mount_path ? { mountPath: input.mount_path } : {}),
      ...(includeMeta && input.filename ? { filename: input.filename } : {}),
    };
  } else {
    candidate = {
      object: "awaken.file_reference",
      fileRef: input.fileRef,
      kind: input.kind,
      ...(input.mountPath !== undefined ? { mountPath: input.mountPath } : {}),
      ...(input.filename !== undefined ? { filename: input.filename } : {}),
      ...(input.mediaType !== undefined ? { mediaType: input.mediaType } : {}),
    };
  }

  const parsed = awakenFilePartSchema.parse(candidate);
  const data: AwakenFileReference = {
    object: parsed.object,
    fileRef: parsed.fileRef,
    kind: parsed.kind,
    ...(parsed.mountPath !== undefined ? { mountPath: parsed.mountPath } : {}),
    ...(parsed.filename !== undefined ? { filename: parsed.filename } : {}),
    ...(parsed.mediaType !== undefined ? { mediaType: parsed.mediaType } : {}),
  };

  return {
    type: "data-awaken-file",
    data,
  };
}

/**
 * Determine whether the latest assistant message has completed browser-owned
 * approval responses and/or browser-executed tool calls and is ready to auto-continue.
 */
export function assistantTurnReadyToContinue(params: {
  readonly messages: readonly AgentUIMessage[];
  readonly allowApprovals?: boolean;
  readonly browserExecutedTools?: ReadonlySet<string>;
}): boolean {
  const { messages, allowApprovals = true, browserExecutedTools } = params;
  const last = messages.at(-1);
  if (!last || last.role !== "assistant") return false;

  // Server-executed tools paused for human approval carry `providerExecuted: true`.
  // AI SDK's built-in helper skips providerExecuted parts, so normalize a
  // read-only view for the readiness check without mutating wire messages.
  const normalizedParts = last.parts.map((part) =>
    isToolUIPart(part) &&
    (part.state === "approval-requested" || part.state === "approval-responded")
      ? { ...part, providerExecuted: false }
      : part,
  );
  const completionView = [{ ...last, parts: normalizedParts }] as AgentUIMessage[];

  const browserToolCompleted =
    browserExecutedTools !== undefined &&
    browserExecutedTools.size > 0 &&
    lastAssistantMessageIsCompleteWithToolCalls({ messages: completionView }) &&
    last.parts.some(
      (part) => isToolUIPart(part) && browserExecutedTools.has(getToolName(part)),
    );

  const approvalsCompleted =
    allowApprovals &&
    lastAssistantMessageIsCompleteWithApprovalResponses({
      messages: completionView,
    });

  return Boolean(browserToolCompleted) || Boolean(approvalsCompleted);
}
