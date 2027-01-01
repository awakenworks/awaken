// @formal surface requirement=protocol.ui_adapters.stream_projection
// @formal reason: The preview client issues AG-UI requests and inspects bounded SSE frames; browser
// @formal reason: transport and rendering do not prove stream order or completeness.
import { textForLocale, type AgentsLocale } from "../../i18n";
import ApiProblemNotice from "../app/ApiProblemNotice";
import { useSubmittedDraft } from "../../lib/useSubmittedDraft";
import { useApplicationProtocolHistory } from "../../lib/useApplicationProtocolHistory";
import { text as uiText, useTranslationUpdates } from "../../i18n";
import { ArrowLeft, ArrowRight, Code2, RefreshCw, X } from "@awaken/ui/icons";
import { Button, CopyButton, InlineNotice } from "@awaken/ui/core";
import {
  ChatComposer,
  ChatMarkdown,
  ChatMessage,
  ChatMessageList,
  ChatThinking,
  ToolCallCard,
} from "@awaken/ui/ai";
// Protocol-specific Preview adapters and their bounded event inspector. Both
// adapters use one Session-bound Application Access Token; management cookies
// and service API keys never enter this browser transport.

import type { BaseEvent, HttpAgent, Message as AgUiMessage } from "@ag-ui/client";

import { useCallback, useEffect, useRef, useState } from "react";
import { useApp } from "../../lib/app-state";
import { CodeBlock, EmptyState } from "../ui";
import { buildSanitizedCurlFromEvent, codeFocusForProtocolEvent } from "../../lib/agent-integration-code";
import { classifyDebugPayload, formatDebugPayload } from "../../lib/safe-json";

export type { ApplicationProtocolAccess as PreviewAccess } from "../../lib/api/application-protocol";
import type { ApplicationProtocolAccess as PreviewAccess } from "../../lib/api/application-protocol";

export type PreviewProtocol = "ai-sdk" | "ag-ui";
export interface PreviewProtocolEvent {
  id: number;
  protocol: PreviewProtocol;
  direction: "request" | "response";
  type: string;
  payload: unknown;
}

function isProtocolEventAnchor(event: PreviewProtocolEvent): boolean {
  return event.direction === "request"
    || event.type.startsWith("HTTP_")
    || event.type === "STREAM_ERROR"
    || /^(?:RUN|STEP|TOOL_CALL|TEXT_MESSAGE)_(?:START|STARTED|END|FINISHED|ERROR)$/.test(event.type);
}

/** Keep the inspector bounded without allowing token-level stream deltas to
 * erase the request and lifecycle frames that explain what the run did. */
export function retainProtocolEvents(
  events: PreviewProtocolEvent[],
  limit: number,
): PreviewProtocolEvent[] {
  if (events.length <= limit) return events;
  const maxAnchors = Math.min(24, limit);
  const allAnchors: PreviewProtocolEvent[] = [];
  const allNonAnchors: PreviewProtocolEvent[] = [];
  for (const event of events) {
    if (isProtocolEventAnchor(event)) allAnchors.push(event);
    else allNonAnchors.push(event);
  }
  const anchors = allAnchors.length > maxAnchors
    ? allAnchors.slice(allAnchors.length - maxAnchors)
    : allAnchors;
  const recentCap = Math.max(0, limit - anchors.length);
  const recent = allNonAnchors.length > recentCap
    ? allNonAnchors.slice(allNonAnchors.length - recentCap)
    : allNonAnchors;
  // Both slices preserve the monotonic `id` order of `events`; merge in O(L)
  // without sorting unless input ids were out of order.
  const merged: PreviewProtocolEvent[] = new Array(anchors.length + recent.length);
  let i = 0;
  let j = 0;
  let k = 0;
  while (i < anchors.length && j < recent.length) {
    merged[k++] = anchors[i]!.id <= recent[j]!.id ? anchors[i++]! : recent[j++]!;
  }
  while (i < anchors.length) merged[k++] = anchors[i++]!;
  while (j < recent.length) merged[k++] = recent[j++]!;
  return merged;
}

export function protocolEventType(payload: unknown): string {
  if (payload && typeof payload === "object" && "type" in payload && typeof payload.type === "string") {
    return payload.type;
  }
  return "data";
}

/** Build the AG-UI tool-result message expected by `awaken-protocol-ag-ui`:
 * an absent `error` field maps to `PermissionDecision::Allow`; a present
 * `error` string maps to `PermissionDecision::Deny { reason }`. */
export function buildAgUiToolDecisionMessage(
  toolCallId: string,
  decision: "approve" | "deny",
  id = `tool-${crypto.randomUUID()}`,
): Extract<AgUiMessage, { role: "tool" }> {
  return decision === "approve"
    ? { id, role: "tool", toolCallId, content: "approved" }
    : { id, role: "tool", toolCallId, content: "denied", error: "Denied by operator" };
}

