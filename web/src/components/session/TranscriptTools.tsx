// @formal surface requirement=protocol.ui_adapters.stream_projection
// @formal reason: Tool card and admin pipeline presentation helpers consume projected stream state.
import { useState, type ReactNode } from "react";
import { Button } from "@awaken/ui/core";
import {
  ChatApproval,
  ToolCallCard as SharedToolCallCard,
  ToolCallGroup,
  type ToolCallView,
} from "@awaken/ui/ai";
import type { GlassBoxPipelineStage, GlassBoxStageState } from "@awaken/ui/glassbox";
import { RichText as UiText, text as uiText, textForLocale, useTranslationUpdates, type AgentsLocale } from "../../i18n";
import type { ContentBlock, SessionEvent } from "../../lib/api/types";
import { useApp } from "../../lib/app-state";
import { readableMcpToolId } from "../../lib/mcp-tool-id";
import type { CurrentRunRequest } from "../../lib/session-execution-evidence";
import { isToolUseEvent, textOf } from "../../lib/session-log";
import ApiProblemNotice from "../app/ApiProblemNotice";
import { Pill } from "../ui";
import ToolApprovalReviewDetails from "./ToolApprovalReviewDetails";

export const ADMIN_TOOL_LABELS: Readonly<Record<string, string>> = {
  admin_get_platform_capabilities: "Read workspace capabilities",
  admin_draft_agent: "Draft Agent configuration",
  admin_patch_agent: "Update Agent draft",
  admin_validate_agent: "Validate draft",
  admin_draft_environment: "Draft Environment",
  admin_draft_skill: "Prepare Skill proposal",
  admin_preview_deployment: "Preview Deployment schedule",
  admin_explain_console: "Look up Console guide",
};

const ADMIN_PIPELINE_STAGE_META: Readonly<Record<string, { readonly id: string; readonly title: string }>> = {
  admin_get_platform_capabilities: { id: "capabilities", title: "Capabilities" },
  admin_explain_console: { id: "guide", title: "Console guide" },
  admin_draft_agent: { id: "draft", title: "Draft" },
  admin_patch_agent: { id: "draft", title: "Draft" },
  admin_validate_agent: { id: "validate", title: "Validate" },
  admin_draft_environment: { id: "environment", title: "Environment" },
  admin_draft_skill: { id: "skill", title: "Skill proposal" },
  admin_preview_deployment: { id: "deployment", title: "Deployment preview" },
};

export function isAdminToolName(name: string): boolean {
  return Object.prototype.hasOwnProperty.call(ADMIN_TOOL_LABELS, name) || name.startsWith("admin_");
}

export function humanizedToolName(name: string, locale: AgentsLocale): string {
  const label = ADMIN_TOOL_LABELS[name];
  return label ? textForLocale(locale, label) : name;
}

/** Derive compact Glass-Box pipeline stages for an active Assistant run with `admin_*` tools. */
export function projectAdminPipelineStages(
  log: readonly SessionEvent[],
  results: ReadonlyMap<string, SessionEvent>,
  active: boolean,
  locale: AgentsLocale,
): GlassBoxPipelineStage[] {
  if (!active) return [];
  let lastUserIdx = -1;
  for (let i = log.length - 1; i >= 0; i -= 1) {
    if (log[i]?.type === "user.message") {
      lastUserIdx = i;
      break;
    }
  }
  const turnEvents = lastUserIdx >= 0 ? log.slice(lastUserIdx + 1) : log;
  const adminTools = turnEvents.filter(
    (ev) => isToolUseEvent(ev) && "name" in ev && typeof ev.name === "string" && isAdminToolName(ev.name),
  );
  if (adminTools.length === 0) return [];

  const stages: Array<{
    id: string;
    title: string;
    state: GlassBoxStageState;
    engineLabel: string;
    detail: string;
    count: number;
  }> = [];
  const byId = new Map<string, number>();

  for (const ev of adminTools) {
    const name = "name" in ev && typeof ev.name === "string" ? ev.name : "";
    const meta = ADMIN_PIPELINE_STAGE_META[name] ?? { id: name, title: humanizedToolName(name, locale) };
    const result = results.get(ev.id);
    const isError = Boolean(result && "is_error" in result && result.is_error === true);
    const state: GlassBoxStageState = result ? (isError ? "warn" : "done") : "running";
    const existingIdx = byId.get(meta.id);
    if (existingIdx !== undefined) {
      const current = stages[existingIdx]!;
      stages[existingIdx] = {
        ...current,
        state,
        engineLabel: name,
        detail: humanizedToolName(name, locale),
        count: current.count + 1,
      };
    } else {
      byId.set(meta.id, stages.length);
      stages.push({
        id: meta.id,
        title: textForLocale(locale, meta.title),
        state,
        engineLabel: name,
        detail: humanizedToolName(name, locale),
        count: 1,
      });
    }
  }

  if (byId.has("draft") && !byId.has("validate")) {
    stages.push({
      id: "validate",
      title: textForLocale(locale, "Validate"),
      state: "pending",
      engineLabel: "admin_validate_agent",
      detail: humanizedToolName("admin_validate_agent", locale),
      count: 0,
    });
  }

  return stages.map((stage, idx) => ({
    id: stage.id,
    order: idx + 1,
    title: stage.title,
    state: stage.state,
    engineLabel: stage.engineLabel,
    ...(stage.count > 1 ? { metric: `${stage.count}×` } : {}),
    detail: stage.detail,
  }));
}

