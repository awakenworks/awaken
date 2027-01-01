// @formal evidence session.runtime_projection_distinguishes_pending_resolving_and_processed_tools_and_fails_closed
// @formal surface requirement=session.lifecycle.session_state
// @formal reason: Session inventory and creation mutations are browser adapters over the Session
// @formal reason: lifecycle.
import { useUnsavedGuard } from "../lib/useUnsavedGuard";
import { text as uiText, useTranslationUpdates } from "../i18n";
import ApiProblemNotice from "../components/app/ApiProblemNotice";
import { ArrowLeft, ArrowRight, ExternalLink, Plus, X } from "@awaken/ui/icons";
import {
  Button,
  Card,
  Combobox,
  type ComboboxOption,
  InlineNotice,
  SearchField,
  SegmentedControl as Segmented,
  StatusPill as SharedStatusPill,
} from "@awaken/ui/core";

// Workspace · Sessions: the scoped session list (GET /v1/sessions,
// tenant-scoped via ws()). Human titles stay primary; technical ids remain
// available on demand. Tenancy fences the list by the active workspace (ADR-0051);
// archive marks a row without removing it.

import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import {
  isManagedSessionActiveStatus,
  managedSessionStatusPresentation,
} from "@awaken/managed-session-projection";
import { useEffect, useRef, useState } from "react";
import { Link, useNavigate, useParams, useSearchParams } from "react-router";
import VaultPicker from "../components/session/VaultPicker";
import SessionEnvironmentPicker from "../components/session/SessionEnvironmentPicker";
import { useDefaultEnvironment, useSessionEnvironments, sessionEnvironmentAvailable } from "../lib/session-environments";
import Drawer from "../components/ui/Drawer";
import { Modal, Pill, TechnicalId, TextAreaField, TextField, useConfirm, useToast } from "../components/ui";
import {
  DEFAULT_ENVIRONMENT_ID,
  api,
  createManagedSession,
  IdempotencyScope,
  ws,
} from "../lib/api/client";
import type {
  AgentConfigList,
  CreateSessionRequest,
  ListSessionsResponse,
  Session,
} from "../lib/api/types";
import { entityDisplayName, identifierLabel, sessionDisplayTitle } from "../lib/presentation";
import { useApp } from "../lib/app-state";
import { authoredAgents } from "../lib/visible-agents";
import EnvironmentsSurface from "./environments";
import AgentsSurface from "./agents";
import { PageNextStep } from "../components/app/PageIntentHeader";

export function StatusPill({ session }: { session: Session }) {
  useTranslationUpdates();
  if (session.archived_at) {
    return <Pill tone="neutral">{uiText("archived")}</Pill>;
  }
  const status = managedSessionStatusPresentation(session.status);
  if (status === "running") {
    return (
      <SharedStatusPill tone="info">
        <span className="dot pulse" style={{ background: "var(--agent)" }} />
        {uiText("running")}
      </SharedStatusPill>
    );
  }
  if (status === "idle") {
    return <Pill tone="ok">{uiText("idle")}</Pill>;
  }
  if (status === "rescheduling") {
    return <Pill tone="info">{uiText("rescheduling")}</Pill>;
  }
  if (status === "terminated") {
    return <Pill tone="neutral">{uiText("terminated")}</Pill>;
  }
  return <Pill tone="warn">{uiText("unknown")}</Pill>;
}

