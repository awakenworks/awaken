// @formal surface requirement=product.dream.dream_job
// @formal reason: Dream detail routes and lifecycle actions are browser projections of the durable job.
import { agentEditorPath, memoryReturnPath, memoryStorePath } from "../lib/navigation/paths";
import { text as uiText, useTranslationUpdates } from "../i18n";
import ApiProblemNotice from "../components/app/ApiProblemNotice";
import { ArrowLeft, ArrowRight, Plus, Settings } from "@awaken/ui/icons";
import { Button, Card, InlineNotice } from "@awaken/ui/core";
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { useNavigate, useParams, useSearchParams } from "react-router";
import DreamCreateModal from "../components/memory/DreamCreateModal";
import { DreamStatusPill } from "../components/memory/DreamList";
import { EmptyState, Modal, Pill, TechnicalId, useConfirm, useToast } from "../components/ui";
import { api, memoryEntriesQuery, ws } from "../lib/api/client";
import type { AgentConfigList, Dream } from "../lib/api/types";
import { dreamMemoryStoreId, dreamSessionIds, isDreamTerminal } from "../lib/dreams";
import { useApp } from "../lib/app-state";
import { formatNumber } from "../lib/format";
import { authoredAgents } from "../lib/visible-agents";
import { useState } from "react";
import { dateTimeLabel, entityDisplayName, identifierLabel } from "../lib/presentation";

function tokenTotal(dream: Dream): number {
  return dream.usage.input_tokens + dream.usage.output_tokens + dream.usage.cache_creation_input_tokens + dream.usage.cache_read_input_tokens;
}

export default function DreamDetailSurface() {
  const { dreamId = "" } = useParams();
  return <DreamDetailWorkspace key={ws(`/v1/dreams/${encodeURIComponent(dreamId)}`)} />;
}

