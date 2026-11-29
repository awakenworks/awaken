import { openConsolePreferences } from "../record/support/ui-locators.mjs";
import { test, expect, type Page, type APIRequestContext, type Locator } from "@playwright/test";
import { readFileSync } from "node:fs";
import AxeBuilder from "@axe-core/playwright";
import { createHash, randomBytes } from "node:crypto";
import { MANAGED_HEADERS } from "./betas";
import { workspaceApiPath, workspaceId } from "./workspace";
import { startTemplateMcp } from "../../e2e/fixtures/template_mcp_fixture.mjs";
import { startFakeAnthropic } from "../../e2e/fixtures/fake_anthropic_fixture.mjs";
import { createMcpAccountCredentials, runMcpAccountReadJourney } from "./journeys/mcp-account.mjs";
import { openAgentConfiguration, openAgentFirstRun, openAgentRunDialog, saveAgentDraft } from "./agent-editor-journey";

const tokenA = randomBytes(24).toString("hex"), tokenB = randomBytes(24).toString("hex");
const marker = `mcp-ui-${randomBytes(6).toString("hex")}`;
const runId = randomBytes(4).toString("hex");
const live = process.env.AWAKEN_UIUX_LIVE === "1";
const liveKey = live ? process.env.DEEPSEEK_API_KEY : undefined;
const model = liveKey ? "deepseek-flash" : `mcp-ui-model-${runId}`;
// Playwright projects share one owned backend but load this module in separate
// workers. One idempotent Provider route per backend avoids manufacturing two
// indistinguishable model bindings before the second viewport starts.
const providerRunId = live && process.env.AWAKEN_E2E_OWNED_DATA_DIR
  ? createHash("sha256").update(process.env.AWAKEN_E2E_OWNED_DATA_DIR).digest("hex").slice(0, 12)
  : runId;
let mcp: Awaited<ReturnType<typeof startTemplateMcp>>;
let upstream: Awaited<ReturnType<typeof startFakeAnthropic>>;
let credentialA: string, credentialB: string, vaultB: string;
let authorCredential: string;
let serverId: string;
let providerCredential: string | undefined;

test.beforeAll(async ({ request }) => {
  if (live) expect(liveKey, "live acceptance requires a DeepSeek key; never fall back to a fixture").toBeTruthy();
  if (live) expect(process.env.AWAKEN_E2E_OWNED_DATA_DIR, "live multi-viewport review requires one owned backend identity").toBeTruthy();
  mcp = await startTemplateMcp({ tools: { accounts: ["read_source"], objects: ["resource.type.history", "resource.type.check", "resource.type.save", "resource.type.select"] }, records: { accounts: [{ marker }], objects: [{ marker: `${marker}-author` }] } }, { accounts: { [tokenA]: "Product", [tokenB]: "Personal" } });
  const providerKey = "mcp-ui-provider-key"; // awaken-allow(secret):
  if (!liveKey) upstream = await startFakeAnthropic(providerKey, { models: [model], behavior: (req: { messages?: { content?: unknown[] }[]; tools?: { name: string }[] }) => {
    const blocks = (req.messages ?? []).flatMap((m) => Array.isArray(m.content) ? m.content : []) as { type?: string }[];
    const results = blocks.filter((b) => b.type === "tool_result");
    if (results.length) return { text: JSON.stringify(results.at(-1)) };
    const tool = req.tools?.find((t) => t.name.includes("read_source"))
      ?? req.tools?.find((t) => t.name.includes("resource") && t.name.includes("history"));
    if (!tool) return { text: "No MCP tool available" };
    return { tool: { id: "ui-read", name: tool.name, input: {} } };
  } });
  const workspace = await workspaceId(request);
  const supplied = await request.post(await workspaceApiPath(request, "/v1/config/provider-connections"), { data: {
    workspace_id: workspace, idempotency_key: `mcp-ui-provider-${providerRunId}`, provider_id: liveKey ? "deepseek" : "anthropic", endpoint_name: `mcp-ui-${providerRunId}`,
    display_name: "MCP UI test", dialect: liveKey ? "open_ai_chat" : "anthropic_messages", base_url: liveKey ? "https://api.deepseek.com" : `${upstream.url}/v1`, secret: liveKey ?? providerKey, timeout_secs: 120,
  } });
  expect(supplied.ok(), await supplied.text()).toBe(true);
  providerCredential = ((await supplied.json()) as { credential: { id: string } }).credential.id;
  const accounts = await createMcpAccountCredentials({
    request, apiPath: (path: string) => workspaceApiPath(request, path), mcpUrl: mcp.servers[0].url,
    tokens: { product: tokenA, personal: tokenB }, runId, headers: MANAGED_HEADERS,
  });
  credentialA = accounts.product.credentialId;
  credentialB = accounts.personal.credentialId;
  vaultB = accounts.personal.vaultId;
  const authorAccount = await request.post(await workspaceApiPath(request, `/v1/vaults/${vaultB}/credentials`), { headers: MANAGED_HEADERS, data: {
    display_name: "Objects author", auth: { type: "static_bearer", mcp_server_url: mcp.servers.find((server: { name: string }) => server.name === "objects")!.url, token: tokenB },
  } });
  expect(authorAccount.ok(), await authorAccount.text()).toBe(true);
  authorCredential = (await authorAccount.json()).id;
});
test.afterAll(async ({ request }) => {
  // The provider connection outlives this file in the shared backend. Archive its
  // credential so later suites never route a model request to the closed upstream.
  if (providerCredential) {
    const path = await workspaceApiPath(request, `/v1/config/credentials/${providerCredential}`);
    const current = await request.get(path);
    expect(current.ok(), await current.text()).toBe(true);
    const archived = await request.post(`${path}/archive`, { data: { expected_version: (await current.json()).version } });
    expect(archived.ok(), await archived.text()).toBe(true);
  }
  await mcp?.close(); await upstream?.close();
});

test("MCP catalog config selects an exact account and runs through the real UI", async ({ page, request }) => {
  // Graph: C1 local definition, C2 two matching credentials, C3 selected B,
  // C4 actual probe, C5 exact debug publication, C6 approval. U1 C1+C2 -> both
  // accounts; U2 C3+C4 -> B validation; U3 save/reload -> same default; U4 C5+C6
  // -> actual B tool invocation/marker plus committed MCP/approval events; U5
  // Vault service grouping preserves both.
  test.setTimeout(liveKey ? 180_000 : 90_000);
  await page.goto("/w/default/mcp");
  const journey = await runMcpAccountReadJourney({
    page, request, apiPath: (path: string) => workspaceApiPath(request, path),
    mcp, marker, model, runId, headers: MANAGED_HEADERS,
    accounts: { product: { credentialId: credentialA }, personal: { credentialId: credentialB } },
    onConfigured: async () => { await page.screenshot({ path: test.info().outputPath("mcp-configuration.png"), fullPage: true }); },
  });
  serverId = journey.serverId;
  await test.info().attach("execution-evidence", { body: JSON.stringify({
    live, model, selected_account: "Personal", session_id: journey.sessionId,
    actual_calls: journey.actualCalls, source_marker: marker,
  }), contentType: "application/json" });
  await page.screenshot({ path: test.info().outputPath("mcp-debug-conversation.png"), fullPage: true });
  await page.goto("/w/default/vaults"); await page.getByRole("button", { name: "By MCP service" }).click();
  await expect(page.getByText(new RegExp(`Product Notion · static_bearer · Product UI Vault ${runId}`))).toBeVisible();
  await expect(page.getByText(new RegExp(`Personal Notion · mcp_oauth · Personal UI Vault ${runId}`))).toBeVisible();
  // U6 a selected catalog default seeds the Agent server plus first-run Vault;
  // shared-account opt-in stays false; switching editor stages cannot silently
  // turn that Session identity into an Agent-wide credential. U7 the existing
  // execution-settings disclosure hides details, never their selected value.
  await page.goto(`/w/default/agents/new?mcp=${encodeURIComponent(`local:${serverId}`)}`);
  // The first-run Vault selection belongs to Test mode's Session start.
  await openAgentFirstRun(page);
  await expect(page.getByRole("checkbox", { name: new RegExp(`Personal UI Vault.*${vaultB}`) })).toBeChecked();
  // Sharing the account Agent-wide is an Agent configuration choice, off by default.
  await openAgentConfiguration(page, "integrations");
  await expect(page.getByRole("checkbox", { name: "Pin this shared account to the Agent for all future Sessions" })).not.toBeChecked();
  await expect(page.getByLabel("Server name")).toHaveValue(serverId);
  await expect(page.getByLabel("Credential account").last()).toHaveValue("");
  expect(vaultB).toBeTruthy(); expect(credentialA).not.toBe(credentialB);
});

