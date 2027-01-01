// @formal surface requirement=product.admin_console.console_workflows
// @formal reason: One Managed Agents SDK snippet template shared by the Quickstart integrate step and the
// @formal reason: protocol directory, so both show the same example. Static content; it calls nothing.
// @formal reason: Classification only, not formal evidence.
// The Managed Agents SDK example. It lives outside the protocol directory so
// the Quickstart integrate step can show the same snippet without importing
// that whole surface; the directory re-exports it, keeping one template.

import managedSource from "@awaken/application-example/managed.mjs?raw";
import supportSource from "@awaken/application-example/support.mjs?raw";
import { safeAgentVersion } from "./agent-versions";
import consolePackage from "../../package.json";
import managedOraclePackage from "../../../packages/managed-sdk-oracle/package.json";
import { PROTOCOL_CLIENT_PACKAGES, type ProtocolId } from "./protocol-guide";

export function sdkPackageSpec(name: string): string {
  if (name === "@anthropic-ai/sdk") return managedOraclePackage.dependencies["@anthropic-ai/sdk-current"].replace(/^npm:/, "");
  const range = (consolePackage.dependencies as Record<string,string>)[name];
  if (range) return `${name}@${range}`;
  // These client compatibility lines are exercised by the original installed
  // A2A/MCP SDKs in e2e. Do not replace them with an untested latest major.
  if (name === "@a2a-js/sdk") return `${name}@0.3`;
  if (name === "@modelcontextprotocol/sdk") return `${name}@1`;
  throw new Error(`Unknown integration client ${name}`);
}

export function sdkInstallCommand(protocol: ProtocolId): string {
  return `npm install ${PROTOCOL_CLIENT_PACKAGES[protocol].map(sdkPackageSpec).join(" ")}`;
}

/** Exact companion module from the same runnable source, never a second template. */
export function sdkSupportSource(protocol: ProtocolId): string | undefined {
  return protocol === "managed" ? supportSource : undefined;
}

const sdkTaskExpression = 'process.env.AWAKEN_TEST_TASK || "Explain what you can help me with."';

export interface ManagedSdkContext {
  agentId?: string | null;
  agentVersion?: number | null;
  environmentId?: string | null;
  workspaceId?: string | null;
  /** An SDK-required placeholder only for an explicitly discovered no-login
   * deployment. It is never an authenticated/local/Cloud credential. */
  noLogin?: boolean;
}

function sdkCoordinate(value: string | null | undefined, environmentVariable: string): string {
  return value?.trim() ? JSON.stringify(value) : `process.env.${environmentVariable}`;
}

function sdkAgentReference(context: ManagedSdkContext): string {
  if (context.agentVersion != null && (!context.agentId?.trim() || !safeAgentVersion(context.agentVersion))) {
    throw new Error("Choose an exact published Agent version");
  }
  return context.agentVersion == null ? sdkCoordinate(context.agentId, "AWAKEN_AGENT_ID")
    : JSON.stringify({ id: context.agentId, type: "agent", version: context.agentVersion });
}

// The runnable example owns its behavior; Console projects its coordinates and
// the explicitly discovered credential boundary without a second SDK template.
export function managedSdkExample(context: ManagedSdkContext = {}): string {
  let source = `// Node.js 22+; save as integration.mjs
// Keep the matching support.mjs file beside this script.
// node --env-file=.env integration.mjs
${managedSource.replace("// npm install @anthropic-ai/sdk", `// ${sdkInstallCommand("managed")}`)}`;
  for (const [replacement, expression] of [
    [sdkAgentReference(context), 'process.env.AWAKEN_AGENT_ID'],
    [sdkCoordinate(context.environmentId, "AWAKEN_ENVIRONMENT_ID"), 'process.env.AWAKEN_ENVIRONMENT_ID'],
    [sdkCoordinate(context.workspaceId, "AWAKEN_WORKSPACE_ID"), 'process.env.AWAKEN_WORKSPACE_ID'],
  ] as const) {
    source = source.replaceAll(expression, replacement);
  }
  source = source.replace(
    "process.env.AWAKEN_API_KEY ?? 'local'",
    context.noLogin === true ? JSON.stringify("local-no-login") : "process.env.AWAKEN_API_KEY",
  );
  source = source.replace(
    "process.env.AWAKEN_BASE_URL ?? 'http://127.0.0.1:8080'",
    "process.env.AWAKEN_BASE_URL",
  );
  // Keep real CLI positionals first. Only the displayed example's default
  // sample changes; the runnable module and its receipt/observation law remain.
  source = source.replace("'Reply with a two-item API review checklist.'", `(${sdkTaskExpression})`);
  return source;
}

