// @formal surface requirement=protocol.ui_adapters.stream_projection
// @formal reason: Activity grouping, redaction, export, and selection are read projections, not Runtime state.
import { text as uiText, useTranslationUpdates } from "../../i18n";
import ApiProblemNotice from "../app/ApiProblemNotice";
// One activity renderer over committed Session/Thread history. The containing
// surface owns reads and controls; URL selection owns inspection and filters.
import { useEffect, useMemo, useState } from "react";
import { Link, useSearchParams } from "react-router";
import { ArrowLeft, ArrowRight, Braces, Check, Copy, Sparkles } from "@awaken/ui/icons";
import { Button, EventItem, EventList } from "@awaken/ui/core";
import { Drawer, JsonInspector, Pill } from "../ui";
import type { SessionEvent } from "../../lib/api/types";
import { isToolUseEvent, pairToolResults, traceGroups, traceSpans } from "../../lib/session-log";
import type { SpanKind, TraceSpan } from "../../lib/session-log";
import { sessionEventSearch, sessionViewSearch } from "../../lib/session-view";
import { agentEditorPath } from "../../lib/navigation/paths";
import { ASSISTANT_REQUEST_EVENT, wrapConsoleContextMessage } from "../../lib/assistant-events";
import {
  buildTraceDiagnosePrompt,
  enrichToolDiagnostics,
  extractOutcomeEvaluation,
  firstUserMessageText,
  redactForTraceDisplay,
  summarizeModelRequestGroup,
  summarizeTrace,
} from "../../lib/trace-presentation";

const KIND_LABEL: Record<SpanKind, string> = {
  inference: "Agent response", model_request: "Model request", tool: "Tool call",
  tool_result: "Tool result", status: "Status", outcome: "Outcome", other: "Event",
};
function fmtMs(ms: number): string { return ms < 1000 ? `${ms}ms` : `${(ms / 1000).toFixed(2)}s`; }
function fmtCount(value: number): string { return value.toLocaleString(); }
function eventText(event: SessionEvent | undefined): string {
  if (!event) return "";
  if (event.type === "session.error") return event.error.message;
  const outcome = extractOutcomeEvaluation(event);
  if (outcome?.explanation) return outcome.explanation;
  if ("content" in event && Array.isArray(event.content)) {
    return event.content
      .flatMap(block => "text" in block && typeof block.text === "string" ? [block.text] : [])
      .join("\n");
  }
  return "";
}

type TraceFilter = "all" | "errors" | "tools" | "requests" | "outcomes";

function normalizeFilter(value: string | null): TraceFilter {
  return value === "errors" || value === "tools" || value === "requests" || value === "outcomes" ? value : "all";
}

function outcomeTone(result?: string): "ok" | "warn" | "danger" | "neutral" {
  if (result === "satisfied") return "ok";
  if (result === "failed" || result === "max_iterations_reached") return "danger";
  if (result === "needs_revision" || result === "evaluating" || result === "running") return "warn";
  return "neutral";
}