test("controlled-source labels retain the same account-bound MCP result", async ({ page, request }) => {
  // V1 source is a local controlled service, not a Notion integration; V2
  // Product and Personal credentials still resolve to the original fixture.
  // E1 the film's honest labels survive UI save/reload; E2 actual MCP call,
  // explicit Allow, terminal result marker and exact Session events remain
  // unchanged; visible content alone is not completion while Agent is working.
  // E3 the short stable server id belongs to this run, while editorial
  // milestones are observational and cannot replace those state receipts.
  // E4 desktop and mobile project workers share one backend-owned Provider
  // route, so a duplicate same-name model cannot make the second publication
  // unresolvable; the viewport changes, not the executable model identity.
  test.setTimeout(liveKey ? 180_000 : 90_000);
  const storyRun = `${runId}-source`;
  const accounts = await createMcpAccountCredentials({
    request, apiPath: (path: string) => workspaceApiPath(request, path), mcpUrl: mcp.servers[0].url,
    tokens: { product: tokenA, personal: tokenB }, runId: storyRun,
    headers: MANAGED_HEADERS, credentialLabel: "source",
  });
  await page.goto("/w/default/mcp");
  const journey = await runMcpAccountReadJourney({
    page, request, apiPath: (path: string) => workspaceApiPath(request, path),
    mcp, marker, model, accounts, runId: storyRun, headers: MANAGED_HEADERS,
    credentialLabel: "source", serverDisplayName: `Controlled source ${storyRun}`,
    serverIdPrefix: "controlled-source",
    onResult: async () => {
      // V4: a narrow viewport must retain the first column of the result
      // without a hidden conversation-wide horizontal scroll. Record only
      // element geometry, never source values or credential material.
      const geometry = await page.getByLabel("Session conversation").evaluate((node) => {
        const box = node.getBoundingClientRect();
        const header = node.querySelector(".ui-chat-tool__header");
        const badgeLane = node.querySelector(".ui-chat-tool__badges");
        return { scrollLeft: node.scrollLeft, scrollWidth: node.scrollWidth, clientWidth: node.clientWidth,
          header: header ? { display: getComputedStyle(header).display, width: Math.round(header.getBoundingClientRect().width),
            columns: getComputedStyle(header).gridTemplateColumns } : null,
          badgeLane: badgeLane ? { display: getComputedStyle(badgeLane).display, width: Math.round(badgeLane.getBoundingClientRect().width) } : null,
          overflow: [...node.querySelectorAll("*")].flatMap((element) => {
            const rect = element.getBoundingClientRect();
            const left = Math.round(rect.left - box.left + node.scrollLeft);
            const right = Math.round(rect.right - box.left + node.scrollLeft);
            return right > node.clientWidth + 1
              ? [{ tag: element.tagName, className: typeof element.className === "string" ? element.className : "",
                left, right }]
              : [];
          }).sort((a, b) => b.right - a.right).slice(0, 15) };
      });
      await test.info().attach("conversation-layout", { body: JSON.stringify(geometry), contentType: "application/json" });
      if (page.viewportSize()!.width <= 390) {
        expect(geometry.scrollLeft, JSON.stringify(geometry)).toBe(0);
        expect(geometry.scrollWidth, JSON.stringify(geometry)).toBeLessThanOrEqual(geometry.clientWidth + 1);
      }
    },
  });
  expect(journey.serverId).toBe(`controlled-source-${storyRun}`);
  expect(journey.actualCalls.filter((call: { connector: string; name: string; account: string }) =>
    call.connector === "accounts" && call.name === "read_source" && call.account === "Personal")).toHaveLength(1);
});

test("discovered Object authoring reuses one exact MCP Agent Session and recovers lost publication", async ({ page, request }) => {
  // A1 no probe -> no author entry; A2 successful exact three-tool discovery ->
  // entry. A3 original account/model/environment frozen + actual publication
  // committed then response lost -> ONE save, same publication revision retry.
  // A4 create -> exact published narrow ToolSet; A5 approval -> real socket call
  // with selected account. A6 non-author tools remain disabled, not prompt-only.
  // A7 discovery was valid but the preparation-time inspection is unavailable
  // -> zero Agent/publication writes, with account/model/environment fixed.
  // A8 explicit retry after recovery -> inspect once more, then one original
  // prepare/save; ambiguous publication retry must not repeat discovery.
  // MCP/provider here are explicit deterministic fixtures, NOT native Objects
  // domain persistence or real-LLM authoring acceptance.
  test.setTimeout(liveKey ? 180_000 : 90_000);
  const id = `ui-objects-${runId}`;
  await page.goto("/w/default/mcp");
  await page.getByRole("button", { name: "Add MCP server", exact: true }).click();
  const modal = page.getByRole("dialog");
  await modal.getByLabel("Server ID").fill(id);
  await modal.getByLabel("Display name").fill("Objects authoring service");
  await modal.getByLabel("MCP URL").fill(mcp.servers.find((server: { name: string }) => server.name === "objects")!.url);
  await modal.getByRole("button", { name: "Save server", exact: true }).click();
  await expect(modal).not.toBeVisible();
  await expect(page.getByRole("button", { name: "Design Object types", exact: true })).toHaveCount(0);
  await page.getByLabel("Credential account").selectOption(authorCredential);
  await page.getByRole("button", { name: "Check connection", exact: true }).click();
  await expect(page.getByLabel("Connection test result")).toContainText("resource.type.save");
  await page.getByRole("button", { name: "Design Object types", exact: true }).click();
  await page.getByLabel("Model", { exact: true }).selectOption(model);
  await expect(page.getByText("Only type history, checks and candidate saves are enabled. Review saved versions in Objects; enabling a type and migrating records remain separate human actions.")).toBeVisible();
  const saved: unknown[] = [], publications: unknown[] = [];
  let publicationLost = false;
  let preparationInspections = 0;
  await page.route(/\/config\/mcp-servers\/[^/]+\/inspect$/, async (route) => {
    preparationInspections++;
    if (preparationInspections === 1) {
      await route.fulfill({ status: 503, json: { type: "about:blank", title: "Temporarily unavailable" } });
      return;
    }
    await route.continue();
  });
  await page.route(/\/config\/agents\/mcp-[^/]+(?:\/publish)?$/, async (route) => {
    const path = new URL(route.request().url()).pathname;
    if (route.request().method() === "PUT") saved.push(route.request().postDataJSON());
    if (path.endsWith("/publish") && route.request().method() === "POST") {
      publications.push(route.request().postDataJSON());
      if (!publicationLost) {
        const committed = await route.fetch();
        expect(committed.ok(), await committed.text()).toBe(true);
        publicationLost = true;
        await route.abort("failed");
        return;
      }
    }
    await route.continue();
  });
  await page.getByRole("button", { name: "Start designing", exact: true }).click();
  await expect(page.getByRole("button", { name: "Retry the same session", exact: true })).toBeVisible();
  expect(saved).toHaveLength(0);
  expect(publications).toHaveLength(0);
  expect(preparationInspections).toBe(1);
  await expect(page.getByLabel("Credential account")).toBeDisabled();
  await expect(page.getByLabel("Model", { exact: true })).toHaveValue(model);
  await page.getByRole("button", { name: "Retry the same session", exact: true }).click();
  await expect.poll(() => publications.length).toBe(1);
  await expect(page.getByRole("button", { name: "Retry the same session", exact: true })).toBeVisible();
  await expect(page.getByLabel("Model", { exact: true })).toBeDisabled();
  await expect(page.getByLabel("Authoring environment", { exact: true })).toBeDisabled();
  await expect(page.getByLabel("Credential account")).toBeDisabled();
  await page.getByRole("button", { name: "Retry the same session", exact: true }).click();
  const link = page.getByRole("link", { name: "Open full Session", exact: true });
  await expect(link).toBeVisible();
  expect(saved).toHaveLength(1);
  expect(publications).toHaveLength(2);
  expect(preparationInspections).toBe(2);
  expect(publications[0]).toEqual(publications[1]);
  const sessionId = (await link.getAttribute("href"))!.split("/").at(-1)!;
  const session = await (await request.get(await workspaceApiPath(request, `/v1/sessions/${sessionId}`), { headers: MANAGED_HEADERS })).json();
  const config = await (await request.get(await workspaceApiPath(request, `/v1/config/agents/${session.agent.id}`))).json();
  expect(config.tools).toEqual([{
    type: "mcp_toolset", mcp_server_name: id,
    default_config: { enabled: false, permission_policy: { type: "always_ask" } },
    configs: ["resource.type.history", "resource.type.check", "resource.type.save"].map((name) => ({ name, enabled: true, permission_policy: { type: "always_ask" } })),
  }]);
  expect(config.mcp_servers[0].credential.id).toBe((await (await request.get(await workspaceApiPath(request, "/v1/config/mcp-servers/credential-inventory"))).json()).data.find((credential: { id: string }) => credential.id === authorCredential).source.id);
  await page.getByRole("textbox", { name: "Message to agent" }).fill("Call resource.type.history once. Return the exact source marker. Do not save or enable anything.");
  await page.getByRole("button", { name: "Send", exact: true }).click();
  await expect(page.getByRole("button", { name: "Allow", exact: true })).toBeVisible({ timeout: 90_000 });
  const before = mcp.state.calls.length;
  await page.getByRole("button", { name: "Allow", exact: true }).click();
  await expect(page.getByLabel("Session conversation")).toContainText(`${marker}-author`, { timeout: 90_000 });
  const actual = mcp.state.calls.slice(before);
  expect(actual.some((call: { connector: string; name: string; account: string }) => call.connector === "objects" && call.name === "resource.type.history" && call.account === "Personal")).toBe(true);
  expect(actual.some((call: { name: string }) => call.name === "resource.type.select")).toBe(false);
  await test.info().attach("authoring-consumer-evidence", { body: JSON.stringify({ model, source_kind: liveKey ? "real-model-with-fixture-tools" : "deterministic-model-and-tool-fixtures", saves: saved.length, publications, actual_calls: actual }), contentType: "application/json" });
});

