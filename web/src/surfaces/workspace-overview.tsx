// @formal surface requirement=product.admin_console.console_workflows
// @formal reason: Workspace overview routing and queries project the current product context without
// @formal reason: selecting server authority.
import { text as uiText, useTranslationUpdates } from "../i18n";
import { Check, ChevronRight, TriangleAlert } from "@awaken/ui/icons";
import { Button, Card, Skeleton } from "@awaken/ui/core";
import ApiProblemNotice from "../components/app/ApiProblemNotice";
// Workspace · Overview: one setup checklist, exception-first Needs You strip, then drafts and recent work in the active scope.
// session list (GET /v1/sessions via ws()). Observation only — the console
// operates the platform; end users interact through the SDK.

import { skipToken, useQuery, useQueryClient } from "@tanstack/react-query";
import { isManagedSessionActiveStatus, managedSessionPresentationPhase, managedSessionStatusPresentation, projectManagedSessionRuntime } from "@awaken/managed-session-projection";
import { Link, useNavigate, useParams } from "react-router";
import { api, ws } from "../lib/api/client";
import type { AgentConfigList, ListSessionsResponse, Session, SessionEvent } from "../lib/api/types";
import type { ReactNode } from "react";
import { useApp } from "../lib/app-state";
import { hasSurface, navPath } from "../lib/navigation/paths";
import { SETUP_STEPS, nextSetupStep, setupStepDestination, setupStepDetail, setupStepDone, setupStepLabel, type SetupFacts, type SetupStep } from "../lib/setup-journey";
import { useModels } from "../lib/useModels";
import { useConfigCapabilities } from "../lib/useConfigCapabilities";
import { StatusPill } from "./sessions";
import { TechnicalId } from "../components/ui";
import { entityDisplayName, identifierLabel, sessionDisplayTitle } from "../lib/presentation";
import { authoredAgents } from "../lib/visible-agents";
import { sessionHistoryQuery, sessionProjectionErrorKey } from "../lib/useSessionLog";

