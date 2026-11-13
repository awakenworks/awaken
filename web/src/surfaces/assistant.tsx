// @formal surface requirement=product.admin_tools.private_registry
// @formal reason: The management assistant invokes private tools through browser state; tool privacy is
// @formal reason: enforced server-side.
import { agentToolPolicyLabel } from "../lib/agent-toolsets";
import { text as uiText, useTranslationUpdates } from "../i18n";
import { ArrowRight, Check, Info, LoaderCircle } from "@awaken/ui/icons";
import { InlineNotice, Skeleton, Button, Card, ChatComposer } from "@awaken/ui";

// Console Assistant: an in-console copilot that authors agents in plain English. It is a
// chat against the built-in `__admin_assistant` agent (same <Transcript> engine as the
// session detail and editor Sandbox). Its authoring tools PERSIST each draft as an
// unpublished config agent, so the loop closes here: describe → it drafts → a status card
// with Open-in-editor → review → publish. Reused by the full page AND the global FAB;
// when opened over an agent editor it targets that agent (patch), not a fresh draft.

import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";

import { useEffect, useRef, useState, type ReactNode } from "react";
import { useLocation, useNavigate, useParams } from "react-router";
import { TranscriptView } from "../components/session/Transcript";
import { Pill } from "../components/ui";
import { assistantContextForLocation, type AssistantSurfaceContext } from "../lib/assistant-guidance";
import {
  BUILTIN_LOCAL_ENVIRONMENT_ID,
  api,
  agentConfigQuery,
  createManagedSession,
  IdempotencyScope,
  ws,
} from "../lib/api/client";
import ApiProblemNotice from "../components/app/ApiProblemNotice";
import { assertRequestWorkspace } from "../lib/agent-session-preparation";
import { safeAgentVersion } from "../lib/agent-versions";
import type { Agent, CreateSessionRequest, Session, SessionEvent } from "../lib/api/types";
import { assistantDraftChange, assistantSkillProposal } from "../lib/assistant-events";
import { useGate } from "../lib/useGate";
import { useSessionLog } from "../lib/useSessionLog";
import { useModels } from "../lib/useModels";

const ASSISTANT_ID = "__admin_assistant";

/** Reads the current persisted draft after a committed authoring result, with
 * a link to the same editor. Another writer can advance this read; it is not
 * an exact configuration snapshot of that tool operation. */
function DraftCard({ id, wsId, sid }: { id: string; wsId: string; sid: string }) {
  useTranslationUpdates();
  const nav = useNavigate();
  const cfg = useQuery({
    ...agentConfigQuery(wsId, id),
  });
  const c = cfg.data;
  if (cfg.isLoading) return <Skeleton height={50} />;
  if (cfg.error) return <ApiProblemNotice error={cfg.error} actions={<Button variant="ghost" onClick={() => void cfg.refetch()}>{uiText("Retry")}</Button>} />;
  if (!c) return null;
  const overrides = c.tool_overrides?.length ?? 0;
  const plugins = c.plugins ?? [];
  const unpublished = !c.published;
  return (
    <Card className="assistant-draft-card" style={{ padding: "10px 12px", display: "grid", minWidth: 0, gap: 6 }}>
      <strong style={{ overflowWrap: "anywhere" }}>{c.name || id}</strong>
      <span className="mut" style={{ fontSize: 12 }}>
        {agentToolPolicyLabel(c.tools ?? [])}
        {overrides > 0 && ` · ${overrides} ${uiText("overrides")}`}
        {plugins.length > 0 && ` · ${plugins.join(", ")}`}
        {unpublished && ` · ${uiText("draft")}`}
      </span>
      <Button
        variant="ghost"
        style={{ justifySelf: "start", minBlockSize: 44 }}
        onClick={() => nav(`/w/${encodeURIComponent(wsId)}/agents/${encodeURIComponent(id)}?${new URLSearchParams({ view: "review", assistant_session: sid })}`)}
      >
        {uiText("Open in editor")} <ArrowRight />
      </Button>
    </Card>
  );
}

