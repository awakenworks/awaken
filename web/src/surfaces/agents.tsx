// @formal surface requirement=control.agent_profiles.immutable_profile
// @formal reason: Agent inventory queries and route transitions project immutable published profiles.
import { text as uiText, useTranslationUpdates } from "../i18n";
import ApiProblemNotice from "../components/app/ApiProblemNotice";
import { Plus, Sparkles } from "@awaken/ui/icons";
import { Button, SegmentedControl as Segmented } from "@awaken/ui";
// Workspace · Agents: the config-plane authoring list (GET /v1/config/agents).
// The console authors the rich agent object here directly — our own management
// API — rather than the SDK-facing /v1/agents registry. Publish (in the editor)
// compiles + installs a config so sessions run it. Row → the tabbed editor.

import { useQuery } from "@tanstack/react-query";
import { Link, useNavigate, useParams, useSearchParams } from "react-router";
import { DataGrid, type Column } from "../components/ui/DataGrid";
import { Pill, TechnicalId } from "../components/ui";
import AgentCollaborationsOverview from "../components/agent/AgentCollaborationsOverview";
import { api, ws } from "../lib/api/client";
import type { AgentConfigItem, AgentConfigList } from "../lib/api/types";
import { modelSelectionLabel } from "../lib/agent-model-selection";
import { useListState } from "../lib/useListState";
import { authoredAgents } from "../lib/visible-agents";
import { entityDisplayName, identifierLabel } from "../lib/presentation";
import { agentToolPolicyLabel } from "../lib/agent-toolsets";
import { PageNextStep } from "../components/app/PageIntentHeader";

export default function AgentsSurface() {
  useTranslationUpdates();
  const nav = useNavigate();
  const { ws: wsId = "default" } = useParams();
  const [searchParams, setSearchParams] = useSearchParams();
  const view = searchParams.get("view") === "collaborations" ? "collaborations" : "all";
  const list = useListState("id");
  const agents = useQuery({
    queryKey: ["config-agents", wsId],
    queryFn: () => api.get<AgentConfigList>(ws("/v1/config/agents")),
    refetchInterval: 30_000,
  });
  const allAuthored: AgentConfigItem[] = authoredAgents(agents.data?.data);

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
          <Pill tone="ok">{uiText("published")}</Pill>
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
      <Segmented
        className="agent-list-views"
        options={[
          { value: "all", label: uiText("All Agents") },
          { value: "collaborations", label: uiText("Collaborations") },
        ]}
        value={view}
        onChange={(next) => setSearchParams(next === "collaborations" ? { view: next } : {}, { replace: true })}
      />
      {agents.error ? <ApiProblemNotice intent="read" error={agents.error} actions={<Button onClick={() => void agents.refetch()}>{uiText("Try again")}</Button>} /> : (view === "all" ? <DataGrid
        rows={allAuthored}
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
    </>
  );
}