test("Vault names do not restrict authentication types", async ({ page, request }) => {
  // V1 historical category prefix + new credentials -> all official auth
  // types remain selectable; V2 public resource discriminator stays vault.
  const response=await request.post(await workspaceApiPath(request,"/v1/vaults"),{headers:MANAGED_HEADERS,data:{display_name:`Integrations · mixed types ${runId}`}});
  expect(response.ok()).toBe(true);expect((await response.json()).type).toBe("vault");
  await page.goto("/w/default/vaults");
  const header=page.locator(".row").filter({has:page.getByText(`Integrations · mixed types ${runId}`,{exact:true})});
  await header.getByRole("button",{name:"Add credential",exact:true}).click();
  const modal=page.getByRole("dialog");
  await expect(modal.getByRole("button",{name:/Environment variable/})).toBeVisible();
  await expect(modal.getByRole("button",{name:/MCP bearer token/})).toBeVisible();
  await expect(modal.getByRole("button",{name:/MCP OAuth/})).toBeVisible();
});


async function configured(request: APIRequestContext, name = `UX ${randomBytes(5).toString("hex")}`, url = mcp.servers[0].url) {
  const id = `ux-${randomBytes(6).toString("hex")}`;
  const endpoint = await workspaceApiPath(request, "/v1/config/mcp-servers");
  const current = await (await request.get(endpoint)).json();
  const response = await request.put(endpoint, { data: { expected_revision: current.revision,
    definition: { id, name, description: "Configuration acceptance", icon: null, transport: { type: "url", url }, prompts_as_skills: false } } });
  expect(response.ok(), await response.text()).toBe(true);
  return { id, name, key: `local:${id}`, endpoint };
}
async function openServer(page: Page, server: { name: string }) {
  await page.goto("/w/default/mcp");
  await page.getByLabel("Search MCP servers").fill(server.name);
  await page.getByRole("button", { name: `${server.name} Configuration acceptance HTTP · local`, exact: true }).click();
}
async function noOverflow(page: Page) {
  await expect.poll(() => page.evaluate(() => document.documentElement.scrollWidth <= innerWidth + 1)).toBe(true);
}

async function inspectApiFailure(page: Page, primary: string, diagnostic: string, timeout?: number) {
  // F1 failure -> one visible localized explanation; F2 native keyboard
  // disclosure -> the exact original diagnostic becomes visible. Hidden DOM
  // text alone cannot satisfy the operator's ability to inspect the failure.
  const notice = page.getByRole("alert");
  await expect(notice).toHaveCount(1);
  await expect(notice).toContainText(primary, timeout === undefined ? undefined : { timeout });
  await expect(notice.locator("details")).not.toHaveAttribute("open");
  await notice.locator("summary").focus();
  await page.keyboard.press("Enter");
  await expect(notice.locator("details p")).toBeVisible();
  await expect(notice.locator("details p")).toHaveText(diagnostic);
}
async function accessibility(page: Page) {
  const result = await new AxeBuilder({ page }).withTags(["wcag2a", "wcag2aa", "wcag21aa"]).analyze();
  await test.info().attach("accessibility", { body: JSON.stringify(result.violations, null, 2), contentType: "application/json" });
  expect(result.violations.map((v) => ({ id: v.id, nodes: v.nodes.map((n) => n.target) }))).toEqual([]);
}

test("UX form keeps transport drafts, validates inputs, traps focus and confirms discard", async ({ page }) => {
  // F1 empty/invalid fields -> no save; F2 transport roundtrip -> values retained;
  // F3 Tab/Shift-Tab -> dialog containment; F4 Escape dirty -> stay/discard choice.
  await page.goto("/w/default/mcp");
  const add = page.getByRole("button", { name: "Add MCP server", exact: true });
  await add.click(); const dialog = page.getByRole("dialog");
  await expect(dialog.getByRole("button", { name: "Save server" })).toBeDisabled();
  await dialog.getByLabel("Server ID").fill("bad space"); await dialog.getByLabel("Display name").fill("Form UX");
  // Validate ID independently: an invalid URL must not mask a broken pattern
  // attribute (Chromium applies Unicode-v character-class syntax).
  await dialog.getByLabel("MCP URL").fill("https://fixture.test/mcp");
  expect(await dialog.getByLabel("Server ID").evaluate((input: HTMLInputElement) => input.validity.patternMismatch)).toBe(true);
  await dialog.getByLabel("MCP URL").fill("invalid");
  await dialog.getByRole("button", { name: "Save server" }).click();
  expect(await dialog.locator("form").evaluate((f: HTMLFormElement) => f.checkValidity())).toBe(false);
  await dialog.getByLabel("Server ID").fill("valid-ux"); await dialog.getByLabel("MCP URL").fill("https://fixture.test/mcp");
  await dialog.getByLabel("Transport", { exact: true }).selectOption("sandbox_stdio");
  await dialog.getByLabel("Sandbox command").fill("node"); await dialog.getByLabel("Arguments · one per line").fill("--flag\nscript.js");
  await dialog.getByLabel("Transport", { exact: true }).selectOption("url"); await expect(dialog.getByLabel("MCP URL")).toHaveValue("https://fixture.test/mcp");
  await dialog.getByLabel("Transport", { exact: true }).selectOption("sandbox_stdio"); await expect(dialog.getByLabel("Sandbox command")).toHaveValue("node");
  await expect(dialog.getByLabel("Arguments · one per line")).toHaveValue("--flag\nscript.js");
  await dialog.getByLabel("Transport", { exact: true }).focus();
  for (const key of ["Tab", "Shift+Tab"]) for (let n = 0; n < 14; n++) { await page.keyboard.press(key); await expect.poll(() => dialog.evaluate((d) => d.contains(document.activeElement))).toBe(true); }
  await accessibility(page);
  await page.keyboard.press("Escape"); await expect(page.getByText("Discard unsaved server changes?")).toBeVisible();
  await page.getByRole("button", { name: "Cancel", exact: true }).click(); await expect(dialog.getByLabel("Sandbox command")).toHaveValue("node");
  await dialog.getByRole("button", { name: "Close", exact: true }).click(); await page.getByRole("button", { name: "Discard", exact: true }).click();
  await expect(dialog).not.toBeVisible(); await expect(add).toBeFocused();
});

