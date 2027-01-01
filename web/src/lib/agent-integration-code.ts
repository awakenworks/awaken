// @formal surface requirement=product.admin_console.console_workflows
// @formal reason: Pure projection of Agent config and protocol coordinates into integration snippets; never executes network calls or emits credentials.
import type { AgentConfig, InputBinding } from "./api/types";
import type { ManagedSdkContext } from "./sdk-examples";
import type { PreviewAccess, PreviewProtocol, PreviewProtocolEvent } from "../components/session/ProtocolDebugger";
import { safeJsonStringify } from "./safe-json";

export interface AgentIntegrationCapabilities {
  readonly hasToolApproval: boolean;
  readonly hasResources: boolean;
  readonly hasMcp: boolean;
  readonly hasSubagents: boolean;
  readonly hasStateMachine: boolean;
}

export type AiSdkClientStyle = "awaken" | "native";
export type BffClientStyle = "server-sdk" | "raw-fetch";
export type AgentVersionPinMode = "pinned" | "latest";

export interface CodeEventFocus {
  readonly section: "send" | "approval" | "stream" | "stop" | "auth";
  readonly label: string;
  readonly patterns: readonly RegExp[];
}

function hasAskPolicy(policy: { type?: string } | null | undefined): boolean {
  return policy?.type === "always_ask" || policy?.type === "auto";
}

export interface AgentCapabilitySource {
  readonly tools?: readonly unknown[] | null;
  readonly mcp_servers?: readonly unknown[] | null;
  readonly multiagent?: { readonly agents?: readonly unknown[] | null } | null;
  readonly plugins?: readonly string[] | null;
  readonly plugin_config?: Record<string, unknown> | null;
}

/** Inspect an Agent configuration and bound resources to determine which integration handlers are needed. */
export function detectAgentIntegrationCapabilities(
  config?: AgentCapabilitySource | Partial<AgentConfig> | null,
  resources: readonly InputBinding[] = [],
): AgentIntegrationCapabilities {
  const toolEntries = config?.tools ?? [];
  const toolsetApproval = toolEntries.some((entry) => {
    if (!entry || typeof entry !== "object") return false;
    const record = entry as {
      type?: string;
      default_config?: { permission_policy?: { type?: string } };
      configs?: Array<{ permission_policy?: { type?: string } }>;
    };
    if (hasAskPolicy(record.default_config?.permission_policy)) return true;
    return Boolean(record.configs?.some((item) => hasAskPolicy(item.permission_policy)));
  });
  const mcpServers = config?.mcp_servers ?? [];
  const mcpApproval = mcpServers.some((server) => {
    if (!server || typeof server !== "object") return false;
    return hasAskPolicy((server as { permission_policy?: { type?: string } }).permission_policy);
  });
  const pluginConfig = config?.plugin_config as Record<string, unknown> | undefined;
  const hasStateMachine = Boolean(
    config?.plugins?.some((plugin) => plugin.includes("state_machine") || plugin.includes("state-machine"))
      || (pluginConfig && Object.keys(pluginConfig).some((key) => key.includes("state_machine") || key.includes("state-machine"))),
  );

  return {
    hasToolApproval: toolsetApproval || mcpApproval,
    hasResources: resources.length > 0,
    hasMcp: mcpServers.length > 0,
    hasSubagents: (config?.multiagent?.agents?.length ?? 0) > 0,
    hasStateMachine,
  };
}

/** Build highlight patterns that call out dynamically injected coordinates and credential placeholders. */
export function coordinateHighlightPatterns(
  context: Pick<ManagedSdkContext, "agentId" | "agentVersion" | "environmentId"> & { baseUrl?: string },
): (string | RegExp)[] {
  const patterns: (string | RegExp)[] = [
    /\bAWAKEN_(?:BASE_URL|API_KEY|MCP_TOKEN|MODEL_ID)\b/,
  ];
  if (context.agentId?.trim()) patterns.push(context.agentId.trim());
  if (context.agentVersion != null) patterns.push(new RegExp(`"version"\\s*:\\s*${context.agentVersion}\\b|\\bversion:\\s*${context.agentVersion}\\b`));
  if (context.environmentId?.trim()) patterns.push(context.environmentId.trim());
  if (context.baseUrl?.trim()) patterns.push(context.baseUrl.trim());
  return patterns;
}

