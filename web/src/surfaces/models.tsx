// @formal surface requirement=model.routing.exact_binding
// @formal reason: Model catalog, connection, and selection mutations author route intent at the browser
// @formal reason: edge.
import { startPreparedAgentSession, type PreparedAgentSessionAttempt } from "../lib/agent-session-preparation";
import ApiProblemNotice from "../components/app/ApiProblemNotice";
import { text as uiText, useTranslationUpdates } from "../i18n";
import { TriangleAlert } from "@awaken/ui/icons";
import { Skeleton, Button, Card, InlineNotice } from "@awaken/ui";

// Workspace Models: Provider → ProtocolEndpoint → Offering, profiles and dry-run resolve.

import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { useEffect, useRef, useState } from "react";
import Transcript from "../components/session/Transcript";
import { Modal, Pill, UsageBadges } from "../components/ui";
import {
  BUILTIN_LOCAL_ENVIRONMENT_ID,
  api,
  IdempotencyScope,
  workspaceQuery,
  ws,
} from "../lib/api/client";
import type {
  AgentConfig,
  CatalogSyncResult,
  CredentialSource,
  ProviderCatalog,
  ProviderConnectionSummary,
  ProviderDriverDescriptor,
  Session,
} from "../lib/api/types";
import { useApp } from "../lib/app-state";
import { useConfigCapabilities } from "../lib/useConfigCapabilities";
import {
  cloudModelUiState,
  CloudModelBadge,
  CloudModelNotice,
  CloudModelRefresh,
  modelCatalogPresentation,
} from "./model-cloud-capability";
import ProviderConnectionPanel, { connectionStatusLabel, providerModelCountLabel } from "./provider-connection-panel";
import ModelDirectory from "../components/agent/ModelDirectory";
import { useModels } from "../lib/useModels";
import { executableModelKey, selectedModelId } from "../lib/agent-model-selection";
import { agentEditorPath, protocolHelpPath } from "../lib/navigation/paths";
import { Link, useLocation, useNavigate } from "react-router";
import RuntimeConnections from "./runtime-connections";
import CredentialsSurface from "./credentials";
import { useUnsavedGuard } from "../lib/useUnsavedGuard";
import { PageNextStep } from "../components/app/PageIntentHeader";

/** Compact a token count for the catalog list: 200000 → "200k", 1_000_000 → "1M". */
export function fmtTokens(n: number | null | undefined, unknown = "Not reported"): string {
  if (n == null) return unknown;
  if (n >= 1_000_000) return `${(n / 1_000_000).toFixed(n % 1_000_000 ? 1 : 0)}M`;
  if (n >= 1_000) return `${Math.round(n / 1_000)}k`;
  return String(n);
}

interface CloudLoginStatus {
  state: "sign_in_required" | "authorizing" | "authenticated" | "failed";
  authorize_url?: string;
  error_code?: string;
}

function fnv1a64(value: string): string {
  let hash = 0xcbf29ce484222325n;
  for (const byte of new TextEncoder().encode(value)) {
    hash ^= BigInt(byte);
    hash = BigInt.asUintN(64, hash * 0x100000001b3n);
  }
  return hash.toString(16).padStart(16, "0");
}

export function modelTestAgentId(model: AgentConfig["model"]): string {
  return "awaken-model-test-" + fnv1a64(typeof model === "string" ? model : JSON.stringify(model));
}

export function modelTestAgentConfig(model: AgentConfig["model"]): AgentConfig {
  return {
    id: modelTestAgentId(model),
    name: "Model test · " + selectedModelId(model),
    get description() { return uiText("Internal Agent used to verify a published model connection."); },
    model: typeof model === "string" ? { id: model } : model,
    system: "Follow the user's requested output format exactly. Do not add explanation.",
    metadata: { "awaken.internal": "model-test" },
    tools: [{ type: "agent_toolset_20260401", default_config: { enabled: false, permission_policy: { type: "always_ask" } }, configs: [] }],
    mcp_servers: [],
    skills: [],
    max_steps: 2,
    plugins: [],
    plugin_config: {},
    context_policy: { kind: "keep_all" },
  };
}

/** A live model test. Runtime refuses to stitch an arbitrary model id onto a
 * different Agent's published backend/credential pins, so each model gets one
 * deterministic internal publication and then uses the real durable Session. */
