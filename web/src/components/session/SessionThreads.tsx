// @formal surface requirement=session.multiagent.thread_authority
// @formal reason: Thread selection and event reads project existing identities; commands retain their owner.
import { text as uiText, useTranslationUpdates } from "../../i18n";
import ApiProblemNotice from "../app/ApiProblemNotice";
import { Button, InlineNotice } from "@awaken/ui/core";
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { isManagedSessionActiveStatus } from "@awaken/managed-session-projection";
import { Link, useSearchParams } from "react-router";
import type { SessionEvent, SessionThread } from "../../lib/api/types";
import { api } from "../../lib/api/client";
import { useApp } from "../../lib/app-state";
import { statusLabel } from "../../lib/presentation";
import { sessionThreadSearch } from "../../lib/session-view";
import { agentEditorPath } from "../../lib/navigation/paths";
import { mergeCommittedSessionCache } from "../../lib/useSessionLog";
import { JsonInspector, Pill, useConfirm, useToast } from "../ui";
import TraceView from "./TraceView";

function statusTone(status: SessionThread["status"]): "neutral" | "warn" | "agent" {
  return status === "rescheduling" ? "warn" : status === "running" ? "agent" : "neutral";
}
function agentLabel(thread: SessionThread): string {
  return thread.agent.type === "advisor"
    ? thread.agent.model
    : thread.agent.name || ("id" in thread.agent ? thread.agent.id : thread.agent.type);
}

/** Parent and child activity share the same Trace/inspection renderer. A child
 * is read only after its exact identity appears in this Session's roster. */
