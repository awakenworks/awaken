// @formal surface requirement=protocol.ui_adapters.stream_projection
// @formal reason: Activity grouping and selection are read projections, not Runtime state.
import { text as uiText, useTranslationUpdates } from "../../i18n";
import ApiProblemNotice from "../app/ApiProblemNotice";
// One activity renderer over committed Session/Thread history. The containing
// surface owns reads and controls; URL selection owns inspection and filters.
import { useEffect, useMemo, useState } from "react";
import { Link, useSearchParams } from "react-router";
import { Button, EventItem, EventList, SelectField } from "@awaken/ui";
import { Drawer, JsonInspector, Pill } from "../ui";
import type { SessionEvent } from "../../lib/api/types";
import { isToolUseEvent, pairToolResults, toolDiagnostics, toolIdentity, traceGroups } from "../../lib/session-log";
import type { SpanKind, TraceSpan } from "../../lib/session-log";
import { sessionEventSearch, sessionViewSearch } from "../../lib/session-view";

const KIND_LABEL: Record<SpanKind, string> = {
  inference: "Agent response", model_request: "Model request", tool: "Tool call",
  tool_result: "Tool result", status: "Status", outcome: "Outcome", other: "Event",
};
function fmtMs(ms: number): string { return ms < 1000 ? `${ms}ms` : `${(ms / 1000).toFixed(2)}s`; }
function eventText(event: SessionEvent | undefined): string {
  if (!event) return "";
  if (event.type === "session.error") return event.error.message;
  if ("content" in event && Array.isArray(event.content)) return event.content.flatMap(block => "text" in block && typeof block.text === "string" ? [block.text] : []).join("\n");
  return "";
}

