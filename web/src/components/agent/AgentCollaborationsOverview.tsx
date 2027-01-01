// @formal surface requirement=runtime.pending_input_delegation.delegation_delivery
// @formal reason: The overview projects delegation relationships; it is classified without claiming
// @formal reason: protocol proof.
import { agentEditorPath } from "../../lib/navigation/paths";
import { text as uiText, useTranslationUpdates } from "../../i18n";
import { ArrowRight, Plus } from "@awaken/ui/icons";
import { Button, Card } from "@awaken/ui/core";
import { useMemo, useState } from "react";
import { useQuery } from "@tanstack/react-query";
import { useNavigate } from "react-router";
import type { Agent, AgentConfigItem, Page } from "../../lib/api/types";
import { api, ws } from "../../lib/api/client";
import { isAdvisorTarget, projectCollaborations, rosterOf } from "../../lib/agent-collaboration";
import { useApp } from "../../lib/app-state";
import { EmptyState, Pill, TextField } from "../ui";

export default function AgentCollaborationsOverview({ agents }: { agents: AgentConfigItem[] }) {
  useTranslationUpdates();
  const app = useApp();
  const nav = useNavigate();
  const [filter, setFilter] = useState("");
  const projection = useMemo(() => projectCollaborations(agents), [agents]);
  const agentById = useMemo(() => new Map(agents.map((agent) => [agent.id, agent])), [agents]);
  const releases = useQuery({
    queryKey: ["managed-agents", app.workspaceId],
    queryFn: () => api.get<Page<Agent>>(ws("/v1/agents?limit=100")),
  });
  const releaseById = useMemo(
    () => new Map((releases.data?.data ?? []).map((agent) => [agent.id, agent])),
    [releases.data?.data],
  );
  const normalizedFilter = filter.trim().toLowerCase();
  const coordinators = projection.coordinators.filter((coordinator) => {
    if (!normalizedFilter) return true;
    return [coordinator.id, coordinator.name, ...rosterOf(coordinator).map((target) => target.id)]
      .some((value) => value?.toLowerCase().includes(normalizedFilter));
  });

  return (
    <div className="collaboration-overview">
      <div className="collaboration-summary" aria-label={uiText("Collaboration summary")}>
        <Card><strong>{projection.coordinators.length}</strong><span>{uiText("Coordinators")}</span></Card>
        <Card><strong>{projection.referencedAgentIds.size}</strong><span>{uiText("Referenced Agents")}</span></Card>
        <Card><strong>{projection.recursiveCoordinatorIds.size}</strong><span>{uiText("Built-in auxiliaries")}</span></Card>
        <Card className={projection.brokenReferences.length ? "collaboration-summary-danger" : ""}>
          <strong>{projection.brokenReferences.length}</strong><span>{uiText("Broken references")}</span>
        </Card>
      </div>
      <Card className="collaboration-guidance">
        <div>
          <h2>{uiText("One relationship owner")}</h2>
          <p className="hint">{uiText("This page is a workspace projection. Edit a roster from its coordinator so publication review remains the only way relationships become active.")}</p>
        </div>
        <TextField
          aria-label={uiText("Filter collaborations")}
          placeholder={uiText("Filter coordinators or auxiliary Agents…")}
          value={filter}
          onChange={(event) => setFilter(event.target.value)}
        />
      </Card>

      {(coordinators.length === 0 ? (
        <Card>
          <EmptyState
            title={(normalizedFilter ? uiText("No matching collaboration.") : uiText("No Agent collaborations yet."))}
            hint={uiText("Open Advanced → Orchestration to enable self copies or select published Agents.")}
            action={!normalizedFilter ? <Button variant="primary" onClick={() => nav(`/w/${app.workspaceId}/agents/new`)}><Plus /> {uiText("New Agent")}</Button> : undefined}
          />
        </Card>
      ) : (
        <div className="coordinator-list">
          {coordinators.map((coordinator) => {
            const targets = rosterOf(coordinator);
            return (
              <Card className="coordinator-card" key={coordinator.id}>
                <div className="coordinator-head">
                  <div>
                    <div className="row" style={{ gap: 8 }}>
                      <h2>{coordinator.name || coordinator.id}</h2>
                      <Pill tone={coordinator.published ? "ok" : "warn"}>
                        {(coordinator.published ? uiText("published") : uiText("draft"))}
                      </Pill>
                    </div>
                    <span className="mono mut">{coordinator.id}</span>
                  </div>
                  <Button onClick={() => nav(agentEditorPath(app.workspaceId, coordinator.id, "orchestration"))}>
                    {uiText("Edit roster")} <ArrowRight />
                  </Button>
                </div>
                {(coordinator.multiagent?.agents ?? []).filter(isAdvisorTarget).map((advisor, index) => <p key={index}>{uiText("Advisor")}: <bdi>{advisor.model}</bdi></p>)}
                <div className="relationship-flow" role="list" aria-label={uiText("{value0} {value1}", { values: { value0: coordinator.id, value1: uiText("auxiliary Agents") } })}>
                  <span className="relationship-origin">{coordinator.name || coordinator.id}</span>
                  <ArrowRight />
                  <div className="relationship-targets">
                    {targets.map((target, index) => {
                      const item = agentById.get(target.id);
                      const release = releaseById.get(target.id);
                      return (
                        <div role="listitem" className="relationship-target" key={`${target.id}-${index}`}>
                          <span>
                            <strong>{(target.recursiveSelf ? uiText("Built-in auxiliary") : item?.name || release?.name || target.id)}</strong>
                            <small className="mono">{(target.recursiveSelf ? uiText("inherits {value0}", { values: { value0: coordinator.id } }) : target.id)}</small>
                          </span>
                          {(target.recursiveSelf ? (
                            <Pill tone="agent">{uiText("default")}</Pill>
                          ) : (!item ? (
                            <Pill tone="danger">{uiText("missing")}</Pill>
                          ) : (!item.published ? (
                            <Pill tone="warn">{uiText("draft only")}</Pill>
                          ) : (target.version !== undefined ? (
                            <Pill tone="agent">{uiText("pinned v{value0}", { values: { value0: target.version } })}</Pill>
                          ) : (
                            <Pill tone="neutral">{(release?.version ? uiText("resolve at publish · current v{value0}", { values: { value0: release.version } }) : uiText("resolve at publish"))}</Pill>
                          )))))}
                        </div>
                      );
                    })}
                  </div>
                </div>
              </Card>
            );
          })}
        </div>
      ))}

      {projection.standaloneAgents.length > 0 && (
        <Card className="unused-agents">
          <h2>{uiText("Agents without collaboration links")}</h2>
          <p className="hint">{uiText("These Agents have no authored roster and are not referenced by another Agent. They remain available for direct use or future collaboration.")}</p>
          <div className="row" style={{ flexWrap: "wrap" }}>
            {projection.standaloneAgents.map((agent) => <Pill key={agent.id}>{agent.name || agent.id}</Pill>)}
          </div>
        </Card>
      )}
    </div>
  );
}