export default function TraceView({
  log,
  loadError,
  selectedEventId,
  sessionId,
  agentId,
  workspaceId,
  assistantAvailable = false,
}: {
  log: SessionEvent[];
  loadError: Error | null;
  selectedEventId?: string;
  sessionId?: string;
  agentId?: string;
  workspaceId?: string;
  assistantAvailable?: boolean;
}) {
  useTranslationUpdates();
  const [search, setSearch] = useSearchParams();
  const [visibleCount, setVisibleCount] = useState(200);
  const [inspectedId, setInspectedId] = useState(selectedEventId);
  const [query, setQuery] = useState("");
  const [expandMode, setExpandMode] = useState<"auto" | "all" | "none">("auto");
  const [copiedId, setCopiedId] = useState<string | null>(null);
  useEffect(() => { if (selectedEventId) setInspectedId(selectedEventId); }, [selectedEventId]);

  const results = useMemo(() => pairToolResults(log), [log]);
  const resultIdToCallId = useMemo(() => {
    const rev = new Map<string, string>();
    for (const [callId, result] of results) rev.set(result.id, callId);
    return rev;
  }, [results]);
  const allSpans = useMemo(() => traceSpans(log, results), [log, results]);
  const spansById = useMemo(() => new Map(allSpans.map(span => [span.id, span])), [allSpans]);
  const groups = useMemo(() => traceGroups(log, allSpans), [log, allSpans]);
  const tools = useMemo(() => enrichToolDiagnostics(log, results), [log, results]);
  const events = useMemo(() => new Map(log.map(event => [event.id, event])), [log]);
  const summary = useMemo(() => summarizeTrace(log, allSpans, tools), [log, allSpans, tools]);
  const firstUserText = useMemo(() => firstUserMessageText(log), [log]);

  const selected = selectedEventId ? events.get(selectedEventId) : undefined;
  const selectedCallId = selected && (isToolUseEvent(selected) ? selected.id : resultIdToCallId.get(selected.id));
  const selectedCall = selectedCallId ? events.get(selectedCallId) : undefined;
  const selectedResult = selectedCallId ? results.get(selectedCallId) : undefined;
  const selectedSpan = selectedEventId ? spansById.get(selectedEventId) : undefined;

  const filter = normalizeFilter(search.get("filter"));
  const setFilter = (nextFilter: TraceFilter) => {
    const next = sessionViewSearch(search, "activity");
    if (nextFilter === "all") next.delete("filter");
    else next.set("filter", nextFilter);
    setSearch(next);
  };

  const normalizedQuery = query.trim().toLowerCase();

  const requestIndexById = useMemo(() => {
    const map = new Map<string, number>();
    let n = 0;
    for (const group of groups) {
      if (group.request) map.set(group.id, ++n);
    }
    return map;
  }, [groups]);

  const filterCounts = useMemo(() => ({
    all: allSpans.length,
    errors: allSpans.filter(span => span.error).length,
    tools: allSpans.filter(span => span.kind === "tool" || span.kind === "tool_result").length,
    requests: allSpans.filter(span => span.kind === "model_request").length,
    outcomes: allSpans.filter(span => span.kind === "outcome").length,
  }), [allSpans]);

  const { matchingGroups, firstVisible, displayedGroups } = useMemo(() => {
    const matchesFilter = (span: TraceSpan) => (
      filter === "errors" ? Boolean(span.error)
        : filter === "tools" ? span.kind === "tool" || span.kind === "tool_result"
          : filter === "requests" ? span.kind === "model_request"
            : filter === "outcomes" ? span.kind === "outcome"
              : true
    );
    const matchesSearch = (span: TraceSpan) => {
      if (!normalizedQuery) return true;
      const event = events.get(span.id);
      const server = event && "mcp_server_name" in event && typeof event.mcp_server_name === "string" ? event.mcp_server_name : "";
      const text = eventText(event);
      return [span.label, span.id, event?.type ?? "", server, text].some(value => value.toLowerCase().includes(normalizedQuery));
    };
    const isVisible = (span: TraceSpan) => span.id === selectedEventId || (matchesFilter(span) && matchesSearch(span));
    const matched = groups
      .map(group => ({ ...group, events: group.events.filter(isVisible) }))
      .filter(group => group.events.length);
    const first = Math.max(0, matched.length - visibleCount);
    const focusId = selectedEventId ?? inspectedId;
    const displayed = matched.filter((group, index) => index >= first || group.events.some(event => event.id === focusId));
    return { matchingGroups: matched, firstVisible: first, displayedGroups: displayed };
  }, [groups, filter, normalizedQuery, events, selectedEventId, inspectedId, visibleCount]);
  const visibleSpans = useMemo(() => displayedGroups.flatMap(group => group.events), [displayedGroups]);
  const selectedIndex = selectedEventId ? visibleSpans.findIndex(span => span.id === selectedEventId) : -1;
  const prevSpan = selectedIndex > 0 ? visibleSpans[selectedIndex - 1] : undefined;
  const nextSpan = selectedIndex >= 0 && selectedIndex < visibleSpans.length - 1 ? visibleSpans[selectedIndex + 1] : undefined;

  useEffect(() => {
    if (!selectedEventId) return;
    document.getElementById(`event-${selectedEventId}`)?.scrollIntoView({ block: "center" });
  }, [selectedEventId, log.length]);

  const diagnoseWithAssistant = (focused?: SessionEvent) => {
    const errorSummaries = allSpans
      .filter(span => span.error)
      .map(span => {
        const ev = events.get(span.id);
        const pairedCallId = ev ? resultIdToCallId.get(ev.id) : undefined;
        const pairedCall = pairedCallId ? events.get(pairedCallId) : undefined;
        const callName = pairedCall && "name" in pairedCall && typeof pairedCall.name === "string" ? pairedCall.name : undefined;
        const text = eventText(ev);
        return `${callName ?? span.label} (${ev?.type ?? span.kind}): ${text || span.id}`;
      });
    const focusedLabel = focused
      ? (selectedCall && "name" in selectedCall && typeof selectedCall.name === "string"
        ? selectedCall.name
        : focused.type)
      : undefined;
    const visibleText = focusedLabel
      ? uiText("Diagnose event {value0} in this Session Trace.", { values: { value0: focusedLabel } })
      : sessionId
        ? uiText("Diagnose errors in Session {value0}.", { values: { value0: sessionId } })
        : uiText("Diagnose errors in this Session Trace.");
    const machineContext = buildTraceDiagnosePrompt({
      sessionId,
      agentId,
      selectedEvent: focused,
      selectedCall: focused ? selectedCall : undefined,
      selectedResult: focused ? selectedResult : undefined,
      errorSummaries,
    });
    window.dispatchEvent(new CustomEvent(ASSISTANT_REQUEST_EVENT, {
      detail: {
        requestId: `trace-diagnose-${focused?.id ?? sessionId ?? "session"}-${Date.now()}`,
        message: wrapConsoleContextMessage(visibleText, machineContext),
      },
    }));
  };

  const exportTrace = () => {
    const payload = {
      session_id: sessionId ?? null,
      agent_id: agentId ?? null,
      exported_at: new Date().toISOString(),
      summary,
      events: log.map(event => redactForTraceDisplay(event)),
    };
    const blob = new Blob([JSON.stringify(payload, null, 2)], { type: "application/json" });
    const url = URL.createObjectURL(blob);
    const link = document.createElement("a");
    link.href = url;
    link.download = `trace-${(sessionId || "session").replace(/[^a-zA-Z0-9_-]/g, "_")}.json`;
    link.click();
    URL.revokeObjectURL(url);
  };

  const copySelectedJson = () => {
    if (!selected || typeof navigator === "undefined" || !navigator.clipboard) return;
    const text = JSON.stringify(redactForTraceDisplay(selected), null, 2);
    void navigator.clipboard.writeText(text).then(() => {
      setCopiedId(selected.id);
      window.setTimeout(() => setCopiedId(current => (current === selected.id ? null : current)), 1500);
    }, () => undefined);
  };

  if (loadError) return <ApiProblemNotice error={loadError} />;

  const renderEvent = (span: TraceSpan) => {
    const event = events.get(span.id);
    const text = eventText(event);
    const outcome = extractOutcomeEvaluation(event);
    const platformLabel = span.kind !== "tool" && span.kind !== "tool_result";
    const barPct = span.kind === "tool" && span.durationMs != null && summary.maxToolDurationMs && summary.maxToolDurationMs > 0
      ? Math.max(4, Math.round((span.durationMs / summary.maxToolDurationMs) * 100))
      : undefined;
    return <EventItem key={span.id} id={`event-${span.id}`}
      className={`trace-event${selectedEventId === span.id ? " trace-event-selected" : ""}`}
      title={platformLabel ? uiText(span.label) : span.label}
      metadata={<span className="row" style={{ gap: 6 }}>
        <Pill tone={span.error ? "danger" : span.kind === "inference" || span.kind === "model_request" ? "agent" : span.kind === "outcome" ? outcomeTone(outcome?.result) : "neutral"}>
          {uiText(KIND_LABEL[span.kind])}
        </Pill>
        {outcome?.result ? <Pill tone={outcomeTone(outcome.result)}>{outcome.result.replaceAll("_", " ")}</Pill> : null}
        {outcome?.iteration ? <span className="mut" style={{ fontSize: 11 }}>{uiText("Iteration {value0}", { values: { value0: outcome.iteration } })}</span> : null}
      </span>}
      timestamp={span.durationMs != null ? <span className="trace-duration-cell" title={uiText("Call to result, including approval wait")}>
        {barPct != null ? <span className="trace-duration-bar" aria-hidden="true"><span className={span.error ? "trace-duration-bar__fill is-error" : "trace-duration-bar__fill"} style={{ width: `${barPct}%` }} /></span> : null}
        <span className="mono">{fmtMs(span.durationMs)}</span>
      </span>
        : span.elapsedSincePreviousMs != null ? <span className="mono mut" title={uiText("Time since previous event")}>+{fmtMs(span.elapsedSincePreviousMs)}</span> : undefined}
      actions={<Link className="trace-event-link" to={`?${sessionEventSearch(search, span.id)}`}
        aria-label={uiText("Link to event {value0}", { values: { value0: span.id } })}>{uiText("Inspect")}</Link>}>
      {text ? <p className="trace-excerpt" dir="auto">{(() => { const safe = redactForTraceDisplay(text); return safe.length > 220 ? `${safe.slice(0, 220)}…` : safe; })()}</p> : null}
      {outcome?.usage ? <span className="mut mono" style={{ fontSize: 11 }}>
        {uiText("Tokens")} {fmtCount(outcome.usage.inputTokens)} → {fmtCount(outcome.usage.outputTokens)}
      </span> : null}
    </EventItem>;
  };

  const hasRequests = requestIndexById.size > 0;
  const filterOptions: Array<{ key: TraceFilter; label: string; count: number }> = [
    { key: "all", label: uiText("All activity"), count: filterCounts.all },
    { key: "errors", label: uiText("Errors"), count: filterCounts.errors },
    { key: "tools", label: uiText("Tool calls"), count: filterCounts.tools },
    { key: "requests", label: uiText("Model requests"), count: filterCounts.requests },
    ...(filterCounts.outcomes > 0 ? [{ key: "outcomes" as const, label: uiText("Outcomes"), count: filterCounts.outcomes }] : []),
  ];

  return <div className="trace ui-stack">
    {log.length > 0 ? (
      <div className="trace-kpi-strip" aria-label={uiText("Trace overview")}>
        <button type="button" className="trace-kpi-cell" onClick={() => setFilter("requests")}>
          <span className="trace-kpi-cell__label">{uiText("Model requests")}</span>
          <strong className="mono">{fmtCount(summary.modelRequests)}</strong>
          <span className="mut">
            {summary.compactions > 0
              ? uiText("{value0} compacted", { values: { value0: summary.compactions } })
              : uiText("{value0} events", { values: { value0: summary.totalEvents } })}
          </span>
        </button>
        <button type="button" className="trace-kpi-cell" onClick={() => setFilter("tools")}>
          <span className="trace-kpi-cell__label">{uiText("Tool calls")}</span>
          <strong className="mono">{fmtCount(summary.toolCalls)}</strong>
          <span className={summary.toolFailures > 0 ? "err" : "mut"}>
            {uiText("{value0} failed · {value1} pending", { values: { value0: summary.toolFailures, value1: summary.toolPending } })}
          </span>
        </button>
        <div className="trace-kpi-cell">
          <span className="trace-kpi-cell__label">{uiText("Tokens")}</span>
          <strong className="mono">
            {summary.usage ? `${fmtCount(summary.usage.inputTokens)} → ${fmtCount(summary.usage.outputTokens)}` : uiText("Not provided")}
          </strong>
          <span className="mut">
            {summary.usage && summary.usage.cacheReadTokens > 0
              ? uiText("{value0} cached", { values: { value0: fmtCount(summary.usage.cacheReadTokens) } })
              : summary.usage
                ? uiText("{value0} total", { values: { value0: fmtCount(summary.usage.inputTokens + summary.usage.outputTokens) } })
                : uiText("Usage not reported")}
          </span>
        </div>
        <button type="button" className="trace-kpi-cell" onClick={() => setFilter(summary.errorCount > 0 ? "errors" : summary.outcomeCount > 0 ? "outcomes" : "all")}>
          <span className="trace-kpi-cell__label">{uiText("Errors")}</span>
          <strong className={summary.errorCount > 0 ? "mono err" : "mono"}>{fmtCount(summary.errorCount)}</strong>
          <span className="mut">
            {summary.latestOutcomeResult
              ? `${uiText("Outcome")}: ${summary.latestOutcomeResult.replaceAll("_", " ")}`
              : summary.errorCount > 0 ? uiText("Click to filter errors") : uiText("No errors recorded")}
          </span>
        </button>
      </div>
    ) : null}

    <div className="trace-toolbar">
      <div className="trace-filter-pills" role="group" aria-label={uiText("Show activity")}>
        {filterOptions.map(option => (
          <button
            key={option.key}
            type="button"
            className="trace-filter-pill"
            data-active={filter === option.key || undefined}
            aria-pressed={filter === option.key}
            onClick={() => setFilter(option.key)}
          >
            <span>{option.label}</span>
            <span className="mono trace-filter-pill__count">{option.count}</span>
          </button>
        ))}
      </div>
      <div className="trace-toolbar__right">
        <input
          type="search"
          className="ui-input trace-search-input"
          value={query}
          onChange={(event) => setQuery(event.target.value)}
          placeholder={uiText("Search tools, events, or text…")}
          aria-label={uiText("Search trace")}
        />
        {hasRequests ? (
          <Button
            type="button"
            variant="ghost"
            onClick={() => setExpandMode(current => (current === "all" ? "none" : "all"))}
          >
            {expandMode === "all" ? uiText("Collapse all") : uiText("Expand all")}
          </Button>
        ) : null}
        {assistantAvailable && summary.errorCount > 0 ? (
          <Button type="button" variant="secondary" onClick={() => diagnoseWithAssistant()}>
            <Sparkles /> {uiText("Diagnose with Assistant")}
          </Button>
        ) : null}
        {log.length > 0 ? (
          <Button type="button" variant="ghost" onClick={exportTrace}>
            <Braces /> {uiText("Export JSON")}
          </Button>
        ) : null}
        {workspaceId && agentId && firstUserText ? (
          <Link
            className="ui-button"
            data-variant="ghost"
            to={agentEditorPath(workspaceId, agentId, "instructions", { view: "test" })}
          >
            {uiText("Try in Agent editor")} <ArrowRight />
          </Link>
        ) : null}
      </div>
    </div>

    {tools.length > 0 ? (
      <details className="trace-tool-summary" open={summary.toolFailures > 0 || undefined}>
        <summary>{uiText("Tool diagnostics")} <span className="mut">({tools.length})</span></summary>
        <p className="hint">{uiText("Call to result, including approval wait")}</p>
        <div className="trace-tool-table-wrap">
          <table className="ui-data-grid__table trace-tool-table">
            <thead>
              <tr>
                <th>{uiText("Tool")}</th>
                <th>{uiText("Calls")}</th>
                <th>{uiText("Failed")}</th>
                <th>{uiText("Pending")}</th>
                <th>{uiText("Median")}</th>
                <th>{uiText("Total")}</th>
              </tr>
            </thead>
            <tbody>
              {tools.map(tool => {
                const targetId = tool.targetEventId;
                const pending = Math.max(0, tool.calls - tool.completed);
                return (
                  <tr key={tool.key}>
                    <td>
                      {targetId ? (
                        <Link to={`?${sessionEventSearch(search, targetId)}`}>
                          <code>{tool.server ? `${tool.server} · ` : ""}{tool.name}</code>
                        </Link>
                      ) : (
                        <code>{tool.server ? `${tool.server} · ` : ""}{tool.name}</code>
                      )}
                    </td>
                    <td className="mono">{tool.calls}</td>
                    <td className={tool.failures > 0 ? "mono err" : "mono mut"}>{tool.failures}</td>
                    <td className={pending > 0 ? "mono" : "mono mut"}>{pending}</td>
                    <td className="mono mut">{tool.medianDurationMs == null ? uiText("Not provided") : fmtMs(tool.medianDurationMs)}</td>
                    <td className="mono">
                      {tool.totalDurationMs == null ? (
                        <span className="mut">{uiText("Not provided")}</span>
                      ) : (
                        <span className="trace-duration-cell">
                          {tool.sharePct != null ? (
                            <span className="trace-duration-bar" aria-hidden="true">
                              <span className={tool.failures > 0 ? "trace-duration-bar__fill is-error" : "trace-duration-bar__fill"} style={{ width: `${Math.max(4, tool.sharePct)}%` }} />
                            </span>
                          ) : null}
                          <span>{fmtMs(tool.totalDurationMs)}</span>
                        </span>
                      )}
                    </td>
                  </tr>
                );
              })}
            </tbody>
          </table>
        </div>
      </details>
    ) : null}

    {groups.length === 0 ? <span className="mut">{uiText("No spans yet.")}</span> : null}
    {groups.length > 0 && !matchingGroups.length ? <p className="mut">{uiText("No matching activity.")}</p> : null}
    {firstVisible > 0 ? <div className="row"><Button onClick={() => setVisibleCount(count => count + 200)}>{uiText("Show earlier activity")}</Button>
      <span className="hint">{uiText("Showing {value0} of {value1} activity groups.", { values: { value0: displayedGroups.length, value1: matchingGroups.length } })}</span></div> : null}

    {displayedGroups.map(group => {
      const rows = group.events;
      if (!group.request) return <EventList key={group.id} density="compact">{rows.map(renderEvent)}</EventList>;
      const reqSummary = summarizeModelRequestGroup(rows, events, requestIndexById.get(group.id) ?? 1);
      const isOpen = expandMode === "all"
        ? true
        : expandMode === "none"
          ? rows.some(row => row.id === selectedEventId)
          : rows.some(row => row.error || row.id === selectedEventId);
      return <details className="trace-request" key={`${group.id}:${expandMode}`} open={isOpen}>
        <summary className="trace-request__summary">
          <span>{uiText("Model request")} #{reqSummary.index}</span>
          {reqSummary.isError ? <Pill tone="danger">{uiText("Error")}</Pill> : null}
          {reqSummary.usage ? (
            <span className="mono mut">
              {fmtCount(reqSummary.usage.inputTokens)} → {fmtCount(reqSummary.usage.outputTokens)} {uiText("tokens")}
              {reqSummary.usage.cacheReadTokens > 0 ? ` · ${uiText("{value0} cached", { values: { value0: fmtCount(reqSummary.usage.cacheReadTokens) } })}` : ""}
            </span>
          ) : null}
          <span className="mut">{uiText("Timing not recorded")}</span>
          {reqSummary.toolCalls > 0 ? (
            <span className="mut">
              {uiText("{value0} tool call(s)", { values: { value0: reqSummary.toolCalls } })}
              {reqSummary.toolErrors > 0 ? ` · ${uiText("{value0} failed", { values: { value0: reqSummary.toolErrors } })}` : ""}
            </span>
          ) : null}
        </summary>
        <EventList density="compact">{rows.map(renderEvent)}</EventList>
      </details>;
    })}

    {selectedEventId ? <Drawer title={uiText(selected ? "Event details" : "Event unavailable")} onClose={() => setSearch(sessionEventSearch(search, null))}>
      {selected ? <div className="ui-stack">
        <div className="row trace-drawer-actions">
          <div className="row" style={{ gap: 6 }}>
            <Button
              type="button"
              variant="ghost"
              disabled={!prevSpan}
              onClick={() => prevSpan && setSearch(sessionEventSearch(search, prevSpan.id))}
            >
              <ArrowLeft /> {uiText("Previous")}
            </Button>
            {selectedIndex >= 0 ? <span className="mut mono" style={{ fontSize: 12 }}>{selectedIndex + 1} / {visibleSpans.length}</span> : null}
            <Button
              type="button"
              variant="ghost"
              disabled={!nextSpan}
              onClick={() => nextSpan && setSearch(sessionEventSearch(search, nextSpan.id))}
            >
              {uiText("Next")} <ArrowRight />
            </Button>
          </div>
          <div className="row" style={{ gap: 6 }}>
            <Button type="button" variant="ghost" onClick={copySelectedJson}>
              {copiedId === selected.id ? <Check /> : <Copy />} {copiedId === selected.id ? uiText("Copied") : uiText("Copy JSON")}
            </Button>
            {assistantAvailable ? (
              <Button type="button" variant="secondary" onClick={() => diagnoseWithAssistant(selected)}>
                <Sparkles /> {uiText("Diagnose with Assistant")}
              </Button>
            ) : null}
          </div>
        </div>
        {selectedCall && "name" in selectedCall ? <h3 className="trace-detail-text" dir="auto">{selectedCall.name}</h3> : null}
        {selectedCall?.type === "agent.mcp_tool_use" ? <span className="hint" dir="auto">MCP · {selectedCall.mcp_server_name}</span> : null}
        <strong>{selected.type}</strong>
        <code dir="ltr">{selected.id}</code>
        {selected.processed_at ? <span className="mut mono" style={{ fontSize: 12 }}>{selected.processed_at}</span> : null}
        {selectedSpan?.durationMs != null ? (
          <span className="mut mono" style={{ fontSize: 12 }}>
            {uiText("Duration")}: {fmtMs(selectedSpan.durationMs)}
            {selectedCall?.processed_at && selectedResult?.processed_at ? ` (${selectedCall.processed_at} → ${selectedResult.processed_at})` : ""}
          </span>
        ) : null}
        {eventText(selected) ? <p className="trace-detail-text" dir="auto">{redactForTraceDisplay(eventText(selected))}</p> : null}
        {selectedCall && "input" in selectedCall ? <section><h3>{uiText("Input")}</h3><JsonInspector value={redactForTraceDisplay(selectedCall.input)} /></section> : null}
        {selectedResult ? <section><h3>{uiText("Result")}</h3><p className="trace-detail-text">{redactForTraceDisplay(eventText(selectedResult))}</p><JsonInspector value={redactForTraceDisplay(selectedResult)} collapsed /></section> : null}
        <JsonInspector value={redactForTraceDisplay(selected)} collapsed />
      </div> : <p>{uiText("This event is not available in the recorded history. Keep the original link and retry the read.")}</p>}
    </Drawer> : null}
  </div>;
}
