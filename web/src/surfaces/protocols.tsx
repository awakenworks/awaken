// @formal surface requirement=protocol.adapters.adapter_projection
// @formal reason: Protocol capability presentation is a UI projection and cannot prove peer conformance.
import { textForLocale } from "../i18n";
import { text as uiText, useTranslationUpdates } from "../i18n";
import { ArrowRight, ExternalLink } from "@awaken/ui/icons";
import {
  Button,
  Card,
  CopyButton,
  InlineNotice,
  SelectField,
  Skeleton,
  Stack,
} from "@awaken/ui/core";
import { ChatMarkdown } from "@awaken/ui/ai";
import ApiProblemNotice from "../components/app/ApiProblemNotice";
// Built-in connection guide for every execution/protocol adapter mounted by the
// production binary. Keep the paths here aligned with router conformance tests.

import { useApp, type Locale } from "../lib/app-state";
import { Link, useLocation, useNavigate, useParams, useSearchParams } from "react-router";
import A2aSurface from "./a2a";
import { CodeBlock, Pill } from "../components/ui";
import { detectAgentIntegrationCapabilities } from "../lib/agent-integration-code";
import { useConfigCapabilities } from "../lib/useConfigCapabilities";
import { protocolExample, rustEmbeddedContractDocument } from "../lib/integration-guide";
import IntegrationInstructions from "../components/integrations/IntegrationInstructions";
import { AgentTermHelp } from "../components/glassbox/AgentTermHelp";
import { useCallback, useEffect } from "react";
import { useQuery } from "@tanstack/react-query";
import { api, DEFAULT_ENVIRONMENT_ID, ws as workspaceApi } from "../lib/api/client";
import type { AgentConfigList, Environment } from "../lib/api/types";
import { authoredAgents } from "../lib/visible-agents";
import { agentVersionFromQuery, agentVersionLifecycle, safeAgentVersion, useAgentVersions } from "../lib/agent-versions";
import { useDefaultEnvironment, useSessionEnvironments, sessionEnvironmentAvailable } from "../lib/session-environments";
import { agentEditorPath } from "../lib/navigation/paths";
import { suiteCloudUrl, suiteHubUrl, useSuiteNavigation } from "../lib/suite-navigation";

import { PROTOCOLS, PROTOCOL_EXTENSIONS, type ProtocolId } from "../lib/protocol-guide";

export function protocolDocsUrl(locale: Locale, slug: string) {
  const prefix = locale === "zh" ? "/zh" : "";
  return `https://awakenworks.com${prefix}/docs/agents/protocols/${slug}/`;
}

export function normalizeConnectionBaseUrl(origin: string) {
  return origin.replace(/\/+$/, "");
}

export function connectionEndpoint(baseUrl: string, endpoint: string) {
  const normalized = normalizeConnectionBaseUrl(baseUrl);
  if (!normalized || !endpoint.startsWith("/")) return endpoint;
  return `${normalized}${endpoint}`;
}
interface ProtocolHelp {
  credential: string;
  steps: readonly [string, string, string];
}

