// @formal evidence session.runtime_projection_distinguishes_pending_resolving_and_processed_tools_and_fails_closed
// @formal surface requirement=session.lifecycle.session_state
// @formal reason: Session detail queries and commands project durable Session state into browser
// @formal reason: workflows.
import { agentEditorPath, hasSurface } from "../lib/navigation/paths";
import { useConfigCapabilities } from "../lib/useConfigCapabilities";
import { editorDestinationForPath } from "../components/agent/agent-editor-navigation";
import { text as uiText, useTranslationUpdates, RichText as UiText } from "../i18n";
import ApiProblemNotice from "../components/app/ApiProblemNotice";
import { ArrowRight, Flag, Package, Pencil, Square } from "@awaken/ui/icons";
import { Button, Card, InlineNotice, TabNav, TabNavItem } from "@awaken/ui/core";
import { LiveActivityGlyph } from "@awaken/ui/glassbox";
import { AgentTermHelp } from "../components/glassbox/AgentTermHelp";
// Session detail: header actions (rename/archive/interrupt) + an
// agent/properties aside around the shared TranscriptView. This surface owns
// exactly one live SessionLog; header, chat, approvals, and trace consume it.

import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { useEffect, useState } from "react";
import { Link, useParams, useSearchParams } from "react-router";
import SessionExecutionDetails from "../components/session/SessionExecutionDetails";
import { useSessionExecutionEvidence, sessionRuntime } from "../lib/session-execution-evidence";
export { sessionRuntime } from "../lib/session-execution-evidence";
import SessionConfigurationDetails from "../components/session/SessionConfigurationDetails";
import { TranscriptView } from "../components/session/Transcript";
import SessionFiles from "../components/session/SessionFiles";
import SessionIntegrations from "../components/session/SessionIntegrations";
import SessionThreads from "../components/session/SessionThreads";
import SessionControlsPanel from "../components/session/SessionControlsPanel";
import { Drawer, Modal, Pill, TechnicalId, TextField, useConfirm, useToast } from "../components/ui";
import { PageHelp } from "../components/app/PageIntentHeader";
import { api, ws } from "../lib/api/client";
import type { Environment, Page, Session, SessionAgent } from "../lib/api/types";
import { mcpToolsetPolicySummary, type McpToolsetPolicySummary } from "../lib/agent-toolsets";
import { useApp } from "../lib/app-state";
import { formatDateTime } from "../lib/format";
import { sessionDisplayTitle } from "../lib/presentation";
import { sessionErrorText } from "../lib/session-log";
import { useSessionLog } from "../lib/useSessionLog";
import QuickstartIntegrateNotice from "../components/session/QuickstartIntegrateNotice";
import SessionOutcomeDialog from "../components/session/SessionOutcomeDialog";
import { sessionDetailLiveStream, sessionPrimaryView, sessionSummaryRefetchInterval, sessionViewFromSearch, sessionViewSearch } from "../lib/session-view";
export { sessionDetailLiveStream, sessionSummaryRefetchInterval };
import {
  type OutcomeDraft,
  activeOutcome,
  defineOutcomeEvent,
  outcomeDraftComplete,
} from "../lib/session-outcome";

/** The agent's model can arrive as a bare id or a `{ id }` object — coerce to text. */
function modelText(m: unknown): string {
  if (typeof m === "string") return m;
  if (m && typeof m === "object" && "id" in m) return String((m as { id: unknown }).id);
  return "";
}

export function sessionEnvironmentName(
  environmentId: string | null | undefined,
  environments: Environment[] | undefined,
  defaultLabel: string,
): string {
  if (!environmentId) return defaultLabel;
  return environments?.find((environment) => environment.id === environmentId)?.name || environmentId;
}

interface MonetaryAmount {
  amount: string;
  currency: string;
}

/** Managed Agents currently prices in USD minor units. Keep the wire integer as
 * text until display so a cost never gains binary floating-point rounding. */
export function managedMoneyLabel(value: MonetaryAmount | null | undefined): string | null {
  if (!value || !/^-?\d+$/.test(value.amount)) return null;
  const negative = value.amount.startsWith("-");
  const digits = negative ? value.amount.slice(1) : value.amount;
  const padded = digits.padStart(3, "0");
  const major = padded.slice(0, -2).replace(/^0+(?=\d)/, "");
  const minor = padded.slice(-2);
  return `${value.currency} ${negative ? "-" : ""}${major}.${minor}`;
}

