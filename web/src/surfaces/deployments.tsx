// @formal surface requirement=platform.resilience.failure_safety
// @formal reason: Deployment queries and mutations render externally scheduled work; UI state is not
// @formal reason: failure-safety proof.
import { textForLocale } from "../i18n";
import ApiProblemNotice from "../components/app/ApiProblemNotice";
import { text as uiText, useTranslationUpdates } from "../i18n";
import { ArrowRight, Check, Plus } from "@awaken/ui/icons";
import { InlineNotice, Button, Card } from "@awaken/ui";
// Workspace · Deployments: schedule an Agent to run on a cron
// (Managed Agents `/v1/deployments`). Each firing creates a session from the
// deployment's initial_events, running the agent in its environment.

import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { useState } from "react";
import { Link, useParams } from "react-router";
import { Modal, Pill, SelectField, TechnicalId, TextAreaField, TextField, useConfirm, useToast } from "../components/ui";
import { api, DEFAULT_ENVIRONMENT_ID, ws } from "../lib/api/client";
import type { AgentConfigList, CursorPage, Deployment, DeploymentRun, Page } from "../lib/api/types";
import { useApp, type Locale } from "../lib/app-state";
import { localeTag } from "../lib/format";
import { authoredAgents } from "../lib/visible-agents";
import { dateTimeLabel, entityDisplayName, identifierLabel } from "../lib/presentation";
import { sessionEnvironmentAvailable, useDefaultEnvironment, useSessionEnvironments } from "../lib/session-environments";
import SessionEnvironmentPicker from "../components/session/SessionEnvironmentPicker";
import { PageNextStep } from "../components/app/PageIntentHeader";


function cronTime(hour: number, minute: number, locale: Locale): string {
  return new Intl.DateTimeFormat(localeTag(locale), {
    hour: "numeric",
    minute: "2-digit",
    hour12: locale === "en",
    timeZone: "UTC",
  }).format(new Date(Date.UTC(2026, 0, 1, hour, minute)));
}

/** Present the common schedules Awaken creates without hiding their exact cron.
 * Unusual expressions remain explicitly identified as cron instead of being
 * guessed into an inaccurate promise. */
export function cronScheduleLabel(expression: string, locale: Locale): string {
  const fields = expression.trim().split(/\s+/);
  if (fields.length !== 5) return textForLocale(locale, "Custom cron schedule");
  const [minuteText, hourText, dayOfMonth, month, dayOfWeek] = fields;
  const minute = Number(minuteText);
  const hour = Number(hourText);
  if (minuteText.startsWith("*/") && hourText === "*" && dayOfMonth === "*" && month === "*" && dayOfWeek === "*") {
    const interval = Number(minuteText.slice(2));
    if (Number.isInteger(interval) && interval > 0) {
      return textForLocale(locale, "Every {value0} minutes", { values: { value0: interval } });
    }
  }
  if (!Number.isInteger(minute) || minute < 0 || minute > 59 || !Number.isInteger(hour) || hour < 0 || hour > 23) {
    return textForLocale(locale, "Custom cron schedule");
  }
  if (dayOfMonth !== "*" || month !== "*") return textForLocale(locale, "Custom cron schedule");
  const time = cronTime(hour, minute, locale);
  if (dayOfWeek === "*") return textForLocale(locale, "Every day at {value0}", { values: { value0: time } });
  if (dayOfWeek === "1-5") return textForLocale(locale, "Weekdays at {value0}", { values: { value0: time } });
  const weekday = Number(dayOfWeek) === 7 ? 0 : Number(dayOfWeek);
  if (Number.isInteger(weekday) && weekday >= 0 && weekday <= 6) {
    const day = new Intl.DateTimeFormat(localeTag(locale), {
      weekday: locale === "zh" ? "short" : "long", timeZone: "UTC",
    }).format(new Date(Date.UTC(2026, 0, 4 + weekday)));
    return textForLocale(locale, "Every {value0} at {value1}", { values: { value0: day, value1: time } });
  }
  return textForLocale(locale, "Custom cron schedule");
}

export function deploymentRunPresentation(run: DeploymentRun): "failed" | "session_created" | "starting" {
  if (run.error) return "failed";
  if (run.session_id) return "session_created";
  return "starting";
}

function CreateModal({ onClose }: { onClose: () => void }) {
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
  const [expression, setExpression] = useState("0 20 * * 5");
  const [timezone, setTimezone] = useState("UTC");
  const [message, setMessage] = useState("Run the scheduled task.");

  // Published config agents are the deployable set — the same source the console
  // authors against (/v1/config/agents), not the managed registry projection.
  const agents = useQuery({
    queryKey: ["config-agents", workspace],
    queryFn: () => api.get<AgentConfigList>(ws("/v1/config/agents")),
  });
  const envs = useSessionEnvironments();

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
        <TextField
          label={uiText("Name")}
          value={name}
          onChange={(e) => setName(e.target.value)}
          placeholder={uiText("nightly-report")}
        />
        <SelectField label={uiText("Agent")} value={agentId} onChange={(e) => setAgentId(e.target.value)}>
          <option value="">{uiText("Select an agent…")}</option>
          {authoredAgents(agents.data?.data)
            .filter((a) => a.published)
            .map((a) => (
              <option key={a.id} value={a.id}>
                {entityDisplayName(a.name, identifierLabel(a.id))}
              </option>
            ))}
        </SelectField>
        <SessionEnvironmentPicker value={envId} onChange={setSelectedEnvId} environments={envs.data?.data}
          disabled={create.isPending} error={envs.error instanceof Error ? envs.error : null}
          onRetry={() => void envs.refetch()} />
        <div className="ui-field">
          <label>{uiText("Cron expression")}</label>
          <input className="ui-input mono" value={expression} onChange={(e) => setExpression(e.target.value)} placeholder="0 20 * * 5" />
          <span className="mut">
            {cronScheduleLabel(expression, app.locale)} · {uiText("Each firing creates a separate Session.")}
          </span>
        </div>
        <TextField
          label={uiText("Timezone")}
          mono
          value={timezone}
          onChange={(e) => setTimezone(e.target.value)}
          placeholder="UTC"
        />
        <TextAreaField
          label={uiText("Kickoff message")}
          rows={3}
          value={message}
          onChange={(e) => setMessage(e.target.value)}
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
  const qc = useQueryClient();
  const confirm = useConfirm();
  const toast = useToast();
  const [creating, setCreating] = useState(false);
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
      <div className="row" style={{ justifyContent: "space-between" }}>
        <span />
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
                <td className="responsive-table-actions" style={{ textAlign: "right" }}>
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
      {creating && <CreateModal onClose={() => setCreating(false)} />}
    </>
  );
}