/** Complete trusted-backend protocol smoke example. It creates one standard
 * Anthropic-compatible Managed Session via POST /v1/sessions (user-blind, with
 * Idempotency-Key) and mints/renews short-lived browser capability tokens via
 * POST /v1/awaken/sessions/:id/tokens on the SAME Session. Service keys never
 * enter a browser. */
export function applicationSdkExample(protocol: "ai-sdk" | "ag-ui", context: ManagedSdkContext = {}): string {
  const transport = protocol === "ai-sdk" ? `const transport = new DefaultChatTransport({
  api: new URL(grant.endpoints?.ai_sdk ?? \`/v1/ai-sdk/threads/\${encodeURIComponent(threadId)}/runs\`, baseURL).href,
  fetch: applicationFetch,
});
const stream = await transport.sendMessages({
  trigger: "submit-message", chatId: threadId, messageId: undefined,
  abortSignal: abort.signal,
  messages: [{ id: randomUUID(), role: "user", parts: [{ type: "text", text: task }] }],
});
for await (const message of readUIMessageStream({ stream, terminateOnError: true })) {
  console.log(message.parts.filter(part => part.type === "text").map(part => part.text).join(""));
}` : `const agent = new HttpAgent({
  url: new URL(grant.endpoints?.ag_ui ?? \`/v1/ag-ui/agents/\${encodeURIComponent(agentId)}\`, baseURL).href,
  agentId, threadId, fetch: applicationFetch,
});
agent.addMessage({ id: randomUUID(), role: "user", content: task });
await agent.runAgent({ runId: randomUUID() }, {
  onEvent: ({ event }) => console.log(event.type, event.type === "TEXT_MESSAGE_CONTENT" ? event.delta : ""),
});`;
  const imports = protocol === "ai-sdk" ? 'import { DefaultChatTransport, readUIMessageStream } from "ai";' : 'import { HttpAgent } from "@ag-ui/client";';
  const close = protocol === "ai-sdk" ? 'abort.abort();' : 'agent.abortRun();';
  return `// Node.js 22+; save as integration.mjs
// ${sdkInstallCommand(protocol)}
// node --env-file=.env integration.mjs
// ${protocol === "ai-sdk" ? "Vercel AI SDK DefaultChatTransport" : "AG-UI HttpAgent"} owns the actual run below.
// POST /v1/sessions creates a standard Managed Session (user/tenant-blind).
// POST /v1/awaken/sessions/:id/tokens mints and renews short-lived aat_* tokens for the SAME Session.
// Set AWAKEN_BASE_URL and AWAKEN_API_KEY on this trusted machine.
import { randomUUID } from "node:crypto";
${imports}

const baseURL = process.env.AWAKEN_BASE_URL;
if (!baseURL) throw new Error("Set AWAKEN_BASE_URL");
const serviceKey = ${context.noLogin === true ? '"local-no-login"' : 'process.env.AWAKEN_API_KEY'};
if (!serviceKey) throw new Error("Set AWAKEN_API_KEY on the backend only");
const environmentId = ${sdkCoordinate(context.environmentId, "AWAKEN_ENVIRONMENT_ID")};
const workspaceId = ${sdkCoordinate(context.workspaceId, "AWAKEN_WORKSPACE_ID")};
const threadId = randomUUID();
const createIdempotencyKey = randomUUID();
const task = ${sdkTaskExpression};
let sessionId, agentId, grant, issuing;
async function ensureSession() {
  if (sessionId) return;
  const response = await fetch(new URL("/v1/sessions", baseURL), {
    method: "POST",
    headers: {
      Authorization: \`Bearer \${serviceKey}\`,
      "anthropic-beta": "managed-agents-2026-04-01",
      "content-type": "application/json",
      "Idempotency-Key": createIdempotencyKey,
    },
    body: JSON.stringify({
      agent: ${sdkAgentReference(context)},
      environment_id: environmentId || "env_default",
      ...(process.env.AWAKEN_SESSION_TITLE ? { title: process.env.AWAKEN_SESSION_TITLE } : {}),
    }),
  });
  if (!response.ok) throw new Error(\`Managed Session creation failed (HTTP \${response.status})\`);
  const session = await response.json();
  if (!session?.id) throw new Error("Managed Session creation returned no id");
  sessionId = session.id;
  agentId = typeof session.agent === "string" ? session.agent : session.agent?.id;
}
async function authorize() {
  if (issuing) return issuing;
  issuing = (async () => {
    await ensureSession();
    const response = await fetch(
      new URL(\`/v1/awaken/sessions/\${encodeURIComponent(sessionId)}/tokens\`, baseURL),
      {
        method: "POST",
        headers: {
          Authorization: \`Bearer \${serviceKey}\`,
          "content-type": "application/json",
        },
        body: JSON.stringify({
          external_thread_id: threadId,
          protocols: [${JSON.stringify(protocol)}],
          operations: ["thread.run", "thread.messages.read"],
          expires_in_seconds: 300,
        }),
      },
    );
    if (!response.ok) throw new Error(\`Session token issuance failed (HTTP \${response.status})\`);
    const next = await response.json();
    if (!next?.access_token || !Number.isFinite(Date.parse(next.expires_at)) || Date.parse(next.expires_at) <= Date.now()) {
      throw new Error("Session token issuance returned an invalid or expired token");
    }
    grant = next;
  })();
  try { await issuing; } finally { issuing = undefined; }
}
async function applicationFetch(input, init = {}) {
  init.signal?.throwIfAborted();
  if (!grant || Date.parse(grant.expires_at) <= Date.now() + 30_000) await authorize();
  const submitted = grant.access_token;
  const send = () => {
    const headers = new Headers(init.headers);
    headers.set("Authorization", \`Bearer \${grant.access_token}\`);
    return fetch(input, { ...init, headers, credentials: "omit" });
  };
  const response = await send();
  if (response.status !== 401) return response;
  if (grant.access_token === submitted) await authorize();
  init.signal?.throwIfAborted();
  if (response.body) await response.body.cancel();
  return send();
}
await authorize();
const consolePath = \`/w/\${encodeURIComponent(workspaceId || "default")}/sessions/\${encodeURIComponent(sessionId)}\`;
console.log("Open this test Session:", new URL(consolePath, baseURL).href);
${protocol === "ai-sdk" ? "const abort = new AbortController();" : ""}
process.on("SIGINT", () => { void stopOriginalRun().catch(error => console.error(error.message)); });
${transport}

// For a deliberate Stop in your application, await this command before
// aborting its stream. A browser disconnect alone does not stop a durable Run.
async function stopOriginalRun() {
  const stopPath = grant.endpoints?.stop ?? \`/v1/${protocol}/threads/\${encodeURIComponent(threadId)}/runs\`;
  const response = await applicationFetch(new URL(stopPath, baseURL), { method: "DELETE" });
  if (response.status !== 202) throw new Error(\`Stop was not confirmed (HTTP \${response.status})\`);
  const receipt = await response.json();
  if (typeof receipt?.id !== "string" || !receipt.id.trim() || receipt.thread_id !== sessionId) {
    throw new Error("Stop returned no receipt for this Session");
  }
  ${close}
}
// Your application may call stopOriginalRun() from its explicit Stop button.
`;
}

