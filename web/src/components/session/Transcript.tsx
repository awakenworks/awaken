// @formal surface requirement=protocol.ui_adapters.stream_projection
// @formal reason: Transcript rendering consumes projected stream state; perception and rendering are not
// @formal reason: formally proved.
import { textForLocale, type AgentsLocale } from "../../i18n";
import ApiProblemNotice from "../app/ApiProblemNotice";
import { text as uiText, useTranslationUpdates, RichText as UiText } from "../../i18n";
import { ClipboardCheck, X } from "@awaken/ui/icons";
import { InlineNotice, Button, ChatApproval, ChatComposer, ChatMarkdown, ChatMessage, ChatMessageList, ChatThinking, CopyButton, ToolCallCard as SharedToolCallCard } from "@awaken/ui";
// The session transcript: a pure view over one SessionLog owner, with inline
// HITL and a composer. The default export is the thin standalone owner used by
// isolated chats; parent surfaces can render TranscriptView with their existing
// owner so controls never fork transport identity or pending state.

import { useEffect, useRef, useState, type ReactNode } from "react";

import { Pill } from "../ui";
import type { ContentBlock, InboundEvent, Session, SessionEvent } from "../../lib/api/types";
import { useApp } from "../../lib/app-state";
import { isToolUseEvent, sessionErrorText, textOf } from "../../lib/session-log";
import { readableMcpToolId } from "../../lib/mcp-tool-id";
import { useSessionLog, type SessionLog } from "../../lib/useSessionLog";
import { retainedToolResponseScope } from "../../lib/useSessionLog/send";
import { useSubmittedDraft, type ComposerDraft } from "../../lib/useSubmittedDraft";
import SessionInputs, { type ConversationInputControls } from "./SessionInputs";
import MessageAttachments from "./MessageAttachments";
import SessionProgressNotice from "./SessionProgressNotice";
import { CommittedThinking, LiveThinkingIndicator } from "./ThinkingBlock";
import { filesFromTransfer, type InputReference } from "../../lib/conversation-inputs";
import { currentToolApproval, toolApprovalScope, type CurrentRunRequest } from "../../lib/session-execution-evidence";
import ToolApprovalReviewDetails from "./ToolApprovalReviewDetails";

export function userFacingRunError(message: string, locale: AgentsLocale): string {
  if (message.includes("package requirements requested but backend cannot provision packages")) {
    return textForLocale(locale, "The selected Environment requires packages, but this executor cannot install them. Remove the package requirements or use a package-capable Environment provider.");
  }
  if (message.includes("dispatch pool never drove it to completion") || message.includes("durable run did not settle")) {
    return textForLocale(locale, "The execution worker has not confirmed completion. Check this Session's history and worker status before resending the original request.");
  }
  return message;
}

export function toolRegionLabel(name: string, locale: AgentsLocale): string {
  return textForLocale(locale, "Tool {value0}", { values: { value0: name } });
}

/** The Assistant's committed user-channel context remains available in Trace,
 * but ordinary chat displays the operator's exact text. Only this explicitly
 * contextual surface hides one complete generated leading line. */
export function operatorMessageText(text: string, contextual: boolean): string {
  return contextual ? text.replace(/^\[Console context: [^\r\n]*\]\r?\n/, "") : text;
}

/** The sole composer receives new visible context without dropping human text.
 * This is local presentation only; no message, permission or execution is sent. */
export function receivePreparedMessage(draft: string, previous: string | undefined, incoming: string | undefined): { draft: string; prepared?: string } {
  return !draft.trim() || draft === previous ? { draft: incoming ?? "" }
    : { draft, ...(incoming?.trim() ? { prepared: incoming } : {}) };
}

export function proposedFileWrite(ev: { type: string; name?: unknown; input?: unknown }): { path: string; content: string } | null {
  if (ev.type !== "agent.tool_use" || ev.name !== "write" || !("input" in ev)) return null;
  const input = ev.input;
  if (!input || typeof input !== "object" || Array.isArray(input)) return null;
  const path = "file_path" in input ? input.file_path : undefined;
  const content = "content" in input ? input.content : undefined;
  return typeof path === "string" && path.length > 0 && typeof content === "string"
    ? { path, content }
    : null;
}

