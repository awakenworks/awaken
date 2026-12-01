// MCP egress proof: the production Awaken binary exposes an explicit, bearer-
// protected tool set over Streamable HTTP.
import { BACKEND, requireOk } from "../support/control-plane.mjs";
import { cardWithHeading } from "../support/ui-locators.mjs";

const TOKEN = process.env.AWAKEN_RECORD_MCP_TOKEN ?? "";

export function consoleGuideFromMcpResult(body) {
  if (!body || typeof body !== "object" || body.error || body.result?.isError === true) {
    throw new Error("MCP Console guidance call was refused");
  }
  const content = body.result?.content;
  const text = Array.isArray(content) ? content.find((item) => item?.type === "text")?.text : undefined;
  if (typeof text !== "string") throw new Error("MCP Console guidance has no text result");
  let guide;
  try { guide = JSON.parse(text); }
  catch { throw new Error("MCP Console guidance is not structured JSON"); }
  if (guide?.topic !== "connect-model"
    || ["what", "why", "where", "how", "gotchas"].some((field) =>
      typeof guide[field] !== "string" || !guide[field].trim())) {
    throw new Error("MCP Console guidance is incomplete");
  }
  return guide;
}

export async function run({ page, goto, checkpoint, expect }) {
  if (!TOKEN) throw new Error("18-mcp-server-export requires AWAKEN_RECORD_MCP_TOKEN matching the all-in-one config's mcp_bearer_token");
  await goto("/w/default/protocols");
  const card = cardWithHeading(page, "MCP Server");
  await expect(card).toBeVisible();

  const headers = {
    authorization: `Bearer ${TOKEN}`,
    accept: "application/json, text/event-stream",
    "content-type": "application/json",
  };
  const initialized = await page.request.post(`${BACKEND}/v1/mcp`, {
    headers,
    data: {
      jsonrpc: "2.0", id: 1, method: "initialize",
      params: { protocolVersion: "2025-06-18" },
    },
  });
  await requireOk(initialized, "MCP initialize");
  const sessionId = initialized.headers()["mcp-session-id"];
  expect(sessionId).toBeTruthy();

  const initializedNotification = await page.request.post(`${BACKEND}/v1/mcp`, {
    headers: { ...headers, "mcp-session-id": sessionId },
    data: { jsonrpc: "2.0", method: "notifications/initialized", params: {} },
  });
  await requireOk(initializedNotification, "MCP initialized notification");

  const toolsResponse = await page.request.post(`${BACKEND}/v1/mcp`, {
    headers: { ...headers, "mcp-session-id": sessionId },
    data: { jsonrpc: "2.0", id: 2, method: "tools/list", params: {} },
  });
  await requireOk(toolsResponse, "MCP tools/list");
  const tools = await toolsResponse.json();
  await checkpoint("the authenticated MCP client receives only the explicit Awaken exports", async () => {
    const names = tools.result.tools.map((tool) => tool.name);
    expect(names).toEqual(expect.arrayContaining([
      "admin_get_platform_capabilities",
      "admin_draft_agent",
      "admin_validate_agent",
      "admin_explain_console",
    ]));
    expect(names.some((name) => name === "bash" || name.startsWith("mcp__"))).toBeFalsy();
    await expect(card).toContainText("/v1/mcp");
  });

  const explained = await page.request.post(`${BACKEND}/v1/mcp`, {
    headers: { ...headers, "mcp-session-id": sessionId },
    data: { jsonrpc: "2.0", id: 3, method: "tools/call",
      params: { name: "admin_explain_console", arguments: { topic: "connect-model" } } },
  });
  await requireOk(explained, "MCP read-only Console guidance call");
  await checkpoint("the exported MCP tool returns actionable model-connection guidance", async () => {
    // R1 valid bearer/session + listed read-only tool -> five typed help
    // sections and no model call or configuration write. R2 owner error ->
    // reject a JSON-RPC error or isError result instead of treating HTTP 200
    // or a visible endpoint as successful MCP execution.
    const guide = consoleGuideFromMcpResult(await explained.json());
    expect(guide.topic).toBe("connect-model");
    expect(guide.how).toMatch(/provider/i);
  });
}
