import {
  isFileUIPart,
  isReasoningUIPart,
  isTextUIPart,
  type ChatStatus,
} from "ai";
import {
  useCallback,
  useEffect,
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
  type ComponentType,
  type FormEvent,
  type ReactNode,
} from "react";
import { operatorDisplayMessages } from "../messages.js";
import type {
  AgentUIMessage,
  AwakenFileReference,
  AwakenTransientActivity,
} from "../schemas.js";
import type { AwakenChatContextMarkers } from "../useAwakenChat.js";
import {
  extractToolPartView,
  resolveToolRenderer,
  type AwakenCanvasNotification,
  type AwakenToolApprovalDecision,
  type AwakenToolOutputSubmission,
  type AwakenToolPartView,
  type ToolUiRegistry,
} from "./tool-registry.js";

/** Structural subset of `@awaken/ui`'s `ChatRole` / `ToolCallTone` / `ToolCallView` (v0.26–v0.41 compatible). */
export type AwakenUiChatRole = "user" | "assistant" | "system" | "reasoning";
export type AwakenUiToolCallTone = "pending" | "running" | "done" | "error";

export interface AwakenUiToolCallView {
  readonly id: string;
  readonly name: string;
  readonly statusLabel: string;
  readonly tone: AwakenUiToolCallTone;
  readonly input?: string | null;
  readonly output?: string | null;
}

export interface AwakenUiChatMessageProps {
  readonly role: AwakenUiChatRole;
  readonly authorLabel: string;
  readonly body?: ReactNode;
  readonly timestamp?: string;
  readonly children?: ReactNode;
  readonly className?: string;
}

export interface AwakenUiChatComposerTestIds {
  readonly input?: string;
  readonly send?: string;
  readonly stop?: string;
}

export interface AwakenUiChatComposerProps {
  readonly value: string;
  readonly onChange: (value: string) => void;
  readonly onSubmit: () => void;
  readonly onStop?: () => void;
  readonly busy?: boolean;
  readonly disabled?: boolean;
  readonly placeholder: string;
  readonly ariaLabel: string;
  readonly sendLabel: string;
  readonly stopLabel?: string;
  readonly leadingActions?: ReactNode;
  readonly trailingActions?: ReactNode;
  readonly testIds?: AwakenUiChatComposerTestIds;
  readonly className?: string;
}

export interface AwakenUiChatApprovalProps {
  readonly title: ReactNode;
  readonly description?: ReactNode;
  readonly approveLabel: string;
  readonly rejectLabel: string;
  readonly onApprove: () => void;
  readonly onReject: () => void;
  readonly pending?: boolean;
}

export interface AwakenUiChatThinkingProps {
  readonly label: string;
  readonly className?: string;
}

export interface AwakenUiReasoningBlockProps {
  readonly label: string;
  readonly children: ReactNode;
  readonly defaultOpen?: boolean;
  readonly streaming?: boolean;
  readonly className?: string;
}

export interface AwakenUiToolCallGroupProps {
  readonly calls: ReadonlyArray<AwakenUiToolCallView>;
  readonly summaryLabel: string;
  readonly labels: {
    readonly input: string;
    readonly output: string;
    readonly inputAriaLabel: string;
    readonly outputAriaLabel: string;
  };
  readonly defaultOpen?: boolean;
  readonly className?: string;
}

export interface AwakenUiChatMarkdownProps {
  readonly body: string;
  readonly copyCodeLabel: string;
  readonly copiedCodeLabel: string;
  readonly copyFailedLabel: string;
  readonly className?: string;
}

/**
 * Optional structural UI overrides matching `@awaken/ui` v0.26 and v0.29 exports.
 * Any omitted slot falls back to clean, accessible semantic HTML.
 */
export interface AwakenConversationUiComponents {
  readonly ChatMessage?: ComponentType<AwakenUiChatMessageProps>;
  readonly ChatComposer?: ComponentType<AwakenUiChatComposerProps>;
  readonly ChatApproval?: ComponentType<AwakenUiChatApprovalProps>;
  readonly ChatThinking?: ComponentType<AwakenUiChatThinkingProps>;
  readonly ReasoningBlock?: ComponentType<AwakenUiReasoningBlockProps>;
  readonly ToolCallGroup?: ComponentType<AwakenUiToolCallGroupProps>;
  readonly ChatMarkdown?: ComponentType<AwakenUiChatMarkdownProps>;
}