export const PROTOCOL_HELP: Record<ProtocolId, ProtocolHelp> = {
  managed: {
    credential: "Workspace service API key",
    steps: [
      "Under Access, create a dedicated Workspace administrator service API key so this client can create Sessions, then copy its one-time secret.",
      "Point the official Anthropic SDK at Awaken from your trusted backend. Never expose this key to browser or mobile code.",
      "Run the example in examples/application with its support.mjs helper; send events and inspect the same Session in Awaken.",
    ],
  },
  "ai-sdk": { credential: "Application access token", steps: ["Your backend resolves one Managed Session.", "Mint a short-lived token bound to that Session.", "Return only the token and external thread id to the browser."] },
  "ag-ui": { credential: "Application access token", steps: ["Your backend resolves one Managed Session.", "Mint a short-lived token with the ag-ui protocol and required operations.", "Connect the AG-UI client with the token; renew against the same Session."] },
  a2a: { credential: "Service API key", steps: ["Publish the Agent that should receive federated work.", "Let peers discover this deployment from its public Agent Card.", "Send or stream a message, then inspect the resulting Session."] },
  mcp: { credential: "Dedicated MCP bearer token", steps: ["Ask the deployment administrator to configure mcp_bearer_token in the protected deployment config and provide the dedicated MCP token.", "Connect your MCP client to this deployment's /v1/mcp endpoint with that token. Without an enabled export, the endpoint is unavailable.", "Inspect the exported tools, then test the intended call. External MCP server connections are configured separately."] },
  "llm-gateway": {
    credential: "Workspace service API key",
    steps: [
      "Connect at least one BYOK model provider under Models (or enable a local ACP runtime) and copy a model_id from the connected catalog.",
      "Under Access, create a dedicated Workspace service API key and keep it on your trusted backend.",
      "Point the official Anthropic SDK at /v1/messages (or OpenAI SDK at /v1/chat/completions or /v1/responses) with that model_id.",
    ],
  },
} as const;

/** Credential ownership is a projection of deployment capabilities, not a new issuer. */
export function serviceKeyOwner(
  accessManagement: boolean,
  identityMode: string | undefined,
  hosted = false,
) {
  if (hosted || identityMode === "awaken-cloud") return "cloud";
  if (accessManagement) return "workspace";
  if (identityMode === "no-login") return "no-login";
  return "unavailable";
}

export function managedCredentialLabel(
  accessManagement: boolean, identityMode: string | undefined, locale: Locale, hosted = false,
) {
  return textForLocale(locale, {
    cloud: "Cloud Developer Key",
    workspace: "Workspace service API key",
    "no-login": "No key required in local no-login mode",
    unavailable: "Service API keys unavailable in this deployment",
  }[serviceKeyOwner(accessManagement, identityMode, hosted)]);
}

export function connectionSteps(
  protocol: typeof PROTOCOLS[number],
  locale: Locale,
  accessManagement: boolean,
  identityMode: string | undefined,
  hosted = false,
) {
  const owner = serviceKeyOwner(accessManagement, identityMode, hosted);
  if (protocol.id === "mcp" && owner === "cloud") {
    return [
      "Ask the deployment administrator whether Awaken's MCP export is enabled and request its dedicated token. A Cloud Developer Key is not a substitute.",
      ...PROTOCOL_HELP.mcp.steps.slice(1),
    ].map(message => textForLocale(locale, message));
  }
  if (protocol.id === "managed" && owner === "cloud") {
    return [
      "Ask your organization administrator for a Cloud Developer Key bound to this Agents Workspace with Awaken API access.",
      "Keep this key in your trusted backend. Model-only keys and browser application tokens do not replace it.",
      "Use the published Agent and Environment with the official SDK. Hosted access does not require restarting Awaken in self-managed mode.",
    ].map(message => textForLocale(locale, message));
  }
  if (protocol.id === "managed" && owner !== "workspace") {
    const steps = owner === "no-login"
      ? ["Local no-login mode does not require an API key.", "For authenticated access, restart Awaken in self-managed identity mode and create a Workspace service API key under Access.", "Point the official Anthropic SDK at Awaken from your trusted backend, then inspect the same Session in Console."]
      : ["This deployment does not expose service API key management.", "For a long-lived backend credential, restart Awaken in self-managed identity mode and create the key under Access.", "Point the official Anthropic SDK at Awaken from your trusted backend, then inspect the same Session in Console."];
    return steps.map(message => textForLocale(locale, message));
  }
  return PROTOCOL_HELP[protocol.id].steps.map(message => textForLocale(locale, message));
}

export function protocolForHash(hash: string) {
  return PROTOCOLS.find(protocol => `#protocol-${protocol.id}` === hash)
    ?? (hash === "#a2a-federation" ? PROTOCOLS.find(protocol => protocol.id === "a2a") : undefined)
    ?? PROTOCOLS[0];
}

