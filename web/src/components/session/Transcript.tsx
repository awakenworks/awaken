// @formal surface requirement=protocol.ui_adapters.stream_projection
// @formal reason: Transcript rendering consumes projected stream state; perception and rendering are not
// @formal reason: formally proved.
import ApiProblemNotice from "../app/ApiProblemNotice";
import { text as uiText, useTranslationUpdates, RichText as UiText } from "../../i18n";
import { ClipboardCheck, X } from "@awaken/ui/icons";
import { Button, CopyButton, InlineNotice } from "@awaken/ui/core";
import {
  ChatComposer,
  ChatMarkdown,
  ChatMessage,
  ChatMessageList,
  ChatThinking,
} from "@awaken/ui/ai";
import { ChatDraftHandoffBanner, ToolCallGroup } from "@awaken/ui/ai";
import { GlassBoxPipelineRail } from "@awaken/ui/glassbox";
import {
  buildToolGroupViews,
  groupTranscriptLog,
  operatorMessageText,
  receivePreparedMessage,
  userFacingRunError,
} from "./transcript-tool-groups";
// The session transcript: a pure view over one SessionLog owner, with inline
// HITL and a composer. The default export is the thin standalone owner used by
// isolated chats; parent surfaces can render TranscriptView with their existing
// owner so controls never fork transport identity or pending state.

import { useEffect, useRef, useState, type ReactNode } from "react";

import type { ContentBlock, InboundEvent, Session, SessionEvent } from "../../lib/api/types";
import { useApp } from "../../lib/app-state";
import { isToolUseEvent, sessionErrorText, textOf } from "../../lib/session-log";
import { useSessionLog, type SessionLog } from "../../lib/useSessionLog";
import { retainedToolResponseScope } from "../../lib/useSessionLog/send";
import { useSubmittedDraft, type ComposerDraft } from "../../lib/useSubmittedDraft";
import SessionInputs, { type ConversationInputControls } from "./SessionInputs";
import MessageAttachments from "./MessageAttachments";
import SessionProgressNotice from "./SessionProgressNotice";
import { CommittedThinking, LiveThinkingIndicator } from "./ThinkingBlock";
import { filesFromTransfer, type InputReference } from "../../lib/conversation-inputs";
import { currentToolApproval, toolApprovalScope, type CurrentRunRequest } from "../../lib/session-execution-evidence";
import {
  ADMIN_TOOL_LABELS,
  AdminToolGroup,
  ToolCard,
  humanizedToolName,
  isAdminToolName,
  projectAdminPipelineStages,
  proposedFileWrite,
  toolRegionLabel,
} from "./TranscriptTools";

export {
  ADMIN_TOOL_LABELS,
  ToolCard,
  humanizedToolName,
  isAdminToolName,
  operatorMessageText,
  projectAdminPipelineStages,
  proposedFileWrite,
  receivePreparedMessage,
  toolRegionLabel,
  userFacingRunError,
};

export interface TranscriptProps {
  /** Session base path, already workspace-scoped via ws(). */
  base: string;
  /** One Session input controller feeds chips and the shared composer. */
  inputBase?: string;
  draftKey?: string;
  /** Stable cache key for this session's events. */
  queryKey: readonly unknown[];
  /** Show the message composer (default true). */
  composer?: boolean;
  /** Aggregate-owned status used by the shared conservative admission join. */
  sessionStatus?: Session["status"];
  /** Placeholder for the composer input. */
  placeholder?: string;
  /** Name the purpose when design and test composers share one screen. */
  composerLabel?: string;
  /** Uses the shared ChatMessage compact recipe in a persistent design rail. */
  compactMessages?: boolean;
  /** Visible initial composer content only; never an automatic model turn. */
  initialMessage?: string;
  /** Rendered above the log (e.g. an empty-state hint). */
  header?: ReactNode;
  /** Poll + subscribe to SSE (default true). */
  live?: boolean;
  /** Round-trip latency (send → next agent message), measured client-side. */
  onLatency?: (ms: number) => void;
  /** Prepended (invisibly to the reader) to each sent message — used to inject
   * task context, e.g. "refine agent X via admin_patch_agent". */
  contextPrefix?: string;
  /** Send a parent-authored message once. Used by editor workflows that hand a
   * validation failure to the Console Assistant without asking the operator to copy it. */
  autoMessage?: { id: string; text: string };
  /** Reports completed tools without exposing the session-log hook to consumers. */
  onToolComplete?: (tool: SessionEvent, result: SessionEvent) => void;
  /** Optional inline artifact/review card rendered right beneath the tool call
   * (or tool group) that produced it inside the conversation stream. */
  renderToolArtifact?: (tool: SessionEvent, result: SessionEvent | undefined) => ReactNode;
  /** Fires after a locally started request returns to idle. */
  onRunSettled?: () => void;
  /** Reports local/inbox activity to the owning Session controls. */
  onRunStateChange?: (active: boolean) => void;
}