test("UX list and credential read failures recover without blank-success states", async ({ page, request }) => {
  // L1 failed list -> alert + reload, no editable unloaded form; L2 retry -> data;
  // L3 account failure -> disabled selector + retry; L4 recovery -> both accounts.
  const server = await configured(request); let listFail = true;
  await page.route("**/config/mcp-servers", async (route) => { if (listFail && route.request().method() === "GET") await route.abort("internetdisconnected"); else await route.continue(); });
  await page.goto("/w/default/mcp"); await expect(page.getByRole("alert")).toBeVisible();
  await expect(page.getByRole("button", { name: "Add MCP server", exact: true })).toBeDisabled();
  listFail = false; await page.getByRole("button", { name: "Reload configuration" }).click();
  await page.getByLabel("Search MCP servers").fill(server.name); await page.getByRole("button", { name: `${server.name} Configuration acceptance HTTP · local` }).click();
  let accountsFail = true;
  await page.route("**/config/mcp-servers/credentials?*", async (route) => { if (accountsFail) await route.fulfill({ status: 503, json: { error: { message: "Account service unavailable" } } }); else await route.continue(); });
  await page.reload(); await page.getByLabel("Search MCP servers").fill(server.name); await page.getByRole("button", { name: `${server.name} Configuration acceptance HTTP · local` }).click();
  await inspectApiFailure(page, "A dependency is temporarily unavailable.", "Account service unavailable"); await expect(page.getByLabel("Credential account")).toBeDisabled();
  accountsFail = false; await page.getByRole("button", { name: "Retry accounts" }).click();
  await expect(page.getByLabel("Credential account")).toBeEnabled(); await expect(page.getByLabel("Credential account").locator(`option[value="${credentialB}"]`)).toBeAttached();
});

test("UX pending probe fixes identity and timeout retry clears the previous result", async ({ page, request }) => {
  // P1 in-flight check -> account fixed/no duplicate call; P2 timeout -> alert;
  // P3 explicit retry -> actual selected account; P4 changing account clears proof.
  const server = await configured(request); await openServer(page, server);
  await page.getByLabel("Credential account").selectOption(credentialB);
  let release!: () => void; const gate = new Promise<void>((r) => { release = r; }); let fault = true;
  await page.route("**/mcp-servers/*/inspect", async (route) => {
    if (fault) { await gate; await route.fulfill({ status: 504, json: { error: { message: "Connection timed out" } } }); } else await route.continue();
  });
  await page.getByRole("button", { name: "Check connection", exact: true }).click();
  await expect(page.getByRole("button", { name: "Checking…" })).toBeDisabled(); await expect(page.getByLabel("Credential account")).toBeDisabled();
  release(); await inspectApiFailure(page, "The request could not be completed.", "Connection timed out");
  fault = false; await page.getByRole("button", { name: "Check connection", exact: true }).click();
  await expect(page.getByLabel("Connection test result")).toContainText("Personal Notion");
  await page.getByLabel("Credential account").selectOption(credentialA); await expect(page.getByLabel("Connection test result")).not.toBeVisible();
});

test("UX concurrent edit keeps draft, reloads revision and supports exact retry", async ({ page, request }) => {
  // C1 server changes after page read -> CAS conflict, draft retained;
  // C2 reload latest revision -> explicit retry succeeds; C3 remove cancel ->
  // definition retained; C4 confirm remove -> definition absent after reload.
  const server = await configured(request); await openServer(page, server);
  await page.getByRole("button", { name: "Edit server", exact: true }).click();
  await page.getByRole("dialog").getByLabel("Display name").fill("Edited retained draft");
  await configured(request, "Concurrent writer");
  await page.getByRole("dialog").getByRole("button", { name: "Save server" }).click();
  await expect(page.getByRole("dialog").getByRole("alert")).toBeVisible();
  await expect(page.getByRole("dialog").getByLabel("Display name")).toHaveValue("Edited retained draft");
  // Recovery remains accessible inside the dialog, not behind its focus trap.
  await page.getByRole("dialog").getByRole("button", { name: "Reload configuration" }).click();
  await page.getByRole("dialog").getByRole("button", { name: "Save server" }).click(); await expect(page.getByRole("dialog")).not.toBeVisible();
  await page.getByRole("button", { name: "Remove local definition" }).click(); await page.getByRole("button", { name: "Cancel", exact: true }).click();
  let data = await (await request.get(server.endpoint)).json(); expect(data.servers.some((s: { key: string }) => s.key === server.key)).toBe(true);
  await page.getByRole("button", { name: "Remove local definition" }).click(); await page.getByRole("button", { name: "Remove definition", exact: true }).click();
  await expect.poll(async () => (await (await request.get(server.endpoint)).json()).servers.some((s: { key: string }) => s.key === server.key)).toBe(false);
});

for (const [width, locale, theme] of [[360, "zh", "dark"], [768, "en", "light"], [1280, "en", "dark"], [640, "zh", "light"]] as const) {
  test(`UX responsive accessibility ${width} ${locale} ${theme}`, async ({ page, request }) => {
    // R1 phone/tablet/desktop/200%-equivalent 1280->640 reflow, both themes and
    // languages; long metadata -> no document overflow, dialog remains operable.
    const server = await configured(request, `Long ${randomBytes(3).toString("hex")}-${width}-${theme} ${"名称Account".repeat(12)}`, `https://example.test/${"long-path-".repeat(35)}`);
    await page.addInitScript(({ locale, theme }) => { localStorage.setItem("awaken.console.locale", locale); localStorage.setItem("awaken.console.theme", theme); }, { locale, theme });
    await page.setViewportSize({ width, height: 900 }); await page.goto("/w/default/mcp");
    await page.getByLabel(locale === "zh" ? "搜索 MCP 服务器" : "Search MCP servers").fill(server.name);
    await page.locator(".template-card").click(); await noOverflow(page); await accessibility(page);
    await page.screenshot({ path: test.info().outputPath(`mcp-${width}-${locale}-${theme}.png`), fullPage: true });
    await page.getByRole("button", { name: locale === "zh" ? "编辑服务器" : "Edit server", exact: true }).click();
    await expect(page.getByRole("dialog")).toBeVisible(); await noOverflow(page); await accessibility(page);
    await page.screenshot({ path: test.info().outputPath(`mcp-form-${width}-${locale}-${theme}.png`), fullPage: true });
    await page.getByRole("dialog").getByRole("button", { name: locale === "zh" ? "关闭" : "Close", exact: true }).click();
    await page.goto("/w/default/vaults"); await page.getByRole("button", { name: locale === "zh" ? "按 MCP 服务" : "By MCP service" }).click();
    await noOverflow(page); await accessibility(page);
  });
}