function TestChat({ model, onCommandLocked }: { model: AgentConfig["model"]; onCommandLocked: (locked: boolean) => void }) {
  useTranslationUpdates();
  const app = useApp();
  const [sid, setSid] = useState<string | null>(null);
  const [latencyMs, setLatencyMs] = useState<number | undefined>();
  const started = useRef(false);
  const attempt = useRef<PreparedAgentSessionAttempt | undefined>(undefined);
  const start = useMutation({
    mutationFn: () => {
      if (!attempt.current) {
        const config = modelTestAgentConfig(model);
        attempt.current = {
          id: config.id, config: structuredClone(config), scope: ws("/v1/"),
          environment: BUILTIN_LOCAL_ENVIRONMENT_ID,
          title: uiText("test · {value0}", { values: { value0: selectedModelId(model) } }),
          identity: new IdempotencyScope("model-test-session-create"), resourceRevision: 0,
          metadata: { "awaken.session.origin": "model-test" },
        };
      }
      return startPreparedAgentSession(attempt.current);
    },
    onSuccess: (s) => {
      setSid(s.id);
    },
  });
  const errorStatus = (start.error as { status?: number } | null)?.status;
  const unconfirmed = Boolean(start.error) && !(errorStatus && [400, 401, 403, 404, 409, 422].includes(errorStatus));
  useEffect(() => {
    onCommandLocked(start.isPending || unconfirmed);
    return () => onCommandLocked(false);
  }, [onCommandLocked, start.isPending, unconfirmed]);
  useEffect(() => {
    if (!started.current) {
      started.current = true;
      start.mutate();
    }
  }, [start]);
  const session = useQuery({
    queryKey: ["test-session", app.workspaceId, sid],
    enabled: !!sid,
    queryFn: () => api.get<Session>(ws(`/v1/sessions/${sid}`)),
    refetchInterval: 4_000,
  });
  if (start.error instanceof Error) {
    return (
      <ApiProblemNotice
        error={start.error}
        title={uiText("Connection test could not start")}
        tone="warning"
        icon={<TriangleAlert />}
        actions={
          <>
            <Button
              disabled={start.isPending}
              onClick={() => {
                start.reset();
                start.mutate();
              }}
            >
              {uiText("Retry")}
            </Button>
          </>
        }
      />
    );
  }
  if (!sid) {
    return (
      <div>
        <Skeleton height={60} />
        <p className="hint">{uiText("Starting a secure test session…")}</p>
      </div>
    );
  }
  return (
    <div className="model-test-chat">
      <div className="row" style={{ margin: "4px 0 8px" }}>
        <Pill tone="agent">{selectedModelId(model)}</Pill>
        <UsageBadges usage={session.data?.usage} latencyMs={latencyMs} />
        <Link target="_blank" rel="noreferrer" to={`/w/${app.workspaceId}/sessions/${sid}`}>{uiText("Open Session")}</Link>
        {session.data?.agent?.version ? <Link target="_blank" rel="noreferrer" to={protocolHelpPath(app.workspaceId, "managed", { agentId: session.data.agent.id, agentVersion: session.data.agent.version, environmentId: session.data.environment_id })}>{uiText("Developer integrations")}</Link> : null}
      </div>
      <Transcript
        base={ws(`/v1/sessions/${sid}`)}
        queryKey={["test-events", app.workspaceId, sid]}
        sessionStatus={session.data?.status}
        autoMessage={{
          id: `model-test-${sid}`,
          text: "Reply with exactly: MODEL READY",
        }}
        placeholder={uiText("Say hello…")}
        onLatency={setLatencyMs}
      />
    </div>
  );
}

type ModelsSurfaceProps = {
  onSelect?: (selection: AgentConfig["model"]) => void;
  onCommandLocked?: (locked: boolean) => void;
};

/** Embedded authoring delegates navigation protection to its existing editor
 * guard. A standalone route has exactly one guard of its own. */
export default function ModelsSurface(props: ModelsSurfaceProps = {}) {
  const workspace = useApp().workspaceId;
  return props.onSelect ? <ModelsWorkspace key={workspace} {...props} /> : <StandaloneModels key={workspace} />;
}

function StandaloneModels() {
  const [locked, setLocked] = useState(false);
  useUnsavedGuard(locked, uiText("The connection result was not confirmed. Keep this request and retry it before changing the configuration."));
  return <ModelsWorkspace onCommandLocked={setLocked} />;
}

