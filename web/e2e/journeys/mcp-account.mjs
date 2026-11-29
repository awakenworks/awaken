import { expect } from "@playwright/test";

/** One fixture owner for the two account choices used by acceptance and film. */
export async function createMcpAccountCredentials({ request, apiPath, mcpUrl, tokens, runId, headers, credentialLabel = "Notion" }) {
  const accounts = {};
  for (const [name, token, authType] of [
    ["Product", tokens.product, "static_bearer"],
    ["Personal", tokens.personal, "mcp_oauth"],
  ]) {
    const created = await request.post(await apiPath("/v1/vaults"), {
      headers, data: { display_name: `${name} UI Vault ${runId}` },
    });
    expect(created.ok(), await created.text()).toBe(true);
    const vault = await created.json();
    expect(vault.type).toBe("vault");
    const response = await request.post(await apiPath(`/v1/vaults/${vault.id}/credentials`), {
      headers, data: { display_name: `${name} ${credentialLabel}`, auth: {
        type: authType, mcp_server_url: mcpUrl,
        ...(authType === "mcp_oauth" ? { access_token: token } : { token }),
      } },
    });
    expect(response.ok(), await response.text()).toBe(true);
    const credential = await response.json();
    accounts[name.toLowerCase()] = { credentialId: credential.id, vaultId: vault.id };
  }
  return accounts;
}