/** Generate a focused, capability-tailored React frontend snippet for AI SDK or AG-UI. */
export function agentFrontendIntegrationCode({
  protocol,
  sdkStyle = "awaken",
  capabilities,
  samplePrompt,
  agentName,
}: {
  readonly protocol: PreviewProtocol;
  readonly sdkStyle?: AiSdkClientStyle;
  readonly capabilities: AgentIntegrationCapabilities;
  readonly samplePrompt?: string;
  readonly agentName?: string | null;
}): string {
  const promptLiteral = JSON.stringify(samplePrompt?.trim() || "Summarize today's open priorities.");
  const title = agentName?.trim() || "Awaken Agent";

  if (protocol === "ag-ui") {
    const approvalBlock = capabilities.hasToolApproval
      ? `\n// Tool approval handler (enabled because this Agent uses ask/auto permissions)\nasync function respondToToolApproval(toolCallId: string, approved: boolean) {\n  agent.addMessage(\n    approved\n      ? { id: crypto.randomUUID(), role: "tool", toolCallId, content: "approved" }\n      : { id: crypto.randomUUID(), role: "tool", toolCallId, content: "denied", error: "Denied by operator" },\n  );\n  await agent.runAgent({ runId: crypto.randomUUID() });\n}\n`
      : "";
    return `// React / TypeScript client for ${title} (AG-UI)
// Browser receives only a short-lived aat_* grant from your BFF (/api/awaken-token).
import { HttpAgent } from "@ag-ui/client";

const grant = await fetch("/api/awaken-token", {
  method: "POST",
  headers: { "content-type": "application/json" },
  body: JSON.stringify({ conversationId, protocol: "ag-ui" }),
}).then((r) => r.json());

const agent = new HttpAgent({
  url: grant.endpoints?.ag_ui ?? \`/v1/ag-ui/agents/\${encodeURIComponent(grant.agent_id)}\`,
  agentId: grant.agent_id,
  threadId: grant.external_thread_id,
  fetch: (input, init = {}) => {
    const headers = new Headers(init.headers);
    headers.set("Authorization", \`Bearer \${grant.access_token}\`);
    return fetch(input, { ...init, headers, credentials: "omit" });
  },
});

// Send a task and stream AG-UI events
agent.addMessage({ id: crypto.randomUUID(), role: "user", content: ${promptLiteral} });
await agent.runAgent(
  { runId: crypto.randomUUID() },
  {
    onEvent: ({ event }) => {
      if (event.type === "TEXT_MESSAGE_CONTENT") console.log(event.delta);
    },
  },
);${approvalBlock}
// Explicit Stop: confirm server interrupt before aborting the local stream
async function stopRun() {
  await fetch(grant.endpoints?.stop ?? \`/v1/ag-ui/threads/\${encodeURIComponent(grant.external_thread_id)}/runs\`, {
    method: "DELETE",
    headers: { Authorization: \`Bearer \${grant.access_token}\` },
  });
  agent.abortRun();
}`;
  }

  if (sdkStyle === "awaken") {
    const attachmentImport = capabilities.hasResources ? ", useAwakenAttachments" : "";
    const attachmentHook = capabilities.hasResources
      ? `\n  const attachments = useAwakenAttachments({ auth });\n`
      : "";
    const approvalProp = capabilities.hasToolApproval
      ? `\n      onToolApprovalResponse={chat.addToolApprovalResponse}`
      : "";
    return `// Recommended React client for ${title} (@awaken/ai-sdk-react)
// npm install @awaken/ai-sdk-react @awaken/client-auth ai @ai-sdk/react
import { useAwakenChat${attachmentImport} } from "@awaken/ai-sdk-react";
import { AwakenConversationView } from "@awaken/ai-sdk-react/ui";
import { createAwakenClientAuth } from "@awaken/client-auth";

const auth = createAwakenClientAuth({
  authorize: () =>
    fetch("/api/awaken-token", {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ conversationId, protocol: "ai-sdk" }),
    }).then((r) => r.json()),
});

export function AgentChat() {
  const chat = useAwakenChat({ auth });${attachmentHook}
  return (
    <AwakenConversationView
      messages={chat.messages}
      status={chat.status}
      error={chat.error}
      onSend={(text) => chat.sendMessage({ text })}
      onStop={() => chat.stop()}${approvalProp}
      // Example initial prompt: ${promptLiteral}
    />
  );
}`;
  }

  const approvalImport = capabilities.hasToolApproval
    ? ", lastAssistantMessageIsCompleteWithApprovalResponses"
    : "";
  const approvalHookConfig = capabilities.hasToolApproval
    ? `\n    sendAutomaticallyWhen: lastAssistantMessageIsCompleteWithApprovalResponses,`
    : "";
  const approvalHandler = capabilities.hasToolApproval
    ? `\n  // Explicit human approval for tools/MCP requiring confirmation\n  const approve = (approvalId: string, approved: boolean) =>\n    addToolApprovalResponse({ id: approvalId, approved });\n`
    : "";

  return `// Native Vercel AI SDK React client for ${title}
// npm install ai @ai-sdk/react
import { useChat } from "@ai-sdk/react";
import { DefaultChatTransport${approvalImport} } from "ai";

export function AgentChat({ grant }: { grant: AwakenTokenGrant }) {
  const transport = new DefaultChatTransport({
    api: grant.endpoints?.ai_sdk ?? \`/v1/ai-sdk/threads/\${encodeURIComponent(grant.external_thread_id)}/runs\`,
    fetch: (input, init = {}) => {
      const headers = new Headers(init.headers);
      headers.set("Authorization", \`Bearer \${grant.access_token}\`);
      return fetch(input, { ...init, headers, credentials: "omit" });
    },
  });

  const { messages, sendMessage, addToolApprovalResponse, status, stop } = useChat({
    id: grant.external_thread_id,
    transport,${approvalHookConfig}
  });${approvalHandler}
  // Send a task (e.g. from your composer)
  const runSample = () => sendMessage({ text: ${promptLiteral} });

  // Explicit Stop: DELETE /runs before aborting browser stream
  const stopRun = async () => {
    await fetch(grant.endpoints?.stop ?? \`/v1/ai-sdk/threads/\${encodeURIComponent(grant.external_thread_id)}/runs\`, {
      method: "DELETE",
      headers: { Authorization: \`Bearer \${grant.access_token}\` },
    });
    stop();
  };

  return { messages, status, runSample, stopRun${capabilities.hasToolApproval ? ", approve" : ""} };
}`;
}

