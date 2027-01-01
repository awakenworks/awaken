// @formal surface requirement=control.agent_profiles.immutable_profile
// @formal reason: Agent inventory queries and route transitions project immutable published profiles.
import { text as uiText, useTranslationUpdates } from "../i18n";
import ApiProblemNotice from "../components/app/ApiProblemNotice";
import { Code2, Plus, Sparkles } from "@awaken/ui/icons";
import { Button, SegmentedControl as Segmented } from "@awaken/ui/core";
import { useState } from "react";
// Workspace · Agents: the config-plane authoring list (GET /v1/config/agents).
// The console authors the rich agent object here directly — our own management
// API — rather than the SDK-facing /v1/agents registry. Publish (in the editor)
// compiles + installs a config so sessions run it. Row → the tabbed editor.

import { useQuery } from "@tanstack/react-query";
import { Link, useNavigate, useParams, useSearchParams } from "react-router";
import { DataGrid, type Column } from "../components/ui/DataGrid";
import { Pill, TechnicalId } from "../components/ui";
import AgentCollaborationsOverview from "../components/agent/AgentCollaborationsOverview";
import AgentQuickIntegrateDrawer from "../components/agent/AgentQuickIntegrateDrawer";
import { usePublishedAgentVersion } from "../lib/agent-versions";
import { api, ws } from "../lib/api/client";
import type { AgentConfigItem, AgentConfigList } from "../lib/api/types";
import { modelSelectionLabel } from "../lib/agent-model-selection";
import { useListState } from "../lib/useListState";
import { authoredAgents } from "../lib/visible-agents";
import { entityDisplayName, identifierLabel } from "../lib/presentation";
import { agentToolPolicyLabel } from "../lib/agent-toolsets";
import { PageNextStep } from "../components/app/PageIntentHeader";

function AgentListIntegrateDrawer({
  agent,
  onClose,
}: {
  readonly agent: AgentConfigItem;
  readonly onClose: () => void;
}) {
  const publishedVersion = usePublishedAgentVersion(agent.id, true);
  return (
    <AgentQuickIntegrateDrawer
      open
      onClose={onClose}
      agentId={agent.id}
      agentName={agent.name}
      publishedVersion={publishedVersion}
      config={agent}
    />
  );
}