function NewSessionModal({ wsId, onClose }: { wsId: string; onClose: () => void }) {
  useTranslationUpdates();
  const app = useApp();
  const nav = useNavigate();
  const [agent, setAgent] = useState("");
  const defaultEnv = useDefaultEnvironment();
  const defaultEnvironmentId = defaultEnv.data?.environment_id ?? DEFAULT_ENVIRONMENT_ID;
  const [selectedEnvironmentId, setSelectedEnvironmentId] = useState<string | null>(null);
  const environmentId = selectedEnvironmentId ?? defaultEnvironmentId;
  const [title, setTitle] = useState("");
  const [task, setTask] = useState("");
  const [vaultIds, setVaultIds] = useState<string[]>([]);
  const [mcp, setMcp] = useState<{ name: string; url: string }[]>([]);
  const [manage, setManage] = useState<"agents" | "environments" | null>(null);
  const createIdentity = useRef(new IdempotencyScope("console-session-create"));
  const requestAttempt = useRef<CreateSessionRequest | undefined>(undefined);
  const confirm = useConfirm();
  // Inline pickers over the config plane (published agents) + environments.
  const agents = useQuery({
    queryKey: ["config-agents", wsId],
    queryFn: () => api.get<AgentConfigList>(ws("/v1/config/agents")),
  });
  const envs = useSessionEnvironments();
  const create = useMutation({
    mutationFn: (body: CreateSessionRequest) => {
      requestAttempt.current ??= structuredClone(body);
      return createManagedSession(requestAttempt.current, createIdentity.current);
    },
    onError: (cause) => {
      const status = (cause as { status?: number }).status;
      if (status && [400, 401, 403, 404, 409, 422].includes(status)) requestAttempt.current = undefined;
    },
    onSuccess: () => {
      createIdentity.current.complete();
      requestAttempt.current = undefined;
    },
  });
  const unconfirmed = Boolean(create.error && requestAttempt.current);
  const locked = create.isPending || unconfirmed;
  const dirty = Boolean(task || title || mcp.length || vaultIds.length);
  useUnsavedGuard(!create.isSuccess && (locked || dirty), uiText("Your Session request has not been confirmed. Keep it here to continue."));
  useEffect(() => {
    if (create.data) nav(`/w/${encodeURIComponent(wsId)}/sessions/${encodeURIComponent(create.data.id)}`);
  }, [create.data, nav, wsId]);
  const requestClose = () => {
    if (locked) return false;
    if (!dirty) { onClose(); return; }
    void confirm({ title: uiText("Discard this Session request?"), body: uiText("Your unsent task and options will be discarded."), confirmLabel: uiText("Discard") }).then(yes => { if (yes) onClose(); });
    return false;
  };
  return (
    <>
      <Modal title={<>{uiText("New session")} · {app.workspaceName}</>} onClose={requestClose}>
        <fieldset disabled={locked} style={{ border: 0, padding: 0, margin: 0 }}>
        <div className="ui-field">
          <label className="row" style={{ justifyContent: "space-between" }}>
            <span>Agent</span>
            <button className="manage-link" onClick={() => setManage("agents")}>
              {uiText("Manage")} <ExternalLink />
            </button>
          </label>
          <select className="ui-input" aria-label="Agent" value={agent} onChange={(e) => setAgent(e.target.value)}>
            <option value="">{uiText("Select a published Agent…")}</option>
            {authoredAgents(agents.data?.data).filter((a) => a.published).map((a) => (
              <option key={a.id} value={a.id}>
                {entityDisplayName(a.name, identifierLabel(a.id))}
              </option>
            ))}
          </select>
          {agents.error ? <ApiProblemNotice intent="read" error={agents.error} actions={<Button onClick={() => void agents.refetch()}>{uiText("Try again")}</Button>} /> : null}
          {!agents.error && !agents.isLoading && authoredAgents(agents.data?.data).filter((a) => a.published).length === 0 && (
            <InlineNotice tone="warning" icon={<ArrowRight />}><span>{uiText("No published Agent is available. Create and publish an Agent before starting a Session.")}</span></InlineNotice>
          )}
        </div>
        <TextAreaField
          label={uiText("Task · optional")}
          hint={uiText("Sent as the first message when the Session starts. Leave empty to write it in the conversation.")}
          rows={3}
          value={task}
          onChange={(e) => setTask(e.target.value)}
        />
        <details className="new-session-more">
          <summary>{uiText("More options")}</summary>
          <p className="mut">{uiText("Usually leave these as they are. The Agent's published MCP and resource configuration is included automatically.")}</p>
          <SessionEnvironmentPicker value={environmentId} onChange={setSelectedEnvironmentId} environments={envs.data?.data}
            disabled={create.isPending} error={envs.error} onRetry={() => void envs.refetch()} onManage={() => setManage("environments")} />
          <TextField
            label={uiText("Session title · optional")}
            hint={uiText("Use a task or customer reference that will make this run easy to find later.")}
            value={title}
            onChange={(e) => setTitle(e.target.value)}
          />
          <VaultPicker selected={vaultIds} onChange={setVaultIds} />
          <div className="ui-field">
          <label>{uiText("Temporary MCP servers for this Session")}</label>
          {mcp.map((m, i) => (
            <div className="row" key={i}>
              <input
                className="ui-input"
                placeholder="name"
                value={m.name}
                onChange={(e) => setMcp(mcp.map((x, j) => (j === i ? { ...x, name: e.target.value } : x)))}
              />
              <input
                className="ui-input mono"
                style={{ flex: 1 }}
                placeholder="https://…"
                value={m.url}
                onChange={(e) => setMcp(mcp.map((x, j) => (j === i ? { ...x, url: e.target.value } : x)))}
              />
              <Button variant="ghost" aria-label={uiText("Remove MCP server {value0}", { values: { value0: i + 1 } })} onClick={() => setMcp(mcp.filter((_, j) => j !== i))}>
                <X />
              </Button>
            </div>
          ))}
          <Button variant="ghost" onClick={() => setMcp([...mcp, { name: "", url: "" }])}>
            <Plus /> {uiText("Add temporary server")}
          </Button>
          <span className="mut">{uiText("A non-empty list is an official one-session replacement of the Agent's MCP servers. Add reusable servers to the Agent instead.")}</span>
          </div>
        </details>
        </fieldset>
        {create.error instanceof Error && <ApiProblemNotice error={create.error} />}
        {unconfirmed ? <InlineNotice tone="warning">{uiText("Your Session request has not been confirmed. Keep it here to continue.")}</InlineNotice> : null}
        <div className="row" style={{ justifyContent: "flex-end" }}>
          <Button disabled={locked} onClick={requestClose}>
            {uiText("Cancel")}
          </Button>
          <Button
            variant="primary"
            disabled={create.isPending || !agent || !sessionEnvironmentAvailable(environmentId, envs.data?.data, defaultEnvironmentId)}
            onClick={() => {
              const mcpServers = mcp
                .filter((server) => server.name && server.url)
                .map((server) => ({ type: "url" as const, ...server }));
              create.mutate(requestAttempt.current ?? {
                agent: mcpServers.length > 0
                  ? { id: agent, type: "agent_with_overrides", mcp_servers: mcpServers }
                  : agent,
                environment_id: environmentId,
                title: title || undefined,
                vault_ids: vaultIds,
                ...(task.trim() ? { initial_events: [{ type: "user.message" as const, content: [{ type: "text" as const, text: task.trim() }] }] } : {}),
              });
            }}
          >
            {uiText(unconfirmed ? "Retry the same request" : "Create")} <ArrowRight />
          </Button>
        </div>
      </Modal>
      {manage === "agents" && (
        <Drawer title={uiText("Agents")} onClose={() => setManage(null)}>
          <AgentsSurface />
        </Drawer>
      )}
      {manage === "environments" && (
        <Drawer title={uiText("Environments")} onClose={() => setManage(null)}>
          <EnvironmentsSurface />
        </Drawer>
      )}
    </>
  );
}

