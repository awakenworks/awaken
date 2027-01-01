// @formal surface requirement=product.admin_console.console_workflows
// @formal reason: Documentation and coding prompts project the selected public
// @formal reason: contracts. They issue no credentials and execute no requests.
import browserAccessSource from "@awaken/application-example/browser-access.ts?raw";
import browserChatSource from "@awaken/application-example/Chat.tsx?raw";
import appStarterEn from "../../../docs/llms-app-starter.en.md?raw";
import appStarterZh from "../../../docs/llms-app-starter.zh.md?raw";
import aiSdkProtocolEn from "../../../docs/protocols/ai-sdk.md?raw";
import aiSdkProtocolZh from "../../../docs/protocols/ai-sdk.zh.md?raw";
import agUiProtocolEn from "../../../docs/protocols/ag-ui.md?raw";
import agUiProtocolZh from "../../../docs/protocols/ag-ui.zh.md?raw";
import managedProtocolDoc from "../../../docs/protocols/managed-agents.md?raw";
import llmGatewayProtocolDoc from "../../../docs/protocols/llm-gateway.md?raw";
import mcpA2aProtocolDoc from "../../../docs/protocols/mcp-a2a.md?raw";
import rustEmbeddedGuideDoc from "../../../docs/guides/rust-embedded-agent.md?raw";
import llmsIndexDoc from "../../../docs/llms.txt?raw";
import { textForLocale, type AgentsLocale } from "../i18n";
import { PROTOCOLS, type ProtocolId } from "./protocol-guide";
import { applicationSdkExample, a2aClientExample, llmGatewayExample, managedSdkExample, mcpClientExample, sdkInstallCommand, sdkPackageSpec, sdkSupportSource, type ManagedSdkContext } from "./sdk-examples";
import { protocolHelpPath } from "./navigation/paths";

export interface IntegrationGuideContext extends ManagedSdkContext {
  protocol: ProtocolId;
  baseUrl: string;
  locale: AgentsLocale;
  credential: string;
  backendCredential?: string;
  authorizationSteps: readonly string[];
  /** Build-time export supplies the same shared translator with fully loaded
   * catalogs. The interactive page uses its existing lazy-loaded i18n owner. */
  translate?: (message:string)=>string;
}

export function protocolExample(protocol: ProtocolId, context: ManagedSdkContext = {}): string {
  if (protocol === "managed") return managedSdkExample(context);
  if (protocol === "llm-gateway") return llmGatewayExample(context);
  if (protocol === "ai-sdk" || protocol === "ag-ui") return applicationSdkExample(protocol, context);
  return protocol === "a2a" ? a2aClientExample(context) : mcpClientExample();
}

export function integrationEnvironment(context: IntegrationGuideContext): string {
  const lines = [`AWAKEN_BASE_URL=${context.baseUrl}`];
  if (context.protocol === "mcp") lines.push("AWAKEN_MCP_TOKEN=");
  else if (!context.noLogin) lines.push("AWAKEN_API_KEY=");
  if (context.protocol === "llm-gateway") lines.push("AWAKEN_MODEL_ID=your_connected_model_id");
  if (["managed","ai-sdk","ag-ui"].includes(context.protocol)) {
    if (!context.agentId) lines.push("AWAKEN_AGENT_ID=your_published_agent_id");
    if (!context.environmentId) {
      lines.push(context.protocol === "managed"
        ? "AWAKEN_ENVIRONMENT_ID=your_environment_id"
        : "# Optional: AWAKEN_ENVIRONMENT_ID=your_environment_id");
    }
  }
  if(context.protocol!=="mcp")lines.push("# Optional: AWAKEN_TEST_TASK=Your own small test input");
  if(context.protocol==="a2a")lines.push("# Optional: AWAKEN_CONTEXT_ID=existing_context_id");
  if(["managed","ai-sdk","ag-ui"].includes(context.protocol))lines.push("# Optional: AWAKEN_SESSION_TITLE=SDK integration task");
  return lines.join("\n");
}

