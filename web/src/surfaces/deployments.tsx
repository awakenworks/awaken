// @formal surface requirement=platform.resilience.failure_safety
// @formal reason: Deployment queries and mutations render externally scheduled work; UI state is not
// @formal reason: failure-safety proof.
import ApiProblemNotice from "../components/app/ApiProblemNotice";
import { text as uiText, useTranslationUpdates } from "../i18n";
import { ArrowRight, Check, Plus, Sparkles } from "@awaken/ui/icons";
import { Button, Card, InlineNotice } from "@awaken/ui/core";
// Workspace · Deployments: schedule an Agent to run on a cron
// (Managed Agents `/v1/deployments`). Each firing creates a session from the
// deployment's initial_events, running the agent in its environment.

import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { useEffect, useLayoutEffect, useMemo, useRef, useState } from "react";
import { Link, useParams, useSearchParams } from "react-router";
import { Modal, Pill, SelectField, TechnicalId, TextAreaField, TextField, useConfirm, useToast } from "../components/ui";
import ScheduleTimingFields from "../components/deployment/ScheduleTimingFields";
import { api, DEFAULT_ENVIRONMENT_ID, ws } from "../lib/api/client";
import type { AgentConfigList, CursorPage, Deployment, DeploymentRun, Page } from "../lib/api/types";
import { useApp } from "../lib/app-state";
import { authoredAgents } from "../lib/visible-agents";
import { dateTimeLabel, entityDisplayName, identifierLabel } from "../lib/presentation";
import { sessionEnvironmentAvailable, useDefaultEnvironment, useSessionEnvironments } from "../lib/session-environments";
import SessionEnvironmentPicker from "../components/session/SessionEnvironmentPicker";
import { PageNextStep } from "../components/app/PageIntentHeader";
import { useConfigCapabilities } from "../lib/useConfigCapabilities";
import { hasSurface } from "../lib/navigation/paths";
import { useSessionLog } from "../lib/useSessionLog";
import {
  ASSISTANT_REQUEST_EVENT,
  ASSISTANT_SETTLED_EVENT,
  assistantDeploymentProposal,
  DEPLOYMENT_PROPOSAL_EVENT,
  wrapConsoleContextMessage,
  type AssistantDeploymentProposal,
  type DeploymentProposalDetail,
} from "../lib/assistant-events";
import {
  cronScheduleLabel,
  localScheduleTimezone,
  mergeDeploymentProposal,
  type DeploymentDraftField,
} from "../lib/schedule-timing";

export { cronScheduleLabel };

export function deploymentRunPresentation(run: DeploymentRun): "failed" | "session_created" | "starting" {
  if (run.error) return "failed";
  if (run.session_id) return "session_created";
  return "starting";
}

function buildDeploymentDraftPrompt({
  description,
  current,
  owned,
}: {
  description: string;
  current: { name: string; agentId: string; timezone: string; expression: string; message: string };
  owned: ReadonlySet<DeploymentDraftField>;
}): string {
  const hints: Record<string, string> = {};
  if (owned.has("name") && current.name.trim()) hints.name = current.name.trim();
  if (owned.has("agentId") && current.agentId.trim()) hints.agent = current.agentId.trim();
  if (current.timezone.trim()) hints.timezone = current.timezone.trim();
  if (owned.has("expression") && current.expression.trim()) hints.expression = current.expression.trim();
  if (owned.has("message") && current.message.trim()) hints.message = current.message.trim();
  const machineContext = [
    "Prepare a read-only Deployment schedule proposal to auto-fill the New deployment form.",
    "First call admin_get_platform_capabilities to inspect available published_agents, then call admin_preview_deployment.",
    "Do not claim to create or start the Deployment; return the validated proposal only.",
    `Current form hints: ${JSON.stringify(hints)}`,
  ].join("\n");
  return wrapConsoleContextMessage(description.trim(), machineContext);
}