/** The agents this session drafted so far, read from its own tool calls. */
function DraftedAgents({ events, results, wsId, sid }: { events: readonly SessionEvent[]; results: ReadonlyMap<string, SessionEvent>; wsId: string; sid: string }) {
  useTranslationUpdates();
  const nav = useNavigate();
  const candidates = events.flatMap(tool => {
    const proposal = assistantSkillProposal(tool, results.get(tool.id));
    return proposal ? [{ callId: tool.id, proposal }] : [];
  });
  const ids = Array.from(
    new Set(
      events.flatMap((event) => { const change = assistantDraftChange(event, results.get(event.id)); return change ? [change.id] : []; }),
    ),
  );
  if (ids.length === 0 && candidates.length === 0) return null;
  return (
    <div style={{ display: "flex", flexDirection: "column", gap: 6, marginTop: 10 }}>
      {ids.length ? <span className="mut" style={{ fontSize: 11 }}>
        {uiText("Drafted this session — review & publish:")}
      </span> : null}
      {ids.map((id) => (
        <DraftCard key={id} id={id} wsId={wsId} sid={sid} />
      ))}
      {candidates.map(({ callId, proposal }) => <Card key={callId} className="assistant-draft-card ui-stack">
        <strong>{proposal.displayTitle || uiText("Skill candidate")}</strong>
        <span className="mut">{uiText("Not saved or tested. Review the complete file set before saving a version.")}</span>
        <Button onClick={() => nav(`/w/${encodeURIComponent(wsId)}/skills?${new URLSearchParams({ assistant_session: sid, skill_proposal: callId })}`)}>{uiText("Review Skill files")} <ArrowRight /></Button>
      </Card>)}
    </div>
  );
}

function AssistantConversation({
  sid,
  wsId,
  sessionStatus,
  placeholder,
  contextPrefix,
  autoMessage,
  onRunSettled,
  onToolComplete,
  compact,
}: {
  sid: string;
  wsId: string;
  sessionStatus?: Session["status"];
  placeholder: string;
  contextPrefix: string;
  autoMessage?: { id: string; text: string };
  onRunSettled?: () => void;
  onToolComplete: (tool: SessionEvent, result: SessionEvent) => void;
  compact: boolean;
}) {
  useTranslationUpdates();
  const base = ws(`/v1/sessions/${sid}`);
  const sessionLog = useSessionLog(base, ["assistant-events", sid], {
    sessionStatus,
    live: true,
    followLive: true,
  });
  return (
    <>
      <TranscriptView
        key={sid}
        inputBase={base}
        sessionLog={sessionLog}
        placeholder={placeholder}
        composerLabel={uiText("Message to Assistant")}
        compactMessages={compact}
        contextPrefix={contextPrefix}
        autoMessage={autoMessage}
        onRunSettled={onRunSettled}
        onToolComplete={onToolComplete}
      />
      <DraftedAgents events={sessionLog.log} results={sessionLog.results} wsId={wsId} sid={sid} />
    </>
  );
}

/** No credentialed model → the assistant can't run. Say so and point to Models. */
function NoModel({ wsId, onManageModels }: { wsId: string; onManageModels?: () => void }) {
  useTranslationUpdates();
  return (
    <InlineNotice
      tone="neutral"
      className="assistant-prerequisite"
      icon={<Info />}
      actions={
        <>
          <Button variant="ghost" onClick={onManageModels ?? (() => window.open(`/w/${encodeURIComponent(wsId)}/models`, "_blank", "noopener,noreferrer"))}>
            {onManageModels ? uiText("Go to Models") : uiText("Open Models in a new tab")} <ArrowRight />
          </Button>
        </>
      }
    >
      <span className="assistant-prerequisite-copy">
        {uiText("The Assistant needs a model. Open Models to select an available source or restore access.")}
      </span>
    </InlineNotice>
  );
}