export const INTEGRATION_RECOVERY = [
  ["401", "Credential kind and expiry", "Check the Awaken service key on the backend, or renew the application token for the same Session and thread. Provider keys do not authorize these APIs."],
  ["403", "Workspace role, protocol and binding", "Check the Workspace role, selected published Agent, granted protocol and exact thread binding. Do not switch credentials or create another Session as a fallback."],
  ["400 / 422", "Published coordinates and request schema", "Check the published version, Environment and request schema. Keep the rejected coordinates visible while correcting them."],
  ["404", "Public route and export configuration", "Check the client-visible Base URL and selected Agent. MCP export must be enabled by the deployment administrator."],
  ["Network / 503", "Request identity and committed history", "Keep the acknowledged Session, thread and original message or Run identity. Read committed history before deciding whether to retry an uncertain write."],
  ["Browser / CORS", "Origin, data-plane CORS, and token pinning", "In public hosted deployments, configure browser_origins and client_base_url on Awaken and pass allowed_origin when minting tokens (browsers stream directly to /v1/ai-sdk/* or /v1/ag-ui* with GET/HEAD/POST/DELETE, zero SSE proxy code, while control-plane routes stay closed). In private internal deployments, forward only short-lived aat_* tokens through a narrow same-origin proxy without buffering. Never expose a service key to fix CORS."],
] as const;

export const PROTOCOL_EXPECTED: Record<ProtocolId,string> = {
  managed: "The terminal prints an absolute Console link. Open that Session to inspect the accepted input, final result, tool decisions and state; a send acknowledgment is not a completed result.",
  "ai-sdk": "DefaultChatTransport consumes the AI SDK UI Message Stream and prints text. Console shows that same Managed Session. A waiting tool or approval still requires an explicit decision.",
  "ag-ui": "HttpAgent reports RUN_STARTED, text events and RUN_FINISHED or RUN_ERROR. Inspect the same Session in Console; a streaming connection alone is not a completion receipt.",
  a2a: "The SDK discovers the Agent Card and prints the returned Task or Message and context id. An input-required Task needs a response; inspect its Task id before retrying.",
  mcp: "The client initializes the MCP connection, prints the exported tool names, then closes. Discovery does not execute a tool or prove an operation succeeded.",
  "llm-gateway": "The official Anthropic SDK receives a stateless Messages API reply routed through your connected BYOK or local ACP model. OpenAI /v1/chat/completions and /v1/responses share the same catalog.",
};

export const PROTOCOL_CLIENT_DOCS: Record<ProtocolId,string> = {
  managed: "https://github.com/anthropics/anthropic-sdk-typescript",
  "ai-sdk": "https://ai-sdk.dev/docs/ai-sdk-ui/transport",
  "ag-ui": "https://docs.ag-ui.com/sdk/js/client/http-agent",
  a2a: "https://github.com/a2aproject/a2a-js/tree/v0.3.13",
  mcp: "https://github.com/modelcontextprotocol/typescript-sdk/tree/v1.x",
  "llm-gateway": "https://github.com/anthropics/anthropic-sdk-typescript",
};

/** Existing customer auth and conversation storage are required inputs. This
 * is a backend integration function, not an unauthenticated token endpoint. */