export function outcomeTone(result: string): "ok" | "warn" | "danger" | "neutral" {
  if (result === "satisfied") return "ok";
  if (result === "failed" || result === "max_iterations_reached") return "danger";
  if (result === "running" || result === "evaluating" || result === "needs_revision") return "warn";
  return "neutral";
}

export interface SessionMcpPolicy extends McpToolsetPolicySummary {
  name: string;
}

export interface SessionConfigDestination {
  kind: "instructions" | "tools" | "integrations" | "knowledge" | "orchestration";
  href: string;
  count?: number;
}

/** Route runtime evidence back to the one configuration aggregate that owns it.
 * These links intentionally target the current draft: the Managed Session
 * snapshot remains the authority for this run, while edits can only affect a
 * later publication and new Sessions. */
export function sessionConfigDestinations(
  workspaceId: string,
  agent: SessionAgent | undefined,
  fromSessionId?: string,
): SessionConfigDestination[] {
  if (!agent?.id) return [];
  const intent: Record<string, string> = fromSessionId ? { from: `session:${fromSessionId}` } : {};
  const repairPath = (field: string) => agentEditorPath(workspaceId, agent.id, editorDestinationForPath(field).section, intent);
  const destinations: SessionConfigDestination[] = [
    { kind: "instructions", href: repairPath("system") },
  ];
  if ((agent.tools?.length ?? 0) > 0) {
    destinations.push({ kind: "tools", href: repairPath("tools"), count: agent.tools?.length });
  }
  const integrations = (agent.mcp_servers?.length ?? 0) + (agent.skills?.length ?? 0);
  if (integrations > 0) {
    destinations.push({ kind: "integrations", href: repairPath("skills"), count: integrations });
  }
  const multiagentCount = agent.multiagent && "agents" in agent.multiagent
    ? (agent.multiagent.agents?.length ?? 0)
    : 0;
  if (multiagentCount > 0) {
    destinations.push({ kind: "orchestration", href: repairPath("multiagent"), count: multiagentCount });
  }
  return destinations;
}

/** Project the immutable Agent snapshot already returned by the Managed Session
 * API. This is read-only execution evidence, not another configuration source. */
export function sessionMcpPolicies(agent: SessionAgent | undefined): SessionMcpPolicy[] {
  return (agent?.mcp_servers ?? []).map((server) => ({
    name: server.name,
    ...mcpToolsetPolicySummary(agent?.tools ?? [], server.name),
  }));
}

/** Remove only presentational Quickstart provenance; Session view and exact
 * event coordinates remain owned by the existing URL projection. */
export function withoutQuickstartProvenance(searchParams: URLSearchParams): URLSearchParams {
  const next = new URLSearchParams(searchParams);
  next.delete("from");
  return next;
}

