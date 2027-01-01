// @formal surface requirement=protocol.ui_adapters.stream_projection
// @formal reason: Local observation age is presentation only, never execution or Worker authority.
import { useEffect, useState } from "react";
import { Button, InlineNotice } from "@awaken/ui/core";
import { text as uiText, useTranslationUpdates } from "../../i18n";
import type { SessionLog } from "../../lib/useSessionLog";
import { Link } from "react-router";
import ApiProblemNotice from "../app/ApiProblemNotice";
import { useApp } from "../../lib/app-state";
import { activeSessionRun, placementBlockerMessage, useSessionExecutionEvidence, useSessionRunDispatch } from "../../lib/session-execution-evidence";

type Observation = Pick<SessionLog, "log" | "preview" | "presentation" | "runtime" | "loadError" | "projectionError" | "sendError" | "refetch">;

/** The same committed/preview coordinates do not become progress merely
 * because an unchanged HTTP history was read again. No clocks cross owners. */
export function sessionActivityCoordinate({ log, preview }: Pick<Observation, "log" | "preview">): string {
  const last = log.at(-1);
  return JSON.stringify([log.length, last?.id, last?.processed_at, preview.eventId, preview.text, preview.thinking]);
}

export function hasQuietSessionActivity(observation: Observation, quietForMs: number): boolean {
  return observation.presentation.active && observation.presentation.pendingToolIds.size === 0
    && !observation.loadError && !observation.projectionError && !observation.sendError
    && !observation.runtime.latestError && Number.isFinite(quietForMs) && quietForMs >= 30_000;
}

/** A notice over the existing conversation controller, not a timeout policy.
 * The original controller alone admits messages, approvals and interrupts. */
export default function SessionProgressNotice({ observation, sessionBase }: { observation: Observation; sessionBase?: string }) {
  useTranslationUpdates();
  const coordinate = sessionActivityCoordinate(observation);
  const active = observation.presentation.active;
  const waitingForHuman = observation.presentation.pendingToolIds.size > 0;
  const hasError = Boolean(observation.loadError || observation.projectionError || observation.sendError || observation.runtime.latestError);
  const [quiet, setQuiet] = useState({ coordinate, elapsed: 0 });
  useEffect(() => {
    setQuiet({ coordinate, elapsed: 0 });
    if (!active || waitingForHuman || hasError) return;
    const started = performance.now();
    const timer = setInterval(() => setQuiet({ coordinate, elapsed: performance.now() - started }), 1_000);
    return () => clearInterval(timer);
  }, [coordinate, active, waitingForHuman, hasError]);
  if (!hasQuietSessionActivity(observation, quiet.coordinate === coordinate ? quiet.elapsed : 0)) return null;
  return <><InlineNotice tone="warning" role="status" title={uiText("No recent activity")}
    actions={<Button onClick={observation.refetch}>{uiText("Retry history")}</Button>}>
    {uiText("No new activity has been observed for 30 seconds. The run may still be working. Refresh its history before sending this task again.")}
  </InlineNotice>{sessionBase ? <WaitingRunDetails base={sessionBase} /> : null}</>;
}

/** This mounts only for a long wait. Reads share the inspector's original
 * query definition; Run-specific data can never survive a changed identity. */
function WaitingRunDetails({ base }: { base: string }) {
  const app = useApp();
  const evidence = useSessionExecutionEvidence(base, { refetchInterval: 5_000 });
  const run = activeSessionRun(evidence.data, base);
  const dispatch = useSessionRunDispatch(base, run);
  const error = evidence.error ?? dispatch.error;
  const retry = () => { void evidence.refetch(); if (run) void dispatch.refetch(); };
  if (error) return <ApiProblemNotice intent="read" error={error} actions={<Button onClick={retry}>{uiText("Retry read")}</Button>} />;
  if (evidence.isLoading || run && dispatch.isLoading) return <p role="status">{uiText("Loading original execution observations…")}</p>;
  const current = dispatch.data;
  const readiness = current?.phase === "admission_pending" ? current.readiness : undefined;
  return <section className="stack" aria-label={uiText("Worker compatibility")}>
    <strong>{uiText("Worker compatibility")}</strong>
    <p className="mut">{uiText("This Run retains its frozen Environment and Agent version. Editing the current Agent does not rewrite it.")}</p>
    {readiness ? <>
      <p className="mut">{uiText("Compatibility is an observation, not proof of admission or completion. Check the original history before resending.")}</p>
      <small>{uiText("Last checked")} <time dateTime={new Date(readiness.observed_at_ms).toISOString()}>{new Date(readiness.observed_at_ms).toLocaleString(app.locale)}</time></small>
      <p>{uiText("Compatible Workers: {value0}", { values: { value0: readiness.compatible_workers } })}</p>
      {readiness.compatible_workers === 0 ? <ul>{readiness.blockers.map((blocker, index) => <li key={`${blocker.code}:${index}`}>
        {uiText(placementBlockerMessage(blocker.code))}
        {blocker.capability ? <details><summary>{uiText("Technical details")}</summary><code>{blocker.capability}</code></details> : null}
      </li>)}</ul> : null}
    </> : <p>{uiText(current?.phase === "admitted" ? "Dispatch has admitted this Run. New execution activity has not yet been observed."
      : current?.phase === "recovery_pending" ? "Execution recovery has not settled. Check the original Run before retrying."
        : "This deployment did not provide Worker compatibility details.")}</p>}
    <div className="row">
      <Link to={`/w/${encodeURIComponent(app.workspaceId)}/environments`}>{uiText("Open Environments")}</Link>
      <Link to={`/w/${encodeURIComponent(app.workspaceId)}/models`}>{uiText("Open Models")}</Link>
      <Button onClick={retry}>{uiText("Refresh status")}</Button>
    </div>
  </section>;
}