function AssistantGuide({
  context,
  targetAgentId,
  disabled,
  onPrompt,
  compact,
  started,
}: {
  context: AssistantSurfaceContext;
  targetAgentId?: string;
  disabled: boolean;
  onPrompt: (text: string) => void;
  compact: boolean;
  started: boolean;
}) {
  useTranslationUpdates();
  return (
    <div className="assistant-guide">
      <details open={!compact}>
      <summary>{uiText("Assistant scope and limits")}</summary>
      <div className="assistant-scope">
        <span>
          <strong>{uiText("Ask any Console question")}</strong>
          <small>{uiText("The current page and Workspace are included automatically.")}</small>
        </span>
        <span>
          <strong>{uiText("Complete supported setup")}</strong>
          <small>{uiText("Draft Agents, create Environments, and propose Skills from plain language.")}</small>
        </span>
        <span>
          <strong>{uiText("Review before activation")}</strong>
          <small>{uiText("The Assistant never publishes Agents or reveals stored credentials.")}</small>
        </span>
      </div>
      </details>
      <div className="assistant-current-context">
        <span className="mut">{uiText("Current context")}</span>
        <Pill tone="agent">{targetAgentId || context.label}</Pill>
        {targetAgentId && <span className="mut">{uiText("changes apply to this draft")}</span>}
      </div>
      <details open={!compact || !started}>
      <summary>{uiText("Suggested questions")}</summary>
      <div className="assistant-suggestions" role="list" aria-label={uiText("Suggested questions")}>
        {context.suggestions.map((suggestion) => (
          <span role="listitem" key={suggestion}>
            <Button variant="ghost" disabled={disabled} onClick={() => onPrompt(suggestion)}>
              {suggestion}
            </Button>
          </span>
        ))}
      </div>
      </details>
    </div>
  );
}

/** The reusable chat panel. `targetAgentId` steers changes to that exact draft;
 * `surfaceContext` supplies the current route, help topic, and starter questions. */