export type TranscriptViewProps = Omit<
  TranscriptProps,
  "base" | "queryKey" | "sessionStatus" | "live"
> & {
  sessionLog: SessionLog;
};

export default function Transcript({
  base,
  queryKey,
  sessionStatus,
  live = true,
  ...viewProps
}: TranscriptProps) {
  useTranslationUpdates();
  const sessionLog = useSessionLog(base, queryKey, {
    live,
    followLive: viewProps.composer ?? true,
    sessionStatus,
  });
  return <TranscriptView key={base} {...viewProps} inputBase={base} sessionLog={sessionLog} />;
}

export function TranscriptView(props: TranscriptViewProps) {
  const app = useApp();
  const key = props.draftKey ?? (props.inputBase && app.principalScopeKey ? JSON.stringify([app.principalScopeKey, props.inputBase]) : undefined);
  const draftState = useSubmittedDraft(props.initialMessage ?? "", key);
  if (!props.inputBase || props.composer === false) return <TranscriptBody {...props} draftState={draftState} />;
  return <SessionInputs base={props.inputBase} active={props.sessionLog.presentation.active} draft={draftState}>{controls => <TranscriptBody {...props} draftState={draftState} conversationInputs={controls} />}</SessionInputs>;
}

function TranscriptBody({
  draftState,
  sessionLog,
  conversationInputs,
  inputBase,
  composer = true,
  placeholder,
  composerLabel,
  compactMessages = false,
  initialMessage,
  header,
  onLatency,
  contextPrefix,
  autoMessage,
  onToolComplete,
  renderToolArtifact,
  onRunSettled,
  onRunStateChange,
}: TranscriptViewProps & { draftState: ComposerDraft; conversationInputs?: ConversationInputControls }) {
  useTranslationUpdates();
  const app = useApp();
  const {
    log,
    preview,
    results,
    presentation,
    freshCount,
    applyPending,
    send,
    sendError,
    loadError,
    projectionError,
    refetch,
  } = sessionLog;
  const {
    active,
    admission,
    pendingToolIds: pendingIds,
    sending,
  } = presentation;
  const { draft, attachments: pendingReferences, setDraft, beginSubmission, restoreSubmission, finishSubmission } = draftState;
  const [preparedMessage, setPreparedMessage] = useState<string>();
  const seededMessage = useRef(initialMessage);
  useEffect(() => {
    if (initialMessage === seededMessage.current) return;
    // New context may fill a clean composer, never replace human-owned input.
    const received = receivePreparedMessage(draft, seededMessage.current, initialMessage);
    if (received.draft !== draft) setDraft(received.draft);
    setPreparedMessage(received.prepared);
    seededMessage.current = initialMessage;
  }, [draft, initialMessage]);
  const [inputError, setInputError] = useState<Error>();
  const [preparingMessage, setPreparingMessage] = useState(false);
  const preparationLock = useRef(false);
  const [pendingMessage, setPendingMessage] = useState<string | null>(null);
  const reviewEvidence = sessionLog.toolReviewEvidence;
  const handledTools = useRef(new Set<string>());
  const handledAutoMessage = useRef<string | null>(null);
  const hadLocalActivity = useRef(false);
  // Latency: stamp on send, resolve when the next agent.message lands in the log.
  const sentAt = useRef<number | null>(null);
  const agentMsgCount = log.filter((e) => e.type === "agent.message").length;
  const prevMsgCount = useRef(agentMsgCount);
  useEffect(() => {
    onRunStateChange?.(active);
    return () => onRunStateChange?.(false);
  }, [active, onRunStateChange]);
  useEffect(() => {
    if (sentAt.current != null && agentMsgCount > prevMsgCount.current) {
      onLatency?.(Date.now() - sentAt.current);
      sentAt.current = null;
    }
    prevMsgCount.current = agentMsgCount;
  }, [agentMsgCount, onLatency]);

  // Echo the operator's first message immediately. The events POST may remain open
  // for the whole run, and the first committed/SSE frame can arrive later; neither
  // should make a freshly submitted chat look unresponsive.
  useEffect(() => {
    if (!pendingMessage) return;
    const committed = log.some((event) =>
      event.type === "user.message" &&
      textOf(event.content.filter(block => block.type === "text")).endsWith(pendingMessage));
    if (committed) setPendingMessage(null);
  }, [log, pendingMessage]);

  useEffect(() => {
    if (!onToolComplete) return;
    for (const event of log) {
      if (!isToolUseEvent(event)) continue;
      const result = results.get(event.id);
      if (!result || handledTools.current.has(event.id)) continue;
      handledTools.current.add(event.id);
      onToolComplete(event, result);
    }
  }, [log, onToolComplete, results]);

  const sendText = async (userText: string, references: readonly InputReference[] = []) => {
    if (preparationLock.current) throw new Error("A message is already being prepared.");
    preparationLock.current = true; setPreparingMessage(true);
    try {
    setInputError(undefined);
    const attachments = await (conversationInputs?.prepareContent(references) ?? Promise.resolve([])).catch(cause => {
      setInputError(cause instanceof Error ? cause : new Error(String(cause))); throw cause;
    });
    sentAt.current = Date.now();
    const text = contextPrefix ? `${contextPrefix}\n${userText}` : userText;
    setPendingMessage(userText);
    hadLocalActivity.current = true;
    // SessionLog retains request identity. The manual composer caller restores
    // submitted text through the same helper used by the protocol composers.
    return await send([
      {
        type: "user.message",
        content: [{ type: "text", text }, ...attachments],
      },
    ]);
    } finally { preparationLock.current = false; setPreparingMessage(false); }
  };

  useEffect(() => {
    if (!autoMessage || handledAutoMessage.current === autoMessage.id || preparingMessage || sending || !admission.canSendMessage) return;
    handledAutoMessage.current = autoMessage.id;
    void sendText(autoMessage.text).catch(() => undefined);
  // `sendText` intentionally uses the current session/context. An auto-message id is
  // the idempotency boundary; changing render-local callback identities must not resend.
  // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [admission.canSendMessage, autoMessage?.id, preparingMessage, sending]);

  useEffect(() => {
    if (!admission.canSendMessage || sending) return;
    if (!hadLocalActivity.current) return;
    hadLocalActivity.current = false;
    onRunSettled?.();
  }, [admission.canSendMessage, onRunSettled, sending]);

  const confirm = (ev: SessionEvent, allow: boolean, note: string, request: CurrentRunRequest | undefined) => {
    if (!admission.canResolveTools) return;
    if (!request) return;
    const inbound: InboundEvent =
      ev.type === "agent.custom_tool_use"
        ? {
            type: "user.custom_tool_result",
            custom_tool_use_id: ev.id,
            content: [{ type: "text", text: note || (allow ? "ok" : "denied") }],
            is_error: !allow,
          }
        : {
            type: "user.tool_confirmation",
            tool_use_id: ev.id,
            result: allow ? "allow" : "deny",
            deny_message: allow ? undefined : note || undefined,
          };
    // Tool replies use the same shared mutation error owner as messages.
    void send([inbound], { toolUseId: ev.id, scope: toolApprovalScope(request), decision: allow ? "allow" : "deny" }).catch(() => undefined);
  };

  const submit = () => {
    if (!draft.trim() || sending || preparationLock.current || conversationInputs?.busy || !admission.canSendMessage) return;
    // Preserve the operator's exact multiline text (indentation and trailing newline
    // can be meaningful in code/prompts); trimming is only the emptiness check above.
    const references = [...pendingReferences];
    const userText = beginSubmission();
    void sendText(userText, references).then(finishSubmission, restoreSubmission);
  };

  const pipelineStages = projectAdminPipelineStages(log, results, active, app.locale);

  return (
    <div className="transcript" onDragOver={event => { if (conversationInputs && event.dataTransfer.types.includes("Files")) event.preventDefault(); }}
      onDrop={event => { if (conversationInputs && event.dataTransfer.files.length) { event.preventDefault(); conversationInputs.onFiles(filesFromTransfer(event.dataTransfer)); } }}
      onPaste={event => { if (conversationInputs) { const files = filesFromTransfer(event.clipboardData); if (files.length) { event.preventDefault(); conversationInputs.onFiles(files); } } }}
      style={{ display: "flex", flexDirection: "column", gap: 8 }}>
      {header}
      {pipelineStages.length > 0 && (
        <GlassBoxPipelineRail
          className="transcript-admin-pipeline"
          stages={pipelineStages}
          autoExpandOnIssue
          labels={{
            badgePrefix: uiText("Assistant"),
            expand: uiText("Details"),
            collapse: uiText("Hide"),
          }}
        />
      )}
      {freshCount > 0 && (
        <Button style={{ alignSelf: "flex-start", borderRadius: 999 }} onClick={applyPending}>
          <span className="dot pulse" style={{ background: "var(--agent)" }} />
          {freshCount} {uiText("new updates · Refresh")}
        </Button>
      )}
      {loadError && !projectionError && <ApiProblemNotice error={loadError}
        actions={<Button onClick={refetch}>{uiText("Retry history")}</Button>} />}
      {projectionError && (
        <InlineNotice tone="danger">
          {uiText("Committed Session history is inconsistent; input is disabled until the projection is reloaded.")}
        </InlineNotice>
      )}
      <ChatMessageList
        className="transcript-chat-list"
        viewportClassName="transcript-chat-list__viewport"
        ariaLabel={uiText("Session conversation")}
        jumpLabel={uiText("Latest")}
        busy={active}
      >
        {log.length === 0 && !pendingMessage && !active && (
          <div className="transcript-empty-state">
            <strong>{uiText("Start with the result you need")}</strong>
            <span>{uiText("Describe the outcome. This Agent will use the tools, skills, and policies already configured for this Session.")}</span>
          </div>
        )}
        {groupTranscriptLog(
          log,
          results,
          pendingIds,
          typeof sessionLog.unknownToolResponse === "object" ? sessionLog.unknownToolResponse?.toolUseId : undefined,
        ).map((entry) => {
        if (entry.kind === "tool_group") {
          const allAdmin = entry.events.every(
            (ev) => "name" in ev && typeof ev.name === "string" && isAdminToolName(ev.name),
          );
          if (allAdmin) {
            return (
              <AdminToolGroup
                key={`admin-group-${entry.events[0]!.id}`}
                group={entry.events}
                results={results}
                locale={app.locale}
                renderToolArtifact={renderToolArtifact}
              />
            );
          }
          const { calls, previewNames } = buildToolGroupViews(entry.events, results, uiText("done"));
          return (
            <ToolCallGroup
              key={entry.id}
              calls={calls}
              defaultOpen={false}
              summaryLabel={previewNames
                ? uiText("{value0} tool calls · {value1}", { values: { value0: calls.length, value1: previewNames } })
                : uiText("{value0} tool calls", { values: { value0: calls.length } })}
              labels={{
                input: uiText("Input"),
                output: uiText("Result"),
                inputAriaLabel: uiText("Tool input"),
                outputAriaLabel: uiText("Tool result"),
              }}
            />
          );
        }
        const ev = entry.event;
        if (isToolUseEvent(ev)) {
          const observedRequest = inputBase ? currentToolApproval(reviewEvidence, inputBase, { toolUseId: ev.id },
            ev.type === "agent.custom_tool_use" ? "ExternalEvent" : "ToolPermission") : undefined;
          const unknown = sessionLog.unknownToolResponse;
          const retainedScope = retainedToolResponseScope(unknown, ev.id);
          const currentRequest = !sessionLog.toolReviewError && (!retainedScope || (observedRequest && toolApprovalScope(observedRequest) === retainedScope)) ? observedRequest : undefined;
          const res = results.get(ev.id);
          const artifact = renderToolArtifact?.(ev, res);
          const card = <ToolCard key={retainedScope ?? (observedRequest ? toolApprovalScope(observedRequest) : ev.id)} ev={ev} result={res}
          pendingConfirm={pendingIds.has(ev.id) && !res} resolutionEnabled={admission.canResolveTools}
          currentRequest={currentRequest} unconfirmedDecision={retainedScope && typeof unknown === "object" ? unknown.decision : undefined}
          reviewError={sessionLog.toolReviewError} onReadCurrent={refetch} onConfirm={(allow, note) => confirm(ev, allow, note, currentRequest)} />;
          if (!artifact) return card;
          return (
            <div key={`tool-wrap-${ev.id}`} className="transcript-tool-with-artifact">
              {card}
              <div className="transcript-inline-artifact">{artifact}</div>
            </div>
          );
        }
        switch (ev.type) {
          case "user.message":
            return (
              <ChatMessage
                key={ev.id}
                role="user"
                compact={compactMessages}
                authorLabel={uiText("You")}
                body={<div dir="auto">{operatorMessageText(textOf(ev.content.filter(block => block.type !== "document" && block.type !== "image") as ContentBlock[]), Boolean(contextPrefix))}<MessageAttachments content={ev.content as ContentBlock[]} base={inputBase} /></div>}
              />
            );
          case "agent.message": {
            const response = textOf("content" in ev ? (ev.content as ContentBlock[]) : undefined);
            return (
              <ChatMessage
                key={ev.id}
                role="assistant"
                compact={compactMessages}
                authorLabel="Agent"
                actions={response.trim() ? <CopyButton value={response} label={uiText("Copy response")} copiedLabel={uiText("Response copied")} /> : undefined}
                body={(
                  <div dir="auto"><ChatMarkdown
                    body={response}
                    copyCodeLabel={uiText("Copy code")}
                    copiedCodeLabel={uiText("Copied")}
                    copyFailedLabel={uiText("Copy failed")}
                  /></div>
                )}
              />
            );
          }
          case "session.status_running":
            // Historical running frames are facts for Trace, not permanent chat
            // messages. The derived live indicator below is the only working state.
            return null;
          case "session.status_idle": {
            const sr = ("stop_reason" in ev ? ev.stop_reason : { type: "?" }) as { type: string };
            // Approval cards own pending actions. A historical requires_action
            // frame must not remain as a warning after that action is resolved.
            if (sr.type === "end_turn" || sr.type === "requires_action") return null;
            return (
              <InlineNotice
                key={ev.id}
                tone={sr.type === "retries_exhausted" ? "warning" : "neutral"} icon={<X />}
              >
                <span className="mono" style={{ fontSize: 11.5 }}>
                  {sr.type}
                </span>
              </InlineNotice>
            );
          }
          case "session.error":
            return (
              <InlineNotice key={ev.id} tone="warning" icon={<X />} style={{ alignItems: "flex-start" }}>
                <span>
                  <strong>{uiText("Run failed")}</strong>
                  <br />
                  {userFacingRunError(sessionErrorText(ev), app.locale)}
                </span>
              </InlineNotice>
            );
          case "span.outcome_evaluation_start":
          case "span.outcome_evaluation_end":
            return (
              <div key={ev.id} className="row mut" style={{ fontSize: 12 }}><UiText message="{value0} outcome · iteration {value1}{value2}" values={{ value0: <ClipboardCheck />, value1: "iteration" in ev ? String(ev.iteration) : "?", value2: "result" in ev ? ` → ${String(ev.result)}` : "" }} /></div>
            );
          case "agent.thinking":
            return <CommittedThinking key={ev.id} event={ev} />;
          case "agent.tool_result":
          case "agent.mcp_tool_result":
            return null; // folded into its tool card
          default:
            // Usage, internal spans and lifecycle receipts stay in the complete
            // Session log/Trace. They are not conversation messages.
            return null;
        }
        })}
        {pendingMessage && !log.some((event) => event.type === "user.message" && textOf(event.content.filter(block => block.type === "text")).endsWith(pendingMessage)) && (
          <ChatMessage compact={compactMessages} role="user" authorLabel={uiText("You")} body={<div dir="auto">{operatorMessageText(pendingMessage, Boolean(contextPrefix))}</div>} className="transcript-pending-message">
            <span className={sendError ? "err" : "mut"} style={{ fontSize: 10.5 }}>
              {(sendError ? uiText("Submission not confirmed — message retained") : (sending || active ? uiText("sending…") : uiText("sent")))}
            </span>
          </ChatMessage>
        )}
        {preview.text && (
          <div className="transcript-live-preview" data-event-id={preview.eventId} aria-busy="true">
            <ChatMessage compact={compactMessages} role="assistant" authorLabel="Agent" body={
              <div dir="auto"><ChatMarkdown body={preview.text}
                copyCodeLabel={uiText("Copy code")}
                copiedCodeLabel={uiText("Copied")}
                copyFailedLabel={uiText("Copy failed")} /></div>
            } />
          </div>
        )}
        {preview.thinking && !preview.text && <LiveThinkingIndicator />}
        {active && !preview.text && !preview.thinking && pendingIds.size === 0 && (
          <ChatThinking
            className="agent-working"
            label={uiText("Agent is working…")}
            formatElapsed={(seconds) => `${seconds}s`}
          />
        )}
        <SessionProgressNotice observation={sessionLog} sessionBase={inputBase} />
      </ChatMessageList>
      {composer ? (
        <ChatDraftHandoffBanner
          conflict={preparedMessage ? { id: "prepared", text: preparedMessage } : null}
          onReplace={() => {
            if (!preparedMessage || sending) return;
            setDraft((current) => current ? `${current}\n\n${preparedMessage}` : preparedMessage);
            setPreparedMessage(undefined);
          }}
          onKeep={() => setPreparedMessage(undefined)}
          labels={{
            conflictMessage: uiText("A new prepared message is available. Your unsent text is kept."),
            replaceAction: uiText("Add prepared message"),
            keepAction: uiText("Dismiss"),
          }}
        />
      ) : null}
      {composer && conversationInputs?.items}
      {composer && (
        <ChatComposer
          className="transcript-composer"
          sendMode="enter"
          value={draft}
          onChange={setDraft}
          onSubmit={submit}
          busy={sending || preparingMessage || conversationInputs?.busy || !admission.canSendMessage}
          leadingActions={conversationInputs?.action}
          ariaLabel={composerLabel ?? uiText("Message to agent")}
          placeholder={(pendingIds.size > 0 ? uiText("Resolve the pending tool request before sending a message.") : (!admission.canSendMessage ? uiText("Session input is not available in the current state.") : placeholder ?? uiText("Message…")))}
          sendLabel={sending ? uiText("Sending…") : uiText("Send")}
          hint={uiText("Enter to send · Shift+Enter for a new line")}
        />
      )}
      {inputError && <ApiProblemNotice error={inputError} />}
      {sendError && <ApiProblemNotice error={sendError}>
        {userFacingRunError(sendError.message, app.locale) !== sendError.message
          ? userFacingRunError(sendError.message, app.locale) : null}
      </ApiProblemNotice>}
      {sessionLog.unknownToolResponse ? <InlineNotice tone="warning">
        <UiText message="The original decision is unconfirmed. Keep this conversation open and retry that same decision." />
        <Button disabled={!sessionLog.retryOriginalToolResponse} onClick={() => { void sessionLog.retryOriginalToolResponse?.().catch(() => undefined); }}>
          <UiText message="Retry original decision" />
        </Button>
      </InlineNotice> : null}
    </div>
  );
}