export function ToolCard({
  ev,
  result,
  pendingConfirm,
  resolutionEnabled,
  currentRequest,
  reviewError,
  onReadCurrent,
  unconfirmedDecision,
  onConfirm,
}: {
  ev: SessionEvent;
  result?: SessionEvent;
  pendingConfirm: boolean;
  resolutionEnabled: boolean;
  currentRequest?: CurrentRunRequest;
  reviewError?: Error | null;
  onReadCurrent?: () => void;
  unconfirmedDecision?: "allow" | "deny";
  onConfirm: (allow: boolean, note: string) => void;
}) {
  useTranslationUpdates();
  const app = useApp();
  const [note, setNote] = useState("");
  const custom = ev.type === "agent.custom_tool_use";
  const name = "name" in ev && typeof ev.name === "string" ? ev.name : "?";
  const decoded = ev.type === "agent.mcp_tool_use" ? readableMcpToolId(name) : null;
  const mcp = ev.type === "agent.mcp_tool_use" && ev.mcp_server_name
    ? { server: ev.mcp_server_name, tool: decoded?.server === ev.mcp_server_name ? decoded.tool : name }
    : decoded;
  const displayName = mcp?.tool ?? name;
  const isError = result && "is_error" in result && result.is_error === true;
  // Only the existing write preview extracts known string fields. Its numeric
  // effect fields are never reconstructed from a browser-parsed display value.
  let fileWrite: ReturnType<typeof proposedFileWrite> = null;
  if (pendingConfirm && currentRequest?.review?.kind === "arguments") {
    try { fileWrite = proposedFileWrite({ type: ev.type, name, input: JSON.parse(currentRequest.review.arguments_json) }); }
    catch { /* A malformed captured representation cannot create a file preview. */ }
  }
  const showDecision = pendingConfirm || Boolean(unconfirmedDecision);
  const tone = showDecision ? "pending" : result ? (isError ? "error" : "done") : "running";
  const statusLabel = unconfirmedDecision ? uiText("Decision receipt unconfirmed") : pendingConfirm
    ? uiText("awaiting approval")
    : result
      ? isError ? uiText("error") : uiText("done")
      : uiText("running");
  return (
    <section aria-label={toolRegionLabel(mcp ? `${mcp.tool} · ${mcp.server}` : name, app.locale)} data-tool={name} title={mcp ? name : undefined}>
      <SharedToolCallCard
        name={displayName}
        tone={tone}
        statusLabel={statusLabel}
        defaultOpen={showDecision && !fileWrite}
        input={showDecision ? null : JSON.stringify("input" in ev ? ev.input : null, null, 2)}
        output={result ? textOf("content" in result ? (result.content as ContentBlock[]) : undefined) : null}
        labels={{
          input: uiText("Input"),
          output: uiText("Result"),
          inputAriaLabel: uiText("Tool input"),
          outputAriaLabel: uiText("Tool result"),
        }}
        badges={<>
        {mcp && <Pill tone="neutral">MCP · {mcp.server}</Pill>}
        {custom && <Pill tone="neutral"><UiText message="client-executed" /></Pill>}
        {"evaluated_permission" in ev && typeof ev.evaluated_permission === "string" && (
          <Pill tone="neutral">{ev.evaluated_permission}</Pill>
        )}
        </>}
      />
      {fileWrite && <div className="pending-file-review">
        <strong><UiText message="Proposed file" /></strong>
        <code className="pending-file-review__path" dir="ltr">{fileWrite.path}</code>
        <strong><UiText message="File content" /></strong>
        <pre className="pending-file-review__content" aria-label={uiText("File content")} tabIndex={0}>{fileWrite.content}</pre>
        <details><summary>{uiText("Tool input")}</summary><ToolApprovalReviewDetails review={currentRequest?.review ?? null} /></details>
      </div>}
      {showDecision && (!currentRequest?.review || unconfirmedDecision) ? <div className="ui-stack">
        {reviewError ? <ApiProblemNotice error={reviewError} /> : null}
        {onReadCurrent ? <Button variant="ghost" onClick={onReadCurrent}>{uiText("Read current request again")}</Button> : null}
      </div> : null}
      {showDecision && (
        <fieldset disabled={!resolutionEnabled || !currentRequest || Boolean(unconfirmedDecision)} style={{ border: 0, margin: 0, minWidth: 0, padding: 0 }}>
          <ChatApproval
            title={unconfirmedDecision
              ? <UiText message="Original {value0} decision receipt for {value1} is unconfirmed." values={{ value0: uiText(unconfirmedDecision === "allow" ? custom ? "Submit result" : "Allow" : custom ? "Submit failure" : "Deny"), value1: displayName }} />
              : custom ? <UiText message="Submit result for {value0}?" values={{ value0: displayName }} /> : fileWrite
              ? <UiText message="Approve writing {value0}?" values={{ value0: <code className="pending-file-review__path" dir="ltr">{fileWrite.path}</code> }} />
              : <>{uiText("Approve")} <code>{displayName}</code> {uiText("execution?")}</>}
            description={!unconfirmedDecision && !fileWrite ? <ToolApprovalReviewDetails review={currentRequest?.review ?? null} /> : undefined}
            note={note}
            onNoteChange={setNote}
            noteLabel={uiText(custom ? "Tool result" : "Denial note (optional)")}
            notePlaceholder={custom ? uiText("Describe the result or why it failed") : undefined}
            approveLabel={custom ? uiText("Submit result") : currentRequest?.review?.kind === "operation" ? currentRequest.review.allow?.name ?? uiText("Allow") : uiText("Allow")}
            rejectLabel={custom ? uiText("Submit failure") : currentRequest?.review?.kind === "operation" ? currentRequest.review.deny?.name ?? uiText("Deny") : uiText("Deny")}
            approveDisabled={!currentRequest?.review || (currentRequest.review.kind === "operation" && !currentRequest.review.allow)}
            onApprove={() => onConfirm(true, note)}
            onReject={() => onConfirm(false, note)}
          />
        </fieldset>
      )}
    </section>
  );
}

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

  return (
    <div className="transcript" onDragOver={event => { if (conversationInputs && event.dataTransfer.types.includes("Files")) event.preventDefault(); }}
      onDrop={event => { if (conversationInputs && event.dataTransfer.files.length) { event.preventDefault(); conversationInputs.onFiles(filesFromTransfer(event.dataTransfer)); } }}
      onPaste={event => { if (conversationInputs) { const files = filesFromTransfer(event.clipboardData); if (files.length) { event.preventDefault(); conversationInputs.onFiles(files); } } }}
      style={{ display: "flex", flexDirection: "column", gap: 8 }}>
      {header}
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
        {log.map((ev) => {
        if (isToolUseEvent(ev)) {
          const observedRequest = inputBase ? currentToolApproval(reviewEvidence, inputBase, { toolUseId: ev.id },
            ev.type === "agent.custom_tool_use" ? "ExternalEvent" : "ToolPermission") : undefined;
          const unknown = sessionLog.unknownToolResponse;
          const retainedScope = retainedToolResponseScope(unknown, ev.id);
          const currentRequest = !sessionLog.toolReviewError && (!retainedScope || (observedRequest && toolApprovalScope(observedRequest) === retainedScope)) ? observedRequest : undefined;
          return <ToolCard key={retainedScope ?? (observedRequest ? toolApprovalScope(observedRequest) : ev.id)} ev={ev} result={results.get(ev.id)}
          pendingConfirm={pendingIds.has(ev.id) && !results.get(ev.id)} resolutionEnabled={admission.canResolveTools}
          currentRequest={currentRequest} unconfirmedDecision={retainedScope && typeof unknown === "object" ? unknown.decision : undefined}
          reviewError={sessionLog.toolReviewError} onReadCurrent={refetch} onConfirm={(allow, note) => confirm(ev, allow, note, currentRequest)} />;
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
          <ChatMessage compact={compactMessages} role="user" authorLabel={uiText("You")} body={<div dir="auto">{pendingMessage}</div>} className="transcript-pending-message">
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
      {composer && preparedMessage ? <InlineNotice tone="info" actions={<>
        <Button disabled={sending} onClick={() => {
          setDraft((current) => current ? `${current}\n\n${preparedMessage}` : preparedMessage);
          setPreparedMessage(undefined);
        }}><UiText message="Add prepared message" /></Button>
        <Button variant="ghost" onClick={() => setPreparedMessage(undefined)}><UiText message="Dismiss" /></Button>
      </>}>
        <UiText message="A new prepared message is available. Your unsent text is kept." />
        <details><summary><UiText message="View prepared message" /></summary>
          <pre style={{ whiteSpace: "pre-wrap", overflowWrap: "anywhere", maxHeight: 160, overflow: "auto" }}>{preparedMessage}</pre>
        </details>
      </InlineNotice> : null}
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