/** Generate a focused Backend BFF route snippet pinned to an immutable version or following latest published. */
export function agentBackendBffCode({
  protocol,
  context,
  capabilities,
  baseUrl,
  versionPinMode = "pinned",
  bffStyle = "server-sdk",
}: {
  readonly protocol: PreviewProtocol;
  readonly context: ManagedSdkContext;
  readonly capabilities: AgentIntegrationCapabilities;
  readonly baseUrl?: string;
  readonly versionPinMode?: AgentVersionPinMode;
  readonly bffStyle?: BffClientStyle;
}): string {
  const agentPayload = context.agentId && context.agentVersion != null && versionPinMode === "pinned"
    ? `{ id: ${JSON.stringify(context.agentId)}, type: "agent", version: ${context.agentVersion} }`
    : context.agentId
      ? versionPinMode === "latest" && context.agentVersion != null
        ? `${JSON.stringify(context.agentId)} // Follows latest published version (online edits go live on Publish)`
        : `${JSON.stringify(context.agentId)} // Publish first to pin an immutable version`
      : "process.env.AWAKEN_AGENT_ID";
  const serverSdkAgent = context.agentId && context.agentVersion != null && versionPinMode === "pinned"
    ? `{ id: ${JSON.stringify(context.agentId)}, version: ${context.agentVersion} }`
    : context.agentId
      ? versionPinMode === "latest" && context.agentVersion != null
        ? `${JSON.stringify(context.agentId)} // Follows latest published version`
        : `${JSON.stringify(context.agentId)} // Publish first to pin an immutable version`
      : "process.env.AWAKEN_AGENT_ID!";
  const envId = context.environmentId?.trim() ? JSON.stringify(context.environmentId.trim()) : '"env_default"';
  const operations = capabilities.hasResources
    ? '["thread.run", "thread.messages.read", "thread.attachments.upload"]'
    : '["thread.run", "thread.messages.read"]';
  const baseExpr = baseUrl?.trim()
    ? `process.env.AWAKEN_BASE_URL ?? ${JSON.stringify(baseUrl.trim())}`
    : "process.env.AWAKEN_BASE_URL!";
  const keyExpr = context.noLogin
    ? 'process.env.AWAKEN_API_KEY ?? "local-no-login"'
    : "process.env.AWAKEN_API_KEY!";

  if (bffStyle === "server-sdk") {
    return `// Recommended Backend BFF (POST /api/awaken-token) using @awaken/server
// npm install @awaken/server
import { createClientTokenHandler } from "@awaken/server";

export const POST = createClientTokenHandler({
  baseUrl: ${baseExpr},
  apiKey: ${keyExpr}, // Keep on backend only
  authorize: async (request, { externalThreadId }) => {
    const user = await requireAppUser(request); // Authenticate in YOUR app
    if (!user) return null;
    const sessionId = await db.findAwakenSessionId(user.id, externalThreadId);
    const grant = {
      protocols: [${JSON.stringify(protocol)}] as const,
      operations: ${operations} as const,
      expiresInSeconds: 300,
    };
    return sessionId
      ? { ...grant, sessionId }
      : {
          ...grant,
          createSession: {
            agent: ${serverSdkAgent},
            environmentId: ${envId},
          },
        };
  },
  onSessionCreated: async ({ externalThreadId, sessionId }) => {
    await db.saveAwakenSessionId(externalThreadId, sessionId);
  },
});`;
  }

  return `// Trusted Backend BFF (POST /api/awaken-token · raw fetch)
// 1. Authenticate caller in YOUR app & check conversation ACL
// 2. Create or reuse a durable Managed Session (Awaken stays user-blind)
// 3. Mint a 300s browser-only aat_* token for the same Session
const baseURL = ${baseExpr};
const serviceKey = ${keyExpr}; // Keep on backend only

export async function issueBrowserGrant(sessionId: string | null, externalThreadId: string) {
  let activeSessionId = sessionId;
  if (!activeSessionId) {
    const created = await fetch(new URL("/v1/sessions", baseURL), {
      method: "POST",
      headers: {
        Authorization: \`Bearer \${serviceKey}\`,
        "anthropic-beta": "managed-agents-2026-04-01",
        "content-type": "application/json",
        "Idempotency-Key": \`session:\${externalThreadId}\`,
      },
      body: JSON.stringify({
        agent: ${agentPayload},
        environment_id: ${envId},
      }),
    }).then((r) => r.json());
    activeSessionId = created.id;
  }

  return fetch(new URL(\`/v1/awaken/sessions/\${encodeURIComponent(activeSessionId!)}/tokens\`, baseURL), {
    method: "POST",
    headers: {
      Authorization: \`Bearer \${serviceKey}\`,
      "content-type": "application/json",
    },
    body: JSON.stringify({
      external_thread_id: externalThreadId,
      protocols: [${JSON.stringify(protocol)}],
      operations: ${operations},
      expires_in_seconds: 300,
    }),
  }).then((r) => r.json());
}`;
}