function DeploymentProposalHydrator({
  sessionId,
  callId,
  ready,
  onProposal,
}: {
  sessionId: string;
  callId: string;
  ready: boolean;
  onProposal: (proposal: AssistantDeploymentProposal) => void;
}) {
  const history = useSessionLog(
    ws(`/v1/sessions/${encodeURIComponent(sessionId)}`),
    ["assistant-events", sessionId],
    { live: false, subscribe: false },
  );
  const applied = useRef("");
  const onProposalRef = useRef(onProposal);
  useLayoutEffect(() => {
    onProposalRef.current = onProposal;
  });
  useEffect(() => {
    if (!ready) return;
    const key = `${sessionId}:${callId}`;
    if (applied.current === key) return;
    const tool = history.log.find((event) => event.id === callId);
    const proposal = tool ? assistantDeploymentProposal(tool, history.results.get(tool.id)) : undefined;
    if (!proposal) return;
    applied.current = key;
    onProposalRef.current(proposal);
  }, [callId, history.log, history.results, ready, sessionId]);
  return null;
}

function CreateModal({
  onClose,
  assistantAvailable,
  proposalSessionId,
  proposalCallId,
}: {
  onClose: () => void;
  assistantAvailable: boolean;
  proposalSessionId?: string;
  proposalCallId?: string;
}) {
  useTranslationUpdates();
  const app = useApp();
  const workspace = app.workspaceId;
  const qc = useQueryClient();
  const [name, setName] = useState("");
  const [agentId, setAgentId] = useState("");
  const defaultEnv = useDefaultEnvironment();
  const defaultEnvironmentId = defaultEnv.data?.environment_id ?? DEFAULT_ENVIRONMENT_ID;
  const [selectedEnvId, setSelectedEnvId] = useState<string | null>(null);
  const envId = selectedEnvId ?? defaultEnvironmentId;
  const [expression, setExpression] = useState("0 9 * * 1-5");
  const [timezone, setTimezone] = useState(() => localScheduleTimezone());
  const [message, setMessage] = useState("Run the scheduled task.");
  const [nlDescription, setNlDescription] = useState("");
  const [drafting, setDrafting] = useState(false);
  const [appliedProposal, setAppliedProposal] = useState<{
    proposal: AssistantDeploymentProposal;
    agentPublished: boolean;
    skippedOwned: DeploymentDraftField[];
  } | null>(null);

  // Owner-takeover: any field the operator manually edits is never overwritten by an incoming AI proposal.
  const ownedFields = useRef<Set<DeploymentDraftField>>(new Set());
  const markOwned = (field: DeploymentDraftField) => {
    ownedFields.current.add(field);
  };

  // Published config agents are the deployable set — the same source the console
  // authors against (/v1/config/agents), not the managed registry projection.
  const agents = useQuery({
    queryKey: ["config-agents", workspace],
    queryFn: () => api.get<AgentConfigList>(ws("/v1/config/agents")),
  });
  const publishedAgents = useMemo(
    () => authoredAgents(agents.data?.data).filter((a) => a.published),
    [agents.data?.data],
  );
  const publishedAgentIds = useMemo(
    () => new Set(publishedAgents.map((a) => a.id)),
    [publishedAgents],
  );
  const envs = useSessionEnvironments();

  const liveDraftRef = useRef({ name, agentId, selectedEnvId, expression, timezone, message, publishedAgentIds });
  useLayoutEffect(() => {
    liveDraftRef.current = { name, agentId, selectedEnvId, expression, timezone, message, publishedAgentIds };
  });

  const applyProposal = (proposal: AssistantDeploymentProposal) => {
    const live = liveDraftRef.current;
    const merged = mergeDeploymentProposal(
      {
        name: live.name,
        agentId: live.agentId,
        environmentId: live.selectedEnvId,
        expression: live.expression,
        timezone: live.timezone,
        message: live.message,
      },
      proposal,
      ownedFields.current,
      live.publishedAgentIds,
    );
    setName(merged.draft.name);
    setAgentId(merged.draft.agentId);
    setSelectedEnvId(merged.draft.environmentId);
    setExpression(merged.draft.expression);
    setTimezone(merged.draft.timezone);
    setMessage(merged.draft.message);
    setAppliedProposal({
      proposal,
      agentPublished: merged.agentPublished,
      skippedOwned: merged.skippedOwned,
    });
    setDrafting(false);
  };

  // Listen for live proposals emitted by the single Console Assistant panel.
  useEffect(() => {
    const onProposal = (event: Event) => {
      const detail = (event as CustomEvent<DeploymentProposalDetail>).detail;
      if (!detail?.proposal || detail.workspaceId !== workspace) return;
      applyProposal(detail.proposal);
    };
    const onSettled = (event: Event) => {
      const detail = (event as CustomEvent<{ workspaceId: string }>).detail;
      if (detail?.workspaceId === workspace) setDrafting(false);
    };
    window.addEventListener(DEPLOYMENT_PROPOSAL_EVENT, onProposal);
    window.addEventListener(ASSISTANT_SETTLED_EVENT, onSettled);
    return () => {
      window.removeEventListener(DEPLOYMENT_PROPOSAL_EVENT, onProposal);
      window.removeEventListener(ASSISTANT_SETTLED_EVENT, onSettled);
    };
  }, [workspace]);

  const requestAutofill = () => {
    if (!nlDescription.trim() || !assistantAvailable) return;
    setDrafting(true);
    window.dispatchEvent(new CustomEvent(ASSISTANT_REQUEST_EVENT, {
      detail: {
        requestId: `deployment-draft-${Date.now()}`,
        message: buildDeploymentDraftPrompt({
          description: nlDescription,
          current: { name, agentId, timezone, expression, message },
          owned: ownedFields.current,
        }),
      },
    }));
  };

  const create = useMutation({
    mutationFn: () =>
      api.post<Deployment>(ws("/v1/deployments"), {
        name: name || "deployment",
        agent: agentId,
        environment_id: envId,
        schedule: { type: "cron", expression, timezone },
        initial_events: [{ type: "user.message", content: [{ type: "text", text: message }] }],
      }),
    onSuccess: () => {
      void qc.invalidateQueries({ queryKey: ["deployments", workspace] });
      onClose();
    },
  });

  return (
    <Modal title={uiText("New deployment")} onClose={onClose}>
      {proposalSessionId && proposalCallId ? (
        <DeploymentProposalHydrator
          sessionId={proposalSessionId}
          callId={proposalCallId}
          ready={!agents.isLoading}
          onProposal={applyProposal}
        />
      ) : null}
      {assistantAvailable ? (
        <div className="nl-autofill-box">
          <div className="row" style={{ justifyContent: "space-between", alignItems: "center", gap: 8 }}>
            <strong className="row" style={{ gap: 6, fontSize: 13 }}>
              <Sparkles /> {uiText("Describe to auto-fill")}
            </strong>
            {drafting ? <Pill tone="agent">{uiText("Drafting with Assistant…")}</Pill> : null}
          </div>
          <TextAreaField
            rows={2}
            value={nlDescription}
            disabled={create.isPending}
            onChange={(e) => setNlDescription(e.target.value)}
            placeholder={uiText("e.g. Every weekday at 9:00 AM run release-bot to summarize open blockers.")}
          />
          <div className="row" style={{ justifyContent: "space-between", alignItems: "center", gap: 8 }}>
            <span className="mut" style={{ fontSize: 12 }}>
              {uiText("Fills form fields only; fields you edit manually are never overwritten.")}
            </span>
            <Button
              type="button"
              variant="secondary"
              disabled={create.isPending || drafting || !nlDescription.trim()}
              onClick={requestAutofill}
            >
              <Sparkles /> {uiText("Auto-fill with Assistant")}
            </Button>
          </div>
        </div>
      ) : null}

      {appliedProposal ? (
        <InlineNotice tone={appliedProposal.agentPublished ? "info" : "warning"}>
          <div className="ui-stack" style={{ gap: 4 }}>
            <span>
              {appliedProposal.agentPublished
                ? uiText("Schedule proposal applied. Review the fields and upcoming runs before creating.")
                : uiText("Schedule proposal applied, but Agent “{value0}” is not published yet. Select a published Agent before creating.", { values: { value0: appliedProposal.proposal.agent } })}
            </span>
            {appliedProposal.proposal.nextRuns.length > 0 ? (
              <span className="mut" style={{ fontSize: 12 }}>
                {uiText("Upcoming runs")}: {appliedProposal.proposal.nextRuns.map((run) => run.local).join(" · ")}
              </span>
            ) : null}
            {appliedProposal.skippedOwned.length > 0 ? (
              <span className="mut" style={{ fontSize: 12 }}>
                {uiText("Your manually edited fields were preserved.")}
              </span>
            ) : null}
          </div>
        </InlineNotice>
      ) : null}

      <TextField
        label={uiText("Name")}
        value={name}
        onChange={(e) => { markOwned("name"); setName(e.target.value); }}
        placeholder={uiText("nightly-report")}
      />
      <SelectField label={uiText("Agent")} value={agentId} onChange={(e) => { markOwned("agentId"); setAgentId(e.target.value); }}>
        <option value="">{uiText("Select an agent…")}</option>
        {publishedAgents.map((a) => (
          <option key={a.id} value={a.id}>
            {entityDisplayName(a.name, identifierLabel(a.id))}
          </option>
        ))}
      </SelectField>
      <SessionEnvironmentPicker
        value={envId}
        onChange={(next) => { markOwned("environmentId"); setSelectedEnvId(next); }}
        environments={envs.data?.data}
        disabled={create.isPending}
        error={envs.error instanceof Error ? envs.error : null}
        onRetry={() => void envs.refetch()}
      />
      <ScheduleTimingFields
        expression={expression}
        timezone={timezone}
        summary={cronScheduleLabel(expression, app.locale)}
        disabled={create.isPending}
        onExpression={(next) => { markOwned("expression"); setExpression(next); }}
        onTimezone={(next) => { markOwned("timezone"); setTimezone(next); }}
      />
      <TextAreaField
        label={uiText("Kickoff message")}
        rows={3}
        value={message}
        onChange={(e) => { markOwned("message"); setMessage(e.target.value); }}
      />
      {create.error instanceof Error && <ApiProblemNotice error={create.error} />}
      <div className="row" style={{ justifyContent: "flex-end" }}>
        <Button onClick={onClose}>
          {uiText("Cancel")}
        </Button>
        <Button variant="primary" disabled={create.isPending || !agentId || !sessionEnvironmentAvailable(envId, envs.data?.data, defaultEnvironmentId)} onClick={() => create.mutate()}>
          {uiText("Create")}
        </Button>
      </div>
    </Modal>
  );
}