export default function SessionThreads({
  base,
  workspaceId,
  sessionId,
  agentId,
  assistantAvailable = false,
  log,
  loadError,
  selectedEventId,
}: {
  base: string;
  workspaceId: string;
  sessionId?: string;
  agentId?: string;
  assistantAvailable?: boolean;
  log: SessionEvent[];
  loadError: Error | null;
  selectedEventId?: string;
}) {
  useTranslationUpdates();
  const app = useApp();
  const qc = useQueryClient();
  const confirm = useConfirm();
  const toast = useToast();
  const [search] = useSearchParams();
  const selectedId = search.get("thread") ?? "";
  const threadsKey = ["session-threads", workspaceId, base];
  const threads = useQuery({
    queryKey: threadsKey,
    queryFn: ({ signal }) => api.getAll<SessionThread>(`${base}/threads`, signal),
    refetchInterval: query => query.state.data?.some(thread => isManagedSessionActiveStatus(thread.status)) ? 3_000 : false,
  });
  const roster = threads.data ?? [];
  const primary = roster.find(thread => thread.parent_thread_id == null);
  const children = roster.filter(thread => thread.parent_thread_id != null);
  const selected = roster.find(thread => thread.id === selectedId);
  const childSelected = selected?.parent_thread_id != null;
  const eventsKey = ["session-thread-events", workspaceId, base, selectedId];
  const events = useQuery({
    queryKey: eventsKey,
    enabled: childSelected,
    queryFn: async ({ signal }) => mergeCommittedSessionCache(qc, eventsKey, await api.getAll<SessionEvent>(`${base}/threads/${encodeURIComponent(selectedId)}/events`, signal), "authoritative-history"),
    refetchInterval: isManagedSessionActiveStatus(selected?.status) ? 3_000 : false,
  });
  const stopThread = useMutation({
    mutationFn: (threadId: string) => api.post<SessionThread>(`${base}/threads/${encodeURIComponent(threadId)}/archive`),
    onSuccess: thread => {
      toast.ok(uiText("Stopped {value0}.", { values: { value0: agentLabel(thread) } }));
      void qc.invalidateQueries({ queryKey: threadsKey });
    },
    onError: error => toast.err(error instanceof Error ? error : String(error)),
  });
  const stop = async (thread: SessionThread) => {
    const approved = await confirm({ title: uiText("Stop this child run?"),
      body: uiText("Completed output remains available. This does not stop the parent Session or retry the delegated task."),
      confirmLabel: uiText("Stop child run"), danger: true });
    if (approved) stopThread.mutate(thread.id);
  };

  return <div className="session-threads ui-stack">
    {threads.error instanceof Error ? <ApiProblemNotice error={threads.error} title={uiText("Collaboration runs could not load")}
      actions={<Button onClick={() => void threads.refetch()}>{uiText("Retry")}</Button>} /> : null}
    {threads.isLoading ? <p className="mut">{uiText("Loading collaboration runs…")}</p> : null}
    <nav className="activity-thread-selector" aria-label={uiText("Execution threads")}>
      <Link className="primary-thread-row" aria-current={!selectedId || selectedId === primary?.id ? "page" : undefined}
        to={`?${sessionThreadSearch(search, null)}`}>{uiText("Parent")}{primary ? ` · ${agentLabel(primary)}` : ""}</Link>
      {children.map(thread => <Link key={thread.id} aria-current={selectedId === thread.id ? "page" : undefined}
        to={`?${sessionThreadSearch(search, thread.id)}`}>{agentLabel(thread)} <Pill tone={statusTone(thread.status)}>{statusLabel(thread.status, app.locale)}</Pill></Link>)}
    </nav>
    {!threads.isLoading && !threads.error && !children.length ? <p className="hint">{uiText("No child runs in this Session")}</p> : null}
    {selectedId && !selected && !threads.isLoading && !threads.error ? <InlineNotice tone="warning">{uiText("This child run is not available in this Session. Keep its original identity and refresh the roster.")}
      <Button onClick={() => void threads.refetch()}>{uiText("Retry")}</Button></InlineNotice> : null}
    {childSelected && selected ? <section className="thread-node-child ui-stack" aria-label={agentLabel(selected)}>
      <div className="row" style={{ justifyContent: "space-between" }}><h2>{agentLabel(selected)}</h2>
        {selected.status !== "terminated" && !selected.archived_at ? <Button variant="danger" disabled={stopThread.isPending} onClick={() => void stop(selected)}>{uiText("Stop")}</Button> : null}
      </div>
      <div className="row thread-node-metrics"><Pill tone={statusTone(selected.status)}>{statusLabel(selected.status, app.locale)}</Pill>
        <span>{uiText("Tokens")} {selected.usage?.input_tokens ?? "—"} {uiText("in")} · {selected.usage?.output_tokens ?? "—"} {uiText("out")}</span>
        <span>{uiText("Duration")} {typeof selected.stats?.duration_seconds === "number" ? `${selected.stats.duration_seconds.toFixed(1)}s` : uiText("Not provided")}</span>
        <span>{uiText("Parent")} · {roster.some(thread => thread.id === selected.parent_thread_id)
          ? agentLabel(roster.find(thread => thread.id === selected.parent_thread_id)!) : selected.parent_thread_id}</span>
      </div>
      <details><summary>{uiText("Executed Agent")}</summary>
        <p className="hint">{uiText("This immutable snapshot is pinned to this Session. The links below open the current Agent draft; changes affect only future Sessions after publication.")}</p>
        {selected.agent.type === "agent" ? <Link to={agentEditorPath(workspaceId, selected.agent.id, "instructions")}>{uiText("Open current Agent configuration")}</Link> : null}
        <JsonInspector value={selected.agent} collapsed />
      </details>
      {events.isLoading ? <p className="mut">{uiText("Loading events…")}</p> : (
        <TraceView
          log={events.data ?? []}
          loadError={events.error instanceof Error ? events.error : null}
          selectedEventId={selectedEventId}
          sessionId={sessionId}
          agentId={selected.agent.type === "agent" ? selected.agent.id : agentId}
          workspaceId={workspaceId}
          assistantAvailable={assistantAvailable}
        />
      )}
      {events.error ? <Button onClick={() => void events.refetch()}>{uiText("Retry")}</Button> : null}
    </section> : !selectedId || selectedId === primary?.id ? (
      <TraceView
        log={log}
        loadError={loadError}
        selectedEventId={selectedEventId}
        sessionId={sessionId}
        agentId={agentId}
        workspaceId={workspaceId}
        assistantAvailable={assistantAvailable}
      />
    ) : null}
  </div>;
}