export function applicationAuthorizationExample(protocol: "ai-sdk" | "ag-ui"): string {
  return `// Trusted backend (BFF): call after your existing login/SSO middleware.
// Awaken stays 100% blind to your app's user/owner/tenant concepts.
// resolveAuthorizedConversation must verify caller ACL in YOUR database and
// return the SAME persisted Managed Session mapping on load, refresh, and renewal.
export function createAwakenAuthorizer({ baseURL, serviceKey, resolveAuthorizedConversation }) {
  return async function authorize(caller, conversationId, options = {}) {
    const binding = await resolveAuthorizedConversation(caller, conversationId);
    if (!binding) throw new Error("Conversation access denied");
    const operations = binding.readOnly
      ? ["thread.messages.read"]
      : ["thread.run", "thread.messages.read"];
    const response = await fetch(
      new URL(\`/v1/awaken/sessions/\${encodeURIComponent(binding.sessionId)}/tokens\`, baseURL),
      {
        method: "POST", redirect: "error",
        headers: { Authorization: \`Bearer \${serviceKey}\`, "content-type": "application/json" },
        body: JSON.stringify({
          ...(binding.threadId ? { external_thread_id: binding.threadId } : {}),
          protocols: [${JSON.stringify(protocol)}],
          operations,
          expires_in_seconds: 300,
          ...(options.allowedOrigin ? { allowed_origin: options.allowedOrigin } : {}),
        }),
      },
    );
    if (!response.ok) throw new Error(\`Authorization failed (HTTP \${response.status})\`);
    const grant = await response.json();
    return {
      access_token: grant.access_token,
      expires_at: grant.expires_at,
      session_id: grant.session_id ?? binding.sessionId,
      thread_id: grant.external_thread_id ?? grant.thread_id ?? binding.threadId,
      agent_id: binding.agentId,
      ...(grant.allowed_origin ? { allowed_origin: grant.allowed_origin } : {}),
      endpoints: grant.endpoints,
    };
  };
}
// Your authenticated POST /api/awaken-token verifies end-user login + DB ACL,
// calls authorize(currentUser, conversationId, { allowedOrigin }), returns this
// JSON with Cache-Control: no-store, and NEVER returns serviceKey.
// To create a new Session on the backend, call standard POST /v1/sessions
// (via official @anthropic-ai/sdk) and store (conversation_id -> session_id) in your DB.
`;
}

/** The runnable application owns AI chat and the shared access boundary.
 * These are exact raw-file projections, not parallel browser implementations.
 * AG-UI keeps only its protocol-specific transport in this existing owner. */
export function browserIntegrationFiles(protocol: "ai-sdk" | "ag-ui"): readonly { path: string; content: string }[] {
  const access = { path: "src/browser-access.ts", content: browserAccessSource };
  if (protocol === "ai-sdk") return [access, { path: "src/Chat.tsx", content: browserChatSource }];
  return [access, { path: "src/chat.js", content: `// Use in your existing UI; this file contains only the AG-UI transport.
import { HttpAgent } from "@ag-ui/client";
import { connectAwaken } from "./browser-access";
export async function openConversation(conversationId, onEvent) {
  const access = await connectAwaken({ protocol: "ag-ui",
    authorizationUrl: "/api/awaken-token", protocolBase: "/v1/ag-ui", conversationId });
  const agent = new HttpAgent({
    url: access.agentUrl,
    agentId: access.agentId, threadId: access.threadId,
    initialMessages: access.messages, fetch: access.request,
  });
  let pending, busy = false;
  async function runOriginal() {
    if (busy || !pending) return;
    busy = true;
    try {
      let finished = false;
      await agent.runAgent({ runId: pending.runId }, { onEvent,
        onRunFinishedEvent: ({ outcome }) => { finished = outcome === "success"; },
      });
      // Local abort/disconnect and Stop ACK do not resolve an unknown input.
      if (finished) pending = undefined;
    } finally { busy = false; }
  }
  return {
    agent,
    async send(text) {
      if (busy || pending) throw new Error("Resolve the original request before sending new input");
      agent.addMessage({ id: crypto.randomUUID(), role: "user", content: text });
      pending = { runId: crypto.randomUUID(), messages: structuredClone(agent.messages), state: structuredClone(agent.state) };
      await runOriginal();
    },
    async retryOriginal() {
      if (busy || !pending) return;
      await access.readMessages();
      agent.messages = structuredClone(pending.messages);
      agent.state = structuredClone(pending.state);
      await runOriginal();
    },
    async stop() { await access.stop(); agent.abortRun(); },
  };
}
// const chat = await openConversation(yourConversationId,
//   ({ event }) => renderEventInYourUI(event));
// await chat.send("Summarize these notes.");` }];
}