export default function TraceView({ log, loadError, selectedEventId }: {
  log: SessionEvent[]; loadError: Error | null; selectedEventId?: string;
}) {
  useTranslationUpdates();
  const [search, setSearch] = useSearchParams();
  const [visibleCount, setVisibleCount] = useState(200);
  const [inspectedId, setInspectedId] = useState(selectedEventId);
  useEffect(() => { if (selectedEventId) setInspectedId(selectedEventId); }, [selectedEventId]);
  const groups = useMemo(() => traceGroups(log), [log]);
  const tools = useMemo(() => toolDiagnostics(log), [log]);
  const results = useMemo(() => pairToolResults(log), [log]);
  const events = useMemo(() => new Map(log.map(event => [event.id, event])), [log]);
  const selected = selectedEventId ? events.get(selectedEventId) : undefined;
  const selectedCallId = selected && (isToolUseEvent(selected) ? selected.id : [...results].find(([, result]) => result.id === selected.id)?.[0]);
  const selectedCall = selectedCallId ? events.get(selectedCallId) : undefined;
  const selectedResult = selectedCallId ? results.get(selectedCallId) : undefined;
  const filter = search.get("filter") ?? "all";
  const visible = (span: TraceSpan) => span.id === selectedEventId || (filter === "errors" ? span.error
    : filter === "tools" ? span.kind === "tool" || span.kind === "tool_result"
      : filter === "requests" ? span.kind === "model_request" : true);
  const matchingGroups = groups.map(group => ({ ...group, events: group.events.filter(visible) })).filter(group => group.events.length);
  const firstVisible = Math.max(0, matchingGroups.length - visibleCount);
  const displayedGroups = matchingGroups.filter((group, index) => index >= firstVisible || group.events.some(event => event.id === (selectedEventId ?? inspectedId)));

  useEffect(() => {
    if (!selectedEventId) return;
    document.getElementById(`event-${selectedEventId}`)?.scrollIntoView({ block: "center" });
  }, [selectedEventId, log.length]);

  if (loadError) return <ApiProblemNotice error={loadError} />;
  const renderEvent = (span: TraceSpan) => {
    const event = events.get(span.id);
    const text = eventText(event);
    const platformLabel = span.kind !== "tool" && span.kind !== "tool_result";
    return <EventItem key={span.id} id={`event-${span.id}`}
      className={`trace-event${selectedEventId === span.id ? " trace-event-selected" : ""}`}
      title={platformLabel ? uiText(span.label) : span.label}
      metadata={<Pill tone={span.error ? "danger" : span.kind === "inference" || span.kind === "model_request" ? "agent" : "neutral"}>{uiText(KIND_LABEL[span.kind])}</Pill>}
      timestamp={span.durationMs != null ? <span className="mono" title={uiText("Call to result, including approval wait")}>{fmtMs(span.durationMs)}</span>
        : span.elapsedSincePreviousMs != null ? <span className="mono mut" title={uiText("Time since previous event")}>+{fmtMs(span.elapsedSincePreviousMs)}</span> : undefined}
      actions={<Link className="trace-event-link" to={`?${sessionEventSearch(search, span.id)}`}
        aria-label={uiText("Link to event {value0}", { values: { value0: span.id } })}>{uiText("Inspect")}</Link>}>
      {text ? <p className="trace-excerpt" dir="auto">{text.length > 220 ? `${text.slice(0, 220)}…` : text}</p> : null}
    </EventItem>;
  };
  return <div className="trace ui-stack">
    <SelectField label={uiText("Show activity")} value={["all", "errors", "tools", "requests"].includes(filter) ? filter : "all"}
      onChange={event => { const next = sessionViewSearch(search, "activity"); if (event.target.value === "all") next.delete("filter"); else next.set("filter", event.target.value); setSearch(next); }}>
      <option value="all">{uiText("All activity")}</option><option value="errors">{uiText("Errors")}</option>
      <option value="tools">{uiText("Tool calls")}</option><option value="requests">{uiText("Model requests")}</option>
    </SelectField>
    {tools.length > 0 ? <details className="trace-tool-summary"><summary>{uiText("Tool diagnostics")}</summary>
      <p className="hint">{uiText("Call to result, including approval wait")}</p>
      <ul className="trace-tool-list">{tools.map(tool => {
        const matching = log.filter(event => toolIdentity(event) === tool.key);
        const target = matching.find(event => { const result = results.get(event.id); return result && "is_error" in result && result.is_error; }) ?? matching.at(-1)!;
        return <li key={tool.key}><Link to={`?${sessionEventSearch(search, target.id)}`}><code>{tool.server ? `${tool.server} · ` : ""}{tool.name}</code></Link>
          <span>{uiText("{value0} calls · {value1} failed · {value2} pending", { values: { value0: tool.calls, value1: tool.failures, value2: tool.calls - tool.completed } })}</span>
          <span>{uiText("Median")} {tool.medianDurationMs == null ? uiText("Not provided") : fmtMs(tool.medianDurationMs)}</span></li>;
      })}</ul>
    </details> : null}
    {groups.length === 0 ? <span className="mut">{uiText("No spans yet.")}</span> : null}
    {groups.length > 0 && !matchingGroups.length ? <p className="mut">{uiText("No matching activity.")}</p> : null}
    {firstVisible > 0 ? <div className="row"><Button onClick={() => setVisibleCount(count => count + 200)}>{uiText("Show earlier activity")}</Button>
      <span className="hint">{uiText("Showing {value0} of {value1} activity groups.", { values: { value0: displayedGroups.length, value1: matchingGroups.length } })}</span></div> : null}
    {displayedGroups.map(group => {
      const rows = group.events;
      return group.request ? <details className="trace-request" key={group.id} open={rows.some(row => row.error || row.id === selectedEventId)}>
        <summary>{uiText("Model request")} <span className="mut">{uiText("Timing not recorded")}</span></summary>
        <EventList density="compact">{rows.map(renderEvent)}</EventList>
      </details> : <EventList key={group.id} density="compact">{rows.map(renderEvent)}</EventList>;
    })}
    {selectedEventId ? <Drawer title={uiText(selected ? "Event details" : "Event unavailable")} onClose={() => setSearch(sessionEventSearch(search, null))}>
      {selected ? <div className="ui-stack">
        {selectedCall && "name" in selectedCall ? <h3 className="trace-detail-text" dir="auto">{selectedCall.name}</h3> : null}
        {selectedCall?.type === "agent.mcp_tool_use" ? <span className="hint" dir="auto">MCP · {selectedCall.mcp_server_name}</span> : null}
        <strong>{selected.type}</strong><code dir="ltr">{selected.id}</code>
        {eventText(selected) ? <p className="trace-detail-text" dir="auto">{eventText(selected)}</p> : null}
        {selectedCall && "input" in selectedCall ? <section><h3>{uiText("Input")}</h3><JsonInspector value={selectedCall.input} /></section> : null}
        {selectedResult ? <section><h3>{uiText("Result")}</h3><p className="trace-detail-text">{eventText(selectedResult)}</p><JsonInspector value={selectedResult} collapsed /></section> : null}
        <JsonInspector value={selected} collapsed />
      </div> : <p>{uiText("This event is not available in the recorded history. Keep the original link and retry the read.")}</p>}
    </Drawer> : null}
  </div>;
}
