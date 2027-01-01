// @formal surface requirement=runtime.pending_input_delegation.delegation_delivery
// @formal reason: The collaboration editor authors delegation relationships and routes; UI tests do not
// @formal reason: prove delivery semantics.
import { text as uiText, useTranslationUpdates, RichText as UiText } from "../../i18n";
import ApiProblemNotice from "../app/ApiProblemNotice";
import { ExternalLink, Info, Plus, TriangleAlert, X } from "@awaken/ui/icons";
import { Button, Card, InlineNotice, Switch } from "@awaken/ui/core";
import { useMemo, useState } from "react";
import { useQuery } from "@tanstack/react-query";
import { Link } from "react-router";
import type {
  Agent,
  AgentConfig,
  AgentConfigList,
  DelegationLimits,
  MultiagentTarget,
  Page,
} from "../../lib/api/types";
import { api, ws } from "../../lib/api/client";
import {
  DEFAULT_DELEGATION_LIMITS,
  CONSERVATIVE_DELEGATION_LIMITS,
  agentTarget,
  collaborationIssues,
  delegateTargetView,
  isAdvisorTarget,
  withRoster,
} from "../../lib/agent-collaboration";
import { useApp } from "../../lib/app-state";
import { authoredAgents } from "../../lib/visible-agents";
import { Pill, SelectField, TextField } from "../ui";

const BALANCED: DelegationLimits = { max_depth: 3, max_parallel: 4, max_total: 16 };

function sameLimits(left: DelegationLimits, right: DelegationLimits): boolean {
  return left.max_depth === right.max_depth
    && left.max_parallel === right.max_parallel
    && left.max_total === right.max_total;
}

function targetId(target: MultiagentTarget, ownerId: string): string {
  return delegateTargetView(target, ownerId).id;
}

function isSelf(target: MultiagentTarget): boolean {
  return typeof target !== "string" && target.type === "self";
}