test("UX catalog failure keeps cache and source repair retries successfully", async ({ page, request }) => {
  // S1 failed sync -> visible failure + existing definitions stay; S2 repaired
  // source -> same standard sync succeeds; successful status is announced.
  const server = await configured(request); await openServer(page, server);
  await page.getByText("Catalog synchronization", { exact: true }).click();
  // A catalog consumer cannot be mistaken for a cloud publication service.
  // No positive publish action is rendered until that separate service exists.
  await expect(page.getByRole("button", { name: /Publish catalog/i })).toHaveCount(0);
  await page.getByLabel("Catalog source URL").fill("https://fixture.test/catalog.json");
  await page.getByRole("button", { name: "Save catalog source" }).click(); await expect(page.getByRole("status").filter({ hasText: "Catalog source saved." })).toBeVisible();
  let fault = true;
  await page.route("**/mcp-catalog/sync", async (route) => fault
    ? route.fulfill({ status: 503, json: { error: { message: "Catalog download failed" } } })
    : route.fulfill({ json: await (await request.get(server.endpoint)).json() }));
  await page.getByRole("button", { name: "Sync now" }).click(); await inspectApiFailure(page, "A dependency is temporarily unavailable.", "Catalog download failed");
  await expect(page.getByRole("button", { name: `${server.name} Configuration acceptance HTTP · local` })).toBeVisible();
  fault = false; await page.getByRole("button", { name: "Sync now" }).click(); await expect(page.getByRole("status").filter({ hasText: "Catalog synchronized." })).toBeVisible();
});


test("UX archived default is explicit and never silently replaced by another account", async ({ page, request }) => {
  // A1 saved default becomes archived -> unavailable option remains explicit;
  // A2 inspect fails before MCP I/O; A3 selecting valid account -> real result.
  const server = await configured(request); const vault = await (await request.post(await workspaceApiPath(request, "/v1/vaults"), { headers: MANAGED_HEADERS, data: { display_name: "Retired UX Vault" } })).json();
  const credential = await (await request.post(await workspaceApiPath(request, `/v1/vaults/${vault.id}/credentials`), { headers: MANAGED_HEADERS, data: { display_name: "Retired account", auth: { type: "static_bearer", mcp_server_url: mcp.servers[0].url, token: tokenA } } })).json();
  const data = await (await request.get(server.endpoint)).json();
  expect((await request.put(`${server.endpoint}/${server.key}/default-credential`, { data: { expected_revision: data.revision, credential_id: credential.id } })).ok()).toBe(true);
  expect((await request.post(await workspaceApiPath(request, `/v1/vaults/${vault.id}/credentials/${credential.id}/archive`), { headers: MANAGED_HEADERS, data: {} })).ok()).toBe(true);
  await openServer(page, server); await expect(page.getByLabel("Credential account")).toHaveValue(credential.id);
  await expect(page.getByLabel("Credential account").locator("option:checked")).toContainText("Selected credential unavailable");
  const before = mcp.state.authentications.length;
  await page.getByRole("button", { name: "Check connection", exact: true }).click(); await expect(page.getByRole("alert")).toContainText("unavailable");
  expect(mcp.state.authentications.length).toBe(before);
  await page.getByLabel("Credential account").selectOption(credentialB); await page.getByRole("button", { name: "Check connection", exact: true }).click();
  await expect(page.getByLabel("Connection test result")).toContainText("Personal Notion");
});

test("UX missing models, forbidden writes and empty search give actionable feedback", async ({ page, request }) => {
  // E1 no model -> start disabled + in-place model setup, then return to the
  // same server without starting a Session; E2 403 on save ->
  // retained form/permission message; E3 search zero -> explicit empty state.
  const server = await configured(request); await page.route("**/config/executable-models**", (route) => route.fulfill({ json: [] }));
  await openServer(page, server); await page.getByRole("button", { name: "Test with an Agent" }).click();
  await expect(page.getByRole("button", { name: "Start debug session" })).toBeDisabled();
  await page.getByRole("button", { name: "Configure a model", exact: true }).click();
  const models = page.getByRole("dialog", { name: "Models", exact: true });
  await expect(models).toBeVisible();
  await models.getByRole("button", { name: "Close", exact: true }).click();
  await expect(page.getByRole("button", { name: "Start debug session" })).toBeDisabled();
  await expect(page.getByRole("button", { name: `${server.name} Configuration acceptance HTTP · local`, exact: true })).toBeVisible();
  await page.getByRole("button", { name: "Edit server", exact: true }).click(); await page.getByRole("dialog").getByLabel("Display name").fill("Forbidden retained");
  await page.route("**/config/mcp-servers", async (route) => route.request().method() === "PUT" ? route.fulfill({ status: 403, json: { error: { message: "Permission denied: credential write required" } } }) : route.continue());
  await page.getByRole("dialog").getByRole("button", { name: "Save server" }).click();
  await inspectApiFailure(page, "This Workspace does not authorize the requested action.", "Permission denied: credential write required"); await expect(page.getByRole("dialog").getByLabel("Display name")).toHaveValue("Forbidden retained");
  await page.getByRole("dialog").getByRole("button", { name: "Close", exact: true }).click(); await page.getByRole("button", { name: "Discard", exact: true }).click();
  await page.getByLabel("Search MCP servers").fill("does-not-exist-ever"); await expect(page.getByText("No servers match your search.")).toBeVisible();
});

test("UX debug retry reuses Session identity and denial prevents tool effects", async ({ page, request }) => {
  // D1 response lost after Session create -> show error; D2 explicit retry ->
  // same idempotency key and Session id, no second Session; D3 Deny -> zero call.
  // D4 selected source name -> initial Session title; lost ACK + retry retains
  // that exact human context rather than creating or renaming another Session.
  test.setTimeout(120_000); const server = await configured(request); await openServer(page, server);
  await page.getByLabel("Credential account").selectOption(credentialB); await page.getByRole("button", { name: "Test with an Agent" }).click();
  await page.getByLabel("Model", { exact: true }).selectOption(model);
  let lost = false; const sessionIds: string[] = [], keys: string[] = [];
  await page.route("**/v1/**", async (route) => {
    if (!/\/sessions$/.test(new URL(route.request().url()).pathname) || route.request().method() !== "POST") return route.continue();
    keys.push(route.request().headers()["idempotency-key"]);
    expect(route.request().postDataJSON().title).toBe(server.name);
    const response = await route.fetch(); const body = await response.json(); sessionIds.push(body.id);
    if (!lost) { lost = true; await route.abort("connectionreset"); } else await route.fulfill({ response });
  });
  await page.getByRole("button", { name: "Start debug session" }).click(); await expect(page.getByRole("alert")).toBeVisible();
  // D2's recovery is explicitly a retry, not another start. Its controls
  // retain the original model/environment while the same create is reconciled.
  await expect(page.getByLabel("Model", { exact: true })).toBeDisabled();
  await expect(page.getByLabel("Debug environment", { exact: true })).toBeDisabled();
  await page.getByRole("button", { name: "Retry the same session", exact: true }).click(); await expect(page.getByRole("link", { name: "Open full Session" })).toBeVisible();
  expect(keys[0]).toBeTruthy(); expect(new Set(keys).size).toBe(1); expect(new Set(sessionIds).size).toBe(1);
  const before = mcp.state.calls.length; await page.getByRole("textbox", { name: "Message to agent" }).fill("Call read_source once."); await page.getByRole("button", { name: "Send", exact: true }).click();
  await page.getByRole("button", { name: "Deny", exact: true }).click(); await expect(page.getByLabel("Session conversation")).toContainText("denied"); expect(mcp.state.calls.length).toBe(before);
  await page.getByRole("button", { name: "Interrupt debug run" }).click(); await expect(page.getByText("Interrupt submitted. Follow the Session events for settlement.")).toBeVisible();
});

