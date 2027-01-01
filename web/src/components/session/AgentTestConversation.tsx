// @formal surface requirement=protocol.ui_adapters.stream_projection
// @formal reason: Agent test conversations project AI SDK stream states into the Session tool presentation.
import { textForLocale, type AgentsLocale, text as uiText, useTranslationUpdates, RichText as UiText } from "../../i18n";
import ApiProblemNotice from "../app/ApiProblemNotice";
import { useSubmittedDraft } from "../../lib/useSubmittedDraft";
import { useApplicationProtocolHistory } from "../../lib/useApplicationProtocolHistory";
import { ArrowRight, Code2, RefreshCw, TriangleAlert, X } from "@awaken/ui/icons";
import { Button, Card, CopyButton, InlineNotice, ResizableSplitPane } from "@awaken/ui/core";
import {
  ChatApproval,
  ChatComposer,
  ChatMarkdown,
  ChatMessage,
  ChatMessageList,
  ChatThinking,
  ToolCallCard,
  type ToolCallTone,
} from "@awaken/ui/ai";
import { useChat } from "@ai-sdk/react";
import { DefaultChatTransport, getToolName, isToolUIPart, lastAssistantMessageIsCompleteWithApprovalResponses, type DynamicToolUIPart, type ToolUIPart, type UIMessage } from "ai";
import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { Link } from "react-router";
import { protocolHelpPath, type ProtocolHelpContext } from "../../lib/navigation/paths";
import { useApp } from "../../lib/app-state";
import { EmptyState, Pill } from "../ui";
import { ws } from "../../lib/api/client";
import { currentToolApproval, toolApprovalScope, useSessionExecutionEvidence } from "../../lib/session-execution-evidence";
import ToolApprovalReviewDetails from "./ToolApprovalReviewDetails";
import SandboxLiveCodePane from "./SandboxLiveCodePane";
import type { AgentIntegrationCapabilities } from "../../lib/agent-integration-code";
import { AgUiConversation, ProtocolEventInspector, inspectProtocolSse, protocolEventType, previewToolLabel, retainProtocolEvents, type PreviewAccess, type PreviewProtocol, type PreviewProtocolEvent } from "./ProtocolDebugger";

/** Attach to the owned Thread after its last committed message. */
export function previewReconnectPath(threadId: string, afterMessageId?: string): string {
  const path = `/v1/ai-sdk/threads/${encodeURIComponent(threadId)}/stream`;
  return afterMessageId ? `${path}?after=${encodeURIComponent(afterMessageId)}` : path;
}

export function previewRequestLabel(init?: RequestInit): "GET_STREAM" | "POST_RUN" {
  return (init?.method ?? "POST").toUpperCase() === "GET" ? "GET_STREAM" : "POST_RUN";
}

export const PREVIEW_RECONNECT_LIMIT = 3;

/** Draft and exact-publication tests have the same real execution boundary. */
export function AgentTestEffectsNotice() {
  useTranslationUpdates();
  return <InlineNotice tone="info">{uiText("Tests may use model credits and run real tools. External changes are not automatically rolled back.")}</InlineNotice>;
}

export function uiMessageText(message: UIMessage): string {
  let text = "", boundary = false;
  for (const part of message.parts) {
    if (part.type !== "text") { boundary ||= Boolean(text); continue; }
    if (!part.text) continue;
    if (boundary && text && part.text && !/\s$/.test(text) && !/^\s/.test(part.text)) text += "\n\n";
    text += part.text;
    boundary = false;
  }
  return text;
}

/** Final prose is the result; earlier tool narration remains visible activity. */
export function previewMessageSections(message: UIMessage) {
  let lastTool = -1;
  message.parts.forEach((part, index) => { if (isToolUIPart(part)) lastTool = index; });
  const answer = uiMessageText({ ...message, parts: message.parts.slice(lastTool + 1) });
  if (lastTool >= 0 && answer.trim()) return {
    text: answer,
    activity: uiMessageText({ ...message, parts: message.parts.slice(0, lastTool + 1) }),
    textPartKey: `answer-${lastTool + 1}`,
  };
  return { text: uiMessageText(message), activity: "", textPartKey: `progress-${lastTool}` };
}