/** Public connection coordinates only. The application's backend must authorize
 * conversationId; these options confer no permission and create no Session. */
export function browserConnectionOptions(protocol: "ai-sdk" | "ag-ui") {
  return { protocol, authorizationUrl: "/api/awaken-token", protocolBase: `/v1/${protocol}`,
    conversationId: "your_authorized_conversation_id" };
}

export function browserIntegrationExample(protocol: "ai-sdk" | "ag-ui"): string {
  const usage = protocol === "ai-sdk"
    ? `// Render the actual App from src/Chat.tsx in your existing React screen:
// <App connectionOptions={${JSON.stringify(browserConnectionOptions(protocol))}} />
// Authorize that conversation on your backend before returning a grant.
`
    : "";
  return browserIntegrationFiles(protocol).map(file => `// ${file.path}\n${file.content}`).join("\n") + usage;
}

export function appStarterDocsUrl(locale: AgentsLocale): string {
  const prefix = locale === "zh" ? "/zh" : "";
  return `https://awakenworks.com${prefix}/llms-app-starter.txt`;
}

export function clientSessionCurlExample(context: {
  baseUrl: string;
  agentId?: string | null;
  agentVersion?: number | null;
  environmentId?: string | null;
  protocol?: string;
  readOnly?: boolean;
  noLogin?: boolean;
}): string {
  const base = (context.baseUrl || "http://127.0.0.1:8080").replace(/\/+$/, "");
  const agent = context.agentVersion
    ? { id: context.agentId || "your_published_agent_id", type: "agent", version: context.agentVersion }
    : (context.agentId || "your_published_agent_id");
  const clientProtocol = context.protocol === "ag-ui" ? "ag-ui" : "ai-sdk";
  const createPayload = {
    agent,
    environment_id: context.environmentId || "env_default",
    title: "New session",
  };
  const tokenPayload = {
    protocols: [clientProtocol],
    operations: context.readOnly ? ["thread.messages.read"] : ["thread.run", "thread.messages.read"],
    expires_in_seconds: 300,
    allowed_origin: "https://app.example.com",
  };
  const authHeader = context.noLogin ? "Bearer local-no-login" : "Bearer $AWAKEN_API_KEY";
  return [
    `# 1) Create a standard Managed Session on your backend (user/tenant-blind; store conversation_id -> SESSION_ID in your app DB)`,
    `SESSION_ID=$(curl -sS -X POST "${base}/v1/sessions" \\`,
    `  -H "Authorization: ${authHeader}" \\`,
    `  -H "anthropic-beta: managed-agents-2026-04-01" \\`,
    `  -H "Content-Type: application/json" \\`,
    `  -H "Idempotency-Key: ses-$(date +%s)" \\`,
    `  -d '${JSON.stringify(createPayload, null, 2)}' | node -pe "JSON.parse(fs.readFileSync(0,'utf8')).id")`,
    ``,
    `# 2) After your BFF authorizes the end-user, mint a 300s browser capability token (aat_*)`,
    `curl -sS -X POST "${base}/v1/awaken/sessions/$SESSION_ID/tokens" \\`,
    `  -H "Authorization: ${authHeader}" \\`,
    `  -H "Content-Type: application/json" \\`,
    `  -d '${JSON.stringify(tokenPayload, null, 2)}'`,
  ].join("\n");
}

export function protocolContractDocument(locale: AgentsLocale, protocol: ProtocolId): string {
  if (protocol === "ai-sdk") return (locale === "zh" ? aiSdkProtocolZh : aiSdkProtocolEn).trim();
  if (protocol === "ag-ui") return (locale === "zh" ? agUiProtocolZh : agUiProtocolEn).trim();
  if (protocol === "managed") return managedProtocolDoc.trim();
  if (protocol === "llm-gateway") return llmGatewayProtocolDoc.trim();
  return mcpA2aProtocolDoc.trim();
}