/** Inspect a cloned SSE response without consuming the stream used by the real
 * protocol client. Frames are emitted only after a complete SSE data record is
 * available, so chunk boundaries cannot manufacture or merge events. */
export async function inspectProtocolSse(
  stream: ReadableStream<Uint8Array> | null,
  onPayload: (payload: unknown) => void,
): Promise<void> {
  if (!stream) return;
  const reader = stream.getReader();
  const decoder = new TextDecoder();
  let buffer = "";
  const consume = (final = false) => {
    buffer += final ? decoder.decode() : "";
    const records = buffer.split(/\r?\n\r?\n/);
    buffer = final ? "" : (records.pop() ?? "");
    for (const record of records) {
      const data = record.split(/\r?\n/)
        .filter((line) => line.startsWith("data:"))
        .map((line) => line.slice(5).trimStart())
        .join("\n");
      if (!data || data === "[DONE]") continue;
      try {
        onPayload(JSON.parse(data));
      } catch {
        onPayload(data);
      }
    }
  };
  while (true) {
    const { value, done } = await reader.read();
    if (done) break;
    buffer += decoder.decode(value, { stream: true });
    consume();
  }
  consume(true);
}

export function agUiMessageText(message: AgUiMessage): string {
  if (!("content" in message) || message.content == null) return "";
  if (typeof message.content === "string") return message.content;
  return (message.content as Array<{ type: string; text?: string }>)
    .filter((part) => part.type === "text")
    .map((part) => part.text ?? "")
    .join("");
}

export function previewToolLabel(name: string, locale: AgentsLocale): string {
  return textForLocale(locale, "Tool {value0}", { values: { value0: name } });
}

export function ProtocolEventInspector({
  events,
  onClear,
  onLocateInCode,
  access,
}: {
  events: PreviewProtocolEvent[];
  onClear: () => void;
  onLocateInCode?: (event: PreviewProtocolEvent) => void;
  access?: Pick<PreviewAccess, "threadId" | "agentId">;
}) {
  useTranslationUpdates();
  const baseUrl = typeof window === "undefined" ? "" : window.location.origin;
  return (
    <section className="agent-preview-events" aria-label={uiText("Protocol events")}>
      <div className="agent-preview-events__header">
        <span>
          <strong>{uiText("Protocol events")}</strong>{" "}
          <span className="mut">{uiText("requests and stream events from this run")}</span>
        </span>
        <Button variant="ghost" style={{ height: 24 }} disabled={events.length === 0} onClick={onClear}>
          {uiText("Clear")}
        </Button>
      </div>
      <div className="agent-preview-events__list" role="log" aria-live="polite">
        {(events.length === 0 ? (
          <p className="mut">{uiText("Send a task to see this protocol's event sequence.")}</p>
        ) : retainProtocolEvents(events, 60).map((event) => {
          const focus = codeFocusForProtocolEvent(event);
          const formatted = formatDebugPayload(classifyDebugPayload(event.payload));
          return (
            <details className="agent-preview-event" key={event.id}>
              <summary>
                <span aria-hidden="true">{(event.direction === "request" ? <ArrowRight /> : <ArrowLeft />)}</span>{" "}
                <code>{event.type}</code>
              </summary>
              {(onLocateInCode && focus) || (event.direction === "request" && access) ? (
                <div className="agent-preview-event__actions">
                  {onLocateInCode && focus ? (
                    <Button variant="ghost" size="sm" onClick={() => onLocateInCode(event)}>
                      <Code2 size={14} /> {uiText("Locate in code")}
                    </Button>
                  ) : null}
                  {event.direction === "request" && access ? (
                    <CopyButton
                      value={buildSanitizedCurlFromEvent(event, baseUrl, access)}
                      label={uiText("Copy as cURL")}
                      copiedLabel={uiText("Copied")}
                    />
                  ) : null}
                </div>
              ) : null}
              <CodeBlock
                code={formatted.code}
                language={formatted.language}
                ariaLabel={event.type}
              />
            </details>
          );
        }))}
      </div>
    </section>
  );
}