function DreamDetailWorkspace() {
  useTranslationUpdates();
  const app = useApp();
  const nav = useNavigate();
  const qc = useQueryClient();
  const toast = useToast();
  const confirm = useConfirm();
  const { ws: wsId = "default", dreamId = "" } = useParams();
  const [memoryContext] = useSearchParams();
  const [useOutput, setUseOutput] = useState(false);
  const [repeat, setRepeat] = useState(false);
  const dream = useQuery({
    queryKey: ["dream", wsId, dreamId],
    queryFn: () => api.get<Dream>(ws(`/v1/dreams/${dreamId}`)),
    refetchInterval: (query) => ["pending", "running"].includes(query.state.data?.status ?? "") ? 2_500 : false,
  });
  const item = dream.data;
  const sourceId = item ? dreamMemoryStoreId(item) : undefined;
  const outputId = item?.outputs[0]?.memory_store_id;
  const source = useQuery({ ...memoryEntriesQuery(sourceId ?? ""), enabled: !!sourceId });
  const output = useQuery({ ...memoryEntriesQuery(outputId ?? ""), enabled: !!outputId });
  const agents = useQuery({ queryKey: ["config-agents", wsId], enabled: useOutput, queryFn: () => api.get<AgentConfigList>(ws("/v1/config/agents")) });
  const cancel = useMutation({
    mutationFn: () => api.post<Dream>(ws(`/v1/dreams/${dreamId}/cancel`)),
    onSuccess: (result) => { qc.setQueryData(["dream", wsId, dreamId], result); void qc.invalidateQueries({ queryKey: ["dreams"] }); toast.ok(uiText("Dream canceled.")); },
    onError: (error) => toast.err(error instanceof Error ? error : String(error)),
  });
  const archive = useMutation({
    mutationFn: () => api.post<Dream>(ws(`/v1/dreams/${dreamId}/archive`)),
    onSuccess: (result) => { qc.setQueryData(["dream", wsId, dreamId], result); void qc.invalidateQueries({ queryKey: ["dreams"] }); toast.ok(uiText("Dream archived.")); },
    onError: (error) => toast.err(error instanceof Error ? error : String(error)),
  });
  if (dream.isLoading) return <Card><div className="mut">{uiText("Loading Dream…")}</div></Card>;
  const backToMemory = <Button onClick={() => nav(memoryReturnPath(wsId, memoryContext))}>{uiText("Back to Memory")}</Button>;
  if (dream.error instanceof Error) return <Card><ApiProblemNotice intent="read" error={dream.error} title={uiText("Dream could not be loaded")} actions={backToMemory} /></Card>;
  if (!item) return <Card><EmptyState title={uiText("Dream could not be loaded")} hint={dreamId} action={backToMemory} /></Card>;
  const createFromOutput = <Button variant="primary" onClick={() => nav(agentEditorPath(wsId, "new", "knowledge", { memory_store: outputId ?? "" }))}><Plus /> {uiText("Create Agent")}</Button>;
  const comparisonReady = (!sourceId || source.isSuccess) && output.isSuccess;
  const comparisonError = source.error ?? output.error;
  const sourceByPath = new Map((source.data?.data ?? []).map((memory) => [memory.path, memory]));
  const outputByPath = new Map((output.data?.data ?? []).map((memory) => [memory.path, memory]));
  const changes = Array.from(new Set([...sourceByPath.keys(), ...outputByPath.keys()])).sort().map((path) => {
    const before = sourceByPath.get(path); const after = outputByPath.get(path);
    return { path, kind: !before ? "added" : !after ? "removed" : before.content_sha256 === after.content_sha256 ? "unchanged" : "changed" } as const;
  }).filter((change) => change.kind !== "unchanged");
  return <div className="stack dream-detail">
    <div className="row" style={{ justifyContent: "space-between", alignItems: "flex-start" }}>
      <div><div className="row"><Button variant="ghost" onClick={() => nav(memoryReturnPath(wsId, memoryContext))}><ArrowLeft /> {uiText("Memory")}</Button><h2 style={{ margin: 0 }}>{uiText("Dream run")}</h2><DreamStatusPill status={item.status} />{item.archived_at && <Pill tone="neutral">{uiText("archived")}</Pill>}<Pill tone="info">{uiText("research preview")}</Pill></div><TechnicalId value={item.id} /><div className="mut">{dateTimeLabel(item.created_at, app.locale)}{(item.ended_at ? uiText(" → {value0}", { values: { value0: dateTimeLabel(item.ended_at, app.locale) } }) : "")}</div></div>
      <div className="row">
        {(item.status === "pending" || item.status === "running") && <Button variant="danger" disabled={cancel.isPending} onClick={async () => { if (await confirm({ title: uiText("Cancel this Dream?"), body: uiText("Execution stops, but an already-created output store remains available for review."), confirmLabel: uiText("Cancel Dream"), danger: true })) cancel.mutate(); }}>{uiText("Cancel")}</Button>}
        {isDreamTerminal(item.status) && !item.archived_at && <Button disabled={archive.isPending} onClick={() => archive.mutate()}>{uiText("Archive")}</Button>}
        <Button onClick={() => setRepeat(true)}>{uiText("Run again")}</Button>
      </div>
    </div>
    {item.error && <InlineNotice tone="danger" title={item.error.type}>{item.error.message}</InlineNotice>}
    <div className="dream-summary-grid">
      <Card><span className="mut">{uiText("Source store")}</span><div><strong>{(sourceId ? uiText("Memory Store") : uiText("Not available"))}</strong>{sourceId && <TechnicalId value={sourceId} />}</div>{sourceId && <Button onClick={() => nav(memoryStorePath(wsId, sourceId, memoryContext))}>{uiText("Open source")}</Button>}</Card>
      <Card><span className="mut">{uiText("Evidence Sessions")}</span><div><strong>{dreamSessionIds(item).length}</strong> {uiText("Sessions")}</div><div className="row dream-id-list">{dreamSessionIds(item).slice(0, 8).map((id, index) => <button className="manage-link" title={id} key={id} onClick={() => nav(`/w/${wsId}/sessions/${id}`)}>{uiText("Session {value0}", { values: { value0: index + 1 } })}</button>)}</div></Card>
      <Card><span className="mut">{uiText("Model usage")}</span><div>{identifierLabel(item.model.id)}</div><div>{formatNumber(tokenTotal(item), app.locale)} {uiText("tokens")}</div></Card>
      <Card><span className="mut">{uiText("Output store")}</span><div><strong>{(outputId ? uiText("Memory Store") : uiText("Not created yet"))}</strong>{outputId && <TechnicalId value={outputId} />}</div>{outputId && <div className="row"><Button variant="primary" onClick={() => nav(memoryStorePath(wsId, outputId, memoryContext))}>{uiText("Open output")}</Button><Button onClick={() => setUseOutput(true)}>{uiText("Use in Agent")}</Button></div>}</Card>
    </div>
    {item.session_id && <Card><div className="row" style={{ justifyContent: "space-between" }}><div><strong>{uiText("Execution Session")}</strong><TechnicalId value={item.session_id} /></div><Button onClick={() => nav(`/w/${wsId}/sessions/${item.session_id}`)}>{uiText("Open run details")} <ArrowRight /></Button></div></Card>}
    <Card><strong>{uiText("Guidance")}</strong><pre className="mono dream-guidance">{item.instructions || uiText("Default Dream curation guidance")}</pre></Card>
    {outputId && <Card style={{ padding: 0, overflow: "hidden" }}><div className="row" style={{ padding: 12, justifyContent: "space-between" }}><strong>{uiText("Compare current store contents")}</strong>{comparisonReady ? <span className="mut">{changes.length} {uiText("changed paths")}</span> : null}</div><p className="hint" style={{ paddingInline: 12 }}>{uiText("These stores may have been edited since this Dream ran.")}</p>{comparisonError ? <ApiProblemNotice intent="read" error={comparisonError} actions={<Button onClick={() => { if (sourceId) void source.refetch(); void output.refetch(); }}>{uiText("Try again")}</Button>} /> : !comparisonReady ? <p className="mut">{uiText("Loading…")}</p> : <table className="ui-data-grid__table"><thead><tr><th>{uiText("Path")}</th><th>{uiText("Change")}</th></tr></thead><tbody>{changes.map((change) => <tr key={change.path}><td className="mono">{change.path}</td><td><Pill tone={change.kind === "removed" ? "danger" : change.kind === "added" ? "ok" : "warn"}>{uiText(change.kind === "removed" ? "removed" : change.kind === "added" ? "added" : "changed")}</Pill></td></tr>)}{!source.isLoading && !output.isLoading && changes.length === 0 && <tr><td colSpan={2} className="mut">{uiText("No content changes detected.")}</td></tr>}</tbody></table>}</Card>}
    <div className="row" style={{ justifyContent: "flex-end" }}><Button variant="ghost" onClick={() => nav(agentEditorPath(wsId, "new", "instructions", { template: "dream" }))}><Settings /> {uiText("Customize Dream Agent")}</Button></div>
    {useOutput && outputId && <Modal title={uiText("Use output in Agent")} onClose={() => setUseOutput(false)}><p className="mut">{uiText("Choose an Agent. The output Store is added to its draft for review; save and publish the Agent when the binding is correct.")}</p><div className="stack">{authoredAgents(agents.data?.data).map((agent) => <Button title={agent.id} key={agent.id} onClick={() => nav(agentEditorPath(wsId, agent.id, "knowledge", { memory_store: outputId }))}>{entityDisplayName(agent.name, identifierLabel(agent.id))}</Button>)}{agents.error instanceof Error ? <ApiProblemNotice error={agents.error} title={uiText("Agent catalog could not load.")} actions={createFromOutput} /> : !agents.isLoading && authoredAgents(agents.data?.data).length === 0 && <EmptyState title={uiText("No authored Agents are available")} hint={uiText("Create an Agent and attach this Dream output as its first Memory resource.")} action={createFromOutput} />}</div></Modal>}
    {repeat && <DreamCreateModal initialStoreId={sourceId} onClose={() => setRepeat(false)} />}
  </div>;
}