test("UX saving a seeded new Agent preserves its first-run Vault selection", async ({ page, request }) => {
  // V1 configured default -> first run identity; V2 new->saved route transition
  // is the same Agent, so identity survives; switching Agent remains a reset.
  // V3 reopening the canonical execution settings after a tab remount reveals
  // the same selected Vault, without pinning its account to future Sessions.
  const server = await configured(request); const data = await (await request.get(server.endpoint)).json();
  await request.put(`${server.endpoint}/${server.key}/default-credential`, { data: { expected_revision: data.revision, credential_id: credentialB } });
  await page.goto(`/w/default/agents/new?mcp=${encodeURIComponent(server.key)}`);
  await openAgentFirstRun(page);
  await expect(page.getByRole("checkbox", { name: new RegExp(`Personal UI Vault.*${vaultB}`) })).toBeChecked();
  await openAgentConfiguration(page); await openAgentConfiguration(page, "instructions");
  await page.locator(".agent-workspace__main").getByLabel("System instructions", { exact: true }).fill("Read the selected MCP source when requested.");
  await saveAgentDraft(page); await expect(page).not.toHaveURL(/agents\/new/);
  await openAgentFirstRun(page);
  await expect(page.getByRole("checkbox", { name: new RegExp(`Personal UI Vault.*${vaultB}`) })).toBeChecked();
});


test("UX many servers search by name and URL remains responsive", async ({ page, request }) => {
  // B1 max-size presentation fixture -> bounded page layout; B2 exact name/URL
  // search -> one result; B3 clear -> all definitions. Rendering fixture only;
  // create/config persistence is proven by the other real-backend scenarios.
  const endpoint = await workspaceApiPath(request, "/v1/config/mcp-servers");
  const current = await (await request.get(endpoint)).json(); const sample = current.servers[0];
  const rows = Array.from({ length: 128 }, (_, i) => ({ ...sample, key: `local:volume-${i}`, origin: "local", definition: { ...sample.definition, id: `volume-${i}`, name: `Server ${String(i).padStart(3, "0")}`, transport: { type: "url", url: `https://volume-${i}.example.test/mcp` } } }));
  await page.route("**/config/mcp-servers", (route) => route.fulfill({ json: { ...current, servers: rows } }));
  await page.setViewportSize({ width: 360, height: 800 }); await page.goto("/w/default/mcp"); await expect(page.locator(".template-card")).toHaveCount(128);
  const started = Date.now(); await page.getByLabel("Search MCP servers").fill("Server 127"); await expect(page.locator(".template-card")).toHaveCount(1);
  const elapsed = Date.now() - started; await test.info().attach("search-latency-ms", { body: String(elapsed), contentType: "text/plain" }); expect(elapsed).toBeLessThan(2000);
  await page.getByLabel("Search MCP servers").fill("volume-37.example"); await expect(page.locator(".template-card")).toContainText("Server 037");
  await noOverflow(page); await page.getByLabel("Search MCP servers").fill(""); await expect(page.locator(".template-card")).toHaveCount(128);
});

test("UX stdio form persists arguments and makes credential limits explicit", async ({ page, request }) => {
  // T1 stdio authoring -> exact command/args survive reload; T2 HTTP probe/account
  // disabled, Session debug available; T3 no implicit credential injection claim.
  const id = `stdio-ux-${randomBytes(4).toString("hex")}`;
  await page.goto("/w/default/mcp"); await page.getByRole("button", { name: "Add MCP server", exact: true }).click();
  const dialog = page.getByRole("dialog"); await dialog.getByLabel("Server ID").fill(id); await dialog.getByLabel("Display name").fill(id);
  await dialog.getByLabel("Transport", { exact: true }).selectOption("sandbox_stdio"); await dialog.getByLabel("Sandbox command").fill("/usr/bin/node");
  await dialog.getByLabel("Arguments · one per line").fill("/mnt/session/uploads/server.js\n--readonly");
  await dialog.getByRole("button", { name: "Save server" }).click(); await expect(dialog).not.toBeVisible();
  await expect(page.getByLabel("Credential account")).toBeDisabled(); await expect(page.getByRole("button", { name: "Check connection", exact: true })).toBeDisabled();
  await expect(page.getByText(/This configuration does not inject Vault secrets/)).toBeVisible();
  await expect(page.getByRole("region", { name: "Tool preview" })).toContainText("Tools have not been discovered");
  const rows = await (await request.get(await workspaceApiPath(request, "/v1/config/mcp-servers"))).json();
  expect(rows.servers.find((s: { key: string }) => s.key === `local:${id}`).definition.transport).toEqual({ type: "sandbox_stdio", command: "/usr/bin/node", args: ["/mnt/session/uploads/server.js", "--readonly"] });
});

test("UX stdio preview displays discovered schemas and stays scoped to the selected environment", async ({ page, request }) => {
  const id = `preview-stdio-${randomBytes(4).toString("hex")}`;
  const endpoint = await workspaceApiPath(request, "/v1/config/mcp-servers");
  const config = await (await request.get(endpoint)).json();
  const saved = await request.put(endpoint, { data: {
    expected_revision: config.revision,
    definition: { id, name: id, description: "", transport: { type: "sandbox_stdio", command: "/usr/bin/mcp", share_tool_catalog: true } },
  } });
  expect(saved.ok()).toBeTruthy();
  let probes = 0;
  await page.route("**/mcp-servers/*/inspect", (route) => { probes++; return route.abort(); });
  await page.route(/\/environments(?:\?.*)?$/, (route) => route.fulfill({ json: { data: [
    { id: "env-one", name: "First image", archived_at: null },
    { id: "env-two", name: "Second image", archived_at: null },
  ] } }));
  await page.route("**/mcp-servers/*/tools?*", (route) => {
    const environment = new URL(route.request().url()).searchParams.get("environment_id");
    return route.fulfill({ json: environment === "env-one"
      ? { source: "discovered", observed_at_unix_ms: 1800000000000, tools: [
        { name: "lookup", description: "<script>shown as text</script>", input_schema: { type: "object" } },
      ] } : { source: environment === "env-two" ? "discovered" : "pending", tools: [] },
    });
  });
  await page.goto("/w/default/mcp");
  await page.getByRole("button", { name: new RegExp(id) }).click();
  const preview = page.getByRole("region", { name: "Tool preview" });
  await preview.getByLabel("Preview environment").selectOption("env-one");
  await expect(preview).toContainText("Recently discovered");
  await preview.getByText("lookup", { exact: true }).click();
  await expect(preview).toContainText("<script>shown as text</script>");
  await preview.getByLabel("Preview environment").selectOption("env-two");
  await expect(preview).toContainText("No tools found");
  await expect(preview.getByText("lookup", { exact: true })).toHaveCount(0);
  expect(probes).toBe(0);
});


test("UX endpoint edits invalidate old default and allow explicit clearing", async ({ page, request }) => {
  // U1 target changes -> fingerprint mismatch notice + no old credential applied;
  // U2 clear default -> persisted null; reloading cannot restore the old identity.
  const server = await configured(request); let data = await (await request.get(server.endpoint)).json();
  await request.put(`${server.endpoint}/${server.key}/default-credential`, { data: { expected_revision: data.revision, credential_id: credentialB } });
  await openServer(page, server); await page.getByRole("button", { name: "Edit server", exact: true }).click();
  await page.getByRole("dialog").getByLabel("MCP URL").fill("https://unmatched.example.test/mcp");
  await page.getByRole("dialog").getByRole("button", { name: "Save server" }).click(); await expect(page.getByRole("dialog")).not.toBeVisible();
  await expect(page.getByText("The endpoint changed. Choose a matching credential again.")).toBeVisible();
  await expect(page.getByLabel("Credential account")).toHaveValue(""); await expect(page.getByText(/No matching accounts/)).toBeVisible();
  await page.getByRole("button", { name: "Save default credential" }).click(); await expect(page.getByText("Default saved. Existing Agents and Sessions are unchanged.")).toBeVisible();
  data = await (await request.get(server.endpoint)).json(); expect(data.servers.find((s: { key: string }) => s.key === server.key).default_credential).toBeNull();
});

