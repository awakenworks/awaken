import { openAgentConfiguration, openAgentDesignAssistant, openAgentRunDialog } from "./agent-editor-journey";
import { expect, test } from "@playwright/test";
import { logicalApiPath } from "./workspace";
import { defaultAuthoringEnvironment } from "./authoring-fixture";
import { createServer } from "node:http";

for (const failure of ["none", "inspection", "session", "configuration"] as const) {
test(`embedded authoring selects the exact endpoint and recovers ${failure} without dispatching from a handoff`, async ({ page, baseURL }) => {
  if (!baseURL) throw new Error("Objects authoring requires the configured Console origin");
  const consoleOrigin = new URL(baseURL).origin;
  // DT-EM1 real parent/child windows + visible intent -> only matching MCP
  // profile offered. EM2 readiness/handoff/selection -> zero runtime writes.
  // EM3 explicit Start -> original inspect/prepare/Session chain;
  // debug widening remains absent. This is controlled UI, not provider proof.
  const commands: string[] = [];
  const sessionRequests: { body: unknown; identity: string | undefined }[] = [];
  let failed = false;
  let modelConfigured = failure !== "configuration";
  let credentialsRead = 0;
  const endpoint = "https://objects.example/w/native/api/workspaces/native/mcp";
  // DT-EM-ENV: C1 the seeded default is listed and C2 its binding resolves
  // to that same ID. E1 Start designing can enter the existing inspect/prepare
  // chain; without either fact the UI must block before a Session write.
  const defaultEnvironment = defaultAuthoringEnvironment();
  await page.route("**/.well-known/awaken-suite-navigation", (route) => route.fulfill({ json: {} }));
  await page.route("**/v1/**", (route) => {
    const request = route.request(); const path = logicalApiPath(request.url());
    if (request.method() !== "GET") {
      commands.push(path);
      if (path.endsWith("/inspect") && failure === "inspection" && !failed) {
        failed = true; return route.fulfill({ status: 503, json: { error: { message: "Connection temporarily unavailable" } } });
      }
      if (path.endsWith("/inspect")) return route.fulfill({ json: { checked_at: "2026-10-07T00:00:00Z", location: "control", status: "valid",
        tools: ["resource.type.history", "resource.type.check", "resource.type.save"].map((name) => ({ name, description: name, input_schema: { type: "object" } })) } });
      if (path.endsWith("/prepare")) return route.fulfill({ json: { revision: 1, binding: { name: "objects", url: endpoint, credential: null, prompts_as_skills: false } } });
      if (request.method() === "PUT" && path.startsWith("/v1/config/agents/")) return route.fulfill({ json: { generation: 1 } });
      if (path.endsWith("/publish")) return route.fulfill({ json: { source_revision: 1 } });
      if (path === "/v1/config/agents/__admin_assistant/ensure") return route.fulfill({ json: { status: "ready" } });
      if (path === "/v1/sessions") {
        sessionRequests.push({ body: request.postDataJSON(), identity: request.headers()["idempotency-key"] });
        if (failure === "session" && !failed) { failed = true; return route.fulfill({ status: 503, json: { error: { message: "Session response unavailable" } } }); }
        return route.fulfill({ json: { id: "author-session", status: "idle", title: "Object type authoring" } });
      }
      return route.fulfill({ status: 409, json: { error: { type: "unexpected_command", message: "No runtime dispatch allowed" } } });
    }
    if (path === "/v1/session") return route.fulfill({ json: {} });
    if (path === "/v1/config/workspace-context") return route.fulfill({ json: { workspace_id: "default", workspace_display_name: "Authoring account" } });
    if (path === "/v1/config/capabilities") return route.fulfill({ json: { identity: { mode: "no-login", authenticated: true, cloud_login_enabled: false },
      models: { byok_enabled: true, local_catalog_enabled: true, cloud_models_enabled: false, profile_authoring_enabled: true }, surfaces: { managed_runtime: true } } });
    if (path === "/v1/config/mcp-servers") return route.fulfill({ json: { revision: 1, catalog: { revision: 0, source_url: null }, servers: [
      { key: "local:objects", origin: "local", target_fingerprint: "objects", default_matches_target: true, definition: { id: "objects", name: "Native Objects", description: "Exact native Workspace", transport: { type: "url", url: endpoint } } },
      { key: "local:other", origin: "local", target_fingerprint: "other", default_matches_target: true, definition: { id: "other", name: "Other Workspace", description: "Do not substitute", transport: { type: "url", url: "https://objects.example/api/workspaces/other/mcp" } } },
    ] } });
    if (path === "/v1/config/mcp-credentials") return route.fulfill({ json: [] });
    if (path === "/v1/config/mcp-servers/credentials") { credentialsRead += 1; return route.fulfill({ json: { data: [] } }); }
    if (path === "/v1/vaults") return route.fulfill({ json: { data: [] } });
    if (path === "/v1/config/executable-models") return route.fulfill({ json: modelConfigured ? [{ model_id: "authoring-fixture-model", readiness: "ready" }] : [] });
    if (path === "/v1/environments") return route.fulfill({ json: { data: [defaultEnvironment] } });
    if (path === "/v1/awaken/environments/default") return route.fulfill({ json: {
      environment_id: defaultEnvironment.id, environment: defaultEnvironment,
    } });
    if (path === "/v1/agents/__admin_assistant" && commands.includes("/v1/config/agents/__admin_assistant/ensure")) return route.fulfill({ json: { id: "__admin_assistant" } });
    if (path === "/v1/sessions/author-session") return route.fulfill({ json: { id: "author-session", status: "idle" } });
    if (path.endsWith("/events/stream")) return route.fulfill({ contentType: "text/event-stream", body: "" });
    if (path === "/v1/sessions/author-session/events") return route.fulfill({ json: { data: [{ id: "idle-1", type: "session.status_idle", stop_reason: { type: "end_turn" }, processed_at: "2026-10-07T00:00:00Z" }] } });
    return route.fulfill({ status: 404, json: { error: { type: "not_found", message: "Optional read absent" } } });
  });
  const parent = createServer((_request, response) => { response.setHeader("content-type", "text/html"); response.end(`<!doctype html><html><body>
    <style>body{margin:0}iframe{width:100vw;height:100dvh;border:0;display:block}</style>
    <iframe id="author" title="Authoring" src="${consoleOrigin}/w/default/mcp?embed=object-authoring"></iframe>
    <output id="received"></output>
    <script>addEventListener('message', event => { if(event.origin !== ${JSON.stringify(consoleOrigin)} || event.source !== document.getElementById('author').contentWindow) return;
    if(event.data?.type === 'awaken.objects-authoring.received' && event.data.id === 'intent-1') document.getElementById('received').textContent = String(event.data.accepted);
    if(event.data?.type === 'awaken.objects-authoring.ready') event.source.postMessage(${JSON.stringify({ type: "awaken.objects-authoring.request", version: 1, id: "intent-1", endpoint, text: "Design a customer type; ask before saving" })}, event.origin); });</script>
    </body></html>`); });
  await new Promise<void>((resolve) => parent.listen(0, "127.0.0.1", resolve));
  const address = parent.address(); if (!address || typeof address === "string") throw new Error("parent fixture address unavailable");
  try {
  // Real loopback origin is intentional: an intercepted public document must
  // not be used to bypass Chrome's local-network boundary on the child frame.
  await page.goto(`http://127.0.0.1:${address.port}/parent`);
  const frame = page.frameLocator("#author");
  // EM4 exact content acknowledgement reaches only the initiating origin.
  await expect(page.locator("#received")).toHaveText("true");
  await expect(frame.getByText("Native Objects", { exact: true })).toBeVisible();
  await expect(frame.getByRole("button", { name: /Other Workspace/ })).toHaveCount(0);
  expect(commands).toEqual([]);
  // A unique exact endpoint opens only the original connection settings.
  // It does not choose credentials, inspect, publish or start a model turn.
  await expect(frame.getByRole("button", { name: "Start designing", exact: true })).toBeVisible();
  // EM12 the child uses the actual desktop/mobile viewport rather than an
  // implicit 300px iframe. Setup stays contained and starts no operation.
  expect(await frame.locator("html").evaluate((node) => node.scrollWidth <= innerWidth)).toBe(true);
  await page.screenshot({ path: test.info().outputPath("object-authoring-start.png"), fullPage: true });
  await expect(frame.getByRole("button", { name: "Design Object types", exact: true })).toHaveCount(0);
  await expect(frame.getByRole("button", { name: "Test with an Agent", exact: true })).toHaveCount(0);
  await expect(frame.getByRole("button", { name: "Use in a new Agent", exact: true })).toHaveCount(0);
  await expect(frame.getByRole("button", { name: "Save default credential", exact: true })).toHaveCount(0);
  expect(commands).toEqual([]);
  if (failure === "configuration") {
    // Cause/effect rules: EM13 missing model/account setup + explicit recovery
    // -> mount the existing management surface in a focus-managed Drawer;
    // EM14 close + changed server projection -> reread choices on the same
    // route and retain the exact authoring request. No inspection, publication,
    // Session or model turn occurs during setup. Readiness is controlled here;
    // real credential/model execution belongs to the existing live suites.
    const frameUrl = page.frames().find((child) => child.url().includes("embed=object-authoring"))!.url();
    await frame.getByRole("button", { name: "Configure a model", exact: true }).click();
    const models = frame.getByRole("dialog", { name: "Models", exact: true });
    await expect(models).toBeVisible();
    modelConfigured = true;
    await models.getByRole("button", { name: "Close", exact: true }).click();
    await expect(frame.getByLabel("Model", { exact: true })).toHaveValue("authoring-fixture-model");
    await expect(frame.getByRole("button", { name: "Start designing", exact: true })).toBeEnabled();
    const readsBefore = credentialsRead;
    await frame.getByRole("button", { name: "Manage credentials", exact: true }).click();
    const credentials = frame.getByRole("dialog", { name: "Manage credentials", exact: true });
    await expect(credentials.getByRole("button", { name: "Create Vault", exact: true })).toBeVisible();
    await credentials.getByRole("button", { name: "Close", exact: true }).click();
    await expect.poll(() => credentialsRead).toBeGreaterThan(readsBefore);
    await expect(frame.getByLabel("Credential account", { exact: true })).toHaveValue("");
    expect(page.frames().find((child) => child.url().includes("embed=object-authoring"))!.url()).toBe(frameUrl);
    expect(commands).toEqual([]);
  }
  await frame.getByRole("button", { name: "Start designing", exact: true }).click();
  // EM10 inspection failure is before any Agent/Session write -> an explicit
  // change can release setup. EM11 unknown Session creation -> choices remain
  // frozen, no reset, same body/key retry; neither path dispatches a model turn.
  if (failure === "inspection") {
    await expect(frame.getByRole("button", { name: "Change connection settings", exact: true })).toBeVisible();
    expect(commands).toEqual(["/v1/config/mcp-servers/local%3Aobjects/inspect"]);
    await frame.getByRole("button", { name: "Change connection settings", exact: true }).click();
    await expect(frame.getByLabel("Credential account", { exact: true })).toBeEnabled();
    await frame.getByRole("button", { name: "Start designing", exact: true }).click();
  } else if (failure === "session") {
    await expect(frame.getByRole("button", { name: "Retry the same session", exact: true })).toBeVisible();
    await expect(frame.getByRole("button", { name: "Change connection settings", exact: true })).toHaveCount(0);
    await expect(frame.getByLabel("Credential account", { exact: true })).toBeDisabled();
    await expect(frame.getByLabel("Model", { exact: true })).toBeDisabled();
    await frame.getByRole("button", { name: "Retry the same session", exact: true }).click();
  }
  const composer = frame.getByRole("textbox", { name: "Message to agent" });
  await expect(composer).toHaveValue("Design a customer type; ask before saving");
  expect(commands[0]).toBe("/v1/config/mcp-servers/local%3Aobjects/inspect");
  expect(commands.indexOf("/v1/config/mcp-servers/local%3Aobjects/prepare")).toBe(failure === "inspection" ? 2 : 1);
  // EM16 the native disclosure owns the technical projection. Check its
  // closed state: WebKit reports a nested summary as visible even while the
  // outer disclosure is closed (confirmed by the captured browser frame).
  const inspection = frame.getByText("Connection test result", { exact: false }).locator("..");
  await expect(inspection).toHaveJSProperty("open", false);
  // EM5 explicit Start -> one canonical publication/Session path, not a turn.
  // EM6 new same-target content may seed a clean composer but never overwrite
  // operator-owned text. Different-target content is rejected with an ACK.
  expect(commands.filter((path) => path === "/v1/sessions")).toHaveLength(failure === "session" ? 2 : 1);
  if (failure === "session") {
    expect(sessionRequests[1]).toEqual(sessionRequests[0]);
    expect(commands.filter((path) => path.endsWith("/prepare"))).toHaveLength(1);
    expect(commands.filter((path) => path.endsWith("/publish"))).toHaveLength(1);
  }
  expect(commands.some((path) => path.endsWith("/events"))).toBe(false);
  const share = (id: string, target: string, text: string) => page.evaluate(({ packet, origin }) => {
    (document.querySelector("#author") as HTMLIFrameElement).contentWindow!.postMessage(packet, origin);
  }, { packet: { type: "awaken.objects-authoring.request", version: 1, id, endpoint: target, text }, origin: consoleOrigin });
  await share("intent-2", endpoint, "Revised clean request");
  await expect(composer).toHaveValue("Revised clean request");
  await composer.fill("My unsent clarification");
  await share("intent-3", endpoint, "Do not overwrite my clarification");
  await expect(frame.getByRole("button", { name: "Add prepared message", exact: true })).toBeVisible();
  await expect(composer).toHaveValue("My unsent clarification");
  await frame.getByRole("button", { name: "Add prepared message", exact: true }).click();
  await expect(composer).toHaveValue("My unsent clarification\n\nDo not overwrite my clarification");
  expect(commands.filter((path) => path === "/v1/sessions")).toHaveLength(failure === "session" ? 2 : 1);
  await share("foreign", "https://objects.example/api/workspaces/other/mcp", "Foreign target");
  await expect(frame.getByText("Foreign target", { exact: true })).toHaveCount(0);
  expect(commands.some((path) => path.endsWith("/events"))).toBe(false);
  // EM7 returning to the ordinary developer shell -> full group caption in
  // the real keyboard palette, not a one-character abbreviation. The original
  // controlled API fixture remains the owner; navigation causes zero commands.
  const commandCount = commands.length;
  await page.goto(`${consoleOrigin}/w/default/mcp`);
  await expect(page.getByRole("button", { name: /Native Objects/ })).toBeVisible();
  await page.keyboard.press("Control+k");
  const palette = page.getByRole("dialog", { name: "Command palette" });
  await palette.getByRole("combobox").fill("Sessions");
  await expect(palette.getByRole("group", { name: "Common" }).getByRole("option", { name: "Sessions" })).toBeVisible();
  await page.keyboard.press("Escape");
  // EM8 custom first use -> visible business name and one suggested identity;
  // manual override survives later naming. API identity is disclosed explicitly; the
  // run Environment is inspected through the same Test workspace; all interactions here remain local draft edits.
  await page.goto(`${consoleOrigin}/w/default/agents/new?view=design`);
  // Opening the global Console Assistant initializes the original
  // Assistant once (an idempotent ensure) and creates no Session.
  const assistant = page.getByRole("textbox", { name: "Message to Assistant" });
  // EM15 desktop companion/phone collapsed rail -> use the same public reveal
  // control before checking the retained composer. Revealing changes only
  // presentation; the original ensure, Session and no-dispatch oracles remain.
  await openAgentDesignAssistant(page);
  await expect(assistant).toBeVisible();
  await expect.poll(() => commands.slice(commandCount)).toEqual(["/v1/config/agents/__admin_assistant/ensure"]);
  await page.locator(".topbar").getByRole("button", { name: "Console Assistant", exact: true }).click();
  const name = page.getByLabel("Name", { exact: true });
  await expect(name).toBeVisible();
  await name.fill("客户助手"); await name.press("Tab");
  const agentId = page.getByLabel("Agent ID", { exact: true });
  // Current shared chrome exposes the original API identity. Retain its
  // suggested value and real manual override rather than a hidden-field claim.
  await expect(agentId).toBeVisible();
  const suggested = await agentId.inputValue();
  expect(suggested).toMatch(/^agent-[0-9a-f-]{36}$/);
  const firstUseImage = test.info().outputPath("first-use-name-and-api-identity.png");
  await page.screenshot({ path: firstUseImage, fullPage: true });
  await test.info().attach("first-use-name-and-api-identity", { path: firstUseImage, contentType: "image/png" });
  await agentId.fill("reviewed-custom-agent");
  await name.fill("Updated customer assistant"); await name.press("Tab");
  await expect(agentId).toHaveValue("reviewed-custom-agent");
  const environment = page.getByLabel("Test Environment", { exact: true });
  await expect(environment).toBeHidden();
  await openAgentRunDialog(page);
  await expect(environment).toBeVisible();
  await openAgentConfiguration(page, "instructions");
  await expect(name).toHaveValue("Updated customer assistant");
  await expect(agentId).toHaveValue("reviewed-custom-agent");
  expect(commands.slice(commandCount)).toEqual(["/v1/config/agents/__admin_assistant/ensure"]);
  // EM9 the persistent assistant was initialized once on entry and never
  // creates/sends a Session. Hiding/reopening retains the same composer and
  // edited name/id; no observer maintains another rail or Runtime state.
  // The global Console Assistant is the only conversation; closing and
  // reopening it keeps the same mounted composer and unsent text.
  await openAgentDesignAssistant(page);
  await expect(assistant).toBeVisible();
  await assistant.fill("Keep my unsent design request");
  const toggle = page.locator(".topbar").getByRole("button", { name: "Console Assistant", exact: true });
  await toggle.click();
  await expect(assistant).toBeHidden();
  await toggle.click();
  await expect(assistant).toHaveValue("Keep my unsent design request");
  expect(commands.slice(commandCount)).toEqual(["/v1/config/agents/__admin_assistant/ensure"]);
  expect(commands.filter((path) => path === "/v1/sessions")).toHaveLength(failure === "session" ? 2 : 1);
  expect(commands.some((path) => path.endsWith("/events"))).toBe(false);
  } finally { await new Promise<void>((resolve, reject) => parent.close((error) => error ? reject(error) : resolve())); }
});
}