export interface AwakenConversationLabels {
  readonly userAuthor: string;
  readonly assistantAuthor: string;
  readonly systemAuthor: string;
  readonly reasoning: string;
  readonly thinking: string;
  readonly empty: string;
  readonly composerPlaceholder: string;
  readonly composerAriaLabel: string;
  readonly send: string;
  readonly stop: string;
  readonly retry: string;
  readonly approve: string;
  readonly reject: string;
  readonly approvalTitle: (toolName: string) => string;
  readonly toolGroupSummary: (count: number) => string;
  readonly toolInput: string;
  readonly toolOutput: string;
  readonly copyCode: string;
  readonly copiedCode: string;
  readonly copyFailed: string;
}

const DEFAULT_LABELS: AwakenConversationLabels = {
  userAuthor: "You",
  assistantAuthor: "Assistant",
  systemAuthor: "System",
  reasoning: "Reasoning",
  thinking: "Working...",
  empty: "No messages yet.",
  composerPlaceholder: "Type a message...",
  composerAriaLabel: "Message",
  send: "Send",
  stop: "Stop",
  retry: "Retry",
  approve: "Approve",
  reject: "Reject",
  approvalTitle: (toolName) => `Approval required: ${toolName}`,
  toolGroupSummary: (count) =>
    count === 1 ? "1 tool call" : `${count} tool calls`,
  toolInput: "Input",
  toolOutput: "Output",
  copyCode: "Copy code",
  copiedCode: "Copied",
  copyFailed: "Copy failed",
};

export interface AwakenConversationViewProps {
  readonly messages: readonly AgentUIMessage[];
  readonly status?: ChatStatus;
  readonly error?: Error;
  readonly activity?: AwakenTransientActivity;
  readonly toolRegistry?: ToolUiRegistry;
  readonly onOpenCanvas?: (notification: AwakenCanvasNotification) => void;
  readonly onSend?: (text: string) => void | Promise<void>;
  readonly onStop?: () => void | Promise<void>;
  readonly onRetry?: () => void | Promise<void>;
  readonly onToolApprovalResponse?: (
    decision: AwakenToolApprovalDecision,
  ) => void | Promise<void>;
  readonly onToolOutput?: (
    submission: AwakenToolOutputSubmission,
  ) => void | Promise<void>;
  /** Controlled composer text (if omitted, uses internal uncontrolled state). */
  readonly composerValue?: string;
  readonly onComposerChange?: (value: string) => void;
  readonly composerDisabled?: boolean;
  readonly composerLeadingActions?: ReactNode;
  readonly composerTrailingActions?: ReactNode;
  readonly composerTestIds?: AwakenUiChatComposerTestIds;
  /** Hide the built-in composer when the parent renders its own (default: `true` when `onSend` is provided). */
  readonly showComposer?: boolean;
  /** Strip trailing bounded context blocks from operator-visible user messages. */
  readonly contextMarkers?: AwakenChatContextMarkers;
  /** Optional `@awaken/ui` component bridge (compatible with v0.26 and v0.29). */
  readonly components?: AwakenConversationUiComponents;
  readonly labels?: Partial<AwakenConversationLabels>;
  /** Optional custom renderer for arbitrary `data-*` parts. */
  readonly renderDataPart?: (
    part: { readonly type: string; readonly data: unknown },
    message: AgentUIMessage,
  ) => ReactNode;
  readonly emptyState?: ReactNode;
  readonly className?: string;
}

function stringifySafe(value: unknown): string | undefined {
  if (value === undefined) return undefined;
  if (typeof value === "string") return value;
  try {
    return JSON.stringify(value, null, 2);
  } catch {
    return String(value);
  }
}

function toolStateToTone(state: string): AwakenUiToolCallTone {
  switch (state) {
    case "output-available":
      return "done";
    case "output-error":
    case "output-denied":
      return "error";
    case "input-streaming":
    case "input-available":
      return "running";
    default:
      return "pending";
  }
}

function toolStateToLabel(state: string): string {
  switch (state) {
    case "output-available":
      return "Completed";
    case "output-error":
      return "Failed";
    case "output-denied":
      return "Denied";
    case "approval-requested":
      return "Awaiting approval";
    case "approval-responded":
      return "Approval submitted";
    case "input-streaming":
      return "Streaming";
    case "input-available":
      return "Running";
    default:
      return "Pending";
  }
}

function isProgressActivity(
  activity: AwakenTransientActivity,
): activity is { readonly stage: string; readonly label: string; readonly percent?: number } {
  return "stage" in activity;
}