test("UX model read failure is distinguished from no models and retry restores debugging", async ({ page, request }) => {
  // M1 model read error -> error+retry (not only empty); M2 retry -> actual ready
  // model, then explicit selection enables start even when prior journeys added
  // other ready models. The canonical mcpSessionModel unit table owns the
  // zero/one/multiple-choice rules; useModels remains the sole query owner.
  const server = await configured(request); let fault = true;
  await page.route("**/config/executable-models**", async (route) => fault ? route.fulfill({ status: 503, json: { error: { message: "Models temporarily unavailable" } } }) : route.continue());
  await openServer(page, server); await page.getByRole("button", { name: "Test with an Agent" }).click();
  await inspectApiFailure(page, "A dependency is temporarily unavailable.", "Models temporarily unavailable", 20000);
  fault = false; await page.getByRole("button", { name: "Retry models" }).click();
  await page.getByLabel("Model", { exact: true }).selectOption(model);
  await expect(page.getByRole("button", { name: "Start debug session" })).toBeEnabled();
});

test.describe("Touch acceptance", () => {
  test.use({ hasTouch: true, viewport: { width: 390, height: 844 } });
  test("UX touch controls use the shared touch density and the form scrolls to Save", async ({ page }) => {
    // H1 coarse pointer -> shared >=44px primary actions; H2 tall form -> body
    // scroll exposes Save and Close; no clipped or unreachable terminal action.
    await page.goto("/w/default/mcp"); const add = page.getByRole("button", { name: "Add MCP server", exact: true });
    expect(await add.evaluate((b) => b.getBoundingClientRect().height)).toBeGreaterThanOrEqual(44);
    await add.tap(); const dialog = page.getByRole("dialog");
    await dialog.getByLabel("Transport", { exact: true }).selectOption("sandbox_stdio");
    const save = dialog.getByRole("button", { name: "Save server" }); await save.scrollIntoViewIfNeeded(); await expect(save).toBeInViewport();
    await expect(dialog.getByRole("button", { name: "Close", exact: true })).toBeInViewport(); await noOverflow(page);
    await page.screenshot({ path: test.info().outputPath("mcp-touch-form.png"), fullPage: true });
  });
});


test("UX creates Vault and MCP credential entirely through the UI and discovers the account", async ({ page, request }) => {
  // K1 UI Vault create -> container; K2 write-only bearer entry -> canonical
  // auth payload and one child; K3 MCP selection discovers new account;
  // K4 another credential form never repopulates the previously entered secret.
  const server = await configured(request); const vaultName = `UI entry ${randomBytes(5).toString("hex")}`;
  const credentialName = `New browser account ${runId}`;
  const { header, modal } = await credentialEntry(page, vaultName); await modal.getByRole("button", { name: /MCP bearer token/ }).click();
  await modal.getByLabel("Credential name").fill(credentialName); await modal.getByLabel("MCP server URL").fill(mcp.servers[0].url);
  await modal.getByLabel("Secret (write-only)", { exact: true }).fill(tokenB);
  // K5 switching auth type or closing the draft clears both displayed and
  // parent-owned secret state; an empty field must never submit a hidden token.
  await modal.getByRole("button", { name: /MCP OAuth/ }).click();
  await expect(modal.getByLabel("Access token (write-only)", { exact: true })).toHaveValue("");
  await modal.getByRole("button", { name: /MCP bearer token/ }).click();
  await modal.getByLabel("MCP server URL").fill(mcp.servers[0].url);
  await modal.getByLabel("Secret (write-only)", { exact: true }).fill(tokenB);
  await modal.getByRole("button", { name: "Close", exact: true }).click();
  await header.getByRole("button", { name: "Add credential", exact: true }).click();
  await expect(modal.getByLabel("Secret (write-only)", { exact: true })).toHaveValue("");
  await expect(modal.getByRole("button", { name: "Save", exact: true })).toBeDisabled();
  await modal.getByLabel("Secret (write-only)", { exact: true }).fill(tokenB);
  const created = page.waitForRequest((r) => /\/vaults\/[^/]+\/credentials$/.test(new URL(r.url()).pathname) && r.method() === "POST");
  await modal.getByRole("button", { name: "Save", exact: true }).click();
  const payload = (await created).postDataJSON(); expect(payload.auth.type).toBe("static_bearer"); expect(payload.type).toBeUndefined();
  await expect(modal).not.toBeVisible();
  await header.getByRole("button", { name: "Add credential", exact: true }).click();
  await expect(modal.getByLabel("Secret (write-only)", { exact: true })).toHaveValue("");
  await modal.getByRole("button", { name: "Close", exact: true }).click();
  await openServer(page, server); await page.getByLabel("Credential account").selectOption({ label: `${credentialName} · ${vaultName} · static_bearer` });
  await page.getByRole("button", { name: "Check connection", exact: true }).click(); await expect(page.getByLabel("Connection test result")).toContainText(credentialName);
});


async function credentialEntry(page: Page, vaultName: string) {
  await page.goto("/w/default/vaults"); await page.getByLabel("Vault name", { exact: true }).fill(vaultName);
  await page.getByRole("button", { name: "Create Vault", exact: true }).click();
  const header = page.locator(".row").filter({ has: page.getByText(vaultName, { exact: true }) });
  await header.getByRole("button", { name: "Add credential", exact: true }).click();
  return { header, modal: page.getByRole("dialog") };
}
for (const auth of ["mcp_oauth", "environment_variable"] as const) {
  test(`UX ${auth} credential form submits the standard auth union`, async ({ page }) => {
    // K6 each auth branch -> standard {auth:{type,...},display_name} request;
    // OAuth refresh off -> no invented grant, ENV -> explicit allowed hosts.
    const { modal } = await credentialEntry(page, `Typed UI ${auth} ${runId}`);
    await modal.getByRole("button", { name: auth === "mcp_oauth" ? /MCP OAuth/ : /Environment variable/ }).click();
    await modal.getByLabel("Credential name").fill(`Typed ${auth}`);
    if (auth === "mcp_oauth") {
      // Existing-token authoring and refresh are supported. An OAuth login
      // authorization flow is absent and must not be presented as available.
      await expect(modal.getByRole("button", { name: /Authorize|Sign in|Connect account/i })).toHaveCount(0);
      await modal.getByLabel("MCP server URL").fill(mcp.servers[0].url);
      await modal.getByLabel("Access token (write-only)", { exact: true }).fill(tokenB);
      // K7 optional refresh off/on clears hidden refresh-token material and
      // incomplete grant fields keep Save disabled until repaired or disabled.
      const refresh = modal.getByRole("checkbox", { name: "Refresh this token automatically" });
      await refresh.check(); await modal.getByLabel("Client id", { exact: true }).fill("ui-client");
      await modal.getByLabel("Token endpoint", { exact: true }).fill("https://fixture.test/token");
      await modal.getByLabel("Refresh token", { exact: true }).fill("synthetic-refresh-draft");
      await refresh.uncheck(); await refresh.check(); await expect(modal.getByLabel("Refresh token", { exact: true })).toHaveValue("");
      await expect(modal.getByRole("button", { name: "Save", exact: true })).toBeDisabled(); await refresh.uncheck();
    } else {
      await modal.getByRole("textbox", { name: "Environment variable", exact: true }).fill("UX_TOKEN");
      await modal.getByLabel("Allowed hosts").fill("api.example.test");
      await modal.getByLabel("Secret (write-only)", { exact: true }).fill(tokenB);
    }
    const created = page.waitForRequest((r) => /\/vaults\/[^/]+\/credentials$/.test(new URL(r.url()).pathname) && r.method() === "POST");
    await modal.getByRole("button", { name: "Save", exact: true }).click();
    const payload = (await created).postDataJSON(); expect(payload.auth.type).toBe(auth); expect(payload.type).toBeUndefined();
    if (auth === "environment_variable") expect(payload.auth.networking).toEqual({ type: "limited", allowed_hosts: ["api.example.test"] });
    else expect(payload.auth.refresh).toBeUndefined();
    await expect(modal).not.toBeVisible(); expect(await page.locator("body").textContent()).not.toContain(tokenB);
  });
}