export interface PreviewToolView {
  name: string;
  tone: ToolCallTone;
  statusLabel: string;
  input: string | null;
  output: string | null;
}

function previewJson(value: unknown): string | null {
  if (value === undefined) return null;
  if (typeof value === "string") return value;
  try {
    return JSON.stringify(value, null, 2);
  } catch {
    return String(value);
  }
}

/** Keep AI SDK wire states visible but translate them into the same compact tool
 * presentation as a durable Session. Raw protocol envelopes are implementation
 * detail and should not make the preview feel like a debugger. */
export function previewToolView(part: ToolUIPart | DynamicToolUIPart, locale: AgentsLocale): PreviewToolView {
  const name = getToolName(part);
  const status = part.state;
  const tone: ToolCallTone = status === "output-error" || status === "output-denied"
    ? "error"
    : status === "output-available"
      ? "done"
      : status === "approval-requested" || status === "approval-responded"
        ? "pending"
        : "running";
  const statusLabel = status === "output-available"
    ? (textForLocale(locale, "done"))
    : status === "output-error"
      ? (textForLocale(locale, "error"))
      : status === "output-denied"
        ? (textForLocale(locale, "denied"))
        : status === "approval-requested"
          ? (textForLocale(locale, "awaiting approval"))
          : status === "approval-responded"
            ? (textForLocale(locale, "approval resolved"))
            : (textForLocale(locale, "running"));
  return {
    name,
    tone,
    statusLabel,
    input: previewJson("input" in part ? part.input : undefined),
    output: status === "output-available"
      ? previewJson(part.output)
      : status === "output-error"
        ? part.errorText
        : status === "output-denied"
          ? (part.approval.reason ?? (textForLocale(locale, "The action was not approved.")))
          : null,
  };
}