export default function SessionDetailSurface() {
  useTranslationUpdates();
  const app = useApp();
  const { ws: wsId = "default", sid = "" } = useParams();
  const [searchParams, setSearchParams] = useSearchParams();
  const fromQuickstart = searchParams.get("from") === "quickstart";
  const capabilities = useConfigCapabilities();
  const assistantAvailable = hasSurface(capabilities.data, "managed_runtime");
  const qc = useQueryClient();
  const confirm = useConfirm();
  const toast = useToast();
  // Workspace-scoped via ws() (tenancy is an edge aspect); flat under default scope.
  const base = ws(`/v1/sessions/${sid}`);
  const eventsKey = ["session-events", wsId, sid];
  const selectedEventId = searchParams.get("event")?.trim() || undefined;
  const view = sessionViewFromSearch(searchParams.get("view"), selectedEventId ?? null);
  const primaryView = sessionPrimaryView(view);
  const [controlResult, setControlResult] = useState<{ kind: "interrupt" | "outcome"; id: string; type: string } | null>(null);
  const [renaming, setRenaming] = useState(false);
  const [titleDraft, setTitleDraft] = useState("");
  const [definingOutcome, setDefiningOutcome] = useState(false);
  const [outcomePending, setOutcomePending] = useState(false);

  const session = useQuery({
    queryKey: ["session", wsId, sid],
    queryFn: () => api.get<Session>(base),
    refetchInterval: (query) => sessionSummaryRefetchInterval(
      query.state.data?.status,
      Boolean(activeOutcome(query.state.data)),
    ),
  });
  const executionEvidence = useSessionExecutionEvidence(base, {
    // Read once for frozen runtime provenance; only poll the full committed
    // history while its inspector is open, rather than on every chat page.
    refetchInterval: view === "configuration" ? sessionSummaryRefetchInterval(session.data?.status) : false,
  });
  useEffect(() => { if (view === "configuration") void executionEvidence.refetch(); }, [base, view, executionEvidence.refetch]);
  const environments = useQuery({
    queryKey: ["environments", wsId],
    queryFn: () => api.get<Page<Environment>>(ws("/v1/environments")),
    staleTime: 30_000,
  });
  // One hook owns merge/reducer/admission, SSE, mutation identity, and pending
  // transport state for every detail control and view. Wait for the first
  // aggregate status, then stay subscribed until the Session terminates so
  // external SDK turns, Outcome revisions, and post-restart continuations
  // stream live without mount-time abort churn.
  const sessionLive = sessionDetailLiveStream(session.data?.status);
  const sessionLog = useSessionLog(base, eventsKey, {
    sessionStatus: session.data?.status,
    live: sessionLive,
    followLive: true,
  });
  const runtime = sessionLog.runtime;
  const presentation = sessionLog.presentation;
  const admission = presentation.admission;
  const effectiveStatus = presentation.phase;
  const runtimeName = sessionRuntime(executionEvidence.data);
  const mcpPolicies = sessionMcpPolicies(session.data?.agent);
  const configDestinations = sessionConfigDestinations(wsId, session.data?.agent, sid || undefined);
  const environmentName = sessionEnvironmentName(
    session.data?.environment_id,
    environments.data?.data,
    uiText("Default"),
  );
  const outcomes = session.data?.outcome_evaluations ?? [];
  const ungradedOutcome = activeOutcome(session.data);
  const budgetLabel = managedMoneyLabel(session.data?.budget?.max_list_cost);
  const costLabel = managedMoneyLabel(session.data?.usage?.list_cost);
  const inputTokens = session.data?.usage?.input_tokens;
  const outputTokens = session.data?.usage?.output_tokens;
  const hasUsageEvidence = budgetLabel != null || costLabel != null
    || inputTokens != null || outputTokens != null || outcomes.length > 0;
  // The shared presentation owns admission. A healthy, visible tool wait is
  // an operator choice to end pending work, not a damaged-run recovery; only
  // an unhealthy projection needs the recovery wording. Both send the same
  // authoritative user.interrupt event.
  const needsRecovery = presentation.needsRecovery;
  const hasPendingReview = needsRecovery
    && !sessionLog.projectionError
    && !sessionLog.loadError
    && presentation.pendingToolIds.size > 0;
  const runControlLabel = hasPendingReview
    ? uiText("End pending run")
    : needsRecovery ? uiText("Recover run") : uiText("Stop run");

  const rename = useMutation({
    mutationFn: (title: string) => api.post<Session>(base, { title }),
    onSuccess: (s) => {
      qc.setQueryData(["session", wsId, sid], s);
      void qc.invalidateQueries({ queryKey: ["sessions", wsId] });
      setRenaming(false);
      toast.ok(uiText("Session renamed."));
    },
  });
  const archive = useMutation({
    mutationFn: () => api.post<Session>(`${base}/archive`),
    onSuccess: (s) => {
      qc.setQueryData(["session", wsId, sid], s);
      void qc.invalidateQueries({ queryKey: ["sessions", wsId] });
      toast.ok(uiText("Session archived."));
    },
    onError: (cause) => toast.err(cause instanceof Error ? cause : String(cause)),
  });
  const archiveSession = async () => {
    const approved = await confirm({
      title: uiText("Archive this session?"),
      body: uiText("It remains readable, but no new work should be sent to it."),
      confirmLabel: uiText("Archive"),
    });
    if (approved) archive.mutate();
  };
  const interruptSession = async () => {
    const approved = await confirm({
      title: hasPendingReview
        ? uiText("End this pending run?")
        : needsRecovery ? uiText("Recover this unresolved run?") : uiText("Stop the current run?"),
      body: hasPendingReview
        ? uiText("Unresolved tool requests will be interrupted without approving them. Completed work and Session history remain available. You can send a new message after the run settles.")
        : needsRecovery
          ? uiText("The unresolved run will be interrupted through the Session event stream. Completed work and history remain available. A new message can be sent once the run settles.")
          : uiText("The current model turn is interrupted. The conversation and completed work remain available, and you can send a new message afterwards."),
      confirmLabel: runControlLabel,
      danger: true,
    });
    if (!approved) return;
    setControlResult(null);
    try {
      const result = await sessionLog.send([{ type: "user.interrupt" }]);
      const receipt = result.data?.at(-1);
      setControlResult(receipt ? { kind: "interrupt", id: receipt.id, type: receipt.type } : null);
      void session.refetch();
    } catch {
      // The shared hook owns and presents the exact transport/projection error.
    }
  };

  /** Outcome definition is an ordinary inbound Session event, so it reuses the
   * one send seam that already owns idempotency, receipts, and projection
   * reconciliation. The read side needs no new wiring: the receipt lands in the
   * log and `outcome_evaluations` takes over once grading starts. */
  const submitOutcome = async (draft: OutcomeDraft) => {
    if (!outcomeDraftComplete(draft)) return;
    setOutcomePending(true);
    setControlResult(null);
    try {
      const result = await sessionLog.send([defineOutcomeEvent(draft)]);
      const receipt = result.data?.at(-1);
      setControlResult(receipt ? { kind: "outcome", id: receipt.id, type: receipt.type } : null);
      setDefiningOutcome(false);
      void session.refetch();
    } catch {
      // The shared hook owns and presents the exact transport/projection error.
    } finally {
      setOutcomePending(false);
    }
  };

  // A deep link to a section opens it on its tab and brings it into view.
  useEffect(() => { document.getElementById(`session-${view}`)?.scrollIntoView?.({ block: "start" }); }, [view]);
  const configurationDetails = <>
          <Card style={{ padding: "12px 14px" }}>
            <h2 style={{ fontSize: 12, textTransform: "uppercase", letterSpacing: ".06em", color: "var(--fg3)" }}>
              {uiText("Configuration")}
            </h2>
            {(session.data ? (
              <>
                <div className="row">
                  <Pill tone="agent" title={session.data.agent.id}>{session.data.agent.name || session.data.agent.id}</Pill>
                  {session.data.agent.version != null && (
                    <Pill tone="neutral">{uiText("revision")} {session.data.agent.version}</Pill>
                  )}
                  {modelText(session.data.agent.model) && <code>{modelText(session.data.agent.model)}</code>}
                </div>
                <div className="mut" style={{ marginTop: 8, fontSize: 12 }}><UiText message="{value0} {value1} · Skills {value2} · MCP {value3}" values={{ value0: uiText("Tools"), value1: session.data.agent.tools?.length ?? 0, value2: session.data.agent.skills?.length ?? 0, value3: session.data.agent.mcp_servers?.length ?? 0 }} /></div>
                <p className="hint" style={{ margin: "10px 0 0" }}>
                  {uiText("These values are reported for this Session. Original publication and Run evidence are shown below when available. Links open the current Agent draft; published edits apply to future Sessions.")}
                </p>
                <SessionConfigurationDetails session={session.data} />
                <SessionExecutionDetails evidence={executionEvidence.data} loading={executionEvidence.isLoading}
                  error={executionEvidence.error instanceof Error ? executionEvidence.error : null}
                  retry={() => void executionEvidence.refetch()} />
                <nav className="session-config-links" aria-label={uiText("Open current Agent configuration")}>
                  {configDestinations.map((destination) => {
                    const labels = {
                      instructions: uiText("Model & instructions"),
                      tools: uiText("Tools & permissions"),
                      integrations: uiText("Skills & MCP"),
                      knowledge: uiText("Memory & files"),
                      orchestration: uiText("Orchestration"),
                    };
                    return (
                      <Link key={destination.kind} to={destination.href}>
                        {labels[destination.kind]}{(destination.count == null ? "" : uiText(" · {value0}", { values: { value0: destination.count } }))} <ArrowRight />
                      </Link>
                    );
                  })}
                </nav>
                {mcpPolicies.length > 0 && (
                  <div style={{ borderTop: "1px solid var(--line)", marginTop: 10, paddingTop: 10 }}>
                    <strong style={{ fontSize: 12 }}>
                      {uiText("Effective MCP policy")}
                    </strong>
                    <div className="mut" style={{ fontSize: 11, marginTop: 3 }}>
                      {uiText("Frozen for this Session")}
                    </div>
                    {mcpPolicies.map((policy) => (
                      <div className="row" key={policy.name} style={{ marginTop: 7, gap: 5 }}>
                        <strong style={{ fontSize: 12 }}>{policy.name}</strong>
                        <Pill tone={policy.enabled ? "ok" : "neutral"}>
                          {(policy.enabled ? uiText("enabled") : uiText("disabled"))}
                        </Pill>
                        <Pill tone={policy.permission === "always_allow" ? "ok" : "warn"}>
                          {(policy.permission === "always_allow" ? uiText("allow by default") : uiText("ask by default"))}
                        </Pill>
                        {policy.namedOverrides > 0 && (
                          <span className="mut" style={{ fontSize: 11 }}>
                            {policy.namedOverrides} {uiText("overrides")}
                          </span>
                        )}
                      </div>
                    ))}
                  </div>
                )}
              </>
            ) : (
              <span className="mut">…</span>
            ))}
          </Card>
          <Card style={{ padding: "12px 14px" }}>
            <h2 style={{ fontSize: 12, textTransform: "uppercase", letterSpacing: ".06em", color: "var(--fg3)" }}>
              {uiText("Properties")}
            </h2>
            <div className="mut" style={{ fontSize: 12, display: "flex", flexDirection: "column", gap: 4 }}>
              <span>{uiText("Created")} {(session.data?.created_at ? formatDateTime(session.data.created_at, app.locale) : "—")}</span>
              <span>{uiText("Status")} {(effectiveStatus === "running" ? uiText("running") : (effectiveStatus === "idle" ? uiText("idle") : (effectiveStatus === "submitting" ? uiText("submitting") : effectiveStatus ?? "—")))}</span>
              <span>{uiText("Pending tools")} {presentation.pendingToolIds.size}</span>
              <span>{uiText("Resolving tools")} {runtime.resolvingToolIds.size}</span>
              <span>{uiText("Resolving inputs")} {runtime.resolvingInputIds.size}</span>
              <span>{uiText("Can send message")} {(admission.canSendMessage ? uiText("yes") : uiText("no"))}</span>
              {runtime.latestError && <span className="err">{uiText("Last error")} {sessionErrorText(runtime.latestError)}</span>}
              <span>
                {uiText("Environment")} <strong title={session.data?.environment_id ?? undefined}>{environmentName}</strong>
              </span>
              {/* Runtime provenance: which backend was frozen for this Session (native vs an
                  ACP CLI), read off the session metadata the environment stamped at create. */}
              <span className="row" style={{ gap: 6, alignItems: "center" }}>
                {uiText("Runtime")}
                <Pill tone={runtimeName && runtimeName !== "native" ? "agent" : "neutral"}>
                  {(runtimeName === "native" ? uiText("Awaken native") : runtimeName ?? uiText("Not recorded"))}
                </Pill>
              </span>
            </div>
          </Card>
  </>;
  const displayTitle = sessionDisplayTitle(session.data?.title, session.data?.agent.id, app.locale);
  const statusLabel = uiText(
    presentation.pendingToolIds.size > 0 && admission.canResolveTools ? "Needs your response" : presentation.sending ? "Sending request"
      : presentation.needsRecovery ? "Status needs verification" : effectiveStatus === "rescheduling" ? "Waiting to resume"
        : presentation.active ? "Agent is working" : effectiveStatus === "terminated" || effectiveStatus === "deleted" ? "Stopped"
          : !session.data || effectiveStatus === "unknown" ? "Checking execution status" : "Ready for your next message",
  );
  return (
    <>
      <div className="session-workbench-header">
        <div className="session-title-line">
          <Link className="session-back-link" to={`/w/${wsId}/sessions`}>‹ {uiText("Sessions")}</Link>
          <h1 className="entity-title session-compact-title" title={displayTitle}>
            {displayTitle}
          </h1>
          <div className="session-runtime-summary" data-phase={presentation.phase} aria-label={uiText("Execution status")}>
            <LiveActivityGlyph active={presentation.active} stalled={presentation.needsRecovery} />
            <Pill tone={presentation.pendingToolIds.size > 0 ? "warn" : presentation.active ? "agent" : "neutral"}>
              {statusLabel}
            </Pill>
            {session.data?.archived_at && <Pill tone="neutral">{uiText("archived")}</Pill>}
            {runtime.latestError ? <span className="err">{sessionErrorText(runtime.latestError)}</span> : null}
          </div>
          <div className="session-id-chip">
            <TechnicalId value={sid} />
          </div>
        </div>
        <div className="session-header-actions">
          <details className="session-more-actions"><summary>{uiText("More actions")}</summary>
          <div className="row">
          <PageHelp />
          {/* One Outcome is graded at a time: the aggregate back-pressures a
              second definition into a pending batch instead of failing it, so
              authoring is disabled rather than silently queued. */}
          <Button
            variant="ghost"
            icon={<Flag />}
            disabled={Boolean(session.data?.archived_at) || ungradedOutcome != null}
            title={(ungradedOutcome ? uiText("An Outcome is still being graded.") : undefined)}
            onClick={() => setDefiningOutcome(true)}
          >
            {uiText("Define outcome")}
          </Button>
          <Button
            variant="ghost"
            icon={<Pencil />}
            onClick={() => {
              setTitleDraft(session.data?.title ?? "");
              setRenaming(true);
            }}
          >
            {uiText("Rename")}
          </Button>
          {!session.data?.archived_at && (
            <Button variant="ghost" icon={<Package />} disabled={archive.isPending} onClick={() => void archiveSession()}>
              {(archive.isPending ? uiText("Archiving…") : uiText("Archive"))}
            </Button>
          )}
          </div></details>
          {admission.canInterrupt && (
            <Button variant="danger" onClick={() => void interruptSession()}>
              <Square /> {runControlLabel}
            </Button>
          )}
        </div>
      </div>

      {renaming && (
        <Modal title={uiText("Rename session")} onClose={() => setRenaming(false)}>
          <TextField label={uiText("Title")} value={titleDraft} onChange={(event) => setTitleDraft(event.target.value)} />
          {rename.error instanceof Error && <ApiProblemNotice error={rename.error} />}
          <div className="row" style={{ justifyContent: "flex-end" }}>
            <Button onClick={() => setRenaming(false)}>{uiText("Cancel")}</Button>
            <Button variant="primary" disabled={rename.isPending} onClick={() => rename.mutate(titleDraft)}>
              {(rename.isPending ? uiText("Saving…") : uiText("Save"))}
            </Button>
          </div>
        </Modal>
      )}

      {definingOutcome && (
        <SessionOutcomeDialog
          pending={outcomePending}
          onClose={() => setDefiningOutcome(false)}
          onSubmit={(draft) => void submitOutcome(draft)}
        />
      )}

      {controlResult && <InlineNotice tone="info">
        <p>{uiText(controlResult.kind === "interrupt"
          ? "Stop request received. Follow the execution status below."
          : "Outcome criteria received. Evaluation results will appear in Usage.")}</p>
        <details className="technical-id"><summary>{uiText("Command receipt")}</summary>
          <code>{controlResult.type} · {controlResult.id}</code>
        </details>
      </InlineNotice>}
      {fromQuickstart && session.data?.agent.id && session.data.agent.version != null && session.data.agent.version > 0 && (
        <QuickstartIntegrateNotice
          workspaceId={wsId}
          agentId={session.data?.agent.id}
          agentVersion={session.data?.agent.version}
          environmentId={session.data?.environment_id}
          onDismiss={() => setSearchParams(withoutQuickstartProvenance(searchParams), { replace: true })}
        />
      )}
      {primaryView !== "chat" && sessionLog.sendError && <ApiProblemNotice error={sessionLog.sendError} />}
      {primaryView !== "chat" && sessionLog.projectionError && (
        <InlineNotice tone="danger">
          {uiText("Committed Session history is inconsistent; input is disabled until the projection is reloaded.")}
        </InlineNotice>
      )}

      <div className="session-detail-layout" data-view={primaryView}>
        <div className="session-detail-main">
          {session.error instanceof Error && <ApiProblemNotice error={session.error} />}
          <div className="session-workbench-nav">
            <TabNav label={uiText("Session views")}>
              {([
                { value: "chat", label: uiText("Conversation") },
                { value: "artifacts", label: uiText("Artifacts") },
                { value: "activity", label: uiText("Trace") },
              ] as const).map(tab => <TabNavItem key={tab.value} current={primaryView === tab.value}
                render={<Link to={`?${sessionViewSearch(searchParams, tab.value)}`} />}>{tab.label}</TabNavItem>)}
            </TabNav>
            <nav className="session-inspection-nav" aria-label={uiText("Session details")}>
              {session.data?.agent ? (
                <span className="session-provenance-strip">
                  <Pill tone="agent" title={session.data.agent.id}>{session.data.agent.name || session.data.agent.id}</Pill>
                  {session.data.agent.version != null && <Pill tone="neutral">v{session.data.agent.version}</Pill>}
                  <AgentTermHelp termKey="durable_session" />
                </span>
              ) : null}
              <Link className="ui-button" data-variant="ghost" data-size="sm" aria-current={view === "controls" ? "page" : undefined}
                to={`?${sessionViewSearch(searchParams, "controls")}`}>{uiText("Controls")}</Link>
              <Link className="ui-button" data-variant="ghost" data-size="sm" aria-current={view === "usage" ? "page" : undefined}
                to={`?${sessionViewSearch(searchParams, "usage")}`}>{uiText("Results & usage")}</Link>
            </nav>
          </div>
          <div className="session-chat-pane" hidden={primaryView !== "chat"}><TranscriptView key={JSON.stringify([app.principalScopeKey, base])} sessionLog={sessionLog} draftKey={app.principalScopeKey ? JSON.stringify([app.principalScopeKey, base]) : undefined} inputBase={base} /></div>
          {primaryView === "activity" && <SessionThreads base={base} workspaceId={wsId} sessionId={sid} agentId={session.data?.agent.id}
            assistantAvailable={assistantAvailable} log={sessionLog.log}
            loadError={sessionLog.loadError} selectedEventId={selectedEventId} />}
          {primaryView === "artifacts" && <SessionFiles sid={sid} />}
          {primaryView === "activity" && <>
            <details id="session-configuration" className="session-trace-section" open={view === "configuration" || undefined}><summary>{uiText("Configuration")}</summary>
              {configurationDetails}</details>
            <details id="session-integrations" className="session-trace-section" open={view === "integrations" || undefined}><summary>{uiText("Integrations")}</summary>
              <SessionIntegrations session={session.data} workspaceId={wsId} /></details>
          </>}
        </div>
        {view === "controls" ? <Drawer title={uiText("Session controls")} onClose={() => setSearchParams(sessionViewSearch(searchParams, "chat"))}>
          <SessionControlsPanel workspaceId={wsId} sessionId={sid} isTerminal={Boolean(session.data?.archived_at) || session.data?.status === "terminated"} />
        </Drawer> : null}
        {view === "usage" ?
          <Drawer title={uiText("Results & usage")} onClose={() => setSearchParams(sessionViewSearch(searchParams, "chat"))}>
          {view === "usage" && (hasUsageEvidence ? (
            <Card style={{ padding: "12px 14px" }}>
              <h2 style={{ fontSize: 12, textTransform: "uppercase", letterSpacing: ".06em", color: "var(--fg3)" }}>
                {uiText("Outcome & usage")}
              </h2>
              <div className="mut" style={{ fontSize: 12, display: "grid", gap: 5 }}>
                {budgetLabel && <span>{uiText("Cost limit")} <strong>{budgetLabel}</strong></span>}
                {costLabel && <span>{uiText("Tracked cost")} <strong>{costLabel}</strong></span>}
                {(inputTokens != null || outputTokens != null) && (
                  <span>
                    {uiText("Tokens")} <strong>{inputTokens ?? "—"}</strong> {uiText("in")} · <strong>{outputTokens ?? "—"}</strong> {uiText("out")}
                  </span>
                )}
              </div>
              {outcomes.length > 0 && (
                <div className="session-outcome-list" aria-label={uiText("Defined outcomes")}>
                  {outcomes.map((outcome) => (
                    <div key={outcome.outcome_id}>
                      <div className="row" style={{ justifyContent: "space-between", alignItems: "flex-start" }}>
                        <strong>{outcome.description}</strong>
                        <Pill tone={outcomeTone(outcome.result)}>{outcome.result.replaceAll("_", " ")}</Pill>
                      </div>
                      {outcome.explanation && <p className="hint">{outcome.explanation}</p>}
                      <TechnicalId value={outcome.outcome_id} />
                    </div>
                  ))}
                </div>
              )}
            </Card>
          ) : <p>{uiText("Usage has not been reported for this Session yet.")}</p>)}
          </Drawer> : null}
      </div>
    </>
  );
}