export function AssistantPanel({
  wsId,
  targetAgentId,
  surfaceContext,
  autoMessage,
  onAgentChanged,
  onRunSettled,
  compactGuide = false,
  onManageModels,
}: {
  wsId: string;
  targetAgentId?: string;
  surfaceContext: AssistantSurfaceContext;
  autoMessage?: { id: string; text: string };
  onAgentChanged?: (id: string, paths: string[]) => void;
  onRunSettled?: () => void;
  compactGuide?: boolean;
  onManageModels?: () => void;
}) {
  useTranslationUpdates();
  const qc = useQueryClient();
  const location = useLocation();
  const gate = useGate(`/v1/agents/${ASSISTANT_ID}`);
  const models = useModels();
  // Only the Session locator travels with the Draft link. Managed Session and
  // Event reads retain history/authorization; the editor stores no transcript.
  const [sid, setSid] = useState<string | null>(() => new URLSearchParams(location.search).get("assistant_session") || null);
  const [promptRequest, setPromptRequest] = useState<{ id: string; text: string }>();
  const [starterDraft, setStarterDraft] = useState("");
  const pendingPrompt = useRef<{ id: string; text: string } | undefined>(undefined);
  const started = useRef(false);
  const autoMessageStarted = useRef<string | undefined>(undefined);
  const ensureAttempted = useRef(false);
  const createIdentity = useRef(new IdempotencyScope("assistant-session-create"));
  const preparation = useRef<{ scope: string; request?: CreateSessionRequest } | undefined>(undefined);
  const ensureAssistant = useMutation({
    mutationFn: () => api.post<{ status: string }>(ws("/v1/config/agents/__admin_assistant/ensure")),
    onSuccess: () => gate.refetch(),
  });
  const start = useMutation({
    mutationFn: async () => {
      const attempt = preparation.current ??= { scope: ws("/v1/") };
      assertRequestWorkspace(attempt.scope);
      if (!attempt.request) {
        await ensureAssistant.mutateAsync();
        assertRequestWorkspace(attempt.scope);
        const published = await api.get<Agent>(ws(`/v1/agents/${ASSISTANT_ID}`));
        if (published.id !== ASSISTANT_ID || !safeAgentVersion(published.version)) throw new Error(uiText("Assistant publication is unavailable. Check model access before trying again."));
        attempt.request = {
          agent: { type: "agent", id: ASSISTANT_ID, version: published.version },
          environment_id: BUILTIN_LOCAL_ENVIRONMENT_ID,
          title: uiText("Assistant · {value0}", { values: { value0: targetAgentId || surfaceContext.label } }),
        };
      }
      assertRequestWorkspace(attempt.scope);
      return createManagedSession(attempt.request, createIdentity.current);
    },
    onSuccess: (s) => {
      createIdentity.current.complete();
      preparation.current = undefined;
      setStarterDraft("");
      setSid(s.id);
      if (pendingPrompt.current) {
        setPromptRequest(pendingPrompt.current);
        pendingPrompt.current = undefined;
      }
    },
    onError: (cause) => {
      started.current = false;
      const status = (cause as { status?: number }).status;
      if (status && [400, 401, 403, 404, 409, 422].includes(status)) preparation.current = undefined;
    },
  });
  const session = useQuery({
    queryKey: ["assistant-session", wsId, sid],
    enabled: !!sid,
    queryFn: () => api.get<Session>(ws(`/v1/sessions/${encodeURIComponent(sid!)}`)),
    refetchInterval: 4_000,
  });
  const beginPrompt = (text: string, requestId = `${Date.now()}-${text}`) => {
    if (!assistantReady) return;
    const trimmed = text.trim();
    if (!trimmed) return;
    const request = { id: requestId, text: trimmed };
    if (sid) {
      setPromptRequest(request);
      return;
    }
    pendingPrompt.current = request;
    if (!started.current) {
      started.current = true;
      start.mutate();
    }
  };
  useEffect(() => {
    if (!autoMessage || autoMessageStarted.current === autoMessage.id || models.ready.length === 0 || gate.status !== "live") return;
    autoMessageStarted.current = autoMessage.id;
    beginPrompt(autoMessage.text, autoMessage.id);
  }, [autoMessage, gate.status, models.ready.length, sid]);
  useEffect(() => {
    if (gate.status !== "absent" || models.ready.length === 0 || ensureAttempted.current) return;
    ensureAttempted.current = true;
    ensureAssistant.mutate();
  }, [ensureAssistant, gate.status, models.ready.length]);

  const contextPrefix = targetAgentId
    ? `[Console context: workspace=${wsId}; route=${surfaceContext.path}; current Agent draft=${targetAgentId}; help topic=${surfaceContext.topic}. Refine only this Agent with admin_patch_agent when the operator requests a change. For questions, explain before proposing changes.]`
    : `[Console context: workspace=${wsId}; route=${surfaceContext.path}; surface=${surfaceContext.label}; help topic=${surfaceContext.topic}. Answer questions using admin_explain_console. Execute only supported Agent, Environment or read-only Skill proposal tools; otherwise give exact UI steps and state the boundary.]`;
  const placeholder = targetAgentId
    ? uiText("Ask about or change {value0}…", { values: { value0: targetAgentId } })
    : uiText("Ask a question or describe what you want to accomplish…");
  const authoringSession = session.data?.agent.id === ASSISTANT_ID;
  const assistantReady = sid ? authoringSession : (!models.loading && !models.error && models.ready.length > 0 && gate.status === "live");
  const guide = (
    <AssistantGuide
      context={surfaceContext}
      targetAgentId={targetAgentId}
      disabled={!assistantReady}
      onPrompt={beginPrompt}
      compact={compactGuide}
      started={Boolean(sid)}
    />
  );

  let prerequisite: ReactNode = null;
  if (!sid && (models.loading || gate.status === "loading")) prerequisite = <Skeleton height={80} />;
  else if (!sid && models.error) prerequisite = <ApiProblemNotice error={models.error} actions={<Button onClick={models.retry}>{uiText("Try again")}</Button>} />;
  else if (!sid && models.ready.length === 0) prerequisite = <NoModel wsId={wsId} onManageModels={onManageModels} />;
  else if (!sid && gate.status === "absent") {
    const actions = <>
      <Button
        variant="ghost"
        disabled={ensureAssistant.isPending}
        onClick={() => {
          ensureAttempted.current = true;
          ensureAssistant.mutate();
        }}
      >{uiText("Retry")}</Button>
      <Button variant="ghost" onClick={onManageModels ?? (() => window.open(`/w/${encodeURIComponent(wsId)}/models`, "_blank", "noopener,noreferrer"))}>{onManageModels ? uiText("Open Models") : uiText("Open Models in a new tab")}</Button>
    </>;
    prerequisite = (
      <>
        {ensureAssistant.error && !ensureAssistant.isPending ? (
          <ApiProblemNotice error={ensureAssistant.error} actions={actions} />
        ) : (
          <InlineNotice
            tone="neutral"
            className="assistant-prerequisite"
            icon={<LoaderCircle className={ensureAssistant.isPending ? "ui-icon--spin" : undefined} />}
            actions={actions}
          >
            <span className="assistant-prerequisite-copy">
              {ensureAssistant.isPending ? uiText("Preparing the Assistant with the verified Workspace model…") : uiText("The Assistant could not be prepared. Inspect the error details.")}
            </span>
          </InlineNotice>
        )}
      </>
    );
  }
  else if (!sid && gate.status === "error") prerequisite = <ApiProblemNotice error={gate.error} />;

  return (
    <>
      {guide}
      {prerequisite}
      {(!sid ? (
          <>
            {start.error instanceof Error && (
              <ApiProblemNotice
                error={start.error}
                actions={
                  <>
                    <Button variant="ghost" disabled={start.isPending} onClick={() => {
                      started.current = true;
                      start.mutate();
                    }}>
                      {(start.isPending ? uiText("Retrying…") : uiText("Try again"))}
                    </Button>
                  </>
                }
              />
            )}
            <ChatComposer
              className="transcript-composer assistant-starter-composer"
              sendMode="enter"
              value={starterDraft}
              onChange={setStarterDraft}
              onSubmit={() => {
                if (!assistantReady) return;
                beginPrompt(starterDraft);
              }}
              // The existing submit gate leaves the draft editable while
              // prerequisites settle; it creates no speculative Session.
              busy={start.isPending || !assistantReady}
              disabled={start.isPending}
              ariaLabel={uiText("Message to Assistant")}
              placeholder={placeholder}
              sendLabel={start.isPending ? uiText("Starting…") : uiText("Send")}
              hint={assistantReady ? uiText("A Session is created only when you send your first message.") : uiText("Keep your draft here. Sending becomes available after setup succeeds.")}
            />
          </>
        ) : session.isPending ? <Skeleton height={80} /> : session.error ? (
          <ApiProblemNotice error={session.error} actions={<Button variant="ghost" onClick={() => void session.refetch()}>{uiText("Try again")}</Button>} />
        ) : !authoringSession ? <InlineNotice tone="warning">{uiText("This Session is not an authoring conversation.")}</InlineNotice> : (
          <>
            {!compactGuide && <div className="assistant-context">
              <Check className="readiness-icon ready" />
              <span>
                <strong>{uiText("Using existing Workspace configuration")}</strong>
                <small>
                  {uiText("This conversation keeps its Session and published model configuration.")}
                </small>
              </span>
            </div>}
            <AssistantConversation
              sid={sid}
              wsId={wsId}
              compact={compactGuide}
              sessionStatus={session.data?.status}
              placeholder={placeholder}
              contextPrefix={contextPrefix}
              autoMessage={promptRequest ?? autoMessage}
              onRunSettled={onRunSettled}
              onToolComplete={(tool, result) => {
                const change = assistantDraftChange(tool, result);
                if (!change) return;
                const query = agentConfigQuery(wsId, change.id);
                void qc.invalidateQueries({ queryKey: query.queryKey, refetchType: "none" });
                onAgentChanged?.(change.id, change.paths);
                // The editor review and card share this one in-flight read;
                // read failures are rendered by the same query, never success.
                void qc.fetchQuery({ ...query, staleTime: 0 }).catch(() => {});
              }}
            />
          </>
        ))}
    </>
  );
}

/** Quickstart hands a plain-English description over by route rather than by
 * shared state, so a reload re-sends the same opening message exactly once —
 * `autoMessage` is already keyed and de-duplicated by the panel. */
export function assistantSeedMessage(search: string): { id: string; text: string } | undefined {
  const seed = new URLSearchParams(search).get("seed")?.trim();
  return seed ? { id: `seed:${seed}`, text: seed } : undefined;
}

export default function AssistantSurface() {
  const locale = useTranslationUpdates();
  const { ws: wsId = "default" } = useParams();
  const location = useLocation();
  const surfaceContext = assistantContextForLocation(location.pathname, location.search, locale);
  return (
    <Card className="assistant-page-card">
      <AssistantPanel
        wsId={wsId}
        surfaceContext={surfaceContext}
        autoMessage={assistantSeedMessage(location.search)}
      />
    </Card>
  );
}
