// @formal surface requirement=protocol.ui_adapters.stream_projection
// @formal reason: Pure presentation grouping of consecutive completed read-only tool calls in Transcript.
import type { ToolCallView } from "@awaken/ui/ai";
import { stripBoundedContextBlock } from "@awaken/ui/pure";
import { textForLocale, type AgentsLocale } from "../../i18n";
import { CONSOLE_CONTEXT_END } from "../../lib/assistant-events";
import type { ContentBlock, SessionEvent } from "../../lib/api/types";
import { readableMcpToolId } from "../../lib/mcp-tool-id";
import { isToolUseEvent, textOf } from "../../lib/session-log";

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
 * contextual surface hides generated leading context lines and bounded
 * `<console-context>...</console-context>` blocks. */
export function operatorMessageText(text: string, contextual: boolean): string {
  if (!contextual) return text;
  const withoutLegacy = text.replace(/^\[Console context: [^\r\n]*\]\r?\n/, "");
  return stripBoundedContextBlock(withoutLegacy, "<console-context>", CONSOLE_CONTEXT_END);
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

export type TranscriptEntry =
  | { readonly kind: "event"; readonly event: SessionEvent }
  | { readonly kind: "tool_group"; readonly id: string; readonly events: readonly SessionEvent[] };

function isSilentInterleavedEvent(event: SessionEvent): boolean {
  return (
    event.type === "agent.tool_result"
    || event.type === "agent.mcp_tool_result"
    || event.type === "session.status_running"
    || event.type === "span.model_request_start"
    || event.type === "span.model_request_end"
  );
}

/**
 * Group consecutive completed, non-error, non-pending tool calls (>= 2) so
 * long read/search chains stay compact while active, pending-approval, and
 * failed calls always remain standalone and immediately inspectable.
 */
export function groupTranscriptLog(
  log: readonly SessionEvent[],
  results: ReadonlyMap<string, SessionEvent>,
  pendingIds: ReadonlySet<string>,
  unknownToolUseId?: string,
): TranscriptEntry[] {
  const entries: TranscriptEntry[] = [];
  let completedRun: SessionEvent[] = [];

  const flushRun = () => {
    if (completedRun.length === 0) return;
    if (completedRun.length === 1) {
      entries.push({ kind: "event", event: completedRun[0]! });
    } else {
      entries.push({
        kind: "tool_group",
        id: `tool-group:${completedRun[0]!.id}`,
        events: completedRun,
      });
    }
    completedRun = [];
  };

  for (const event of log) {
    if (isToolUseEvent(event)) {
      const result = results.get(event.id);
      const isError = Boolean(result && "is_error" in result && result.is_error === true);
      const isPending = pendingIds.has(event.id) || unknownToolUseId === event.id;
      const isCompletedCleanly = Boolean(result) && !isError && !isPending;
      if (isCompletedCleanly) {
        completedRun.push(event);
      } else {
        flushRun();
        entries.push({ kind: "event", event });
      }
      continue;
    }

    if (isSilentInterleavedEvent(event)) {
      continue;
    }

    flushRun();
    entries.push({ kind: "event", event });
  }

  flushRun();
  return entries;
}

export function toolDisplayName(event: SessionEvent): string {
  const name = "name" in event && typeof event.name === "string" ? event.name : "?";
  if (event.type !== "agent.mcp_tool_use") return name;
  const decoded = readableMcpToolId(name);
  if (event.mcp_server_name) {
    return decoded?.server === event.mcp_server_name ? decoded.tool : name;
  }
  return decoded?.tool ?? name;
}

export function buildToolGroupViews(
  events: readonly SessionEvent[],
  results: ReadonlyMap<string, SessionEvent>,
  doneLabel: string,
): { readonly calls: ToolCallView[]; readonly previewNames: string } {
  const seenNames: string[] = [];
  const calls: ToolCallView[] = events.map((event) => {
    const name = toolDisplayName(event);
    if (!seenNames.includes(name)) seenNames.push(name);
    const result = results.get(event.id);
    return {
      id: event.id,
      name,
      tone: "done",
      statusLabel: doneLabel,
      input: JSON.stringify("input" in event ? event.input : null, null, 2),
      output: result ? textOf("content" in result ? (result.content as ContentBlock[]) : undefined) : null,
    };
  });
  const head = seenNames.slice(0, 3).join(", ");
  const previewNames = seenNames.length > 3 ? `${head} +${seenNames.length - 3}` : head;
  return { calls, previewNames };
}