export default function AgentTestConversation({
  agentName,
  access,
  stale,
  restarting,
  canRestart,
  startError,
  labels,
  onNew,
  onConfigure,
  initialMessage,
  initialProtocol = "ai-sdk",
  integrationContext,
  capabilities,
}: {
  agentName?: string | null;
  access: PreviewAccess;
  stale: boolean;
  restarting: boolean;
  canRestart: boolean;
  startError?: Error | string;
  labels?: { scope: string; restart: string; stale: string; conversation: string; emptyHint: string };
  onNew: () => void;
  onConfigure?: (path?: string) => void;
  /** Prefills the composer; nothing is sent until the operator submits. */
  initialMessage?: string;
  initialProtocol?: PreviewProtocol;
  integrationContext?: ProtocolHelpContext;
  capabilities?: AgentIntegrationCapabilities;
}) {
  useTranslationUpdates();
  const app = useApp();
  const [protocol, setProtocol] = useState<PreviewProtocol>(initialProtocol);
  const [showLiveCode, setShowLiveCode] = useState(false);
  const [lastPrompt, setLastPrompt] = useState<string | undefined>(initialMessage);
  const [focusedEvent, setFocusedEvent] = useState<PreviewProtocolEvent | null>(null);
  const [protocolEvents, setProtocolEvents] = useState<PreviewProtocolEvent[]>([]);
  const eventSequence = useRef(0);
  const { draft, setDraft, beginSubmission, restoreSubmission, finishSubmission } = useSubmittedDraft(initialMessage);
  const conversationRef = useRef<HTMLDivElement>(null);
  const [latencyMs, setLatencyMs] = useState<number>();
  const [controlError, setControlError] = useState<Error | string>();
  const [agUiBlocked, setAgUiBlocked] = useState(false);
  const [recovering, setRecovering] = useState(false);
  const [reconnecting, setReconnecting] = useState(false);
  const [recoveryError, setRecoveryError] = useState<Error>();
  const originalInput = useRef<UIMessage | undefined>(undefined);
  const sentAt = useRef<number | undefined>(undefined);
  const committedTail = useRef<string | undefined>(undefined);
  const initiallyAttached = useRef<PreviewAccess | undefined>(undefined);
  const lastReconnectError = useRef<Error | undefined>(undefined);
  const reconnects = useRef(0);
  const appendProtocolEvent = useCallback((
    eventProtocol: PreviewProtocol,
    direction: PreviewProtocolEvent["direction"],
    type: string,
    payload: unknown,
  ) => {
    setProtocolEvents((current) => retainProtocolEvents([...current, {
      id: ++eventSequence.current,
      protocol: eventProtocol,
      direction,
      type,
      payload,
    }], 120));
  }, []);
  const inspectFetch = useCallback(async (input: RequestInfo | URL, init?: RequestInit) => {
    let payload: unknown = init?.body;
    if (typeof init?.body === "string") {
      try { payload = JSON.parse(init.body); } catch { /* retain the exact body */ }
    }
    const last = (payload as { messages?: UIMessage[] })?.messages?.at(-1);
    if (last?.role === "user") originalInput.current = structuredClone(last);
    appendProtocolEvent("ai-sdk", "request", previewRequestLabel(init), payload);
    const response = await access.request(input, init);
    appendProtocolEvent("ai-sdk", "response", `HTTP_${response.status}`, { content_type: response.headers.get("content-type") });
    void inspectProtocolSse(response.clone().body, (frame) => {
      appendProtocolEvent("ai-sdk", "response", protocolEventType(frame), frame);
    }).catch((cause) => {
      appendProtocolEvent("ai-sdk", "response", "STREAM_ERROR", cause instanceof Error ? cause.message : String(cause));
    });
    return response;
  }, [access, appendProtocolEvent]);
  const transport = useMemo(
    () =>
      new DefaultChatTransport({
        api: `/v1/ai-sdk/threads/${encodeURIComponent(access.threadId)}/runs`,
        fetch: inspectFetch,
        prepareReconnectToStreamRequest: () => ({
          api: previewReconnectPath(access.threadId, committedTail.current),
        }),
      }),
    [access, inspectFetch],
  );
  const { messages, setMessages, sendMessage, resumeStream, addToolApprovalResponse, status, error, stop } = useChat({
    id: access.threadId,
    transport,
    // The SDK retains the exact assistant-message/approval identities and sends
    // its existing approval-responded wire only after explicit human decisions.
    sendAutomaticallyWhen: lastAssistantMessageIsCompleteWithApprovalResponses,
    // The SDK reports transport failures here even when sendMessage resolves.
    onError: () => { restoreSubmission(); sentAt.current = undefined; },
    onFinish: ({ isError, isDisconnect, isAbort, finishReason }) => {
      if (!isError && !isDisconnect && !isAbort && finishReason !== undefined && finishReason !== "error") {
        reconnects.current = 0;
      }
    },
  });
  const wasBusy = useRef(false);
  const busy = status === "submitted" || status === "streaming";
  const awaitingApproval = messages.at(-1)?.parts.some(part => isToolUIPart(part) && part.state === "approval-requested") ?? false;
  const retryDecision = Boolean(error) && lastAssistantMessageIsCompleteWithApprovalResponses({ messages });
  const retryInput = Boolean(error && originalInput.current);
  const pendingRecovery = retryDecision || retryInput;
  // A live AI SDK message id is client-generated. The original history read
  // restores committed Message ids before any current-review/source join.
  // An observation can use the committed cursor even when history does not
  // yet prove the original submission. Keep that SDK message available for
  // an exact-id retry until this Session's history contains it.
  const applyHistory = useCallback((committed: UIMessage[]) => {
    committedTail.current = committed.at(-1)?.id;
    const original = originalInput.current;
    if (!original || committed.some(message => message.role === "user" && message.id === original.id)) {
      setMessages(committed);
    }
  }, [setMessages]);
  // A live attachment enters the SDK's busy state and refreshes on settlement.
  // Idle 204 leaves the first committed read current. On error the reconnect
  // below owns the one read before observation, including its abort scope.
  const history = useApplicationProtocolHistory<UIMessage>(access, "ai-sdk",
    protocol === "ai-sdk" && !busy && !recovering && !error, applyHistory);
  const needsReconnect = useCallback(() => {
    if (protocol !== "ai-sdk" || retryDecision) return false;
    if (!error) return initiallyAttached.current !== access;
    return lastReconnectError.current !== error && reconnects.current < PREVIEW_RECONNECT_LIMIT;
  }, [access, error, protocol, retryDecision]);
  const conversationReady = history.ready && !reconnecting && !needsReconnect();
  useEffect(() => {
    if (!history.ready || busy || recovering || restarting || !needsReconnect()) return;
    if (error) {
      // A retained tool decision stays in the SDK for identical replay. Only
      // reconnect ordinary observation, once per transport error and at most
      // PREVIEW_RECONNECT_LIMIT consecutive times.
      lastReconnectError.current = error;
      reconnects.current += 1;
    }
    initiallyAttached.current = access;
    const controller = new AbortController();
    setReconnecting(true);
    void (async () => {
      if (error) {
        const committed = await access.readMessages<UIMessage>("ai-sdk", controller.signal);
        if (controller.signal.aborted) return;
        applyHistory(committed);
      }
      await resumeStream();
    })().catch(cause => {
      if (!controller.signal.aborted) setRecoveryError(cause instanceof Error ? cause : new Error(String(cause)));
    }).finally(() => { if (!controller.signal.aborted) setReconnecting(false); });
    return () => { controller.abort(); setReconnecting(false); };
  }, [access, applyHistory, busy, error, history.ready, needsReconnect, recovering, restarting, resumeStream]);
  const reviewBase = ws(`/v1/sessions/${encodeURIComponent(access.sessionId)}`);
  const reviewEvidence = useSessionExecutionEvidence(reviewBase, {
    includeToolReview: true, enabled: protocol === "ai-sdk" && !busy && awaitingApproval && !retryDecision,
    refetchInterval: 2_500,
  });
  const retryOriginal = async () => {
    if (busy || recovering || reconnecting || restarting) return;
    const input = originalInput.current;
    if (!retryDecision && !input) return;
    const restoreComposer = !retryDecision && input && draft === uiMessageText(input);
    if (restoreComposer) beginSubmission();
    setRecovering(true); setRecoveryError(undefined);
    try {
      // Read first; replay uses the original SDK user/approval identity. A
      // partially streamed assistant is truncated by the SDK's edit operation,
      // never converted into a new user turn or application-owned Run.
      await access.readMessages<UIMessage>("ai-sdk");
      if (retryDecision) await sendMessage();
      else await sendMessage({ ...structuredClone(input!), messageId: input!.id });
    } catch (cause) {
      if (restoreComposer) restoreSubmission();
      setRecoveryError(cause instanceof Error ? cause : new Error(String(cause)));
    } finally { if (restoreComposer) finishSubmission(); setRecovering(false); }
  };

  useEffect(() => {
    // Starting a test is the operator's explicit intent to send a task. A
    // late response must not steal focus after they leave this mode or start
    // using another control; hidden target panes remain mounted on purpose.
    if (restarting || !conversationReady) return;
    const conversation = conversationRef.current;
    const active = document.activeElement;
    if (!conversation?.getClientRects().length || (active !== document.body && active?.isConnected)) return;
    conversation.querySelector<HTMLTextAreaElement>("textarea")?.focus();
  }, [restarting, conversationReady]);

  useEffect(() => {
    if (wasBusy.current && !busy && sentAt.current != null) {
      setLatencyMs(Date.now() - sentAt.current);
      sentAt.current = undefined;
    }
    wasBusy.current = busy;
  }, [busy]);

  const submit = async () => {
    if (!draft.trim() || busy || restarting || recovering || !conversationReady || awaitingApproval || retryDecision) return;
    if (retryInput) { await retryOriginal(); return; }
    const text = beginSubmission();
    setLastPrompt(text);
    setFocusedEvent(null);
    sentAt.current = Date.now();
    try {
      await sendMessage({ text });
    } catch {
      // A transport failure must not destroy the operator's prompt. Only restore
      // when they have not already started writing the next message.
      restoreSubmission();
      sentAt.current = undefined;
    } finally {
      finishSubmission();
    }
  };

  const displayName = agentName?.trim() || uiText("Current draft");

  return (
    <Card className="agent-preview-chat">
      <div className="agent-preview-chat__header">
        <span className="row agent-preview-chat__identity">
          <Pill tone="agent">{displayName}</Pill>
          <Pill tone="ok">{(protocol === "ai-sdk" ? uiText("AI SDK") : uiText("AG-UI"))}</Pill>
          <span className="mut agent-preview-chat__scope">{labels?.scope ?? uiText("Temporary preview")}</span>
          {latencyMs != null && <Pill tone="neutral"><UiText message="{value0} ms" values={{ value0: latencyMs }} /></Pill>}
        </span>
        <span className="row" style={{ gap: 10, flexShrink: 0 }}>
          <Link className="protocol-help-link" target="_blank" rel="noreferrer" to={`/w/${encodeURIComponent(app.workspaceId)}/sessions/${encodeURIComponent(access.sessionId)}`}>{uiText("Open full Session")}</Link>
          <Button variant="ghost" style={{ height: 24 }} disabled={!canRestart || restarting || busy || reconnecting || agUiBlocked || awaitingApproval || pendingRecovery} loading={restarting} loadingLabel={uiText("Authorizing…")} onClick={onNew}>
            <RefreshCw /> {labels?.restart ?? uiText("New preview")}
          </Button>
        </span>
      </div>
      <AgentTestEffectsNotice />
      {awaitingApproval ? <div className="ui-stack">
        {reviewEvidence.error ? <ApiProblemNotice error={reviewEvidence.error} /> : null}
        <Button variant="ghost" disabled={busy || retryDecision} onClick={() => { history.refetch(); void reviewEvidence.refetch(); }}>{uiText("Read current request again")}</Button>
      </div> : null}
      {startError ? <ApiProblemNotice error={startError} actions={onConfigure ? <Button variant="secondary" onClick={() => onConfigure()}>{uiText("Review configuration")}</Button> : undefined} /> : null}
      <div className="agent-preview-protocol-bar">
        <div className="agent-preview-protocol-switch" role="group" aria-label={uiText("Preview protocol")}>
          {(["ai-sdk", "ag-ui"] as const).map((value) => (
            <Button
              key={value}
              variant={protocol === value ? "primary" : "ghost"}
              style={{ height: 28 }}
              aria-pressed={protocol === value}
              disabled={restarting || busy || reconnecting || agUiBlocked || awaitingApproval || pendingRecovery}
              onClick={() => setProtocol(value)}
            >
              {(value === "ai-sdk" ? uiText("AI SDK") : uiText("AG-UI"))}
            </Button>
          ))}
        </div>
        <span className="mut">
          {uiText("Use AI SDK or AG-UI with the same Session.")}
        </span>
        <span className="row" style={{ gap: 8, flexWrap: "wrap" }}>
          <Button
            variant={showLiveCode ? "secondary" : "ghost"}
            style={{ height: 28 }}
            aria-pressed={showLiveCode}
            onClick={() => setShowLiveCode((open) => !open)}
          >
            <Code2 size={14} /> {uiText("Live code")}
          </Button>
          <Link className="protocol-help-link" target="_blank" rel="noreferrer" to={protocolHelpPath(app.workspaceId, protocol, integrationContext)}>
            {uiText("Connection and API key guide")} <ArrowRight />
          </Link>
        </span>
      </div>
      {stale && (
        <InlineNotice tone="warning" icon={<TriangleAlert />} style={{ marginBottom: 8 }}>
          <span>
            {labels?.stale ?? uiText("The draft changed after this preview started. Start a new preview to test the latest edits.")}
          </span>
        </InlineNotice>
      )}
      {(() => {
        const conversationArea = (
          <>
      <div className="agent-preview-conversation" hidden={protocol !== "ai-sdk"} ref={conversationRef}>
      <ChatMessageList
        className="agent-preview-chat__list"
        viewportClassName="agent-preview-chat__viewport"
        ariaLabel={labels?.conversation ?? uiText("Preview conversation")}
        jumpLabel={uiText("Latest")}
        busy={busy}
      >
        {messages.length === 0 && (
          <EmptyState
            title={uiText("Test the behavior you just configured")}
            hint={labels?.emptyHint ?? uiText("Give the Agent a concrete task. Its answer and tool activity stay inside this temporary preview.")}
          />
        )}
        {messages.map((message) => {
          const { text, activity, textPartKey } = previewMessageSections(message);
          const tools = message.parts.filter(isToolUIPart);
          return (
            <ChatMessage
              key={message.id}
              role={message.role === "user" ? "user" : "assistant"}
              authorLabel={message.role === "user" ? uiText("You") : displayName}
              actions={message.role === "assistant" && text.trim() ? <CopyButton value={text} label={uiText("Copy response")} copiedLabel={uiText("Response copied")} /> : undefined}
              body={text && (message.role === "assistant" ? (
                <div data-preview-text-id={`${message.id}:${textPartKey}`}><ChatMarkdown
                  body={text}
                  copyCodeLabel={uiText("Copy code")}
                  copiedCodeLabel={uiText("Copied")}
                  copyFailedLabel={uiText("Copy failed")}
                /></div>
              ) : (
                <div style={{ whiteSpace: "pre-wrap" }}>{text}</div>
              ))}
            >
              {activity && <section className="mut" aria-label={uiText("Activity")}>
                <small>{uiText("Activity")}</small>
                <ChatMarkdown body={activity} copyCodeLabel={uiText("Copy code")} copiedCodeLabel={uiText("Copied")} copyFailedLabel={uiText("Copy failed")} />
              </section>}
              {tools.map((tool) => {
                const view = previewToolView(tool, app.locale);
                // AAT's original binding maps external access.threadId to this
                // Managed Session's primary Native Thread. The external UUID
                // is not a Native Thread identity (authz-enforce resolve_binding).
                const currentRequest = !reviewEvidence.error ? currentToolApproval(reviewEvidence.data, reviewBase,
                  { messageId: message.id, callId: tool.toolCallId, threadId: access.sessionId }) : undefined;
                return (
                  <section key={tool.toolCallId} aria-label={previewToolLabel(view.name, app.locale)} data-tool={view.name}>
                    {tool.state === "approval-requested" ? <fieldset disabled={!currentRequest || !conversationReady || busy || retryDecision} style={{ border: 0, padding: 0, margin: 0, minWidth: 0 }}><ChatApproval
                      key={currentRequest ? toolApprovalScope(currentRequest) : "unread"}
                      title={<>{uiText("Approve")} <code>{view.name}</code> {uiText("execution?")}</>}
                      description={<ToolApprovalReviewDetails review={currentRequest?.review ?? null} />}
                      approveLabel={currentRequest?.review?.kind === "operation" ? currentRequest.review.allow?.name ?? uiText("Allow") : uiText("Allow")}
                      rejectLabel={currentRequest?.review?.kind === "operation" ? currentRequest.review.deny?.name ?? uiText("Deny") : uiText("Deny")}
                      pending={busy || retryDecision}
                      approveDisabled={!currentRequest?.review || (currentRequest.review.kind === "operation" && !currentRequest.review.allow)}
                      onApprove={() => void addToolApprovalResponse({ id: tool.approval.id, approved: true })}
                      onReject={() => void addToolApprovalResponse({ id: tool.approval.id, approved: false })}
                    /></fieldset> : <ToolCallCard
                      {...view}
                      defaultOpen={view.tone === "error" || view.tone === "pending"}
                      labels={{
                        input: uiText("Input"),
                        output: uiText("Result"),
                        inputAriaLabel: uiText("Tool input"),
                        outputAriaLabel: uiText("Tool result"),
                      }}
                    />}
                    {(view.tone === "error" || tool.state === "approval-requested") && onConfigure ? <Button variant="secondary" onClick={() => onConfigure("tools")}>{uiText("Review configuration")}</Button> : null}
                  </section>
                );
              })}
            </ChatMessage>
          );
        })}
        {busy && <ChatThinking label={uiText("Agent is working…")} />}
      </ChatMessageList>
      <ChatComposer
        className="transcript-composer agent-preview-chat__composer"
        sendMode="enter"
        value={draft}
        onChange={setDraft}
        onSubmit={() => void submit()}
        onStop={busy ? () => {
          setControlError(undefined);
          void access.interrupt("ai-sdk").then(() => stop()).catch(cause => setControlError(cause instanceof Error ? cause : String(cause)));
        } : undefined}
        busy={busy}
        disabled={restarting || !conversationReady || recovering || agUiBlocked || awaitingApproval || retryDecision}
        ariaLabel={uiText("Message to agent")}
        placeholder={uiText("Give this Agent a concrete task…")}
        sendLabel={uiText(retryInput ? "Retry original request" : "Send")}
        stopLabel={uiText("Stop generation")}
        hint={uiText(retryInput ? "New text stays as a draft; retry sends only the original request." : "Enter to send · Shift+Enter for a new line")}
      />
      {controlError ? <ApiProblemNotice error={controlError} title={uiText("Stop was not confirmed")} /> : null}
      {recoveryError ? <ApiProblemNotice error={recoveryError} title={uiText("Session history is unavailable")} /> : null}
      {history.error ? <ApiProblemNotice error={history.error} title={uiText("Session history is unavailable")}
        actions={<Button disabled={history.isFetching} onClick={() => void history.refetch()}>{uiText("Retry history read")}</Button>} />
        : !history.ready && !busy ? <InlineNotice tone="info" role="status">{uiText("Loading Session history…")}</InlineNotice> : null}
      {error && (
        <ApiProblemNotice error={error} icon={<X />} title={uiText("Preview failed")}
          actions={<>
            {retryDecision || originalInput.current ? <Button variant="secondary" disabled={busy || recovering || reconnecting} onClick={() => void retryOriginal()}>{uiText(retryDecision ? "Try again" : "Retry original request")}</Button> : null}
            {onConfigure ? <Button variant="secondary" onClick={() => onConfigure()}>{uiText("Review configuration")}</Button> : null}
          </>}>
          <span className="mut">{uiText(retryDecision ? "Your original tool decision is kept. Retry it to confirm the result." : "Your original request is kept. Inspect its Session or retry the same request; new text remains a draft.")}</span>
        </ApiProblemNotice>
      )}
      </div>
      <AgUiConversation
        onConfigure={onConfigure}
        access={access}
        agentName={agentName}
        active={protocol === "ag-ui"}
        suspended={restarting}
        onBlockedChange={setAgUiBlocked}
        onEvent={(direction, type, payload) => {
          if (direction === "request" && type === "RUN_AGENT" && payload && typeof payload === "object" && "message" in payload && typeof (payload as { message?: unknown }).message === "string") {
            setLastPrompt((payload as { message: string }).message);
          }
          appendProtocolEvent("ag-ui", direction, type, payload);
        }}
      />
          </>
        );
        if (!showLiveCode) return conversationArea;
        return (
          <ResizableSplitPane
            className="agent-preview-split"
            defaultRatio={56}
            minRatio={32}
            maxRatio={75}
            storageKey="awaken.console.sandbox.codeSplit"
            handleLabel={uiText("Resize preview and live code panes")}
            start={conversationArea}
            end={
              <SandboxLiveCodePane
                protocol={protocol}
                agentName={displayName}
                integrationContext={integrationContext}
                capabilities={capabilities}
                awaitingApproval={awaitingApproval}
                samplePrompt={lastPrompt}
                focusedEvent={focusedEvent}
                guideHref={protocolHelpPath(app.workspaceId, protocol, integrationContext)}
              />
            }
          />
        );
      })()}
      <details className="agent-test-execution-details">
      <summary>{uiText("Execution details")}</summary>
      <ProtocolEventInspector
        events={protocolEvents.filter((event) => event.protocol === protocol)}
        access={access}
        onLocateInCode={(event) => {
          setFocusedEvent(event);
          setShowLiveCode(true);
        }}
        onClear={() => setProtocolEvents((current) => current.filter((event) => event.protocol !== protocol))}
      />
      </details>
    </Card>
  );
}