/** The same exact-account MCP UI task is exercised by acceptance and media. */
export async function runMcpAccountReadJourney({
  page, request, apiPath, mcp, marker, model, accounts, runId, headers,
  credentialLabel = "Notion", serverDisplayName, serverIdPrefix = "ui-notion",
  task = "Call read_source once and return its exact account and marker.", expectedFacts = [],
  click = target => target.click(), type = (target, text) => target.fill(text),
  narrate = async () => {}, onConfigured = async () => {}, onResult = async () => {},
}) {
  const serverId = `${serverIdPrefix}-${runId}`;
  const displayName = serverDisplayName ?? `Local Notion UI ${runId}`;
  await click(page.getByRole("button", { name: "Add MCP server", exact: true }));
  const modal = page.getByRole("dialog");
  await type(modal.getByLabel("Server ID"), serverId);
  await type(modal.getByLabel("Display name"), displayName);
  await type(modal.getByLabel("Description"), "Read account-specific source records.");
  await type(modal.getByLabel("MCP URL"), mcp.servers[0].url);
  await click(modal.getByRole("button", { name: "Save server" }));
  await expect(modal).not.toBeVisible();
  await narrate("server_saved", page.getByRole("button", { name: new RegExp(`^${displayName} Read`) }));
  const choices = page.getByLabel("Credential account");
  await expect(choices.locator(`option[value="${accounts.product.credentialId}"]`)).toContainText(`Product ${credentialLabel}`);
  await expect(choices.locator(`option[value="${accounts.personal.credentialId}"]`)).toContainText(`Personal ${credentialLabel}`);
  await choices.selectOption(accounts.personal.credentialId);
  await narrate("account_selected", choices);
  await click(page.getByRole("button", { name: "Check connection", exact: true }));
  const result = page.getByLabel("Connection test result");
  await expect(result).toContainText("valid");
  await expect(result).toContainText(`Personal ${credentialLabel}`);
  await expect(result).toContainText("read_source");
  await expect(page.getByRole("button", { name: "Design Object types", exact: true })).toHaveCount(0);
  await narrate("account_verified", result);
  await onConfigured();
  await click(page.getByRole("button", { name: "Save default credential" }));
  await expect(page.getByText("Default saved. Existing Agents and Sessions are unchanged.")).toBeVisible();
  await page.reload();
  await click(page.getByRole("button", { name: new RegExp(`^${displayName} Read`) }));
  await expect(page.getByLabel("Credential account")).toHaveValue(accounts.personal.credentialId);
  await narrate("default_retained", page.getByLabel("Credential account"));
  await click(page.getByRole("button", { name: "Test with an Agent" }));
  await page.getByLabel("Model", { exact: true }).selectOption(model);
  const streaming = page.waitForResponse((response) => /\/events\/stream$/.test(new URL(response.url()).pathname));
  void streaming.catch(() => {});
  const rejectedWrites = [];
  const recordRejection = (response) => {
    if (response.status() >= 400 && ["POST", "PUT"].includes(response.request().method())) {
      rejectedWrites.push(response);
    }
  };
  page.on("response", recordRejection);
  const sessionLink = page.getByRole("link", { name: "Open full Session" });
  try {
    await click(page.getByRole("button", { name: "Start debug session" }));
    await expect(sessionLink).toBeVisible();
  } catch (error) {
    const rejected = await Promise.all(rejectedWrites.map(async (response) => {
      const problem = await response.json().catch(() => ({}));
      return { method: response.request().method(), path: new URL(response.url()).pathname,
        status: response.status(), code: problem.code ?? problem.type,
        sourceRevision: response.request().postDataJSON()?.source_revision };
    }));
    throw new Error(`MCP debug Session did not open; rejected writes: ${JSON.stringify(rejected)}`, { cause: error });
  } finally {
    page.off("response", recordRejection);
  }
  const sessionId = (await sessionLink.getAttribute("href"))?.split("/").at(-1);
  expect(sessionId).toMatch(/^sesn_/);
  await narrate("session_ready", sessionLink);
  await type(page.getByRole("textbox", { name: "Message to agent" }), task);
  await click(page.getByRole("button", { name: "Send", exact: true }));
  expect((await streaming).status()).toBe(200);
  const allow = page.getByRole("button", { name: "Allow", exact: true });
  await expect(allow).toBeVisible({ timeout: 90_000 });
  await narrate("approval_waiting", allow);
  const before = mcp.state.calls.length;
  await click(allow);
  const conversation = page.getByLabel("Session conversation");
  await expect(conversation).toContainText(marker, { timeout: 90_000 });
  await expect(conversation).toHaveAttribute("aria-busy", "false", { timeout: 90_000 });
  const actualCalls = mcp.state.calls.slice(before);
  expect(actualCalls.some((call) => call.account === "Personal")).toBe(true);
  const eventsResponse = await request.get(await apiPath(`/v1/sessions/${sessionId}/events`), { headers });
  expect(eventsResponse.ok(), await eventsResponse.text()).toBe(true);
  const events = (await eventsResponse.json()).data;
  // C1 the account/transport receipts are valid; C2 the requested business
  // facts reach actual Agent prose. Both are required when facts are supplied;
  // a tool card or earlier message cannot stand in for the final answer.
  const answer = events.filter(event => event.type === "agent.message").at(-1);
  const answerText = (answer?.content ?? []).map(part => part.text ?? "").join("\n");
  for (const fact of expectedFacts) expect(answerText).toMatch(fact);
  const toolUse = events.find((event) => event.type === "agent.mcp_tool_use" && event.name?.includes("read_source"));
  expect(toolUse).toBeTruthy();
  expect(events.some((event) => event.type === "user.tool_confirmation" && event.tool_use_id === toolUse.id && event.result === "allow")).toBe(true);
  const toolResult = events.find((event) => event.type === "agent.mcp_tool_result" && event.mcp_tool_use_id === toolUse.id);
  expect(toolResult, JSON.stringify(events.filter((event) => event.type.includes("tool")).map((event) => ({
    type: event.type, name: event.name, id: event.id, tool_use_id: event.tool_use_id,
    mcp_tool_use_id: event.mcp_tool_use_id, is_error: event.is_error,
  })))).toBeTruthy();
  expect(toolResult.is_error).not.toBe(true);
  await expect(conversation).not.toContainText("[session.usage]");
  await expect(conversation).not.toContainText("[span.model_request_start]");
  await expect(conversation).not.toContainText("requires_action");
  const listing = await request.get(await apiPath("/v1/config/mcp-servers"));
  expect(listing.ok(), await listing.text()).toBe(true);
  const saved = (await listing.json()).servers.find((server) => server.key === `local:${serverId}`);
  expect(saved.default_credential.vault_credential_id).toBe(accounts.personal.credentialId);
  await narrate("result_ready", conversation);
  await onResult();
  return { serverId, sessionId, actualCalls };
}