/** Draft trial runs execute a temporary `preview-` Agent registered by the
 * editor's run dialog (see lib/draft-preview). They are ordinary Sessions;
 * this only filters the existing list. */
export function isDraftTrialSession(session: { agent: { id: string } }): boolean {
  return session.agent.id.startsWith("preview-");
}

const SESSIONS_PAGE_SIZE = 20;
type SessionFilter = "all" | "running" | "draft" | "archived";

function parseSessionFilter(raw: string | null): SessionFilter {
  return raw === "running" || raw === "draft" || raw === "archived" ? raw : "all";
}

export default function SessionsSurface() {
  useTranslationUpdates();
  const app = useApp();
  const nav = useNavigate();
  const qc = useQueryClient();
  const confirm = useConfirm();
  const toast = useToast();
  const { ws: wsId = "default" } = useParams();
  const [searchParams, setSearchParams] = useSearchParams();
  const [creating, setCreating] = useState(false);
  const [openId, setOpenId] = useState("");
  const [page, setPage] = useState(1);
  // Anthropic's ListSessions is not server-filtered; scope by status/agent/query via URL params.
  const filter = parseSessionFilter(searchParams.get("status"));
  const agentFilter = searchParams.get("agent") || null;
  const searchQuery = searchParams.get("q") ?? "";

  const updateFilterParams = (patch: { status?: SessionFilter; agent?: string | null; q?: string }) => {
    const next = new URLSearchParams(searchParams);
    if ("status" in patch) {
      if (patch.status && patch.status !== "all") next.set("status", patch.status);
      else next.delete("status");
    }
    if ("agent" in patch) {
      if (patch.agent) next.set("agent", patch.agent);
      else next.delete("agent");
    }
    if ("q" in patch) {
      if (patch.q?.trim()) next.set("q", patch.q);
      else next.delete("q");
    }
    setPage(1);
    setSearchParams(next, { replace: true });
  };

  const sessions = useQuery({
    queryKey: ["sessions", wsId],
    queryFn: () => api.get<ListSessionsResponse>(ws("/v1/sessions")),
    refetchInterval: 15_000,
  });
  const archive = useMutation({
    mutationFn: (sid: string) => api.post<Session>(ws(`/v1/sessions/${sid}/archive`)),
    onSuccess: () => {
      void qc.invalidateQueries({ queryKey: ["sessions"] });
      toast.ok(uiText("Session archived."));
    },
    onError: (cause) => toast.err(cause instanceof Error ? cause : String(cause)),
  });
  const archiveSession = async (sid: string) => {
    const approved = await confirm({
      title: uiText("Archive this session?"),
      body: uiText("It remains readable, but no new work should be sent to it."),
      confirmLabel: uiText("Archive"),
    });
    if (approved) archive.mutate(sid);
  };
  const allSessions = sessions.data?.data ?? [];
  const runningCount = allSessions.filter((s) => isManagedSessionActiveStatus(s.status) && !s.archived_at).length;
  const draftCount = allSessions.filter((s) => isDraftTrialSession(s)).length;
  const archivedCount = allSessions.filter((s) => Boolean(s.archived_at)).length;

  const agentOptions: ComboboxOption[] = Array.from(
    new Map(
      allSessions.map((s) => [
        s.agent.id,
        {
          value: s.agent.id,
          label: entityDisplayName(s.agent.name, identifierLabel(s.agent.id)),
          description: s.agent.id,
          keywords: [s.agent.id, s.agent.name ?? ""],
        },
      ]),
    ).values(),
  ).sort((a, b) => a.label.localeCompare(b.label));

  const queryNeedle = searchQuery.trim().toLowerCase();
  const rows = allSessions.filter((s) => {
    const matchesStatus = filter === "all"
      ? true
      : filter === "archived"
        ? !!s.archived_at
        : filter === "draft"
          ? isDraftTrialSession(s)
          : isManagedSessionActiveStatus(s.status) && !s.archived_at;
    if (!matchesStatus) return false;
    if (agentFilter && s.agent.id !== agentFilter) return false;
    if (!queryNeedle) return true;
    return [
      sessionDisplayTitle(s.title, s.agent.id, app.locale),
      s.id,
      s.agent.name ?? "",
      s.agent.id,
    ].some((value) => value.toLowerCase().includes(queryNeedle));
  });

  const totalPages = Math.max(1, Math.ceil(rows.length / SESSIONS_PAGE_SIZE));
  const currentPage = Math.min(page, totalPages);
  const pageStart = (currentPage - 1) * SESSIONS_PAGE_SIZE;
  const pagedRows = rows.slice(pageStart, pageStart + SESSIONS_PAGE_SIZE);
  const hasActiveFilters = filter !== "all" || Boolean(agentFilter) || Boolean(queryNeedle);

  return (
    <>
      <div className="row sessions-toolbar" style={{ justifyContent: "space-between", flexWrap: "wrap", gap: 10 }}>
        <Segmented
          value={filter}
          onChange={(next) => updateFilterParams({ status: next as SessionFilter })}
          options={[
            { value: "all", label: uiText("{value0} ({value1})", { values: { value0: uiText("All"), value1: allSessions.length } }) },
            { value: "running", label: uiText("{value0} ({value1})", { values: { value0: uiText("Running"), value1: runningCount } }) },
            { value: "draft", label: uiText("{value0} ({value1})", { values: { value0: uiText("Draft trial runs"), value1: draftCount } }) },
            { value: "archived", label: uiText("{value0} ({value1})", { values: { value0: uiText("Archived"), value1: archivedCount } }) },
          ]}
        />
        <Button variant="primary" onClick={() => setCreating(true)}>
          <Plus /> {uiText("New session")}
        </Button>
      </div>
      {allSessions.length > 0 ? (
        <div className="row sessions-filter-controls">
          <SearchField
            className="sessions-search-field"
            value={searchQuery}
            onSearch={(next) => updateFilterParams({ q: next })}
            debounceMs={150}
            placeholder={uiText("Filter sessions…")}
          />
          {agentOptions.length > 1 ? (
            <Combobox
              className="sessions-agent-combobox"
              options={agentOptions}
              value={agentFilter}
              onValueChange={(nextValue) => updateFilterParams({ agent: nextValue })}
              clearable={Boolean(agentFilter)}
              placeholder={uiText("All agents")}
              labels={{ resultsLabel: uiText("Filter by Agent"), toggle: uiText("Filter by Agent") }}
            />
          ) : null}
          {hasActiveFilters ? (
            <Button variant="ghost" size="sm" onClick={() => updateFilterParams({ status: "all", agent: null, q: "" })}>
              {uiText("Reset")}
            </Button>
          ) : null}
        </div>
      ) : null}
      {sessions.error instanceof Error && <ApiProblemNotice intent="read" error={sessions.error} actions={<Button onClick={() => void sessions.refetch()}>{uiText("Try again")}</Button>} />}
      <Card className="responsive-table-card" style={{ padding: 0 }}>
        <table className="ui-data-grid__table">
          <thead>
            <tr>
              <th>{uiText("Session")}</th>
              <th>Agent</th>
              <th>{uiText("Status")}</th>
              <th />
            </tr>
          </thead>
          <tbody>
            {pagedRows.map((s) => (
              <tr key={s.id}>
                <td data-label={uiText("Session")}>
                  <Link to={`/w/${encodeURIComponent(wsId)}/sessions/${encodeURIComponent(s.id)}?from=sessions`}><strong>{sessionDisplayTitle(s.title, s.agent.id, app.locale)}</strong></Link>
                  <TechnicalId value={s.id} />
                </td>
                <td data-label="Agent">
                  <Pill tone="agent">{entityDisplayName(s.agent.name, identifierLabel(s.agent.id))}</Pill>
                </td>
                <td data-label={uiText("Status")}>
                  <StatusPill session={s} />
                </td>
                <td className="responsive-table-actions" style={{ textAlign: "end" }}>
                  {!s.archived_at && (
                    <Button
                      variant="ghost"
                      style={{ height: 22 }}
                      disabled={archive.isPending && archive.variables === s.id}
                      onClick={(e) => {
                        e.stopPropagation();
                        void archiveSession(s.id);
                      }}
                    >
                      {(archive.isPending && archive.variables === s.id ? uiText("Archiving…") : uiText("Archive"))}
                    </Button>
                  )}
                </td>
              </tr>
            ))}
            {!sessions.error && rows.length === 0 && (
              <tr>
                <td colSpan={4} className="mut">
                  {(sessions.isLoading ? "…" : (!hasActiveFilters ? uiText("No Sessions yet. Publish an Agent, then use New session to give it real work.") : uiText("No Sessions in this state. Switch to All to review the complete history.")))}
                  {!sessions.isLoading && !hasActiveFilters && <PageNextStep />}
                </td>
              </tr>
            )}
          </tbody>
        </table>
        {totalPages > 1 ? (
          <div className="row" style={{ justifyContent: "space-between", padding: "10px 14px", borderTop: "1px solid var(--line)" }}>
            <span className="mut">
              {uiText("{value0}–{value1} of {value2}", {
                values: {
                  value0: pageStart + 1,
                  value1: Math.min(pageStart + SESSIONS_PAGE_SIZE, rows.length),
                  value2: rows.length,
                },
              })}
            </span>
            <span className="row" style={{ gap: 6 }}>
              <Button variant="ghost" size="sm" disabled={currentPage <= 1} onClick={() => setPage(currentPage - 1)}>
                <ArrowLeft /> {uiText("Prev")}
              </Button>
              <Button variant="ghost" size="sm" disabled={currentPage >= totalPages} onClick={() => setPage(currentPage + 1)}>
                {uiText("Next")} <ArrowRight />
              </Button>
            </span>
          </div>
        ) : null}
      </Card>
      <details>
        <summary>{uiText("Open a Session by ID")}</summary>
        <div className="row" style={{ marginTop: 8 }}>
          <input className="ui-input mono" aria-label={uiText("Session ID")} style={{ width: 320 }} placeholder={uiText("sesn_…")} value={openId} onChange={(e) => setOpenId(e.target.value)} />
          <Button disabled={!openId.trim()} onClick={() => nav(`/w/${encodeURIComponent(wsId)}/sessions/${encodeURIComponent(openId.trim())}`)}>{uiText("Open Session")}</Button>
        </div>
      </details>
      {creating && <NewSessionModal wsId={wsId} onClose={() => setCreating(false)} />}
    </>
  );
}
