// @formal surface requirement=protocol.adapters.adapter_projection
// @formal reason: One read-only adapter catalogue for the integration guide and its navigation search.
export const PROTOCOLS = [
  { id: "managed", name: "Managed Agents", endpoint: "/v1/sessions", mode: "HTTP + SSE", token: "service", docs: "managed-agents", useWhen: "A trusted backend must start durable Agent work and inspect the same Session later." },
  { id: "ai-sdk", name: "Vercel AI SDK", endpoint: "/v1/ai-sdk/threads/{thread_id}/runs", mode: "UI Message Stream", token: "application", docs: "ai-sdk", useWhen: "A web product already uses Vercel AI SDK message and streaming primitives." },
  { id: "ag-ui", name: "AG-UI", endpoint: "/v1/ag-ui/agents/{agent_id}", mode: "SSE events", token: "application", docs: "ag-ui", useWhen: "An Agent UI needs AG-UI events, state, and CopilotKit-compatible transport." },
  { id: "a2a", name: "A2A", endpoint: "/v1/a2a", mode: "JSON-RPC / HTTP+JSON", token: "service", docs: "a2a", useWhen: "Another Agent must discover Awaken and exchange federated task state." },
  { id: "mcp", name: "MCP Server", endpoint: "/v1/mcp", mode: "Streamable HTTP", token: "dedicated", docs: "mcp", useWhen: "An MCP client must call an explicitly exported set of Awaken tools." },
] as const;

export const PROTOCOL_EXTENSIONS = [
  {
    id: "acp",
    name: "ACP runtimes",
    endpoint: "Agent model runtime",
    docs: "acp",
    useWhen: "A supported coding-agent CLI should act as the Brain while Awaken retains Session, permission, Sandbox, and commit control.",
    guidance: "Choose an acp:<id> model runtime on the Agent, then choose its Sandbox tier independently.",
  },
  {
    id: "live-inbox",
    name: "Live Inbox",
    endpoint: "/v1/awaken/sessions/{session_id}/live-inbox",
    docs: "live-inbox",
    useWhen: "An application must edit input that an active native Run has not consumed yet.",
    guidance: "Use durable Session events when no native Run is active, the input must be retained, or the executor is ACP.",
  },
] as const;

export type ProtocolId = typeof PROTOCOLS[number]["id"];

/** Package names are documentation inputs; dependency versions stay with the
 * existing Console / Managed SDK oracle declarations. */
export const PROTOCOL_CLIENT_PACKAGES: Record<ProtocolId, readonly string[]> = {
  managed: ["@anthropic-ai/sdk"],
  "ai-sdk": ["@anthropic-ai/sdk", "ai"],
  "ag-ui": ["@anthropic-ai/sdk", "@ag-ui/client"],
  a2a: ["@a2a-js/sdk"],
  mcp: ["@modelcontextprotocol/sdk"],
};