function readerLog() { return readFileSync(process.env.AWAKEN_ORCA_LOG!, "utf8"); }
async function heardAfter(cursor: number, expected: string) {
  // The oracle consumes actual Orca utterances, not DOM/AX text or an injected
  // speech mock. A per-action cursor excludes earlier successful utterances.
  await expect.poll(() => readerLog().slice(cursor).split("\n")
    .filter((line) => line.includes("SPEECH OUTPUT:")).join("\n"), { timeout: 15000 }).toContain(expected);
}

async function focusAndHear(page: Page, control: Locator, expected: string) {
  // F1 already-focused control -> focus() has no new native transition/speech.
  // F2 real Tab departure + reader-processed departure + Shift+Tab return ->
  // fresh native focus and per-action speech. F3 DOM blur alone is insufficient:
  // Orca can obsolete a queued sibling focus when return arrives too soon.
  // The browser's own accessible name identifies only that native focus event;
  // target speech below must still come from Orca, never DOM/AX text or a mock.
  const departureCursor = readerLog().length;
  await control.press("Tab");
  await expect(control).not.toBeFocused();
  // F4 modal focus guards can redirect through an unnamed node. Wait for the
  // original headless modal owner to finish, never assign focus around it.
  let nameToken: string | undefined;
  await expect.poll(async () => {
    const departure = await page.locator(":focus").ariaSnapshot();
    nameToken = departure.match(/^- \S+ ("(?:[^"\\]|\\.)*")/m)?.[1];
    return Boolean(nameToken);
  }, { timeout: 15000 }).toBe(true);
  const departureName = JSON.parse(nameToken!) as string;
  // An already-known native locus can process focus without logging a change.
  // Require the non-obsoleted focus-in event, not that optional change message.
  await expect.poll(() => readerLog().slice(departureCursor).split("\n").some(line =>
    line.includes("OBJECT EVENT: object:state-changed:focused")
    && line.includes(departureName) && line.trimEnd().endsWith("(1, 0, 0)")), { timeout: 15000 }).toBe(true);
  const cursor = readerLog().length;
  await page.keyboard.press("Shift+Tab");
  await expect(control).toBeFocused();
  await heardAfter(cursor, expected);
  return cursor;
}

test.describe("Orca acceptance", () => {
  test.skip(!process.env.AWAKEN_ORCA_LOG, "requires the isolated real-reader runner");
  test("account, keyboard action and asynchronous result are spoken", async ({ page, request }) => {
    // O1 focused account -> name/value spoken; O2 keyboard Enter invokes real
    // MCP -> live status spoken; O3 HTTP error -> localized alert without focus;
    // O4 native diagnostic disclosure -> exact backend text is reachable/spoken.
    const server = await configured(request); await openServer(page, server); await page.bringToFront();
    const account = page.getByLabel("Credential account"); await account.selectOption(credentialB);
    let cursor = await focusAndHear(page, page.getByLabel("Search MCP servers"), "Search MCP servers");
    cursor = await focusAndHear(page, account, "Credential account"); await heardAfter(cursor, "Personal Notion");
    cursor = await focusAndHear(page, page.getByRole("button", { name: "Save default credential" }), "Save default credential");
    await heardAfter(cursor, "adding this server to an Agent");
    const check = page.getByRole("button", { name: "Check connection", exact: true });
    cursor = await focusAndHear(page, check, "Check connection");
    cursor = readerLog().length; await page.keyboard.press("Enter"); await heardAfter(cursor, "valid");
    expect(await page.getByLabel("Connection test result").textContent()).toContain("Personal Notion");
    await page.route("**/mcp-servers/*/inspect", (route) => route.fulfill({ status: 504, json: { error: { message: "Connection timed out" } } }));
    cursor = readerLog().length; await check.click(); await heardAfter(cursor, "The request could not be completed");
    const disclosure = page.getByRole("alert").locator("summary");
    cursor = await focusAndHear(page, disclosure, "Diagnostic details");
    cursor = readerLog().length; await page.keyboard.press("Enter");
    await expect(page.getByRole("alert").locator("details")).toHaveAttribute("open", "");
    await page.keyboard.press("ArrowDown"); await page.keyboard.press("ArrowDown");
    await heardAfter(cursor, "Connection timed out");
    await page.screenshot({ path: test.info().outputPath("orca-account-error.png"), fullPage: true });
  });
  test("Agent shared-account choice and Session Vault choice have spoken context", async ({ page, request }) => {
    // I1 Agent-wide pin vs Session-only Vault are different decisions; focusing
    // each native control must expose its label and explanatory scope to Orca.
    // I2 the existing execution-settings disclosure must be expanded before
    // entering its Session-only Vault controls; expansion changes no selection.
    const server = await configured(request); let data = await (await request.get(server.endpoint)).json();
    await request.put(`${server.endpoint}/${server.key}/default-credential`, { data: { expected_revision: data.revision, credential_id: credentialB } });
    await page.goto(`/w/default/agents/new?mcp=${encodeURIComponent(server.key)}`); await page.bringToFront();
    const pin = page.getByRole("checkbox", { name: "Pin this shared account to the Agent for all future Sessions" });
    let cursor = await focusAndHear(page, pin, "all future Sessions");
    await page.getByText("Execution settings", { exact: true }).click();
    const vault = page.getByRole("checkbox", { name: new RegExp(`Personal UI Vault.*${vaultB}`) });
    cursor = await focusAndHear(page, vault, "Personal UI Vault");
    await heardAfter(cursor, "this Session");
    await page.screenshot({ path: test.info().outputPath("orca-agent-vault.png"), fullPage: true });
  });
  test("Chinese document language, required form controls and secret masking", async ({ page }) => {
    // C1 app language -> document lang (voice selection); C2 required field ->
    // localized name/requirement spoken; C3 password input never speaks its value.
    // C4 hear the real language control before changing it: programmatic
    // selection alone can race the reader's initial document-entry events.
    await page.goto("/w/default/mcp"); await page.bringToFront();
    // C5 the header appears before the lazy MCP surface. Its existing enabled
    // Add control proves that page/data admission finished before reader focus.
    await expect(page.getByRole("button", { name: "Add MCP server", exact: true })).toBeEnabled();
    await openConsolePreferences(page);
    const language = page.getByRole("combobox", { name: "Language" });
    await focusAndHear(page, language, "Language");
    await language.selectOption("zh");
    await expect(page.locator("html")).toHaveAttribute("lang", "zh-Hans");
    await page.getByRole("button", { name: "添加 MCP 服务器", exact: true }).click();
    const dialog = page.getByRole("dialog");
    let cursor = await focusAndHear(page, dialog.getByLabel("服务器 ID", { exact: true }), "服务器 ID");
    await heardAfter(cursor, "required");
    await dialog.getByRole("button", { name: "关闭", exact: true }).click();
    await openConsolePreferences(page);
    await page.getByRole("combobox", { name: "语言" }).selectOption("en");
    await expect(page.locator("html")).toHaveAttribute("lang", "en-US");
    const { modal } = await credentialEntry(page, `Reader secret ${runId}`);
    await modal.getByRole("button", { name: /MCP bearer token/ }).click();
    await modal.getByLabel("MCP server URL").fill("https://reader.example.test/mcp");
    const secret = modal.getByLabel("Secret (write-only)", { exact: true });
    cursor = await focusAndHear(page, secret, "Secret");
    const marker = "synthetic-reader-hidden-value";
    await secret.fill(marker); await page.keyboard.press("Tab");
    await heardAfter(cursor, "Save");
    const spoken = readerLog().slice(cursor).split("\n").filter((line) => line.includes("SPEECH OUTPUT:"));
    expect(spoken.join("\n")).not.toContain(marker);
  });
});