export function AgUiConversation({
  access,
  agentName,
  active,
  suspended = false,
  onEvent,
  onConfigure,
  onBlockedChange,
}: {
  access: PreviewAccess;
  agentName?: string | null;
  active: boolean;
  suspended?: boolean;
  onEvent: (direction: PreviewProtocolEvent["direction"], type: string, payload: unknown) => void;
  onConfigure?: (path?: string) => void;
  onBlockedChange?: (blocked: boolean) => void;
}) {
  useTranslationUpdates();
  const app = useApp();
  const { draft, setDraft, beginSubmission, restoreSubmission, finishSubmission } = useSubmittedDraft();
  const [messages, setMessages] = useState<AgUiMessage[]>([]);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<Error | string>();
  const [stopError, setStopError] = useState<Error | string>();
  const [agent, setAgent] = useState<HttpAgent>();
  const pendingTurn = useRef<{ runId: string; text: string; messages: AgUiMessage[]; state: HttpAgent["state"] } | undefined>(undefined);
  const applyHistory = useCallback((items: AgUiMessage[]) => {
    if (!agent) return;
    agent.messages = items; setMessages([...agent.messages]);
  }, [agent]);
  const history = useApplicationProtocolHistory<AgUiMessage>(access, "ag-ui", active && Boolean(agent), applyHistory);
  // Project the existing pending turn through the same parent callback: an
  // unknown request must not be discarded by switching protocols/previews.
  const blocked = busy || Boolean(pendingTurn.current);
  useEffect(() => { onBlockedChange?.(blocked); return () => onBlockedChange?.(false); }, [blocked, onBlockedChange]);
  const displayName = agentName?.trim() || uiText("Current draft");

  useEffect(() => {
    if (!active || agent) return;
    let cancelled = false;
    void import("@ag-ui/client").then(({ HttpAgent: OfficialHttpAgent }) => {
      if (cancelled) return;
      const fetch = access.request;
      setAgent(new OfficialHttpAgent({
        url: `/v1/ag-ui/agents/${encodeURIComponent(access.agentId)}`,
        agentId: access.agentId,
        threadId: access.threadId,
        fetch,
      }));
    }).catch((cause) => {
      if (!cancelled) setError(cause instanceof Error ? cause : String(cause));
    });
    return () => { cancelled = true; };
  }, [access, active, agent]);

  const submit = async () => {
    const text = draft.trim();
    if ((!text && !pendingTurn.current) || busy || suspended || !agent || !history.ready) return;
    const retry = pendingTurn.current;
    const restoreComposer = !retry || draft === retry.text;
    if (restoreComposer) beginSubmission();
    setError(undefined);
    setBusy(true);
    try {
      if (retry) {
        await access.readMessages<AgUiMessage>("ag-ui");
        agent.messages = structuredClone(retry.messages);
        agent.state = structuredClone(retry.state);
      } else {
        agent.addMessage({ id: `user-${crypto.randomUUID()}`, role: "user", content: text });
        pendingTurn.current = { runId: `run-${crypto.randomUUID()}`, text, messages: structuredClone(agent.messages), state: structuredClone(agent.state) };
      }
      const current = pendingTurn.current!;
      setMessages([...agent.messages]);
      onEvent("request", "RUN_AGENT", { endpoint: `/v1/ag-ui/agents/${access.agentId}`, threadId: access.threadId, runId: current.runId, message: current.text });
      await agent.runAgent({ runId: current.runId }, {
        onEvent: ({ event }: { event: BaseEvent }) => onEvent("response", event.type, event),
        onMessagesChanged: ({ messages }) => setMessages([...messages]),
      });
      setMessages([...agent.messages]);
      pendingTurn.current = undefined;
    } catch (cause) {
      if (restoreComposer) restoreSubmission();
      setError(cause instanceof Error ? cause : String(cause));
    } finally {
      if (restoreComposer) finishSubmission();
      setBusy(false);
    }
  };

  const resolveToolApproval = async (toolCallId: string, decision: "approve" | "deny") => {
    if (busy || suspended || !agent || !history.ready) return;
    setError(undefined);
    setBusy(true);
    try {
      const toolMessage = buildAgUiToolDecisionMessage(toolCallId, decision);
      agent.addMessage(toolMessage);
      const runId = `run-${crypto.randomUUID()}`;
      setMessages([...agent.messages]);
      onEvent("request", "TOOL_APPROVAL", { endpoint: `/v1/ag-ui/agents/${access.agentId}`, threadId: access.threadId, runId, toolCallId, decision });
      await agent.runAgent({ runId }, {
        onEvent: ({ event }: { event: BaseEvent }) => onEvent("response", event.type, event),
        onMessagesChanged: ({ messages }) => setMessages([...messages]),
      });
      setMessages([...agent.messages]);
    } catch (cause) {
      setError(cause instanceof Error ? cause : String(cause));
    } finally {
      setBusy(false);
    }
  };

  const resultByTool = new Map(messages
    .filter((message): message is Extract<AgUiMessage, { role: "tool" }> => message.role === "tool")
    .map((message) => [message.toolCallId, message]));

  return (
    <div className="agent-preview-conversation" hidden={!active}>
      <ChatMessageList
        className="agent-preview-chat__list"
        viewportClassName="agent-preview-chat__viewport"
        ariaLabel={uiText("AG-UI preview conversation")}
        jumpLabel={uiText("Latest")}
        busy={busy}
      >
        {messages.every((message) => message.role !== "user" && message.role !== "assistant") && (
          <EmptyState
            title={uiText("Test through AG-UI")}
            hint={uiText("The same temporary Session now runs through AG-UI and exposes its lifecycle events below.")}
          />
        )}
        {messages.filter((message) => message.role === "user" || message.role === "assistant").map((message) => {
          const text = agUiMessageText(message);
          const toolCalls = message.role === "assistant" ? (message.toolCalls ?? []) : [];
          return (
            <ChatMessage
              key={message.id}
              role={message.role}
              authorLabel={message.role === "user" ? uiText("You") : displayName}
              actions={message.role === "assistant" && text.trim() ? <CopyButton value={text} label={uiText("Copy response")} copiedLabel={uiText("Response copied")} /> : undefined}
              body={text && (message.role === "assistant" ? (
                <ChatMarkdown
                  body={text}
                  copyCodeLabel={uiText("Copy code")}
                  copiedCodeLabel={uiText("Copied")}
                  copyFailedLabel={uiText("Copy failed")}
                />
              ) : <div style={{ whiteSpace: "pre-wrap" }}>{text}</div>)}
            >
              {toolCalls.map((tool) => {
                const result = resultByTool.get(tool.id);
                return (
                  <section key={tool.id} aria-label={previewToolLabel(tool.function.name, app.locale)} data-tool={tool.function.name}>
                    <ToolCallCard
                      name={tool.function.name}
                      tone={result?.error ? "error" : result ? "done" : "pending"}
                      statusLabel={result?.error
                        ? uiText("error")
                        : result
                          ? uiText("done")
                          : uiText("awaiting result")}
                      input={tool.function.arguments}
                      output={result ? (result.content != null ? agUiMessageText(result) : (result.error ?? null)) : null}
                      defaultOpen={Boolean(result?.error)}
                      labels={{
                        input: uiText("Input"),
                        output: uiText("Result"),
                        inputAriaLabel: uiText("Tool input"),
                        outputAriaLabel: uiText("Tool result"),
                      }}
                    />
                    {!result && !busy && !suspended && agent && history.ready ? (
                      <div className="row" style={{ gap: 6, marginTop: 6 }}>
                        <Button variant="primary" onClick={() => void resolveToolApproval(tool.id, "approve")}>{uiText("Approve")}</Button>
                        <Button variant="ghost" onClick={() => void resolveToolApproval(tool.id, "deny")}>{uiText("Deny")}</Button>
                      </div>
                    ) : null}
                    {result?.error && onConfigure ? <Button variant="secondary" onClick={() => onConfigure("tools")}>{uiText("Review configuration")}</Button> : null}
                  </section>
                );
              })}
            </ChatMessage>
          );
        })}
        {busy && <ChatThinking label={uiText("Agent is working…")} />}
      </ChatMessageList>
      {(agent && history.ready ? <ChatComposer
        className="transcript-composer agent-preview-chat__composer"
        sendMode="enter"
        value={draft}
        onChange={setDraft}
        onSubmit={() => void submit()}
        disabled={suspended}
        onStop={busy ? () => {
          setStopError(undefined);
          void access.interrupt("ag-ui").then(() => agent.abortRun()).catch(cause => setStopError(cause instanceof Error ? cause : String(cause)));
        } : undefined}
        busy={busy}
        ariaLabel={uiText("Message to agent over AG-UI")}
        placeholder={uiText("Give this Agent a concrete task…")}
        sendLabel={uiText(pendingTurn.current ? "Retry original request" : "Send")}
        stopLabel={uiText("Stop generation")}
        hint={uiText(pendingTurn.current && !busy ? "New text stays as a draft; retry sends only the original request." : "Enter to send · Shift+Enter for a new line")}
      /> : !history.error && (
        <InlineNotice tone="info" icon={<RefreshCw />} role="status">
          <span>{uiText("Loading the shared Session history for AG-UI…")}</span>
        </InlineNotice>
      ))}
      {history.error ? <ApiProblemNotice error={history.error} title={uiText("Session history is unavailable")}
        actions={<Button disabled={history.isFetching} onClick={() => void history.refetch()}>{uiText("Retry history read")}</Button>} /> : null}
      {stopError ? <ApiProblemNotice error={stopError} title={uiText("Stop was not confirmed")} /> : null}
      {error && <ApiProblemNotice error={error} icon={<X />} title={uiText("Preview failed")}
        actions={<>{pendingTurn.current ? <Button disabled={busy || suspended} onClick={() => void submit()}>{uiText("Retry original request")}</Button> : null}
          {onConfigure ? <Button variant="secondary" onClick={() => onConfigure()}>{uiText("Review configuration")}</Button> : null}</>}>
        {pendingTurn.current ? uiText("Your original request is kept. Inspect its Session or retry the same request; new text remains a draft.") : null}
      </ApiProblemNotice>}
    </div>
  );
}