export default function AgentCollaborationEditor({
  config,
  onChange,
}: {
  config: AgentConfig;
  onChange: (patch: Partial<AgentConfig>) => void;
}) {
  useTranslationUpdates();
  const app = useApp();
  const [candidateId, setCandidateId] = useState("");
  const authored = useQuery({
    queryKey: ["config-agents", app.workspaceId],
    queryFn: () => api.get<AgentConfigList>(ws("/v1/config/agents")),
  });
  const published = useQuery({
    queryKey: ["managed-agents", app.workspaceId],
    queryFn: () => api.get<Page<Agent>>(ws("/v1/agents?limit=100")),
  });
  const catalog = authoredAgents(authored.data?.data);
  const catalogById = useMemo(
    () => new Map(catalog.map((agent) => [agent.id, agent])),
    [catalog],
  );
  const publishedById = useMemo(
    () => new Map((published.data?.data ?? []).map((agent) => [agent.id, agent])),
    [published.data?.data],
  );
  const roster = config.multiagent?.agents ?? [];
  const advisors = roster.filter(isAdvisorTarget);
  const delegates = roster.filter((target) => !isSelf(target) && !isAdvisorTarget(target));
  const recursive = roster.some(isSelf);
  const selectedIds = new Set(delegates.map((target) => targetId(target, config.id)));
  const available = catalog.filter((agent) =>
    agent.id !== config.id
    && agent.published === true
    && !selectedIds.has(agent.id));
  const validationErrors = collaborationIssues(config).map((issue) => uiText(issue.message, { values: issue.values }));

  const replaceDelegate = (index: number, replacement: MultiagentTarget) => {
    let delegateIndex = -1;
    const next = roster.map((target) => {
      if (isSelf(target) || isAdvisorTarget(target)) return target;
      delegateIndex += 1;
      return delegateIndex === index ? replacement : target;
    });
    onChange({ multiagent: withRoster(next) });
  };
  const removeDelegate = (index: number) => {
    let delegateIndex = -1;
    const next = roster.filter((target) => {
      if (isSelf(target) || isAdvisorTarget(target)) return true;
      delegateIndex += 1;
      return delegateIndex !== index;
    });
    onChange({ multiagent: withRoster(next) });
  };
  const addDelegate = () => {
    if (!candidateId || roster.length >= 20) return;
    const next = [...delegates, agentTarget(candidateId), ...advisors, ...(recursive ? [{ type: "self" } as const] : [])];
    onChange({
      multiagent: withRoster(next),
      ...(config.multiagent == null && config.delegation_limits == null
        ? { delegation_limits: CONSERVATIVE_DELEGATION_LIMITS }
        : {}),
    });
    setCandidateId("");
  };
  const setRecursive = (enabled: boolean) => {
    const next = enabled
      ? [...delegates, ...advisors, { type: "self" } as const]
      : [...delegates, ...advisors];
    onChange({
      multiagent: withRoster(next),
      ...(enabled && config.multiagent == null && config.delegation_limits == null
        ? { delegation_limits: CONSERVATIVE_DELEGATION_LIMITS }
        : {}),
    });
  };

  const limits = config.delegation_limits ?? DEFAULT_DELEGATION_LIMITS;
  const profile = config.delegation_limits == null
    ? "system"
    : sameLimits(limits, CONSERVATIVE_DELEGATION_LIMITS)
      ? "conservative"
      : sameLimits(limits, BALANCED)
        ? "balanced"
        : "custom";
  const setLimit = (key: keyof DelegationLimits, value: number) => {
    onChange({ delegation_limits: { ...limits, [key]: Math.max(1, Math.floor(value || 1)) } });
  };

  return (
    <Card className="agent-config-card collaboration-editor" data-config-path="multiagent">
      <div className="row collaboration-card-head">
        <div>
          <h2>{uiText("Auxiliary Agents")}</h2>
          <p className="hint">{uiText("Choose published Agents or enable self copies. The roster determines which Agents this coordinator may delegate to.")}</p>
        </div>
        <Pill tone={roster.length > 0 ? "agent" : "neutral"}>
          {(roster.length > 0 ? uiText("{value0} entries", { values: { value0: roster.length } }) : uiText("disabled"))}
        </Pill>
      </div>

      {delegates.length > 0 && (
        <div role="list" aria-label={uiText("Auxiliary Agent roster")} className="delegate-roster">
          {delegates.map((target, index) => {
            const view = delegateTargetView(target, config.id);
            const item = catalogById.get(view.id);
            const release = publishedById.get(view.id);
            const pinned = view.version !== undefined;
            return (
              <div role="listitem" className="delegate-row" key={`${view.id}-${index}`}>
                <div className="delegate-identity">
                  <strong>{item?.name || release?.name || view.id}</strong>
                  <span className="mono mut">{view.id}</span>
                  <span className="row" style={{ gap: 6 }}>
                    <Pill tone={item?.published ? "ok" : item ? "warn" : "danger"}>
                      {(item?.published ? uiText("published") : (item ? uiText("draft only") : uiText("missing")))}
                    </Pill>
                    {release?.version !== undefined && <span className="mut mono"><UiText message="v{value0}" values={{ value0: release.version }} /></span>}
                  </span>
                </div>
                <SelectField
                  label={uiText("Version policy")}
                  value={pinned ? "pinned" : "publish-time"}
                  onChange={(event) => replaceDelegate(index, event.target.value === "pinned"
                    ? agentTarget(view.id, release?.version ?? 1)
                    : agentTarget(view.id))}
                >
                  <option value="publish-time">{uiText("Resolve when parent publishes")}</option>
                  <option value="pinned">{uiText("Pin a version")}</option>
                </SelectField>
                {pinned && (
                  <TextField
                    label={uiText("Published version")}
                    aria-label={uiText("{value0} {value1}", { values: { value0: uiText("Published version"), value1: index + 1 } })}
                    type="number"
                    min={1}
                    value={view.version}
                    onChange={(event) => replaceDelegate(index, agentTarget(view.id, Math.max(1, Number(event.target.value) || 1)))}
                  />
                )}
                <Button
                  variant="ghost"
                  aria-label={uiText("Remove {value0}", { values: { value0: view.id } })}
                  onClick={() => removeDelegate(index)}
                ><X /></Button>
              </div>
            );
          })}
        </div>
      )}

      <div className="delegate-add-row">
        <SelectField
          label={uiText("Add a published specialist")}
          value={candidateId}
          disabled={roster.length >= 20}
          onChange={(event) => setCandidateId(event.target.value)}
        >
          <option value="">{(authored.isLoading ? uiText("Loading Agents…") : uiText("Choose a published Agent…"))}</option>
          {available.map((agent) => (
            <option key={agent.id} value={agent.id}>{agent.name || agent.id} · {agent.id}</option>
          ))}
        </SelectField>
        <Button disabled={!candidateId || roster.length >= 20} onClick={addDelegate}>
          <Plus /> {uiText("Add")}
        </Button>
        {config.id.trim() && config.generation !== undefined && (
          <Link className="ui-button" to={`/w/${app.workspaceId}/agents/new?parent=${encodeURIComponent(config.id.trim())}`}>
            <Plus /> {uiText("New specialist")}
          </Link>
        )}
        <Link className="mut" to={`/w/${app.workspaceId}/agents?view=collaborations`}>
          {uiText("View all relationships")} <ExternalLink />
        </Link>
      </div>
      {authored.error instanceof Error && <ApiProblemNotice error={authored.error} title={uiText("Agent catalog could not load.")} />}
      {!authored.isLoading && available.length === 0 && delegates.length === 0 && (
        <InlineNotice tone="info" icon={<Info />}>
          <span>{uiText("Use a published Agent for specialized work, or create one with its own model, prompt, tools and permissions.")}</span>
        </InlineNotice>
      )}

      <section className="ui-field" aria-label={uiText("Advisor")}>
        <strong>{uiText("Advisor")}</strong>
        <p className="hint">{uiText("The primary thread can consult this model. An Advisor is not a delegate Agent. Publication checks the exact model and Runtime support.")}</p>
        {roster.map((target, index) => isAdvisorTarget(target) ? <div className="row" key={index}>
          <TextField data-config-path={`multiagent.agents.${roster.indexOf(target)}.model`} label={uiText("Advisor model")} value={target.model}
            onChange={(event) => onChange({ multiagent: withRoster(roster.map((entry, position) => position === index ? { type: "advisor", model: event.target.value } : entry)) })} />
          <Button variant="ghost" aria-label={uiText("Remove Advisor")} onClick={() => onChange({ multiagent: withRoster(roster.filter((_, position) => position !== index)) })}><X /></Button>
        </div> : null)}
        {!advisors.length && <Button disabled={roster.length >= 20} onClick={() => onChange({ multiagent: withRoster([...roster, { type: "advisor", model: "" }]) })}><Plus /> {uiText("Add Advisor")}</Button>}
      </section>

      <div className="recursive-control">
        <div>
          <strong>{uiText("Built-in auxiliary Agent")}</strong>
          <p className="hint">{uiText("It inherits this primary Agent's published configuration and runs as a child. Safety limits prevent unbounded recursion.")}</p>
        </div>
        <Switch
          aria-label={uiText("Built-in auxiliary Agent")}
          checked={recursive}
          onChange={(event) => setRecursive(event.target.checked)}
        />
      </div>

      <div className="delegation-budget">
        <div>
          <h3>{uiText("Delegation safety budget")}</h3>
          <p className="hint">{uiText("These limits bound recursive depth, simultaneous child runs, and total delegations in one run.")}</p>
        </div>
        <SelectField
          label={uiText("Budget profile")}
          value={profile}
          onChange={(event) => {
            if (event.target.value === "system") onChange({ delegation_limits: undefined });
            else if (event.target.value === "conservative") onChange({ delegation_limits: CONSERVATIVE_DELEGATION_LIMITS });
            else if (event.target.value === "balanced") onChange({ delegation_limits: BALANCED });
            else onChange({ delegation_limits: { ...limits } });
          }}
        >
          <option value="system">{uiText("System default · 8 / 8 / 64")}</option>
          <option value="conservative">{uiText("Conservative · 2 / 2 / 8 (recommended)")}</option>
          <option value="balanced">{uiText("Balanced · 3 / 4 / 16")}</option>
          <option value="custom">{uiText("Custom")}</option>
        </SelectField>
        <div className="delegation-limit-fields">
          <TextField
            data-config-path="delegation_limits.max_depth"
            label={uiText("Maximum depth")}
            type="number"
            min={1}
            value={limits.max_depth}
            onChange={(event) => setLimit("max_depth", Number(event.target.value))}
          />
          <TextField
            data-config-path="delegation_limits.max_parallel"
            label={uiText("Maximum parallel")}
            type="number"
            min={1}
            value={limits.max_parallel}
            onChange={(event) => setLimit("max_parallel", Number(event.target.value))}
          />
          <TextField
            data-config-path="delegation_limits.max_total"
            label={uiText("Maximum total")}
            type="number"
            min={1}
            value={limits.max_total}
            onChange={(event) => setLimit("max_total", Number(event.target.value))}
          />
        </div>
      </div>

      {validationErrors.map((error) => <div role="alert" className="err" key={error}>{error}</div>)}
      {delegates.some((target) => catalogById.get(targetId(target, config.id))?.published !== true) && (
        <InlineNotice tone="warning" icon={<TriangleAlert />}>
          <span>{uiText("One or more referenced Agents are missing or not published. The existing reference is preserved, but publish validation may reject it.")}</span>
        </InlineNotice>
      )}
    </Card>
  );
}