export function mcpClientExample(): string {
  return `// Node.js 22+; save as integration.mjs
// ${sdkInstallCommand("mcp")}
// node --env-file=.env integration.mjs
// Set AWAKEN_BASE_URL and the dedicated AWAKEN_MCP_TOKEN on this trusted machine.
import { Client } from "@modelcontextprotocol/sdk/client/index.js";
import { StreamableHTTPClientTransport } from "@modelcontextprotocol/sdk/client/streamableHttp.js";

const baseURL = process.env.AWAKEN_BASE_URL;
const token = process.env.AWAKEN_MCP_TOKEN;
if (!baseURL) throw new Error("Set AWAKEN_BASE_URL");
if (!token) throw new Error("Set AWAKEN_MCP_TOKEN");
const client = new Client({ name: "awaken-integration-check", version: "1.0.0" });
await client.connect(new StreamableHTTPClientTransport(new URL("/v1/mcp", baseURL), {
  requestInit: { headers: { Authorization: \`Bearer \${token}\` } },
}));
try { console.log((await client.listTools()).tools.map(tool => tool.name)); }
finally { await client.close(); }
// Discovery proves this connection only. Call an explicitly selected tool
// with its advertised schema to verify the intended operation.
`;
}

export function a2aClientExample(context: ManagedSdkContext = {}): string {
  return `// Node.js 22+; save as integration.mjs
// ${sdkInstallCommand("a2a")}
// node --env-file=.env integration.mjs
import { randomUUID } from "node:crypto";
import { ClientFactory, ClientFactoryOptions, DefaultAgentCardResolver, JsonRpcTransportFactory } from "@a2a-js/sdk/client";

const baseURL = process.env.AWAKEN_BASE_URL;
if (!baseURL) throw new Error("Set AWAKEN_BASE_URL");
const serviceKey = ${context.noLogin === true ? '"local-no-login"' : "process.env.AWAKEN_API_KEY"};
if (!serviceKey) throw new Error("Set AWAKEN_API_KEY on the backend only");
const origin = new URL(baseURL).origin;
async function serviceFetch(input, init = {}) {
  const request = new Request(input, init);
  if (new URL(request.url).origin !== origin) throw new Error("Agent Card selected a different origin; review it before sharing credentials");
  request.headers.set("Authorization", \`Bearer \${serviceKey}\`);
  return fetch(request, { redirect: "error" });
}
const factory = new ClientFactory(ClientFactoryOptions.createFrom(ClientFactoryOptions.default, {
  cardResolver: new DefaultAgentCardResolver({ fetchImpl: serviceFetch }),
  transports: [new JsonRpcTransportFactory({ fetchImpl: serviceFetch })],
  preferredTransports: ["JSONRPC"],
}));
const client = await factory.createFromUrl(baseURL);
const contextId = process.env.AWAKEN_CONTEXT_ID || randomUUID();
const task = ${sdkTaskExpression};
const result = await client.sendMessage({ message: {
  kind: "message", role: "user", messageId: randomUUID(), contextId,
  parts: [{ kind: "text", text: task }],
} });
console.log("A2A context:", contextId);
console.log(JSON.stringify(result, null, 2));
// Keep the returned Task id and contextId. A transport error is not permission
// to submit a second task. Inspect client.getTask({ id }) before a retry.
`;
}