export function isTransparentTranscriptEvent(ev: SessionEvent): boolean {
  if (isToolUseEvent(ev)) return false;
  switch (ev.type) {
    case "user.message":
    case "agent.message":
    case "session.error":
    case "span.outcome_evaluation_start":
    case "span.outcome_evaluation_end":
    case "agent.thinking":
      return false;
    case "session.status_idle": {
      const sr = ("stop_reason" in ev ? ev.stop_reason : { type: "?" }) as { type: string };
      return sr.type === "end_turn" || sr.type === "requires_action";
    }
    case "session.status_running":
    case "agent.tool_result":
    case "agent.mcp_tool_result":
    default:
      return true;
  }
}

export function toolRegionLabel(name: string, locale: AgentsLocale): string {
  return textForLocale(locale, "Tool {value0}", { values: { value0: name } });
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
  const displayName = mcp?.tool ?? humanizedToolName(name, app.locale);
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
  const tooltipName = mcp ? name : displayName !== name ? name : undefined;
  return (
    <section aria-label={toolRegionLabel(mcp ? `${mcp.tool} · ${mcp.server}` : name, app.locale)} data-tool={name} title={tooltipName}>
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

export type TranscriptRenderEntry =
  | { readonly kind: "event"; readonly ev: SessionEvent }
  | { readonly kind: "admin-group"; readonly events: readonly SessionEvent[] };

/** Partition visible events so consecutive completed/running `admin_*` tool calls
 * (never pending human approval or unconfirmed decisions) collapse into ToolCallGroup. */
export function partitionTranscriptEntries(
  log: readonly SessionEvent[],
  isGroupableAdminTool: (ev: SessionEvent) => boolean,
): TranscriptRenderEntry[] {
  const entries: TranscriptRenderEntry[] = [];
  let adminBuffer: SessionEvent[] = [];
  const flush = () => {
    if (adminBuffer.length === 0) return;
    if (adminBuffer.length === 1) entries.push({ kind: "event", ev: adminBuffer[0]! });
    else entries.push({ kind: "admin-group", events: adminBuffer });
    adminBuffer = [];
  };
  for (const ev of log) {
    if (isTransparentTranscriptEvent(ev)) continue;
    if (isGroupableAdminTool(ev)) {
      adminBuffer.push(ev);
      continue;
    }
    flush();
    entries.push({ kind: "event", ev });
  }
  flush();
  return entries;
}

export function AdminToolGroup({
  group,
  results,
  locale,
  renderToolArtifact,
}: {
  group: readonly SessionEvent[];
  results: ReadonlyMap<string, SessionEvent>;
  locale: AgentsLocale;
  renderToolArtifact?: (tool: SessionEvent, result: SessionEvent | undefined) => ReactNode;
}) {
  useTranslationUpdates();
  const toolNames = group.map((ev) => ("name" in ev && typeof ev.name === "string" ? ev.name : "?"));
  const calls: ToolCallView[] = group.map((ev, index) => {
    const rawName = toolNames[index]!;
    const res = results.get(ev.id);
    const isError = Boolean(res && "is_error" in res && res.is_error === true);
    return {
      id: ev.id,
      name: humanizedToolName(rawName, locale),
      tone: res ? (isError ? "error" : "done") : "running",
      statusLabel: res ? (isError ? uiText("error") : uiText("done")) : uiText("running"),
      input: JSON.stringify("input" in ev ? ev.input : null, null, 2),
      output: res ? textOf("content" in res ? (res.content as ContentBlock[]) : undefined) : null,
    };
  });
  const runningCall = calls.find((c) => c.tone === "running");
  const errorCount = calls.filter((c) => c.tone === "error").length;
  const doneCount = calls.filter((c) => c.tone === "done").length;
  const summaryLabel = runningCall
    ? `${runningCall.name} (${doneCount}/${calls.length})`
    : errorCount > 0
      ? uiText("{value0} Assistant steps · {value1} failed", { values: { value0: calls.length, value1: errorCount } })
      : uiText("Completed {value0} Assistant steps", { values: { value0: calls.length } });
  const artifacts = renderToolArtifact
    ? group
        .map((ev) => {
          const artifact = renderToolArtifact(ev, results.get(ev.id));
          return artifact ? <div key={`artifact-${ev.id}`} className="transcript-inline-artifact">{artifact}</div> : null;
        })
        .filter(Boolean)
    : [];
  return (
    <section
      className="transcript-admin-tool-group"
      aria-label={summaryLabel}
      data-tool-group="admin"
      data-tools={toolNames.join(",")}
    >
      {toolNames.map((rawName, idx) => (
        <span key={`${group[idx]!.id}-meta`} className="sr-only" data-tool={rawName} />
      ))}
      <ToolCallGroup
        calls={calls}
        summaryLabel={summaryLabel}
        labels={{
          input: uiText("Input"),
          output: uiText("Result"),
          inputAriaLabel: uiText("Tool input"),
          outputAriaLabel: uiText("Tool result"),
        }}
      />
      {artifacts}
    </section>
  );
}