function ModelsWorkspace({ onSelect, onCommandLocked }: ModelsSurfaceProps) {
  useTranslationUpdates();
  const app = useApp();
  const workspace = app.workspaceId;
  const navigate = useNavigate();
  const qc = useQueryClient();
  const capabilities = useConfigCapabilities();
  const executable = useModels();
  const [connectionForm, setConnectionForm] = useState<{ provider?: string }>();
  const [connectionLocked, setConnectionLocked] = useState(false);
  const [credentialLocked, setCredentialLocked] = useState(false);
  const [testLocked, setTestLocked] = useState(false);
  useEffect(() => {
    onCommandLocked?.(connectionLocked || credentialLocked || testLocked);
    return () => onCommandLocked?.(false);
  }, [connectionLocked, credentialLocked, testLocked, onCommandLocked]);
  const [connected, setConnected] = useState(false);
  const [runtimeSetup, setRuntimeSetup] = useState(false);
  const [testModel, setTestModel] = useState<AgentConfig["model"]>();
  const byok = capabilities.data?.models.byok_enabled === true;
  const catalog = useQuery({
    queryKey: ["catalog", workspace],
    queryFn: () => api.get<ProviderCatalog>(ws("/v1/config/catalog")),
  });
  const descriptors = useQuery({
    queryKey: ["provider-descriptors", workspace],
    queryFn: () => api.get<ProviderDriverDescriptor[]>(ws("/v1/config/provider-descriptors")),
    staleTime: Infinity,
    enabled: byok,
  });
  const connections = useQuery({
    queryKey: ["provider-connections", workspace],
    queryFn: () => api.get<ProviderConnectionSummary[]>(ws(workspaceQuery("/v1/config/provider-connections", workspace))),
    enabled: byok,
  });
  const credentials = useQuery({
    queryKey: ["credentials", workspace],
    queryFn: () => api.get<CredentialSource[]>(ws(workspaceQuery("/v1/config/credentials", workspace))),
    enabled: byok,
  });
  const cloudState = cloudModelUiState(capabilities.data);
  const presentation = modelCatalogPresentation(cloudState);
  const refreshCloudModels = useMutation({
    mutationFn: () => api.post<CatalogSyncResult>(ws("/v1/config/brokered-models/refresh")),
    onSuccess: async () => {
      await Promise.all([
        qc.invalidateQueries({ queryKey: ["catalog", workspace] }),
        qc.invalidateQueries({ queryKey: ["executable-models", workspace] }),
      ]);
    },
  });
  const loginWindow = useRef<Window | null>(null);
  const loginUrlApplied = useRef(false);
  const loginCatalogRefreshed = useRef(false);
  const cloudLogin = useQuery({
    queryKey: ["cloud-login", workspace],
    queryFn: () => api.get<CloudLoginStatus>(ws("/v1/config/cloud-login")),
    enabled: cloudState === "sign_in_required" && capabilities.data?.identity.cloud_login_enabled === true,
    refetchInterval: (query) => query.state.data?.state === "authenticated" ? false : 750,
  });
  const startCloudLogin = useMutation({
    mutationFn: () => api.post<CloudLoginStatus>(ws("/v1/config/cloud-login")),
    onSuccess: (status) => {
      qc.setQueryData(["cloud-login", workspace], status);
      if (status.authorize_url && loginWindow.current && !loginUrlApplied.current) {
        loginWindow.current.location.href = status.authorize_url;
        loginUrlApplied.current = true;
      }
    },
  });
  useEffect(() => {
    const status = cloudLogin.data;
    if (status?.authorize_url && loginWindow.current && !loginUrlApplied.current) {
      loginWindow.current.location.href = status.authorize_url;
      loginUrlApplied.current = true;
    }
    if (status?.state === "authenticated" && !loginCatalogRefreshed.current) {
      loginCatalogRefreshed.current = true;
      void qc.invalidateQueries({ queryKey: ["config-capabilities", workspace] });
      refreshCloudModels.mutate();
    }
  }, [cloudLogin.data, qc, refreshCloudModels, workspace]);
  const beginCloudLogin = () => {
    loginUrlApplied.current = false;
    loginCatalogRefreshed.current = false;
    loginWindow.current = window.open("about:blank", "awaken-cloud-login");
    startCloudLogin.mutate();
  };
  const { hash } = useLocation();
  const openConnection = (provider?: string) => { setConnected(false); setConnectionForm({ provider }); };
  const setupError = descriptors.error ?? credentials.error ?? connections.error;
  const retrySetup = () => { void Promise.all([descriptors.refetch(), credentials.refetch(), connections.refetch()]); };
  return <div className="models-workspace">
    <div className="row" style={{ justifyContent: "space-between", flexWrap: "wrap" }}>
      <p className="hint">{uiText("Choose a model and its access source for your Agent.")}</p>
      <div className="row">
        <CloudModelBadge state={cloudState} />
        <CloudModelRefresh state={cloudState} pending={refreshCloudModels.isPending} onRefresh={() => refreshCloudModels.mutate()} />
      </div>
    </div>
    <CloudModelNotice state={cloudState} loginPending={startCloudLogin.isPending || cloudLogin.data?.state === "authorizing"}
      onSignIn={capabilities.data?.identity.cloud_login_enabled ? beginCloudLogin : undefined} />
    {(startCloudLogin.isError || cloudLogin.data?.state === "failed") && <InlineNotice tone="warning">{uiText("Awaken Cloud sign-in could not be completed. Try again.")}</InlineNotice>}
    {refreshCloudModels.error instanceof Error && <ApiProblemNotice error={refreshCloudModels.error} />}
    <section className="models-available" aria-label={uiText("Available models")}>
    <Card>
      <div className="row" style={{ justifyContent: "space-between", flexWrap: "wrap" }}><h2>{uiText("Available models")}</h2>
        {byok && <Button variant="primary" onClick={() => openConnection()}>{uiText("Add model access")}</Button>}</div>
      {catalog.isPending || executable.loading ? <Skeleton height={120} /> : catalog.error || executable.error
        ? <ApiProblemNotice error={(catalog.error ?? executable.error)!} actions={<Button onClick={() => { void catalog.refetch(); executable.retry(); }}>{uiText("Try again")}</Button>} />
        : <ModelDirectory catalog={catalog.data} options={executable.options} byok={byok} onConnect={openConnection} onTest={setTestModel} onRuntimeSetup={() => setRuntimeSetup(true)}
          onRefresh={() => { void catalog.refetch(); executable.retry(); }}
          onSelect={(selection, option) => {
            if (onSelect) onSelect(selection);
            else navigate(agentEditorPath(workspace, "new", "instructions", { model_source: executableModelKey(option) }));
          }} />}
    </Card>
    </section>
    {byok && <section className="models-providers" aria-label={uiText("Model providers")}>
    <Card>
      <h2>{uiText("Model providers")}</h2>
      {connections.isPending ? <Skeleton height={100} /> : connections.error
        ? <ApiProblemNotice error={connections.error} actions={<Button onClick={retrySetup}>{uiText("Try again")}</Button>} />
        : !connections.data?.length ? <div className="model-access-empty"><p>{uiText("No provider connections yet.")}</p><PageNextStep /></div>
        : connections.data.map((connection) => <div className="model-access-row" key={connection.provider_id}>
          <div><strong>{connection.display_name}</strong><p className="mut">{providerModelCountLabel(connection.active_models, app.locale)}</p></div>
          <div><Pill tone={connection.status === "ready" ? "ok" : "neutral"}>{connectionStatusLabel(connection.status)}</Pill>
            <p className="mut">{uiText("Active credentials: {value0}", { values: { value0: connection.active_credentials } })}</p></div>
          <Button onClick={() => openConnection(connection.provider_id)}>{uiText("Manage")}</Button>
        </div>)}
    </Card>
    </section>}
    {!onSelect && <details id="models-advanced" className="models-advanced" open={hash === "#models-advanced" || undefined}>
      <summary>{uiText("Advanced")}</summary>
      <p className="mut">{uiText("Credential sources, the Claude Code setup token, and runtime and harness integrations.")}</p>
      {byok && <CredentialsSurface embedded onCommandLocked={setCredentialLocked} />}
      <h3>{uiText("Execution integrations")}</h3>
      <RuntimeConnections />
    </details>}
    {byok && connectionForm && <Modal title={uiText("Configure model access")} onClose={() => {
      if (connectionLocked) return false;
      setConnectionForm(undefined);
    }} width="min(640px, 94vw)">
      {connected ? <InlineNotice tone="info" actions={<Button onClick={() => setConnectionForm(undefined)}>{onSelect ? uiText("Return to model selection") : uiText("View models")}</Button>}>
        {uiText("Access verified. Choose the discovered model and source to continue; your Agent draft is unchanged.")}
      </InlineNotice> : descriptors.isPending || credentials.isPending || connections.isPending ? <Skeleton height={100} />
        : setupError ? <ApiProblemNotice error={setupError} actions={<Button onClick={retrySetup}>{uiText("Try again")}</Button>} />
        : <ProviderConnectionPanel credentials={credentials.data ?? []} descriptors={descriptors.data ?? []}
          initialProvider={connectionForm.provider} onCommandLocked={setConnectionLocked} onConnected={() => setConnected(true)} />}
    </Modal>}
    {presentation.allowSessionTest && testModel && <Modal title={uiText("Test model · {value0}", { values: { value0: selectedModelId(testModel) } })} onClose={() => { if (testLocked) return false; setTestModel(undefined); }} width="min(680px, 94vw)" className="model-test-modal">
      <p className="hint">{uiText("A live round-trip through the resolve chain — a real reply proves the connection.")}</p>
      <TestChat model={testModel} onCommandLocked={setTestLocked} />
    </Modal>}
    {runtimeSetup && <Modal title={uiText("Execution integrations")} onClose={() => setRuntimeSetup(false)} width="min(720px, 94vw)"><RuntimeConnections /></Modal>}
  </div>;
}
