// Export Awaken's controlled MCP Server over Streamable HTTP so external tools
// (such as Claude Code or Cursor) can discover and call only explicit read-only exports.
import { BACKEND, requireOk } from "../support/control-plane.mjs";
import { cardWithHeading } from "../support/ui-locators.mjs";
import { consoleGuideFromMcpResult } from "../proofs/18-mcp-server-export.mjs";

const TOKEN = process.env.AWAKEN_RECORD_MCP_TOKEN ?? "";

export const story = {
  title: "把 Awaken 暴露为受控 MCP Server，给外部工具安全调用",
  job: "Connect an external MCP client to Awaken's bearer-protected Streamable HTTP MCP Server",
  stakes: "Exposing an Agent platform to external IDEs without strict tool allowlists and bearer auth risks arbitrary shell execution.",
  handoff: "External MCP clients receive only Awaken's explicit exported tools and structured guidance while unauthenticated callers are rejected.",
  promise: "Inspect the MCP Server endpoint in Console, run a real Streamable HTTP MCP call, and verify auth boundaries.",
  effect: "Authenticated MCP clients list explicit Awaken tools and receive typed guidance; unauthenticated requests are refused.",
  aha: "只暴露白名单工具，鉴权严格把关，外部工具即插即用。",
  next_step: "在协议集成页复制 MCP Server 地址并配置独立 Bearer 凭据，接入你的 IDE 或 CLI。",
  loyalty: "Platform teams expose governed capabilities to IDE tools without duplicating logic.",
  satisfaction: "Real Streamable HTTP initialize, tools/list, and tools/call succeed while shell tools stay hidden.",
  advocacy: "Real JSON-RPC MCP execution proves outbound export works beyond a configuration screen.",
};

export async function run({ page, goto, intro, say, beat, checkpoint, aha, expect }) {
  if (!TOKEN) {
    throw new Error("23-export-agent-as-mcp-server requires AWAKEN_RECORD_MCP_TOKEN matching the all-in-one config's mcp_bearer_token");
  }

  await goto("/w/default/protocols");
  await intro(
    "把定义好的 Awaken 能力作为受控 MCP Server 暴露给外部开发工具。",
    "检查 MCP 入口，实测鉴权握手、白名单工具发现与只读调用。",
  );
  await say("教学样例；真实执行 Streamable HTTP MCP 握手、鉴权拒绝与工具调用。", 4600);

  const card = cardWithHeading(page, "MCP Server");
  await expect(card).toBeVisible();
  await beat("协议页明确列出 MCP Server 地址与 Bearer 鉴权方式。", card, 4400);

  await checkpoint("unauthenticated MCP callers are rejected before any tool discovery", async () => {
    const refused = await page.request.post(`${BACKEND}/v1/mcp`, {
      headers: {
        accept: "application/json, text/event-stream",
        "content-type": "application/json",
      },
      data: {
        jsonrpc: "2.0",
        id: 0,
        method: "initialize",
        params: { protocolVersion: "2025-06-18" },
      },
    });
    expect([401, 403]).toContain(refused.status());
  });

  const headers = {
    authorization: `Bearer ${TOKEN}`,
    accept: "application/json, text/event-stream",
    "content-type": "application/json",
  };
  const initialized = await page.request.post(`${BACKEND}/v1/mcp`, {
    headers,
    data: {
      jsonrpc: "2.0",
      id: 1,
      method: "initialize",
      params: { protocolVersion: "2025-06-18" },
    },
  });
  await requireOk(initialized, "MCP initialize");
  const mcpSessionId = initialized.headers()["mcp-session-id"];
  expect(mcpSessionId).toBeTruthy();

  const notified = await page.request.post(`${BACKEND}/v1/mcp`, {
    headers: { ...headers, "mcp-session-id": mcpSessionId },
    data: { jsonrpc: "2.0", method: "notifications/initialized", params: {} },
  });
  await requireOk(notified, "MCP initialized notification");

  const listed = await page.request.post(`${BACKEND}/v1/mcp`, {
    headers: { ...headers, "mcp-session-id": mcpSessionId },
    data: { jsonrpc: "2.0", id: 2, method: "tools/list", params: {} },
  });
  await requireOk(listed, "MCP tools/list");
  const tools = await listed.json();

  await checkpoint("external MCP clients see only Awaken's explicit allowlisted exports", async () => {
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

  await beat("鉴权通过后，外部客户端只能看到白名单工具，不会暴露底层终端。", card, 4400);

  const called = await page.request.post(`${BACKEND}/v1/mcp`, {
    headers: { ...headers, "mcp-session-id": mcpSessionId },
    data: {
      jsonrpc: "2.0",
      id: 3,
      method: "tools/call",
      params: { name: "admin_explain_console", arguments: { topic: "connect-model" } },
    },
  });
  await requireOk(called, "MCP read-only tools/call");

  await checkpoint("exported read-only MCP tool returns structured actionable guidance", async () => {
    const guide = consoleGuideFromMcpResult(await called.json());
    expect(guide.topic).toBe("connect-model");
    expect(guide.how).toMatch(/provider/i);
  });

  await aha(story.aha, 4000);
}