export function rustEmbeddedContractDocument(): string {
  return rustEmbeddedGuideDoc.trim();
}

export function llmsIndexDocument(): string {
  return llmsIndexDoc.trim();
}

export function applicationStarterPrompt(locale: AgentsLocale, baseUrl = "", protocol?: ProtocolId): string {
  const normalized = baseUrl.replace(/\/+$/, "");
  const core = (locale === "zh" ? appStarterZh : appStarterEn).trim();
  const body = protocol ? `${core}\n\n---\n\n${protocolContractDocument(locale, protocol)}` : core;
  if (!normalized) return `${body}\n`;
  return locale === "zh"
    ? `# 当前部署目标\n- Awaken Base URL: ${normalized}\n\n${body}\n`
    : `# Deployment target\n- Awaken Base URL: ${normalized}\n\n${body}\n`;
}

export function integrationPrompt(context: IntegrationGuideContext): string {
  const t = context.translate ?? ((key:string) => textForLocale(context.locale,key));
  const method = PROTOCOLS.find(row => row.id===context.protocol)!;
  const usesSession=["managed","ai-sdk","ag-ui"].includes(context.protocol);
  const support=sdkSupportSource(context.protocol);
  const coordinates = { base_url: context.baseUrl, workspace: context.workspaceId || "default", protocol:context.protocol,
    ...(usesSession&&context.agentId ? {agent_id:context.agentId} : {}), ...(usesSession&&context.agentVersion ? {agent_version:context.agentVersion} : {}),
    ...(usesSession&&context.environmentId ? {environment_id:context.environmentId} : {}),
    // A copied prompt must carry the actual companion module, not tell the
    // coding Agent to invent setup or fetch an unbound mutable/private package.
    ...(support?{support_files:[{path:"support.mjs",content:support}]}:{}),
    ...((context.protocol === "ai-sdk" || context.protocol === "ag-ui") ? {
      browser_files: browserIntegrationFiles(context.protocol),
      browser_connection_options: browserConnectionOptions(context.protocol),
    } : {}) };
  return [t("Integrate the selected Awaken protocol into my existing application. Reuse the application's framework, authentication and conversation storage."),
    JSON.stringify(coordinates,null,2),
    `${t("Install dependencies")}: ${sdkInstallCommand(context.protocol)}`,
    `${t("Integration guide")}: ${context.baseUrl}${protocolHelpPath(context.workspaceId || "default",context.protocol,usesSession?context:{})}`,
    `${t("Credential")}: ${context.credential}${context.backendCredential?` · ${t("Trusted backend credential")}: ${context.backendCredential}`:""}`,
    t("Keep service/provider keys on the backend. For AI SDK or AG-UI, authorize the user, resolve the same persisted Managed Session, and mint only a short-lived protocol token. Preserve the binding on refresh and renewal; never create a Session just to renew a token."),
    t("Use the protocol's official client. Verify one real request, streamed output or returned result, reload/history, explicit Stop where supported, and 401/403/network recovery without duplicate work. Show required environment variables and run commands; never include a secret in the prompt or frontend."),
    `${method.name}: ${PROTOCOL_CLIENT_DOCS[context.protocol]}`,
    (!context.agentVersion || !context.environmentId) && usesSession
      ? t("Before implementation, select an available published Agent version and Environment in the integration guide; do not treat an unpublished draft as runnable.") : "",
  ].filter(Boolean).join("\n\n");
}

/** Markdown is a download projection of the same code and guide data the page
 * renders; it is not another hand-maintained integration manual. */