export function isTrackBHash(hash: string): boolean {
  return hash === "#protocol-rust-embedded";
}

/** Auto-selects the workspace default (or sole active) Environment only when
 * the URL has no explicit environment coordinate. Explicit/invalid coordinates
 * are never overwritten silently. */
export function resolveDefaultProtocolEnvironment(
  currentEnvironmentId: string,
  environments: readonly Environment[] | undefined,
  defaultEnvironmentId: string = DEFAULT_ENVIRONMENT_ID,
): string | undefined {
  if (currentEnvironmentId.trim()) return undefined;
  const active = (environments ?? []).filter(environment => !environment.archived_at);
  if (active.length === 0) return undefined;
  if (defaultEnvironmentId && active.some(environment => environment.id === defaultEnvironmentId)) {
    return defaultEnvironmentId;
  }
  return active.length === 1 ? active[0]!.id : undefined;
}

export default function ProtocolsSurface() {
  useTranslationUpdates();
  const location = useLocation();
  const app = useApp();
  const configCapabilities = useConfigCapabilities();
  const suiteNavigation = useSuiteNavigation();
  const { ws = "default" } = useParams();
  const [query] = useSearchParams();
  const navigate = useNavigate();
  const setQuery = useCallback((update: (current: URLSearchParams) => URLSearchParams) => {
    const next = update(new URLSearchParams(location.search));
    if (next.toString()===new URLSearchParams(location.search).toString()) return;
    void navigate({ pathname: location.pathname, search: next.toString(), hash: location.hash }, { replace: true });
  },[location.pathname,location.search,location.hash,navigate]);
  const protocol = protocolForHash(location.hash);
  const trackBSelected = isTrackBHash(location.hash);
  const usesSession = ["managed", "ai-sdk", "ag-ui"].includes(protocol.id);
  const agentId = query.get("agent") ?? "";
  const environmentId = query.get("environment") ?? "";
  const requestedVersion = query.get("version");
  const parsedVersion = agentVersionFromQuery(requestedVersion);
  const invalidVersion = requestedVersion !== null && (!agentId.trim() || parsedVersion === undefined);
  const agents = useQuery({ queryKey: ["config-agents", app.workspaceId], queryFn: () => api.get<AgentConfigList>(workspaceApi("/v1/config/agents")), enabled: usesSession });
  const versions = useAgentVersions(agentId, usesSession);
  const environments = useSessionEnvironments();
  const defaultEnv = useDefaultEnvironment();
  const defaultEnvironmentId = defaultEnv.data?.environment_id ?? DEFAULT_ENVIRONMENT_ID;
  const published = versions.rows.filter(version => safeAgentVersion(version.version) && agentVersionLifecycle(version) === "published");
  const selectedVersion = published.find(version => version.version === parsedVersion);
  useEffect(() => {
    if (!usesSession || requestedVersion !== null || !versions.current.data || agentVersionLifecycle(versions.current.data) !== "published" || !safeAgentVersion(versions.current.data.version)) return;
    const version = versions.current.data.version;
    setQuery(current => {
      if (current.get("agent") !== agentId || current.has("version")) return current;
      const next = new URLSearchParams(current); next.set("version", String(version)); return next;
    });
  }, [agentId, requestedVersion, setQuery, usesSession, versions.current.data]);
  useEffect(() => {
    if (!usesSession || !environments.isSuccess) return;
    const resolvedEnv = resolveDefaultProtocolEnvironment(environmentId, environments.data?.data, defaultEnvironmentId);
    if (!resolvedEnv) return;
    setQuery(current => {
      if (current.get("environment")?.trim()) return current;
      const next = new URLSearchParams(current); next.set("environment", resolvedEnv); return next;
    });
  }, [defaultEnvironmentId, environmentId, environments.data?.data, environments.isSuccess, setQuery, usesSession]);
  const accessManagement = configCapabilities.data?.surfaces.access_management === true;
  const identityMode = configCapabilities.data?.identity.mode;
  const hubUrl = suiteHubUrl(suiteNavigation.data, suiteNavigation.isError);
  const hosted = Boolean(hubUrl) || identityMode === "awaken-cloud";
  const keyOwner = serviceKeyOwner(accessManagement, identityMode, hosted);
  const context = { agentId, agentVersion: invalidVersion ? undefined : parsedVersion,
    environmentId, workspaceId: ws, noLogin: identityMode === "no-login" && !hosted };
  const example = usesSession && (invalidVersion || (agentId && !selectedVersion)) ? undefined : protocolExample(protocol.id, context);
  const baseUrl = normalizeConnectionBaseUrl(typeof window === "undefined" ? "" : window.location.origin);
  const update = (key: string, value: string) => setQuery(current => {
    const next = new URLSearchParams(current);
    if (value) next.set(key, value); else next.delete(key);
    if (key === "agent") next.delete("version");
    return next;
  });
  const lifecycleBlocked = Boolean(versions.current.data?.archived_at || versions.current.data?.disabled_at);
  const blocked = !selectedVersion || versions.history.isError || lifecycleBlocked
    || !environmentId || environments.isError || !environments.isSuccess || !sessionEnvironmentAvailable(environmentId, environments.data?.data);
  const testPath = agentId && !blocked ? agentEditorPath(ws, agentId, "instructions", {
    view: "test", target: "published", version: String(selectedVersion!.version), environment: environmentId,
    protocol: protocol.id === "ag-ui" ? "ag-ui" : "ai-sdk",
  }) : undefined;
  const keyQuery = new URLSearchParams(query); keyQuery.set("protocol", protocol.id);
  const methodPath = (id: string) => `${location.pathname}${location.search}#protocol-${id}`;
  const names = authoredAgents(agents.data?.data);
  const selectedAgentConfig = agentId ? names.find(agent => agent.id === agentId) : undefined;
  const selectedAgentCaps = selectedAgentConfig ? detectAgentIntegrationCapabilities(selectedAgentConfig) : undefined;
  const credentialLabel = protocol.token === "service"
    ? managedCredentialLabel(accessManagement, identityMode, app.locale, hosted)
    : uiText(PROTOCOL_HELP[protocol.id].credential);
  const rustExtension = PROTOCOL_EXTENSIONS.find(extension => extension.id === "rust-embedded")!;
  const advancedExtensions = PROTOCOL_EXTENSIONS.filter(extension => extension.id !== "rust-embedded");
  const rustDoc = rustEmbeddedContractDocument();
  const trackBCard = <Card id="protocol-rust-embedded" className="protocol-track-b-card" role="region" aria-labelledby="protocol-heading-rust-embedded">
    <div className="row" style={{ justifyContent: "space-between", flexWrap: "wrap", gap: "8px" }}>
      <div className="row" style={{ flexWrap: "wrap", gap: "8px" }}>
        <h3 id="protocol-heading-rust-embedded">{rustExtension.name}</h3>
        <AgentTermHelp termKey="rust_embedded" />
        <Pill tone="neutral">{uiText("In-process Rust crate")}</Pill>
        <Pill tone="neutral">{uiText("Zero server")}</Pill>
      </div>
      <div className="row" style={{ flexWrap: "wrap", gap: "8px" }}>
        <CopyButton value={rustDoc} label={uiText("Copy Rust embedded guide")} copiedLabel={uiText("Copied")} />
        <a className="protocol-help-link" href={protocolDocsUrl(app.locale, rustExtension.docs)} target="_blank" rel="noreferrer">{uiText("Read {value0} documentation", { values: { value0: rustExtension.name } })} <ExternalLink /></a>
      </div>
    </div>
    <p className="mut">{uiText(rustExtension.useWhen)}</p>
    <p className="hint">{uiText(rustExtension.guidance)}</p>
    <details open={trackBSelected || undefined}>
      <summary>{uiText("Preview Rust embedded guide")}</summary>
      <div className="protocol-markdown-preview" dir="ltr">
        <ChatMarkdown
          body={rustDoc}
          copyCodeLabel={uiText("Copy code")}
          copiedCodeLabel={uiText("Copied")}
          copyFailedLabel={uiText("Copy failed")}
        />
      </div>
      <details style={{ marginTop: "8px" }}>
        <summary>{uiText("View raw Markdown")}</summary>
        <CodeBlock code={rustDoc} language="markdown" ariaLabel={uiText("View raw Markdown")} />
      </details>
    </details>
  </Card>;

  const trackACard = <Card id={`protocol-${protocol.id}`} role="region" aria-labelledby={`protocol-heading-${protocol.id}`}>
    <div className="row" style={{ justifyContent: "space-between", flexWrap: "wrap" }}>
      <div className="row" style={{ gap: "6px", flexWrap: "wrap" }}>
        <h3 id={`protocol-heading-${protocol.id}`}>{protocol.name}</h3>
        {protocol.id === "llm-gateway" ? <AgentTermHelp termKey="llm_gateway" />
          : protocol.token === "application" ? <AgentTermHelp termKey="client_sessions" /> : null}
      </div>
      <Pill tone="neutral">{protocol.mode}</Pill>
    </div>
    <p className="mut">{uiText(protocol.useWhen)}</p>
    {usesSession ? <section className="ui-stack" aria-label={uiText("Integration context")}>
      <div className="integration-context-fields">
        <SelectField label={uiText("Agent")} value={agentId} onChange={event => update("agent", event.target.value)}>
          <option value="">{uiText("Choose an Agent")}</option>
          {agentId && !names.some(agent => agent.id === agentId) ? <option value={agentId}>{agentId}</option> : null}
          {names.map(agent => <option key={agent.id} value={agent.id}>{agent.name || agent.id} · {agent.id}</option>)}
        </SelectField>
        <SelectField label={uiText("Published version")} value={requestedVersion ?? ""} onChange={event => update("version", event.target.value)}>
          <option value="">{uiText("Choose a published version")}</option>
          {requestedVersion && !selectedVersion ? <option value={requestedVersion}>{requestedVersion}</option> : null}
          {published.map(version => <option key={version.version} value={version.version}>v{version.version}</option>)}
        </SelectField>
        <SelectField label={uiText("Environment")} value={environmentId} onChange={event => update("environment", event.target.value)}>
          <option value="">{uiText("Choose an Environment")}</option>
          {!environments.data?.data.length ? <option value={DEFAULT_ENVIRONMENT_ID}>{uiText("Default")}</option> : null}
          {environmentId && !environments.data?.data.some(environment => environment.id === environmentId) ? <option value={environmentId}>{environmentId}</option> : null}
          {environments.data?.data.filter(environment => !environment.archived_at).map(environment => (
            <option key={environment.id} value={environment.id}>
              {(environment.name || environment.id) + (environment.id === defaultEnvironmentId ? ` (${uiText("Default")})` : "")}
            </option>
          ))}
        </SelectField>
      </div>
      {invalidVersion || (requestedVersion !== null && !selectedVersion && !versions.history.isPending) ? <InlineNotice tone="warning">{uiText("Choose a valid published version. The selected version is never replaced silently.")}</InlineNotice> : null}
      {lifecycleBlocked ? <InlineNotice tone="warning">{uiText("This Agent is disabled or archived. Published tests cannot start new Sessions.")}</InlineNotice> : null}
      {agentId && !versions.history.isPending && !versions.history.isError && published.length===0 ? <InlineNotice tone="info"
        actions={<Link className="ui-button" to={agentEditorPath(ws,agentId,"instructions")}>{uiText("Publish this Agent")}</Link>}>
        {uiText("This Agent has no available published version. You can read the guide now; publish it before copying a version-specific integration.")}
      </InlineNotice> : null}
      {agents.error || versions.history.error || environments.error ? <ApiProblemNotice error={agents.error || versions.history.error || environments.error}
        actions={<Button onClick={() => { void agents.refetch(); void versions.history.refetch(); void environments.refetch(); }}>{uiText("Try again")}</Button>} /> : null}
      {versions.history.hasNextPage ? <Button onClick={() => void versions.history.fetchNextPage()}>{uiText("Load more versions")}</Button> : null}
      <div className="integration-context-actions">
        <p className="hint">{testPath
          ? uiText("Examples use these coordinates. Verification opens the existing workbench; it does not start a Session automatically.")
          : uiText("Choose an available published version and Environment to verify. You can still read the generic integration example.")}</p>
        {testPath ? <Link className="ui-button" data-variant="primary" to={testPath}>{uiText("Verify this version")}</Link> : null}
      </div>
      {selectedAgentCaps && (selectedAgentCaps.hasToolApproval || selectedAgentCaps.hasMcp || selectedAgentCaps.hasSubagents || selectedAgentCaps.hasStateMachine) ? (
        <div className="quick-integrate-drawer__caps">
          <span className="mut">{uiText("Detected capabilities")}:</span>
          {selectedAgentCaps.hasToolApproval ? <Pill tone="info">{uiText("Tool approval")}</Pill> : null}
          {selectedAgentCaps.hasMcp ? <Pill tone="info">MCP</Pill> : null}
          {selectedAgentCaps.hasSubagents ? <Pill tone="info">{uiText("Multi-agent")}</Pill> : null}
          {selectedAgentCaps.hasStateMachine ? <Pill tone="info">{uiText("State machine")}</Pill> : null}
        </div>
      ) : null}
    </section> : null}
    <div className="connection-address-grid">
      <section className="connection-address"><span className="hint">{uiText("Client-visible Base URL")}</span><div className="connection-address-value"><code>{baseUrl}</code><CopyButton value={baseUrl} label={uiText("Copy Base URL")} copiedLabel={uiText("Copied")} /></div></section>
      <section className="connection-address"><span className="hint">{uiText("Endpoint")}</span><div className="connection-address-value"><code>{connectionEndpoint(baseUrl, protocol.endpoint)}</code><CopyButton value={connectionEndpoint(baseUrl, protocol.endpoint)} label={uiText("Copy endpoint")} copiedLabel={uiText("Copied")} /></div></section>
    </div>
    <details open className="protocol-key-setup" role="region" aria-label={uiText("Credentials and authorization")}>
      <summary>
        <span>{uiText("Credentials and authorization")}</span>
        {!configCapabilities.isPending && !suiteNavigation.isPending && !configCapabilities.isError ? <Pill tone="neutral">{credentialLabel}</Pill> : null}
      </summary>
      {configCapabilities.isPending || suiteNavigation.isPending ? <Skeleton height={64} />
        : configCapabilities.isError ? <ApiProblemNotice error={configCapabilities.error} actions={<Button onClick={() => void configCapabilities.refetch()}>{uiText("Try again")}</Button>} /> : <>
          <p>{uiText("Credential")} · {credentialLabel}</p>
          {protocol.token === "application" ? <p>{uiText("Trusted backend credential")} · {managedCredentialLabel(accessManagement, identityMode, app.locale, hosted)}</p> : null}
          {protocol.id !== "mcp" ? <p className="hint">{uiText("This key lets your backend call Awaken. Provider keys entered under Models let Awaken call a model provider; they cannot be used here.")}</p> : null}
          {protocol.token === "application" && keyOwner === "cloud" ? <p>{uiText("Ask your organization administrator for a Cloud Developer Key bound to this Agents Workspace with Awaken API access.")}</p> : null}
          <ol>{connectionSteps(protocol, app.locale, accessManagement, identityMode, hosted).map(step => <li key={step}>{step}</li>)}</ol>
          {protocol.id !== "mcp" && keyOwner === "workspace" ? <Link className="ui-button" to={`/w/${encodeURIComponent(ws)}/access?${keyQuery}#create-service-key`}>{uiText("Create access key")} <ArrowRight /></Link>
            : protocol.id !== "mcp" && keyOwner === "cloud" && hubUrl ? <a href={suiteCloudUrl(hubUrl, "/admin/developer/keys")} target="_blank" rel="noreferrer">{uiText("Open Cloud Developer API keys")} <ExternalLink /></a> : null}
          <p className="hint">{uiText("Service keys stay on your backend. Browser clients receive only short-lived application access tokens.")}</p>
        </>}
    </details>
    <IntegrationInstructions key={protocol.id} guide={{ ...context,protocol:protocol.id,baseUrl,locale:app.locale,
      credential:credentialLabel,
      backendCredential:protocol.token==="application"?managedCredentialLabel(accessManagement,identityMode,app.locale,hosted):undefined,
      authorizationSteps:connectionSteps(protocol,app.locale,accessManagement,identityMode,hosted),
    }} example={example} />
    {protocol.id === "a2a" ? <A2aSurface /> : null}
    <a className="protocol-help-link" href={protocolDocsUrl(app.locale, protocol.docs)} target="_blank" rel="noreferrer">{uiText("Read {value0} documentation", { values: { value0: protocol.name } })} <ExternalLink /></a>
    {protocol.id === "mcp" ? <Link className="protocol-help-link" to={`/w/${ws}/mcp`}>{uiText("Manage external MCP connections")} <ArrowRight /></Link> : null}
  </Card>;

  return <Stack className="developer-integrations">
    <Card>
      <h2>{uiText("Connect your application")}</h2>
      <p className="mut">{uiText("Choose your client, keep the execution context, and verify one request before integrating.")}</p>
      <div className="protocol-track-groups">
        <div className="protocol-track-row">
          <span className="protocol-track-label">{uiText("Track A · Connect to Awaken Server")}</span>
          <nav className="row" aria-label={uiText("Integration method")} style={{ flexWrap: "wrap" }}>
            {PROTOCOLS.map(method => <Link className="ui-button" data-variant={!trackBSelected && protocol.id === method.id ? "primary" : "ghost"}
              aria-current={!trackBSelected && protocol.id === method.id ? "page" : undefined} key={method.id} to={methodPath(method.id)}>{method.name}</Link>)}
          </nav>
        </div>
        <div className="protocol-track-b-strip">
          <span className="protocol-track-label">{uiText("Track B · In-Process (No Server)")}</span>
          <Link className="ui-button" data-variant={trackBSelected ? "primary" : "ghost"}
            aria-current={trackBSelected ? "page" : undefined} to={methodPath("rust-embedded")}>{rustExtension.name}</Link>
          <Pill tone="neutral">{uiText("Zero server")}</Pill>
        </div>
      </div>
    </Card>
    {trackBSelected ? <>{trackBCard}{trackACard}</> : <>{trackACard}{trackBCard}</>}
    <details open={advancedExtensions.some(extension => location.hash === `#protocol-${extension.id}`) || undefined}><summary>{uiText("Advanced integration reference")}</summary>
      {advancedExtensions.map(extension => <section id={`protocol-${extension.id}`} className="protocol-extension" key={extension.id}>
        <strong>{extension.name}</strong><p>{uiText(extension.useWhen)}</p><p className="hint">{uiText(extension.guidance)}</p>
        <a href={protocolDocsUrl(app.locale, extension.docs)} target="_blank" rel="noreferrer">{uiText("Read {value0} documentation", { values: { value0: extension.name } })} <ExternalLink /></a>
      </section>)}
      <Link to={`/w/${ws}/models#models-advanced`}>{uiText("Execution integrations")}</Link>
      <p><Link to={`/w/${ws}/webhooks`}>{uiText("Create and monitor Webhooks")} <ArrowRight /></Link></p>
    </details>
  </Stack>;
}
