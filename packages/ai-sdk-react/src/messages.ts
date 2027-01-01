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
export function historyCoversReply(
  history: readonly AgentUIMessage[],
  reply: AgentUIMessage,
  userId?: string,
): boolean {
  const position = history.findIndex((message) =>
    userId
      ? message.id === userId && message.role === "user"
      : message.id === reply.id && message.role === "assistant",
  );
  if (position < 0) return false;
  const following = history.slice(position + (userId ? 1 : 0));
  if (!following.length || following.some((message) => message.role !== "assistant")) {
    return false;
  }
  const parts = following.flatMap((message) => message.parts);
  return reply.parts.every(
    (part) =>
      part.type === "step-start" ||
      parts.some((stored) => {
        if (isTextUIPart(part) || isReasoningUIPart(part)) {
          return (
            stored.type === part.type &&
            "text" in stored &&
            stored.text === part.text
          );
        }
        if (isToolUIPart(part) && isToolUIPart(stored)) {
          return (
            part.toolCallId === stored.toolCallId &&
            getToolName(part) === getToolName(stored) &&
            part.state === stored.state &&
            part.providerExecuted === stored.providerExecuted &&
            isDeepEqualData(part.input, stored.input) &&
            isDeepEqualData(part.output, stored.output) &&
            part.errorText === stored.errorText &&
            // A completed owner result supersedes transient approval fields
            // retained by the SDK; pending decisions must still match exactly.
            (part.state.startsWith("output-") ||
              isDeepEqualData(part.approval, stored.approval))
          );
        }
        return isDeepEqualData(stored, part);
      }),
  );
}

/**
 * Determine whether a committed history snapshot can safely replace local
 * messages without erasing a pending user input or locally answered tool.
 */
export function committedHistoryCanReplace(
  local: readonly AgentUIMessage[],
  committed: readonly AgentUIMessage[],
): boolean {
  const lastUser = [...local].reverse().find((message) => message.role === "user");
  if (
    lastUser &&
    !committed.some((message) => message.id === lastUser.id && message.role === "user")
  ) {
    return false;
  }
  return local.every((message, index) => {
    if (message.role !== "assistant") return true;
    const userId = local
      .slice(0, index)
      .reverse()
      .find((previous) => previous.role === "user")?.id;
    const assistantPosition = committed.findIndex(
      (stored) => stored.id === message.id && stored.role === "assistant",
    );
    const position =
      assistantPosition >= 0
        ? assistantPosition
        : userId
          ? committed.findIndex(
              (stored) => stored.id === userId && stored.role === "user",
            )
          : -1;
    if (position < 0) return false;
    const nextUser = committed.findIndex(
      (stored, offset) => offset > position && stored.role === "user",
    );
    return historyCoversReply(
      committed.slice(position, nextUser < 0 ? undefined : nextUser),
      message,
      assistantPosition < 0 ? userId : undefined,
    );
  });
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