export function integrationMarkdown(context: IntegrationGuideContext): string {
  const t = context.translate ?? ((key:string) => textForLocale(context.locale,key));
  const method = PROTOCOLS.find(row=>row.id===context.protocol)!;
  const support=sdkSupportSource(context.protocol);
  const lines = [`# ${method.name} · ${t("Integration guide")}`, t(method.useWhen),
    `## 1. ${t("Prepare access")}`, ...context.authorizationSteps.map((step,i)=>`${i+1}. ${step}`),
    `${t("Credential")}: ${context.credential}`, ...(context.backendCredential?[`${t("Trusted backend credential")}: ${context.backendCredential}`]:[]),
    t("Use Node.js 22 or newer. Keep .env out of source control."),
    ...(["managed","ai-sdk","ag-ui"].includes(context.protocol)?[t("For Session protocols, publish an Agent, select its exact version and Environment, then copy the personalized guide.")]:[]),
    `## 2. ${t("Install dependencies")}`, "```sh", `mkdir awaken-${context.protocol}`, `cd awaken-${context.protocol}`, "npm init -y", sdkInstallCommand(context.protocol), "```",
    ...(support?["### support.mjs","```js",support,"```"]:[]),
    `## 3. ${t("Configure .env")}`, t("Fill the empty credential value with the Awaken credential described above. Provider keys are configured under Models, not in this application credential field."), "```dotenv", integrationEnvironment(context), "```",
    `## 4. ${t("Run the protocol example")}`, t(context.protocol==="mcp"?"Save this discovery example as integration.mjs. It lists exported tools without executing them.":"Save the following code as integration.mjs, then run the command below. A new test invocation creates new work; do not rerun it to recover an uncertain request."),
    "```sh", "node --env-file=.env integration.mjs", "```", "```js", protocolExample(context.protocol,context), "```",
    `## 5. ${t("Verify the result")}`,t(PROTOCOL_EXPECTED[context.protocol]),
  ];
  if (context.protocol==="ai-sdk" || context.protocol==="ag-ui") lines.push(
    `## ${t("Add to an existing web application")}`,
    t("The Node example above is a complete protocol check on a trusted machine. The frontend/backend split below keeps end-user authentication, ACLs, Session creation, and token issuance strictly on your existing backend (Awaken never sees your app users or tenants)."),
    t("Expose an authenticated POST /api/awaken-token using the backend function below. Resolve conversationId through your existing user permissions and persisted conversation mapping; never trust a Session id supplied by the browser."),
    "```js",applicationAuthorizationExample(context.protocol),"```",
    "```sh",`npm install ${[...(context.protocol==="ai-sdk"?["ai","@ai-sdk/react"]:["@ag-ui/client"])].map(sdkPackageSpec).join(" ")}`,"```",
    t("Split the browser code at the filename comments. For public hosted Awaken deployments, configure browser_origins and client_base_url, pass allowed_origin when minting aat_*, and point protocolBase directly at Awaken's data-plane URL (zero SSE proxy code in your BFF). For private internal deployments, serve /v1 protocol requests through a narrow same-origin proxy forwarding only Bearer aat_* without buffering. Never put a backend key in browser code or proxy config."),
    "```tsx",browserIntegrationExample(context.protocol),"```",
    t("The browser first loads committed history. Token renewal keeps the same binding. Stop waits for the protocol DELETE acknowledgment before aborting the local stream. After an uncertain write, inspect history rather than blindly resubmitting."));
  lines.push(`## ${t("Troubleshooting")}`,[`| ${t("Symptom")} | ${t("Check")} | ${t("Action")} |`,"|---|---|---|",
    ...INTEGRATION_RECOVERY.map(([cause,check,effect])=>`| ${cause} | ${t(check)} | ${t(effect)} |`)].join("\n"),
    t("If the table does not resolve the problem, record SDK versions, route, HTTP status, Session/thread ID and request ID. Do not include tokens, keys or private message content."),
    `## ${t("Production checklist")}`,t("Persist the application conversation-to-Session relation, authorize every caller, retain original message/Run identities on retry, handle tool approvals explicitly, and archive only test Sessions you no longer need. MCP discovery is not tool execution; A2A cancellation follows the returned Task contract."),
    `## ${t("Official client documentation")}`,PROTOCOL_CLIENT_DOCS[context.protocol],
    `## ${t("Integration prompt")}`,"```text",integrationPrompt(context),"```");
  return lines.join("\n\n")+"\n";
}