/** Stateless Claude Platform (POST /v1/messages) & OpenAI gateway example using
 * the official Anthropic SDK routed through Awaken BYOK / local ACP models. */
export function llmGatewayExample(context: ManagedSdkContext = {}): string {
  return `// Node.js 22+; save as integration.mjs
// ${sdkInstallCommand("llm-gateway")}
// node --env-file=.env integration.mjs
// Stateless Claude Platform (POST /v1/messages) gateway — no anthropic-beta header.
// OpenAI-compatible POST /v1/chat/completions and POST /v1/responses share the same
// connected BYOK / ACP model catalog (GET /v1/config/catalog or GET /v1/openai/models).
import Anthropic from "@anthropic-ai/sdk";

const baseURL = process.env.AWAKEN_BASE_URL;
if (!baseURL) throw new Error("Set AWAKEN_BASE_URL");
const apiKey = ${context.noLogin === true ? '"local-no-login"' : "process.env.AWAKEN_API_KEY"};
if (!apiKey) throw new Error("Set AWAKEN_API_KEY on the backend only");
const model = process.env.AWAKEN_MODEL_ID;
if (!model) throw new Error("Set AWAKEN_MODEL_ID from GET /v1/config/catalog");
const task = ${sdkTaskExpression};

const client = new Anthropic({ baseURL, apiKey, maxRetries: 0 });
const message = await client.messages.create({
  model,
  max_tokens: 256,
  messages: [{ role: "user", content: task }],
});
console.log(message.content.filter(block => block.type === "text").map(block => block.text).join(""));
`;
}