export default function AgentsSurface() {
  useTranslationUpdates();
  const nav = useNavigate();
  const { ws: wsId = "default" } = useParams();
  const [searchParams, setSearchParams] = useSearchParams();
  const view = searchParams.get("view") === "collaborations" ? "collaborations" : "all";
  const statusParam = searchParams.get("status");
  const statusFilter: "all" | "published" | "draft" = statusParam === "published" || statusParam === "draft" ? statusParam : "all";
  const [integrateAgent, setIntegrateAgent] = useState<AgentConfigItem | null>(null);
  const list = useListState("id");
  const agents = useQuery({
    queryKey: ["config-agents", wsId],
    queryFn: () => api.get<AgentConfigList>(ws("/v1/config/agents")),
    refetchInterval: 30_000,
  });
  const allAuthored: AgentConfigItem[] = authoredAgents(agents.data?.data);
  const publishedCount = allAuthored.filter((agent) => agent.published).length;
  const draftCount = allAuthored.length - publishedCount;
  const visibleAgents = statusFilter === "all"
    ? allAuthored
    : allAuthored.filter((agent) => (statusFilter === "published" ? agent.published : !agent.published));
  const updateParams = (nextView: "all" | "collaborations", nextStatus: "all" | "published" | "draft") => {
    const next = new URLSearchParams(searchParams);
    if (nextView === "collaborations") next.set("view", "collaborations");
    else next.delete("view");
    if (nextView === "all" && nextStatus !== "all") next.set("status", nextStatus);
    else next.delete("status");
    setSearchParams(next, { replace: true });
  };

  const columns: Column<AgentConfigItem>[] = [
    {
      key: "id",
      header: "Agent",
      sortValue: (a) => a.name || a.id,
      cell: (a) => <span><Link to={`/w/${encodeURIComponent(wsId)}/agents/${encodeURIComponent(a.id)}`}><strong>{entityDisplayName(a.name, identifierLabel(a.id))}</strong></Link><TechnicalId value={a.id} /></span>,
    },
    { key: "model", header: uiText("Model"), sortValue: (a) => modelSelectionLabel(a.model), cell: (a) => <span className="mut">{modelSelectionLabel(a.model) || "—"}</span> },
    { key: "tools", header: uiText("Tools"), sortValue: (a) => agentToolPolicyLabel(a.tools ?? []), cell: (a) => <span className="mut">{agentToolPolicyLabel(a.tools ?? [])}</span> },
    { key: "plugins", header: uiText("Plugins"), sortValue: (a) => a.plugins?.length ?? 0, cell: (a) => <span className="mut">{a.plugins?.length ?? 0}</span> },
    {
      key: "status",
      header: uiText("Status"),
      sortValue: (a) => (a.published ? 1 : 0),
      cell: (a) =>
        a.published ? (
          <span className="row" style={{ gap: 6, flexWrap: "wrap" }}>
            <Pill tone="ok">{uiText("published")}</Pill>
            <Button
              variant="ghost"
              size="sm"
              type="button"
              onClick={(event) => {
                event.stopPropagation();
                setIntegrateAgent(a);
              }}
            >
              <Code2 size={14} /> {uiText("Code")}
            </Button>
          </span>
        ) : (
          <Pill tone="neutral">{uiText("draft")}</Pill>
        ),
    },
  ];

  return (
    <>
      <div className="row" style={{ justifyContent: "flex-end", gap: 8 }}>
        {/* The Console Assistant is an authoring aid, reached from here (not the rail):
            describe an agent in plain English and it drafts one for you. */}
        <Button variant="ghost" onClick={() => nav(`/w/${wsId}/assistant`)}>
          <Sparkles /> {uiText("Ask Console Assistant")}
        </Button>
        <Button variant="ghost" onClick={() => nav(`/w/${wsId}/quickstart`)}>
          {uiText("Quickstart")}
        </Button>
        <Button variant="primary" onClick={() => nav(`/w/${wsId}/agents/new`)}>
          <Plus /> {uiText("New agent")}
        </Button>
      </div>
      <div className="row list-filter-bar" style={{ justifyContent: "space-between", flexWrap: "wrap", gap: 10 }}>
        <Segmented
          className="agent-list-views"
          options={[
            { value: "all", label: uiText("All Agents") },
            { value: "collaborations", label: uiText("Collaborations") },
          ]}
          value={view}
          onChange={(next) => updateParams(next as "all" | "collaborations", statusFilter)}
        />
        {view === "all" && !agents.error ? (
          <Segmented
            className="agent-status-buckets"
            options={[
              { value: "all", label: uiText("{value0} ({value1})", { values: { value0: uiText("All"), value1: allAuthored.length } }) },
              { value: "published", label: uiText("{value0} ({value1})", { values: { value0: uiText("Published"), value1: publishedCount } }) },
              { value: "draft", label: uiText("{value0} ({value1})", { values: { value0: uiText("Drafts"), value1: draftCount } }) },
            ]}
            value={statusFilter}
            onChange={(next) => updateParams("all", next as "all" | "published" | "draft")}
          />
        ) : null}
      </div>
      {agents.error ? <ApiProblemNotice intent="read" error={agents.error} actions={<Button onClick={() => void agents.refetch()}>{uiText("Try again")}</Button>} /> : (view === "all" ? <DataGrid
        rows={visibleAgents}
        columns={columns}
        rowKey={(a) => a.id}
        state={list}
        loading={agents.isLoading}
        filter={(a, q) => [a.name ?? "", a.id, modelSelectionLabel(a.model)].some((value) => value.toLowerCase().includes(q.toLowerCase()))}
        searchPlaceholder={uiText("Filter agents…")}
        emptyTitle={uiText("No agents yet.")}
        emptyHint={uiText("Create an Agent, choose a model, and complete its first real run in Quickstart.")}
        emptyAction={<PageNextStep />}
      /> : <AgentCollaborationsOverview agents={allAuthored} />)}
      {integrateAgent ? (
        <AgentListIntegrateDrawer agent={integrateAgent} onClose={() => setIntegrateAgent(null)} />
      ) : null}
    </>
  );
}