/** Build a compact, zero-secret AI coding prompt tailored to this Agent's exact version and capabilities. */
export function agentIntegrationAiPrompt({
  protocol,
  context,
  capabilities,
  baseUrl,
  samplePrompt,
  versionPinMode = "pinned",
}: {
  readonly protocol: PreviewProtocol;
  readonly context: ManagedSdkContext;
  readonly capabilities: AgentIntegrationCapabilities;
  readonly baseUrl: string;
  readonly samplePrompt?: string;
  readonly versionPinMode?: AgentVersionPinMode;
}): string {
  const capNotes: string[] = [];
  if (capabilities.hasToolApproval) {
    capNotes.push(
      protocol === "ai-sdk"
        ? "- Tool approvals: wire `addToolApprovalResponse` and `lastAssistantMessageIsCompleteWithApprovalResponses`."
        : "- Tool approvals: send role='tool' approval/denial messages via `agent.addMessage(...)` and re-run.",
    );
  }
  if (capabilities.hasResources) {
    capNotes.push("- Attachments/resources: grant `thread.attachments.upload` and wire `useAwakenAttachments`.");
  }
  if (capabilities.hasMcp) capNotes.push("- MCP tools are bound on the published Agent; do not pass MCP secrets from browser code.");
  if (capabilities.hasSubagents) capNotes.push("- Multi-agent orchestration runs server-side inside the same durable Session.");
  if (capNotes.length === 0) capNotes.push("- Standard streaming text & tool progress; no special approval callbacks required.");

  return [
    `Integrate my published Awaken Agent into this web application using ${protocol === "ai-sdk" ? "Vercel AI SDK (@awaken/ai-sdk-react)" : "AG-UI (@ag-ui/client)"}.`,
    "",
    "Public coordinates (no secrets):",
    `- Base URL: ${baseUrl || "https://your-awaken-host"}`,
    `- Agent ID: ${context.agentId || "<published-agent-id>"}`,
    `- Published Version: ${context.agentVersion != null ? (versionPinMode === "pinned" ? `v${context.agentVersion} (pinned immutable)` : `follow latest published (currently v${context.agentVersion})`) : "<publish first>"}`,
    `- Environment ID: ${context.environmentId || "env_default"}`,
    ...(samplePrompt?.trim() ? [`- Verified sample task: ${JSON.stringify(samplePrompt.trim())}`] : []),
    "",
    "Architecture requirements:",
    "- Keep AWAKEN_API_KEY strictly on the backend BFF (never in browser code).",
    "- BFF creates/reuses one Managed Session per authorized app conversation via POST /v1/sessions and mints 300s browser aat_* tokens via POST /v1/awaken/sessions/:id/tokens.",
    "- Explicit Stop must DELETE the run endpoint before aborting the browser stream.",
    "",
    "Detected Agent capabilities:",
    ...capNotes,
  ].join("\n");
}