function isAwakenFilePart(
  part: unknown,
): part is { readonly type: "data-awaken-file"; readonly data: AwakenFileReference } {
  return (
    typeof part === "object" &&
    part !== null &&
    (part as Record<string, unknown>)["type"] === "data-awaken-file" &&
    typeof (part as Record<string, unknown>)["data"] === "object" &&
    (part as Record<string, unknown>)["data"] !== null
  );
}

/**
 * Protocol-to-UI bridge component for Awaken AI SDK conversations.
 * Projects `AgentUIMessage` parts, `data-progress` / `data-activity`,
 * `ToolUiRegistry` inline cards and canvas notifications, tool approval cards,
 * and composer interactions onto optional `@awaken/ui` primitives or accessible
 * semantic HTML fallbacks.
 */
export function AwakenConversationView({
  messages,
  status = "ready",
  error,
  activity,
  toolRegistry,
  onOpenCanvas,
  onSend,
  onStop,
  onRetry,
  onToolApprovalResponse,
  onToolOutput,
  composerValue,
  onComposerChange,
  composerDisabled = false,
  composerLeadingActions,
  composerTrailingActions,
  composerTestIds,
  showComposer,
  contextMarkers,
  components,
  labels: labelOverrides,
  renderDataPart,
  emptyState,
  className,
}: AwakenConversationViewProps) {
  const labels = useMemo<AwakenConversationLabels>(
    () => ({ ...DEFAULT_LABELS, ...(labelOverrides ?? {}) }),
    [labelOverrides],
  );

  const [internalDraft, setInternalDraft] = useState("");
  const [pendingApprovalIds, setPendingApprovalIds] = useState<
    ReadonlySet<string>
  >(() => new Set());
  const draft = composerValue ?? internalDraft;
  const setDraft = useCallback(
    (next: string) => {
      if (onComposerChange) {
        onComposerChange(next);
      } else {
        setInternalDraft(next);
      }
    },
    [onComposerChange],
  );

  const visibleMessages = useMemo(
    () =>
      contextMarkers
        ? operatorDisplayMessages(
            messages,
            contextMarkers.marker,
            contextMarkers.closing,
          )
        : messages,
    [contextMarkers, messages],
  );

  // Deduplicated canvas notification effect for tools configured with `mode: "canvas" | "both"`.
  const notifiedCanvasRef = useRef<Map<string, string>>(new Map());
  const onOpenCanvasRef = useRef(onOpenCanvas);
  const registryRef = useRef(toolRegistry);
  useLayoutEffect(() => {
    onOpenCanvasRef.current = onOpenCanvas;
    registryRef.current = toolRegistry;
  });

  useEffect(() => {
    const registry = registryRef.current;
    if (!registry) return;

    for (const message of visibleMessages) {
      message.parts.forEach((rawPart, partIndex) => {
        const view = extractToolPartView(rawPart, partIndex);
        if (!view) return;
        const renderer = resolveToolRenderer(registry, view.toolName);
        if (!renderer) return;
        const mode = renderer.mode ?? "inline";
        if (mode !== "canvas" && mode !== "both") return;

        let signature: string;
        try {
          signature = `${view.done}:${JSON.stringify(view.unwrappedInput ?? view.input)}:${JSON.stringify(view.unwrappedOutput ?? view.output)}`;
        } catch {
          signature = `${view.done}:${view.state}`;
        }
        if (notifiedCanvasRef.current.get(view.toolCallId) === signature) {
          return;
        }
        notifiedCanvasRef.current.set(view.toolCallId, signature);

        const notification: AwakenCanvasNotification = {
          toolCallId: view.toolCallId,
          toolName: view.toolName,
          input: view.input,
          unwrappedInput: view.unwrappedInput,
          ...(view.output !== undefined ? { output: view.output } : {}),
          ...(view.unwrappedOutput !== undefined
            ? { unwrappedOutput: view.unwrappedOutput }
            : {}),
          done: view.done,
          messageId: message.id,
        };
        renderer.onCanvasUpdate?.(notification);
        onOpenCanvasRef.current?.(notification);
      });
    }
  }, [visibleMessages]);

  const busy = status === "submitted" || status === "streaming";
  const shouldShowComposer = showComposer ?? Boolean(onSend);

  const handleSubmit = useCallback(() => {
    const trimmed = draft.trim();
    if (!trimmed || !onSend || busy || composerDisabled) return;
    if (composerValue === undefined) {
      setInternalDraft("");
    }
    void onSend(trimmed);
  }, [busy, composerDisabled, composerValue, draft, onSend]);

  const handleApproval = useCallback(
    (decision: AwakenToolApprovalDecision) => {
      if (!onToolApprovalResponse) return;
      setPendingApprovalIds((prev) => {
        const next = new Set(prev);
        next.add(decision.id);
        return next;
      });
      void Promise.resolve(onToolApprovalResponse(decision)).finally(() => {
        setPendingApprovalIds((prev) => {
          const next = new Set(prev);
          next.delete(decision.id);
          return next;
        });
      });
    },
    [onToolApprovalResponse],
  );

  const renderMarkdown = (text: string, key: string) => {
    const ChatMarkdown = components?.ChatMarkdown;
    if (ChatMarkdown) {
      return (
        <ChatMarkdown
          key={key}
          body={text}
          copyCodeLabel={labels.copyCode}
          copiedCodeLabel={labels.copiedCode}
          copyFailedLabel={labels.copyFailed}
        />
      );
    }
    return (
      <div key={key} data-awaken-part="text">
        {text}
      </div>
    );
  };

  const renderMessage = (message: AgentUIMessage) => {
    const authorLabel =
      message.metadata?.authorLabel ??
      (message.role === "user"
        ? labels.userAuthor
        : message.role === "system"
          ? labels.systemAuthor
          : labels.assistantAuthor);

    const textNodes: ReactNode[] = [];
    const extraNodes: ReactNode[] = [];
    const fallbackTools: AwakenUiToolCallView[] = [];
    const approvalParts: AwakenToolPartView[] = [];

    message.parts.forEach((rawPart, index) => {
      const partKey = `${message.id}-part-${index}`;

      if (isTextUIPart(rawPart)) {
        if (rawPart.text) {
          textNodes.push(renderMarkdown(rawPart.text, partKey));
        }
        return;
      }

      if (isReasoningUIPart(rawPart)) {
        const ReasoningBlock = components?.ReasoningBlock;
        const streaming = rawPart.state === "streaming";
        if (ReasoningBlock) {
          extraNodes.push(
            <ReasoningBlock key={partKey} label={labels.reasoning} streaming={streaming}>
              {rawPart.text}
            </ReasoningBlock>,
          );
        } else {
          extraNodes.push(
            <details key={partKey} data-awaken-part="reasoning">
              <summary>{labels.reasoning}</summary>
              <div>{rawPart.text}</div>
            </details>,
          );
        }
        return;
      }

      if (isFileUIPart(rawPart)) {
        extraNodes.push(
          <div key={partKey} data-awaken-part="file" data-media-type={rawPart.mediaType}>
            {rawPart.filename ?? rawPart.mediaType}
          </div>,
        );
        return;
      }

      if (isAwakenFilePart(rawPart)) {
        const ref = rawPart.data;
        extraNodes.push(
          <div
            key={partKey}
            data-awaken-part="awaken-file"
            data-file-kind={ref.kind}
            data-file-ref={ref.fileRef}
          >
            <span>{ref.filename ?? ref.fileRef}</span>
            {ref.mountPath ? <code>{ref.mountPath}</code> : null}
          </div>,
        );
        return;
      }

      const toolView = extractToolPartView(rawPart, index);
      if (toolView) {
        if (toolView.state === "approval-requested" && toolView.approval) {
          approvalParts.push(toolView);
        }
        const renderer = resolveToolRenderer(toolRegistry, toolView.toolName);
        const mode = renderer?.mode ?? "inline";
        const canRenderInline = mode === "inline" || mode === "both";

        if (canRenderInline && renderer?.renderInline) {
          const inlineNode = renderer.renderInline({
            part: toolView,
            message,
            ...(onToolApprovalResponse !== undefined
              ? { onToolApprovalResponse: handleApproval }
              : {}),
            ...(onToolOutput !== undefined ? { onToolOutput } : {}),
            ...(onOpenCanvas !== undefined ? { onOpenCanvas } : {}),
          });
          if (inlineNode !== null && inlineNode !== undefined) {
            extraNodes.push(
              <div
                key={partKey}
                data-awaken-part="tool-inline"
                data-tool-name={toolView.toolName}
                data-tool-call-id={toolView.toolCallId}
              >
                {inlineNode}
              </div>,
            );
            return;
          }
        }

        const formattedInput = stringifySafe(
          toolView.unwrappedInput ?? toolView.input,
        );
        const formattedOutput = stringifySafe(
          toolView.errorText ?? toolView.unwrappedOutput ?? toolView.output,
        );
        fallbackTools.push({
          id: toolView.toolCallId,
          name: renderer?.label ?? toolView.toolName,
          statusLabel: toolStateToLabel(toolView.state),
          tone: toolStateToTone(toolView.state),
          ...(formattedInput !== undefined ? { input: formattedInput } : {}),
          ...(formattedOutput !== undefined ? { output: formattedOutput } : {}),
        });
        return;
      }

      if (
        typeof rawPart === "object" &&
        rawPart !== null &&
        typeof (rawPart as Record<string, unknown>)["type"] === "string" &&
        ((rawPart as Record<string, unknown>)["type"] as string).startsWith("data-")
      ) {
        const dataPart = rawPart as { readonly type: string; readonly data: unknown };
        if (renderDataPart) {
          const customNode = renderDataPart(dataPart, message);
          if (customNode !== null && customNode !== undefined) {
            extraNodes.push(<div key={partKey}>{customNode}</div>);
            return;
          }
        }
        if (dataPart.type === "data-progress" && typeof dataPart.data === "object" && dataPart.data !== null) {
          const p = dataPart.data as { stage?: string; label?: string; percent?: number };
          extraNodes.push(
            <div key={partKey} data-awaken-part="data-progress" data-stage={p.stage ?? ""}>
              <span>{p.label ?? p.stage ?? ""}</span>
              {typeof p.percent === "number" ? <span>{`${p.percent}%`}</span> : null}
            </div>,
          );
          return;
        }
        if (dataPart.type === "data-attention" && typeof dataPart.data === "object" && dataPart.data !== null) {
          const a = dataPart.data as { severity?: string; title?: string; description?: string };
          extraNodes.push(
            <div key={partKey} role="status" data-awaken-part="data-attention" data-severity={a.severity ?? "info"}>
              <strong>{a.title ?? ""}</strong>
              {a.description ? <p>{a.description}</p> : null}
            </div>,
          );
          return;
        }
        if (dataPart.type === "data-receipt" && typeof dataPart.data === "object" && dataPart.data !== null) {
          const r = dataPart.data as { resourceType?: string; resourceId?: string; href?: string };
          extraNodes.push(
            <div key={partKey} data-awaken-part="data-receipt">
              <span>{`${r.resourceType ?? "resource"}: ${r.resourceId ?? ""}`}</span>
            </div>,
          );
        }
      }
    });

    if (fallbackTools.length > 0) {
      const ToolCallGroup = components?.ToolCallGroup;
      const summaryLabel = labels.toolGroupSummary(fallbackTools.length);
      if (ToolCallGroup) {
        extraNodes.push(
          <ToolCallGroup
            key={`${message.id}-tools`}
            calls={fallbackTools}
            summaryLabel={summaryLabel}
            labels={{
              input: labels.toolInput,
              output: labels.toolOutput,
              inputAriaLabel: labels.toolInput,
              outputAriaLabel: labels.toolOutput,
            }}
          />,
        );
      } else {
        extraNodes.push(
          <details key={`${message.id}-tools`} data-awaken-part="tool-group">
            <summary>{summaryLabel}</summary>
            <ul>
              {fallbackTools.map((call) => (
                <li key={call.id} data-tool-tone={call.tone}>
                  <span>{call.name}</span> — <span>{call.statusLabel}</span>
                </li>
              ))}
            </ul>
          </details>,
        );
      }
    }

    for (const part of approvalParts) {
      const approvalId = part.approval?.id;
      if (!approvalId) continue;
      const isPending = pendingApprovalIds.has(approvalId);
      const ChatApproval = components?.ChatApproval;
      const title = labels.approvalTitle(part.toolName);
      if (ChatApproval) {
        extraNodes.push(
          <ChatApproval
            key={`${message.id}-approval-${approvalId}`}
            title={title}
            approveLabel={labels.approve}
            rejectLabel={labels.reject}
            pending={isPending}
            onApprove={() =>
              handleApproval({ id: approvalId, approved: true })
            }
            onReject={() =>
              handleApproval({ id: approvalId, approved: false })
            }
          />,
        );
      } else {
        extraNodes.push(
          <div
            key={`${message.id}-approval-${approvalId}`}
            data-awaken-part="approval"
            data-approval-id={approvalId}
          >
            <p>{title}</p>
            <button
              type="button"
              disabled={isPending || !onToolApprovalResponse}
              onClick={() => handleApproval({ id: approvalId, approved: true })}
            >
              {labels.approve}
            </button>
            <button
              type="button"
              disabled={isPending || !onToolApprovalResponse}
              onClick={() =>
                handleApproval({ id: approvalId, approved: false })
              }
            >
              {labels.reject}
            </button>
          </div>,
        );
      }
    }

    const body = textNodes.length > 0 ? <>{textNodes}</> : undefined;
    const ChatMessage = components?.ChatMessage;
    const timestamp = message.metadata?.createdAt;

    if (ChatMessage) {
      return (
        <ChatMessage
          key={message.id}
          role={message.role as AwakenUiChatRole}
          authorLabel={authorLabel}
          {...(body !== undefined ? { body } : {})}
          {...(timestamp !== undefined ? { timestamp } : {})}
        >
          {extraNodes.length > 0 ? extraNodes : null}
        </ChatMessage>
      );
    }

    return (
      <article
        key={message.id}
        data-awaken-message={message.id}
        data-awaken-role={message.role}
      >
        <header>
          <span>{authorLabel}</span>
          {timestamp ? <time dateTime={timestamp}>{timestamp}</time> : null}
        </header>
        {body ? <div>{body}</div> : null}
        {extraNodes.length > 0 ? <div>{extraNodes}</div> : null}
      </article>
    );
  };

  const renderActivity = () => {
    if (activity) {
      const progress = isProgressActivity(activity) ? activity : undefined;
      return (
        <div
          role="status"
          aria-live="polite"
          data-awaken-activity={progress ? "progress" : "activity"}
          data-stage={progress?.stage ?? ""}
        >
          <span>{activity.label}</span>
          {progress && typeof progress.percent === "number" ? (
            <span>{` (${progress.percent}%)`}</span>
          ) : null}
        </div>
      );
    }
    if (busy) {
      const ChatThinking = components?.ChatThinking;
      if (ChatThinking) {
        return <ChatThinking label={labels.thinking} />;
      }
      return (
        <div role="status" aria-live="polite" data-awaken-thinking="true">
          {labels.thinking}
        </div>
      );
    }
    return null;
  };

  const renderComposer = () => {
    if (!shouldShowComposer) return null;
    const ChatComposer = components?.ChatComposer;
    if (ChatComposer) {
      return (
        <ChatComposer
          value={draft}
          onChange={setDraft}
          onSubmit={handleSubmit}
          {...(onStop !== undefined ? { onStop: () => void onStop() } : {})}
          busy={busy}
          disabled={composerDisabled}
          placeholder={labels.composerPlaceholder}
          ariaLabel={labels.composerAriaLabel}
          sendLabel={labels.send}
          stopLabel={labels.stop}
          {...(composerLeadingActions !== undefined
            ? { leadingActions: composerLeadingActions }
            : {})}
          {...(composerTrailingActions !== undefined
            ? { trailingActions: composerTrailingActions }
            : {})}
          {...(composerTestIds !== undefined
            ? { testIds: composerTestIds }
            : {})}
        />
      );
    }

    const onFormSubmit = (event: FormEvent) => {
      event.preventDefault();
      handleSubmit();
    };

    return (
      <form onSubmit={onFormSubmit} data-awaken-composer="true">
        {composerLeadingActions}
        <textarea
          aria-label={labels.composerAriaLabel}
          placeholder={labels.composerPlaceholder}
          value={draft}
          disabled={composerDisabled}
          data-testid={composerTestIds?.input}
          onChange={(event) => setDraft(event.target.value)}
        />
        {composerTrailingActions}
        {busy && onStop ? (
          <button type="button" data-testid={composerTestIds?.stop} onClick={() => void onStop()}>
            {labels.stop}
          </button>
        ) : (
          <button
            type="submit"
            data-testid={composerTestIds?.send}
            disabled={composerDisabled || busy || !draft.trim()}
          >
            {labels.send}
          </button>
        )}
      </form>
    );
  };

  return (
    <section className={className} data-awaken-conversation="true">
      <div data-awaken-messages="true">
        {visibleMessages.length === 0 && !busy ? (
          emptyState ?? <p data-awaken-empty="true">{labels.empty}</p>
        ) : (
          visibleMessages.map(renderMessage)
        )}
      </div>

      {renderActivity()}

      {error ? (
        <div role="alert" data-awaken-error="true">
          <span>{error.message}</span>
          {onRetry ? (
            <button type="button" onClick={() => void onRetry()}>
              {labels.retry}
            </button>
          ) : null}
        </div>
      ) : null}

      {renderComposer()}
    </section>
  );
}