export default function WorkspaceOverviewSurface() {
  useTranslationUpdates();
  const app = useApp();
  const { ws: wsId = "default" } = useParams();
  const capabilities = useConfigCapabilities();
  const managedRuntime = hasSurface(capabilities.data, "managed_runtime");
  const steps = SETUP_STEPS.filter((step) => {
    const surface = setupStepDestination(step).surface;
    return !surface || hasSurface(capabilities.data, surface);
  });
  const models = useModels();
  const sessions = useQuery({
    queryKey: ["sessions", wsId],
    queryFn: () => api.get<ListSessionsResponse>(ws("/v1/sessions")),
    refetchInterval: 15_000,
    enabled: managedRuntime,
  });
  const agents = useQuery({
    queryKey: ["config-agents", wsId],
    queryFn: () => api.get<AgentConfigList>(ws("/v1/config/agents")),
  });
  const authored = authoredAgents(agents.data?.data);
  const drafts = authored.filter((agent) => !agent.published && !agent.archived_at).slice(0, 3);
  const rows = sessions.data?.data ?? [];
  const active = rows.filter((s) => !s.archived_at);
  const runningSessions = active.filter((s) => isManagedSessionActiveStatus(s.status));
  const runningSessionIds = new Set(runningSessions.map((s) => s.id));
  const unknownStatusSessions = active.filter(
    (s) => !runningSessionIds.has(s.id) && managedSessionStatusPresentation(s.status) === "unknown",
  );
  const attentionSessions = [...runningSessions, ...unknownStatusSessions].slice(0, 4);
  const modelsBlocked = !models.loading && !models.error && models.all.length > 0 && models.ready.length === 0;
  const running = runningSessions.length;
  const recent = active.slice(0, 5);
  const facts: SetupFacts = {
    modelReady: models.loading || models.error ? undefined : models.ready.length > 0,
    agentPublished: agents.data ? authoredAgents(agents.data.data).some((agent) => agent.published && !agent.archived_at) : undefined,
  };
  const firstRun = rows.find(session => authored.some(agent => agent.id === session.agent.id && agent.published && !agent.archived_at));

  const setupLoading = capabilities.isPending || models.loading || agents.isLoading || (managedRuntime && sessions.isLoading);
  const setupError = capabilities.error ?? models.error ?? agents.error ?? (managedRuntime ? sessions.error : null);
  const retrySetup = () => { void capabilities.refetch(); models.retry(); void agents.refetch(); if (managedRuntime) void sessions.refetch(); };
  return (
    <div className="workspace-overview">
      {setupLoading ? <div role="status" aria-label={uiText("Loading Workspace data…")}><Skeleton height={80} /></div>
        : setupError ? <ApiProblemNotice intent="read" announce={false} error={setupError} actions={<Button onClick={retrySetup}>{uiText("Try again")}</Button>} />
          : firstRun ? <FirstRunChecklist key={`${wsId}:${firstRun.id}`} steps={steps} facts={facts} workspaceId={wsId} session={firstRun} />
            : <SetupChecklist steps={steps} facts={{ ...facts, runResultAvailable: false }} workspaceId={wsId} />}
      {!setupLoading && !setupError && (modelsBlocked || (managedRuntime && attentionSessions.length > 0)) ? (
        <section aria-label={uiText("Needs you")} className="needs-you-panel">
          <div className="needs-you-panel__head">
            <span className="row" style={{ gap: 8 }}>
              <TriangleAlert className="needs-you-panel__icon" aria-hidden="true" />
              <h2>{uiText("Needs you")}</h2>
            </span>
            <span className="mut">{uiText("Active Sessions and model readiness issues that need inspection.")}</span>
          </div>
          <ul className="needs-you-panel__list">
            {modelsBlocked ? (
              <li className="needs-you-panel__item">
                <div className="needs-you-panel__copy">
                  <strong>{uiText("No executable model is ready")}</strong>
                  <span className="mut">
                    {uiText("{value0} catalog models discovered, but none have a verified execution path.", { values: { value0: models.all.length } })}
                  </span>
                </div>
                <Link className="needs-you-panel__link" to={`/w/${encodeURIComponent(wsId)}/models?from=overview`}>
                  {uiText("Inspect models")} <ChevronRight aria-hidden="true" />
                </Link>
              </li>
            ) : null}
            {managedRuntime ? attentionSessions.map((session) => (
              <li key={session.id} className="needs-you-panel__item">
                <div className="needs-you-panel__copy">
                  <strong>{sessionDisplayTitle(session.title, session.agent.id, app.locale)}</strong>
                  <span className="mut">{entityDisplayName(session.agent.name, identifierLabel(session.agent.id))}</span>
                </div>
                <div className="row" style={{ gap: 10 }}>
                  <StatusPill session={session} />
                  <Link className="needs-you-panel__link" to={`/w/${encodeURIComponent(wsId)}/sessions/${encodeURIComponent(session.id)}?from=overview`}>
                    {uiText("Open Session")} <ChevronRight aria-hidden="true" />
                  </Link>
                </div>
              </li>
            )) : null}
          </ul>
        </section>
      ) : null}
      {agents.isLoading ? <Skeleton height={80} /> : drafts.length ? <section aria-label={uiText("Continue editing")} className="overview-drafts">
        <h2>{uiText("Continue editing")}</h2>
        <div className="overview-draft-grid">{drafts.map((agent) => <Link key={agent.id} className="overview-draft-card" to={`/w/${encodeURIComponent(wsId)}/agents/${encodeURIComponent(agent.id)}`}>
          <strong>{entityDisplayName(agent.name, identifierLabel(agent.id))}</strong>
          <span>{uiText("draft")} <ChevronRight aria-hidden="true" /></span>
        </Link>)}</div>
      </section> : null}
      {managedRuntime && <>
      <Card className="responsive-table-card" style={{ padding: 0 }}>
        <div className="row session-ledger__header" style={{ padding: "13px 16px" }}>
          <span className="ledger-signal" aria-hidden="true" />
          <h2 style={{ margin: 0, fontSize: 14 }}>{uiText("Recent Sessions")}</h2>
          <span className="mut">{uiText("newest first")}</span>
          {sessions.data && <span className="mut overview-session-counts">
            {uiText("{value0} active · {value1} running", { values: { value0: active.length, value1: running } })}
          </span>}
        </div>
        <table className="ui-data-grid__table">
          <thead>
            <tr><th>{uiText("Session")}</th><th>Agent</th><th>{uiText("State")}</th><th><span className="sr-only">{uiText("Open")}</span></th></tr>
          </thead>
          <tbody>
            {recent.map((s) => (
              <tr key={s.id}>
                <td data-label={uiText("Session")}>
                  <Link to={`/w/${encodeURIComponent(wsId)}/sessions/${encodeURIComponent(s.id)}`}><strong>{sessionDisplayTitle(s.title, s.agent.id, app.locale)}</strong></Link>
                  <TechnicalId value={s.id} />
                </td>
                <td data-label="Agent">{entityDisplayName(s.agent.name, identifierLabel(s.agent.id))}</td>
                <td data-label={uiText("State")}>
                  <StatusPill session={s} />
                </td>
                <td style={{ textAlign: "end", color: "var(--fg3)" }}><ChevronRight /></td>
              </tr>
            ))}
            {!sessions.error && recent.length === 0 && (
              <tr>
                <td className="mut" colSpan={4}>
                  {(sessions.isLoading ? "…" : uiText("No Session evidence yet. Publish an Agent and complete a real run to establish the first result."))}
                </td>
              </tr>
            )}
          </tbody>
        </table>
      </Card></>}
    </div>
  );
}