export default function DeploymentsSurface() {
  useTranslationUpdates();
  const app = useApp();
  const { ws: wsId = "default" } = useParams();
  const [searchParams, setSearchParams] = useSearchParams();
  const qc = useQueryClient();
  const confirm = useConfirm();
  const toast = useToast();
  const capabilities = useConfigCapabilities();
  const assistantAvailable = hasSurface(capabilities.data, "managed_runtime");
  const proposalSessionId = searchParams.get("assistant_session") ?? undefined;
  const proposalCallId = searchParams.get("deployment_proposal") ?? undefined;
  const routeCreateRequested = searchParams.get("create") === "1" || Boolean(proposalCallId);
  const [creating, setCreating] = useState(() => routeCreateRequested);
  useEffect(() => {
    if (routeCreateRequested) setCreating(true);
  }, [routeCreateRequested]);
  const closeCreateModal = () => {
    setCreating(false);
    if (searchParams.has("create") || searchParams.has("deployment_proposal")) {
      setSearchParams((current) => {
        const next = new URLSearchParams(current);
        next.delete("create");
        next.delete("deployment_proposal");
        return next;
      }, { replace: true });
    }
  };
  const [lastRun, setLastRun] = useState<DeploymentRun | null>(null);
  const deployments = useQuery({
    queryKey: ["deployments", wsId],
    queryFn: () => api.get<Page<Deployment>>(ws("/v1/deployments")),
    refetchInterval: 30_000,
  });
  const runs = useQuery({
    queryKey: ["deployment-runs", wsId],
    queryFn: () => api.get<CursorPage<DeploymentRun>>(ws("/v1/deployment_runs")),
    refetchInterval: 15_000,
  });
  const act = useMutation({
    mutationFn: ({ id, action }: { id: string; action: string }) =>
      api.post<Deployment | DeploymentRun>(ws(`/v1/deployments/${id}/${action}`)),
    onSuccess: (result, variables) => {
      if (variables.action === "run") setLastRun(result as DeploymentRun);
      void qc.invalidateQueries({ queryKey: ["deployments", wsId] });
      void qc.invalidateQueries({ queryKey: ["deployment-runs", wsId] });
    },
    onError: (cause) => toast.err(cause instanceof Error ? cause : String(cause)),
  });
  const runAction = async (id: string, action: string) => {
    if (action === "archive") {
      const approved = await confirm({
        title: uiText("Archive this deployment?"),
        body: uiText("Its schedule will stop. Existing runs and sessions remain available."),
        confirmLabel: uiText("Archive"),
      });
      if (!approved) return;
    }
    act.mutate({ id, action });
  };
  const rows = deployments.data?.data ?? [];

  return (
    <>
      <div className="row" style={{ justifyContent: "flex-end", gap: 8 }}>
        {assistantAvailable ? (
          <Button
            variant="ghost"
            onClick={() => window.dispatchEvent(new CustomEvent(ASSISTANT_REQUEST_EVENT, { detail: { requestId: crypto.randomUUID() } }))}
          >
            <Sparkles /> {uiText("Ask Console Assistant")}
          </Button>
        ) : null}
        <Button variant="primary" onClick={() => setCreating(true)}>
          <Plus /> {uiText("New deployment")}
        </Button>
      </div>
      {deployments.error instanceof Error && <ApiProblemNotice intent="read" error={deployments.error} actions={<Button onClick={() => void deployments.refetch()}>{uiText("Try again")}</Button>} />}
      {lastRun && (
        <InlineNotice tone="info" icon={<Check />}>
          <span>
            {uiText("Deployment run created.")}
            {(lastRun.session_id ? <>
              {" "}<Link to={`/w/${wsId}/sessions/${lastRun.session_id}`}>{uiText("Open Session")}</Link>
            </> : null)}
            <TechnicalId value={[lastRun.id, lastRun.session_id].filter(Boolean).join(" · ")} />
            {(lastRun.error ? <span className="err"> · {lastRun.error.message ?? lastRun.error.type}</span> : null)}
          </span>
        </InlineNotice>
      )}
      <Card className="responsive-table-card" style={{ padding: 0 }}>
        <table className="ui-data-grid__table">
          <thead>
            <tr>
              <th>{uiText("Deployment")}</th>
              <th>{uiText("Schedule")}</th>
              <th>{uiText("Next run")}</th>
              <th />
            </tr>
          </thead>
          <tbody>
            {rows.map((d) => (
              <tr key={d.id}>
                <td data-label={uiText("Deployment")}><strong>{entityDisplayName(d.name, identifierLabel(d.id))}</strong><TechnicalId value={d.id} /></td>
                <td data-label={uiText("Schedule")}>
                  <strong>{cronScheduleLabel(d.schedule.expression, app.locale)}</strong>
                  <div className="mut" style={{ fontSize: 12, marginTop: 3 }}>
                    {d.schedule.timezone} · <code>{d.schedule.expression}</code>
                  </div>
                </td>
                <td data-label={uiText("Next run")} className="mut">{dateTimeLabel(d.schedule.upcoming_runs_at?.[0], app.locale)}</td>
                <td className="responsive-table-actions" style={{ textAlign: "end" }}>
                  {(d.archived_at ? (
                    <Pill tone="neutral">{uiText("archived")}</Pill>
                  ) : (
                    <div className="row" style={{ justifyContent: "flex-end" }}>
                      <Button
                        variant="primary"
                        style={{ height: 22 }}
                        disabled={act.isPending}
                        onClick={() => void runAction(d.id, "run")}
                      >
                        {uiText("Run once")}
                      </Button>
                      <Button
                        variant="ghost"
                        style={{ height: 22 }}
                        disabled={act.isPending}
                        onClick={() => void runAction(d.id, d.paused_reason ? "unpause" : "pause")}
                      >
                        {(d.paused_reason ? uiText("Unpause") : uiText("Pause"))}
                      </Button>
                      <Button
                        variant="ghost"
                        style={{ height: 22 }}
                        disabled={act.isPending}
                        onClick={() => void runAction(d.id, "archive")}
                      >
                        {uiText("Archive")}
                      </Button>
                    </div>
                  ))}
                </td>
              </tr>
            ))}
            {!deployments.error && rows.length === 0 && (
              <tr>
                <td colSpan={4} className="mut">
                  {(deployments.isLoading ? "…" : uiText("No Deployments yet. Create one after its Agent has completed a successful Session."))}
                  {!deployments.isLoading && <PageNextStep />}
                </td>
              </tr>
            )}
          </tbody>
        </table>
      </Card>
      <div style={{ marginTop: 18 }}>
        <h2 className="section-title">{uiText("Recent deployment runs")}</h2>
        <p className="hint">{uiText("Every scheduled or manual trigger remains visible and links to the Session it created.")}</p>
      </div>
      {runs.error instanceof Error && <ApiProblemNotice intent="read" error={runs.error} />}
      <Card className="responsive-table-card" style={{ padding: 0 }}>
        <table className="ui-data-grid__table">
          <thead>
            <tr>
              <th>{uiText("Deployment")}</th>
              <th>{uiText("Trigger")}</th>
              <th>{uiText("Result")}</th>
              <th>{uiText("Created")}</th>
            </tr>
          </thead>
          <tbody>
            {(runs.data?.data ?? []).map((run) => {
              const deployment = rows.find((candidate) => candidate.id === run.deployment_id);
              const result = deploymentRunPresentation(run);
              return (
                <tr key={run.id}>
                  <td data-label={uiText("Deployment")}>
                    <strong>{entityDisplayName(deployment?.name, identifierLabel(run.deployment_id))}</strong>
                    <TechnicalId value={run.id} />
                  </td>
                  <td data-label={uiText("Trigger")}>
                    <Pill tone="neutral">
                      {(run.trigger_context?.type === "schedule" ? uiText("scheduled") : uiText("manual"))}
                    </Pill>
                  </td>
                  <td data-label={uiText("Result")}>
                    {(result === "failed" ? (
                      <span><Pill tone="danger">{uiText("failed")}</Pill><span className="err"> {run.error?.message ?? run.error?.type}</span></span>
                    ) : (result === "session_created" ? (
                      <span className="row">
                        <Pill tone="ok">{uiText("Session created")}</Pill>
                        <Link to={`/w/${wsId}/sessions/${run.session_id}`}>{uiText("Open Session")} <ArrowRight /></Link>
                      </span>
                    ) : (
                      <Pill tone="warn">{uiText("starting")}</Pill>
                    )))}
                  </td>
                  <td data-label={uiText("Created")} className="mut">{dateTimeLabel(run.created_at, app.locale)}</td>
                </tr>
              );
            })}
            {(runs.data?.data.length ?? 0) === 0 && (
              <tr><td colSpan={4} className="mut">{(runs.isLoading ? "…" : uiText("No Deployment runs yet. Use Run once to verify the first result before relying on the schedule."))}</td></tr>
            )}
          </tbody>
        </table>
      </Card>
      {creating && (
        <CreateModal
          onClose={closeCreateModal}
          assistantAvailable={assistantAvailable}
          proposalSessionId={proposalSessionId}
          proposalCallId={proposalCallId}
        />
      )}
    </>
  );
}
