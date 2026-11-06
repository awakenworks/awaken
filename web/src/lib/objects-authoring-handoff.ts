// @formal surface requirement=protocol.mcp.mcp_protocol
// @formal reason: Objects authoring handoff selects one exact MCP endpoint, never an account.
/** Agents frontend owns this optional authoring delivery contract. A handoff
 * is visible user content, never identity, a credential or permission. */
import type { McpServerRow } from "./api/mcp-types";
export type ObjectsAuthoringHandoff = { type: "awaken.objects-authoring.request"; version: 1; id: string; endpoint: string; text: string };
export function objectsAuthoringHandoff(value: unknown): ObjectsAuthoringHandoff | undefined {
  if (!value || typeof value !== "object" || Array.isArray(value)) return undefined;
  const input = value as Record<string, unknown>;
  if (Object.keys(input).some((key) => !["type", "version", "id", "endpoint", "text"].includes(key))
    || input.type !== "awaken.objects-authoring.request" || input.version !== 1
    || typeof input.id !== "string" || !input.id.trim() || input.id.length > 200
    || typeof input.endpoint !== "string" || typeof input.text !== "string" || !input.text.trim() || input.text.length > 131072) return undefined;
  try {
    const endpoint = new URL(input.endpoint);
    const route = endpoint.pathname.match(/^(?:\/w\/([^/]+))?\/api\/workspaces\/([^/]+)\/mcp$/u);
    // The existing product Console mount can wrap the same native API. It
    // must name the same Workspace; it is not another MCP API or permission.
    if (!(["https:", "http:"].includes(endpoint.protocol)) || endpoint.username || endpoint.password || endpoint.search || endpoint.hash
      || !route || (route[1] && decodeURIComponent(route[1]) !== decodeURIComponent(route[2]!))) return undefined;
  } catch { return undefined; }
  return input as ObjectsAuthoringHandoff;
}

/** A unique exact endpoint may open its settings, never choose an account or
 * dispatch. An explicit missing choice and multiple matches require a person. */
export function objectAuthoringServer(rows: readonly McpServerRow[], endpoint: string, selected: string): McpServerRow | undefined {
  const matches = objectAuthoringServers(rows, endpoint);
  return selected ? matches.find((row) => row.key === selected) : matches.length === 1 ? matches[0] : undefined;
}

/** List and detail selection share this exact endpoint predicate. */
export function objectAuthoringServers(rows: readonly McpServerRow[], endpoint: string): McpServerRow[] {
  return rows.filter((row) => row.definition.transport.type === "url" && row.definition.transport.url === endpoint);
}