/** A recorded reply is inspectable output, never human review or acceptance.
 * Session existence, live preview and a still-active/failed Run cannot prove it. */
export function firstRunReplyAvailable(session: Session, events: readonly SessionEvent[]): boolean {
  const runtime = projectManagedSessionRuntime(events);
  if (managedSessionPresentationPhase(runtime, session.status) !== "idle" || runtime.pendingToolIds.size > 0 || runtime.resolvingInputIds.size > 0) return false;
  return events.some(event => event.type === "agent.message" && event.content.some(block =>
    block.type === "text" && Boolean(block.text.trim())));
}

/** One selected existing Session, using the conversation's complete history
 * reader/cache. No SSE, privileged tool-review read or mutation is started. */
function FirstRunChecklist({ steps, facts, workspaceId, session }: {
  steps: readonly SetupStep[]; facts: SetupFacts; workspaceId: string; session: Session;
}) {
  const qc = useQueryClient();
  const historyKey = ["session-events", workspaceId, session.id];
  const health = useQuery<Error | null>({ queryKey: sessionProjectionErrorKey(historyKey), queryFn: skipToken, enabled: false });
  const result = useQuery({
    ...sessionHistoryQuery(qc, ws(`/v1/sessions/${encodeURIComponent(session.id)}`), historyKey),
    refetchInterval: isManagedSessionActiveStatus(session.status) ? 5_000 : false,
  });
  const readError = health.data ?? result.error;
  const available = result.isSuccess && health.data === null && !readError ? firstRunReplyAvailable(session, result.data) : undefined;
  const status = result.isPending ? <span role="status">{uiText("Loading run evidence…")}</span>
    : readError ? <ApiProblemNotice intent="read" error={readError} actions={<Button onClick={() => void result.refetch()}>{uiText("Retry read")}</Button>} />
      : <span>{uiText(available
        ? "A reply is recorded. Inspect it in the Session; this is not a review or acceptance receipt."
        : isManagedSessionActiveStatus(session.status)
          ? "The Session is still running. A completed result has not been established."
          : "A Session has been created. Open it to inspect its execution and result.")}</span>;
  return <SetupChecklist steps={steps} facts={{ ...facts, runResultAvailable: available }} workspaceId={workspaceId}
    run={{ href: `/w/${encodeURIComponent(workspaceId)}/sessions/${encodeURIComponent(session.id)}`, status }} />;
}

/** The single first-use checklist. The first step that is not done carries
 * the page's one primary action; once the work steps are done it folds away. */
function SetupChecklist({ steps, facts, workspaceId, run }: {
  steps: readonly SetupStep[]; facts: SetupFacts; workspaceId: string;
  run?: { href: string; status: ReactNode };
}) {
  useTranslationUpdates();
  const nav = useNavigate();
  const next = nextSetupStep(steps, facts);
  // Integration is a subsequent guide, not an unprovable completion target.
  // These are derived views of the same steps/facts, never persisted progress.
  const milestones = steps.filter((step) => step !== "integrate");
  const doneCount = milestones.filter((step) => setupStepDone(step, facts)).length;
  const settled = next === undefined || next === "integrate";
  const firstReplyRecorded = next === "integrate" && facts.runResultAvailable === true;
  const list = <ol className="setup-checklist__steps">
    {steps.map((step, index) => {
      const done = setupStepDone(step, facts);
      const path = step === "run" && run ? run.href : navPath(setupStepDestination(step), workspaceId);
      return <li key={step} className="setup-checklist__step" data-state={done ? "done" : step === next ? "current" : "upcoming"}
        aria-current={step === next ? "step" : undefined}>
        <span className="setup-checklist__marker" aria-hidden="true">{done ? <Check /> : index + 1}</span>
        <div className="setup-checklist__text">
          <strong>{setupStepLabel(step)}</strong>
          <span className="mut">{setupStepDetail(step)}</span>
          {step === "run" && run ? <div className="mut">{run.status}</div> : null}
        </div>
        {step === next
          ? <Button variant="primary" onClick={() => nav(path)}>{step === "run" && run ? uiText("Open Session") : setupStepLabel(step)} <ChevronRight aria-hidden="true" /></Button>
          : <Link to={path}>{done ? uiText("Review") : uiText("Open")}</Link>}
      </li>;
    })}
  </ol>;
  const summary = uiText("{value0} of {value1} done", { values: { value0: doneCount, value1: milestones.length } });
  return settled
    ? <details className="setup-checklist">
      <summary><strong>{uiText(firstReplyRecorded ? "First reply recorded" : "Get started")}</strong> <span className="mut">{summary}</span></summary>
      {list}
    </details>
    : <section className="setup-checklist" aria-label={uiText("Get started")}>
      <h2><span>{uiText("Get started")}</span> <span className="mut">{summary}</span></h2>
      {list}
    </section>;
}