/** Map a live Sandbox protocol wire event to the matching SDK handler lines in Live Code. */
export function codeFocusForProtocolEvent(
  event: Pick<PreviewProtocolEvent, "protocol" | "direction" | "type"> | null | undefined,
): CodeEventFocus | null {
  if (!event) return null;
  const type = event.type;
  if (type === "POST_RUN" || type === "RUN_AGENT") {
    return {
      section: "send",
      label: "Send request",
      patterns: [/sendMessage|onSend|agent\.runAgent|agent\.addMessage|DefaultChatTransport/],
    };
  }
  if (type.includes("approval") || type.includes("APPROVAL") || type.includes("TOOL_CALL")) {
    return {
      section: "approval",
      label: "Tool / approval handler",
      patterns: [/addToolApprovalResponse|onToolApprovalResponse|respondToToolApproval|lastAssistantMessageIsCompleteWithApprovalResponses/],
    };
  }
  if (type === "GET_STREAM" || type.includes("text") || type.includes("TEXT_MESSAGE") || type.includes("delta") || type === "finish" || type === "RUN_FINISHED") {
    return {
      section: "stream",
      label: "Stream consumption",
      patterns: [/useAwakenChat|useChat|onEvent|TEXT_MESSAGE_CONTENT|AwakenConversationView/],
    };
  }
  if (type === "STREAM_ERROR" || type === "RUN_ERROR" || type.startsWith("HTTP_4") || type.startsWith("HTTP_5")) {
    return {
      section: "auth",
      label: "Token & transport",
      patterns: [/Authorization|\/api\/awaken-token|createAwakenClientAuth|error/],
    };
  }
  return null;
}

/** Export a live Sandbox request event as a reproducible, token-redacted cURL command. */
export function buildSanitizedCurlFromEvent(
  event: PreviewProtocolEvent,
  baseUrl: string,
  access: Pick<PreviewAccess, "threadId" | "agentId">,
): string {
  const origin = baseUrl.replace(/\/+$/, "") || "http://127.0.0.1:38080";
  if (event.protocol === "ai-sdk") {
    const path = event.type === "GET_STREAM"
      ? `/v1/ai-sdk/threads/${encodeURIComponent(access.threadId)}/stream`
      : `/v1/ai-sdk/threads/${encodeURIComponent(access.threadId)}/runs`;
    const method = event.type === "GET_STREAM" ? "GET" : "POST";
    const serialized = method === "POST" && event.payload != null
      ? safeJsonStringify(event.payload)
      : "";
    const payload = serialized
      ? ` \\\n  -H "content-type: application/json" \\\n  -d '${serialized.replaceAll("'", "'\\''")}'`
      : "";
    return `curl -N -X ${method} "${origin}${path}" \\\n  -H "Authorization: Bearer $AWAKEN_APP_TOKEN"${payload}`;
  }
  const path = `/v1/ag-ui/agents/${encodeURIComponent(access.agentId)}`;
  const serialized = event.payload != null ? safeJsonStringify(event.payload) : "";
  const body = (serialized || safeJsonStringify({ threadId: access.threadId })).replaceAll("'", "'\\''");
  return `curl -N -X POST "${origin}${path}" \\\n  -H "Authorization: Bearer $AWAKEN_APP_TOKEN" \\\n  -H "content-type: application/json" \\\n  -d '${body}'`;
}
