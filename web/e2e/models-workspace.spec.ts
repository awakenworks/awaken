import { expect, test, type Page } from "@playwright/test";
import { openAgentConfiguration, openAgentDesignAssistant, selectAgentModel } from "./agent-editor-journey";
import { SyntheticModelDirectory } from "./synthetic-model";
import { MANAGED_HEADERS } from "./betas";
import { isApiRequest, workspaceApiPath } from "./workspace";

// Boundary: UI composition and command delivery. Catalog/credential responses
// below are controlled fixtures; the existing Console source test and live
// Provider proof separately own actual discovery/publication/model execution.
// Cause/effect decision table:
// M1 two same-name sources -> explicit choice, exact Target in retained draft.
// M2 missing credential + successful connect -> original query refreshes, same
// conversation, unsent input and unrelated fields survive; never auto-publish.
// M3 lost acknowledgement -> immutable command/payload and refused dismissal;
// explicit retry settles the original attempt before new edits.
// M4 denied metadata read -> model browsing remains available, typed recovery.
// M5 managed posture -> no BYOK/endpoint disclosure; M6 empty vs failed reads
// -> setup vs safe read retry; M7 phone/RTL -> accessible controls, no overflow.
const realModel = new SyntheticModelDirectory();
test.beforeAll(async () => { await realModel.start(); });
test.afterAll(async () => { await realModel.stop(); });
test.beforeEach(async ({ request }) => {
  // Prepare only the ordinary Assistant's runtime prerequisite. No test sends
  // a conversation or invokes inference against the controlled directory.
  await realModel.configure(request, "model-workspace-assistant-seed");
});

async function fixture(page: Page, settings: { betaReady?: boolean; managed?: boolean; mixedSources?: boolean; empty?: boolean; denied?: boolean; failedRead?: boolean; multipleCredentials?: boolean } = {}) {
  const state = { betaReady: settings.betaReady ?? true, empty: settings.empty ?? false, failedRead: settings.failedRead ?? false, posts: [] as Record<string, unknown>[], loseFirst: false };
  const endpoint = (provider: string) => ({ id: provider + ".messages", provider_id: provider, workspace_id: null, dialect: "anthropic_messages", base_url: "https://provider.example.test/v1", timeout_secs: 60, display_name: provider + " primary", version: 1 });
  const providers = Object.fromEntries(["alpha", "beta"].map(id => [id, { id, slug: id, display_name: id === "alpha" ? "Alpha" : "Beta", version: 1 }]));
  const catalog = () => ({ providers, endpoints: Object.fromEntries(["alpha", "beta"].map(id => [id + ".messages", endpoint(id)])),
    offerings: state.empty ? [] : ["alpha", "beta"].map(provider_id => ({
      model_id: "shared-model", provider_id, protocol_endpoint_id: provider_id + ".messages", dialect: "anthropic_messages",
      status: "active", source: settings.managed ? "brokered" : "provider_api", version: 1,
    })), model_attributes: {},
  });
  const options = () => state.empty ? [] : ["alpha", "beta"].map(provider_id => ({
    model_id: "shared-model", provider_id, endpoint_id: provider_id + ".messages", backend_ref: "genai", dialect: "anthropic_messages",
    access_kind: settings.managed || (settings.mixedSources && provider_id === "beta") ? "brokered" : "direct", readiness: provider_id === "beta" && !state.betaReady ? "credential_unavailable" : "ready",
  }));
  const credentials = () => state.betaReady ? ["one", ...(settings.multipleCredentials ? ["two"] : [])].map(name => ({ id: "cred:workspace:model:beta:" + name, name, workspace_id: "default", kind: "vault", provider_id: "beta", protocol_endpoint_id: "beta.messages", status: "active", version: 1 })) : [];
  await page.route(/\/v1(?:\/workspaces\/[^/]+)?\/config\/capabilities(?:\?|$)/, route => route.fulfill({ json: {
    identity: { mode: settings.managed ? "awaken-cloud" : "local", cloud_login_enabled: false, authenticated: true },
    models: { local_catalog_enabled: !settings.managed, byok_enabled: !settings.managed, cloud_models_enabled: Boolean(settings.managed), profile_authoring_enabled: !settings.managed },
    surfaces: { managed_runtime: true, access_management: true },
  } }));
  await page.route(/\/v1(?:\/workspaces\/[^/]+)?\/config\/catalog(?:\?|$)/, route => route.fulfill({ json: catalog() }));
  await page.route(/\/v1(?:\/workspaces\/[^/]+)?\/config\/executable-models(?:\?|$)/, route => state.failedRead
    ? route.fulfill({ status: 503, json: { code: "unavailable", detail: "Availability read fixture" } })
    : route.fulfill({ json: options() }));
  await page.route(/\/v1(?:\/workspaces\/[^/]+)?\/config\/credentials(?:\?|$)/, route => settings.denied
    ? route.fulfill({ status: 403, json: { code: "forbidden", detail: "Credential metadata read denied" } })
    : route.fulfill({ json: credentials() }));
  await page.route(/\/v1(?:\/workspaces\/[^/]+)?\/config\/provider-descriptors(?:\?|$)/, route => route.fulfill({ json: ["alpha", "beta"].map(provider_kind => ({
    provider_kind, display_name: provider_kind === "alpha" ? "Alpha" : "Beta", supported_dialects: ["anthropic_messages"], auth_methods: ["api_key"],
    configuration_fields: [{ key: "base_url", label: "Custom endpoint", kind: "text", advanced: true }], default_endpoints: [{ dialect: "anthropic_messages", base_url: "https://provider.example.test/v1" }], supports_model_discovery: true,
    documentation_url: "https://provider.example.test/key-setup",
  })) }));
  await page.route(/\/v1(?:\/workspaces\/[^/]+)?\/config\/provider-connections(?:\?|$)/, async route => {
    if (route.request().method() === "GET") return route.fulfill({ json: state.betaReady ? [{
      provider_id: "beta", display_name: "Beta", endpoint_ids: ["beta.messages"], active_credentials: 1, active_models: 1, unavailable_models: 0, status: "ready",
    }] : [] });
    state.posts.push(route.request().postDataJSON());
    state.betaReady = true;
    if (state.loseFirst && state.posts.length === 1) return route.fulfill({ status: 503, json: { code: "unavailable", detail: "Acknowledgement lost fixture" } });
    return route.fulfill({ json: { provider: providers.beta, endpoint: endpoint("beta"), credential: credentials()[0], sync: { discovered: 1, activated: 1, withdrawn: 0 } } });
  });
  return state;
}

test("model sources stay distinct and the chosen Target enters the same Agent draft", async ({ page }) => {
  await fixture(page);
  await page.goto("/w/default/models");
  await page.getByRole("button", { name: "shared-model", exact: true }).click();
  const detail = page.getByRole("dialog");
  await expect(detail.getByRole("button", { name: "Use in Agent", exact: true })).toBeDisabled();
  await detail.getByRole("radio", { name: /^Beta/ }).check();
  await detail.getByRole("button", { name: "Use in Agent", exact: true }).click();
  await expect(page).toHaveURL(/\/agents\/new\?/);
  await openAgentConfiguration(page);
  await expect(page.getByLabel("ACP working directory", { exact: true })).toHaveCount(0);
  await openAgentConfiguration(page, "source");
  const source = JSON.parse(await page.getByLabel("Agent JSON", { exact: true }).inputValue());
  expect(source.model).toEqual({ mode: "target", backend_ref: "genai", target: {
    model_id: "shared-model", provider_id: "beta", protocol_endpoint_id: "beta.messages", api_dialect: "anthropic_messages",
  } });
});

test("inline access setup refreshes availability and preserves original conversation and edits", async ({ page }) => {
  const state = await fixture(page, { betaReady: false });
  await page.goto("/w/default/agents/new?view=design");
  await openAgentDesignAssistant(page);
  await openAgentConfiguration(page);
  await page.getByLabel("System instructions", { exact: true }).fill("Keep the human instructions during access setup.");
  const composer = page.getByRole("textbox", { name: "Message to Assistant", exact: true });
  await composer.fill("Retain this unsent creation request.");
  const original = await composer.elementHandle();
  await openAgentConfiguration(page, "model");
  await page.getByRole("button", { name: "Manage models", exact: true }).click();
  await page.getByRole("button", { name: "shared-model", exact: true }).click();
  await page.getByRole("button", { name: "Configure access for Beta", exact: true }).click();
  const connection = page.getByRole("dialog", { name: "Configure model access", exact: true });
  await expect(connection.getByRole("combobox", { name: "Provider", exact: true })).toHaveValue("beta");
  await connection.getByLabel("API key (write-only)", { exact: true }).fill("synthetic-never-sent-to-provider");
  await connection.getByRole("button", { name: "Verify & import models", exact: true }).click();
  await connection.getByRole("button", { name: "Return to model selection", exact: true }).click();
  await page.getByRole("button", { name: "shared-model", exact: true }).click();
  const detail = page.getByRole("dialog");
  await detail.getByRole("radio", { name: /^Beta/ }).check();
  await detail.getByRole("button", { name: "Use in Agent", exact: true }).click();
  await expect(composer).toHaveValue("Retain this unsent creation request.");
  expect(await original!.evaluate(element => element.isConnected)).toBe(true);
  await expect(page.getByLabel("System instructions", { exact: true })).toHaveValue("Keep the human instructions during access setup.");
  expect(state.posts).toHaveLength(1);
  expect(state.posts[0]).toMatchObject({ provider_id: "beta", base_url: null, dialect: "anthropic_messages" });
});

test("unconfirmed connection retains the exact request and shared dismissal refusal", async ({ page }) => {
  const state = await fixture(page, { betaReady: false }); state.loseFirst = true;
  await page.goto("/w/default/overview");
  await page.locator(".sidebar summary").filter({ hasText: /^Integrations$/ }).click();
  await page.locator(".sidebar").getByRole("link", { name: "Models & credentials", exact: true }).click();
  await page.getByRole("button", { name: "Add model access", exact: true }).click();
  const dialog = page.getByRole("dialog");
  await dialog.getByRole("combobox", { name: "Provider", exact: true }).selectOption("beta");
  await dialog.getByLabel("API key (write-only)", { exact: true }).fill("synthetic-never-sent-to-provider");
  await dialog.getByRole("button", { name: "Verify & import models", exact: true }).click();
  await expect(dialog.getByRole("button", { name: "Retry the same request", exact: true })).toBeVisible();
  await expect(dialog.getByRole("combobox", { name: "Provider", exact: true })).toBeDisabled();
  await dialog.press("Escape");
  await expect(dialog).toBeVisible();
  expect(await dialog.evaluate(element => element.contains(document.activeElement))).toBe(true);
  page.once("dialog", prompt => prompt.dismiss());
  await page.goBack();
  await expect(page).toHaveURL(/\/models$/);
  await expect(dialog).toBeVisible();
  await dialog.getByRole("button", { name: "Retry the same request", exact: true }).click();
  await expect(dialog.getByRole("button", { name: "View models", exact: true })).toBeVisible();
  expect(state.posts).toHaveLength(2);
  expect(state.posts[1]).toEqual(state.posts[0]);
});

test("multiple reusable accounts require an explicit credential choice", async ({ page }) => {
  // M8 two eligible accounts -> no first-account guess, Verify stays disabled;
  // explicit account -> existing connection command becomes available. Merely
  // opening the directory/dialog performs no credential or model write.
  const state = await fixture(page, { multipleCredentials: true });
  await page.goto("/w/default/models");
  await page.getByRole("button", { name: "Add model access", exact: true }).click();
  const dialog = page.getByRole("dialog", { name: "Configure model access", exact: true });
  await dialog.getByRole("combobox", { name: "Provider", exact: true }).selectOption("beta");
  const account = dialog.getByRole("combobox", { name: "Existing credential", exact: true });
  await expect(account).toHaveValue("");
  await expect(dialog.getByRole("button", { name: "Verify & import models", exact: true })).toBeDisabled();
  await account.selectOption("cred:workspace:model:beta:two");
  await expect(dialog.getByRole("button", { name: "Verify & import models", exact: true })).toBeEnabled();
  expect(state.posts).toEqual([]);
});

test("denied credential metadata does not replace the readable model directory", async ({ page }) => {
  await fixture(page, { denied: true });
  await page.goto("/w/default/models");
  await expect(page.getByRole("button", { name: "shared-model", exact: true })).toBeVisible();
  await page.getByRole("button", { name: "Add model access", exact: true }).click();
  await expect(page.getByRole("dialog").getByRole("alert")).toBeVisible();
  await expect(page.getByRole("dialog").getByRole("combobox", { name: "Provider", exact: true })).toHaveCount(0);
});

test("managed models omit BYOK and internal endpoint configuration", async ({ page }) => {
  await fixture(page, { managed: true });
  await page.goto("/w/default/models");
  await expect(page.getByRole("button", { name: "Add model access", exact: true })).toHaveCount(0);
  await expect(page.getByRole("region", { name: "Model providers", exact: true })).toHaveCount(0);
  await page.getByRole("button", { name: "shared-model", exact: true }).click();
  const detail = page.getByRole("dialog");
  await expect(detail.getByText("Technical details", { exact: true })).toHaveCount(0);
  await expect(detail.getByText("alpha.messages", { exact: true })).toHaveCount(0);
  await expect(detail.getByRole("button", { name: "Test", exact: true })).toHaveCount(0);
});

test("empty directory and failed availability reads have different recovery paths", async ({ page }) => {
  const state = await fixture(page, { empty: true, failedRead: true });
  await page.goto("/w/default/models");
  await expect(page.getByRole("alert")).toBeVisible();
  await expect(page.getByRole("heading", { name: "No models yet", exact: true })).toHaveCount(0);
  state.failedRead = false;
  await page.getByRole("button", { name: "Try again", exact: true }).click();
  await expect(page.getByRole("heading", { name: "No models yet", exact: true })).toBeVisible();
  await expect(page.getByRole("button", { name: "Add model access", exact: true })).toHaveCount(1);
});

test("an empty managed catalog can refresh in place without asking for provider configuration", async ({ page }) => {
  // M9 settled empty managed supply -> read-only refresh. A later original
  // catalog/projection response restores selection in place, with no credential
  // command, tenant BYOK setup, Agent creation or publication.
  const state = await fixture(page, { managed: true, empty: true });
  await page.goto("/w/default/models");
  await expect(page.getByRole("heading", { name: "No models yet", exact: true })).toBeVisible();
  await expect(page.getByRole("button", { name: "Add model access", exact: true })).toHaveCount(0);
  state.empty = false;
  await page.getByRole("button", { name: "Try again", exact: true }).click();
  await expect(page.getByRole("button", { name: "shared-model", exact: true })).toBeVisible();
  expect(state.posts).toEqual([]);
});

test("phone and RTL model/configuration controls remain within the viewport", async ({ page }) => {
  await fixture(page, { betaReady: false });
  await page.setViewportSize({ width: 390, height: 844 });
  await page.goto("/w/default/models");
  await expect(page.getByRole("button", { name: "shared-model", exact: true })).toBeVisible();
  for (const direction of ["ltr", "rtl"]) {
    await page.locator("html").evaluate((element, value) => { element.dir = value; }, direction);
    expect(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth)).toBe(true);
    await page.getByRole("button", { name: "Add model access", exact: true }).click();
    const dialog = page.getByRole("dialog");
    await dialog.getByRole("combobox", { name: "Provider", exact: true }).selectOption("beta");
    await dialog.getByText("Advanced connection settings", { exact: true }).click();
    expect(await dialog.evaluate(element => element.scrollWidth <= element.clientWidth)).toBe(true);
    await dialog.getByRole("button", { name: "Close", exact: true }).click();
  }
});

for (const width of [1280, 390]) for (const direction of ["ltr", "rtl"]) {
  test(`model access form stays readable at ${width}px ${direction}`, async ({ page }, testInfo) => {
    // DT-FORM: F1 no provider -> only the provider field; F2 new API key ->
    // full-width credential/secret fields in reading order, setup link below;
    // F3 advanced open -> independently editable endpoint fields; F4 desktop,
    // phone and either writing direction -> no horizontal spill or overlap.
    // Geometry checks guard usable entry width/order, not particular CSS rules.
    const state = await fixture(page, { betaReady: false });
    await page.setViewportSize({ width, height: 900 });
    await page.goto("/w/default/models");
    await page.locator("html").evaluate((element, value) => { element.dir = value; }, direction);
    await page.getByRole("button", { name: "Add model access", exact: true }).click();
    const dialog = page.getByRole("dialog", { name: "Configure model access", exact: true });
    await expect(dialog.getByLabel("API key (write-only)", { exact: true })).toHaveCount(0);
    await dialog.getByRole("combobox", { name: "Provider", exact: true }).selectOption("beta");
    const provider = (await dialog.getByRole("combobox", { name: "Provider", exact: true }).boundingBox())!;
    const name = (await dialog.getByLabel("Credential name", { exact: true }).boundingBox())!;
    const secret = (await dialog.getByLabel("API key (write-only)", { exact: true }).boundingBox())!;
    const guide = dialog.getByRole("link", { name: "Open Beta key setup guide", exact: true });
    await expect(guide).toHaveAttribute("href", "https://provider.example.test/key-setup");
    expect(name.width).toBeGreaterThanOrEqual(provider.width - 4);
    expect(secret.width).toBeGreaterThanOrEqual(provider.width - 4);
    expect(secret.y).toBeGreaterThan(name.y + name.height);
    expect((await guide.boundingBox())!.y).toBeGreaterThan(secret.y + secret.height);
    await dialog.getByText("Advanced connection settings", { exact: true }).click();
    await expect(dialog.getByLabel("Custom endpoint", { exact: true })).toHaveValue("https://provider.example.test/v1");
    expect(await dialog.evaluate(element => element.scrollWidth <= element.clientWidth)).toBe(true);
    expect(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth)).toBe(true);
    await dialog.screenshot({ path: testInfo.outputPath("model-access-form.png") });
    expect(state.posts).toEqual([]);
  });
}

test("mixed BYOK and Cloud sources retain their own controls and explicit selection", async ({ page }) => {
  // DT-SOURCE: S1 both ready -> no implicit source choice. S2 direct selected
  // -> local test is offered. S3 brokered selected in that SAME directory ->
  // no local test, credential setup or endpoint disclosure for that source.
  // S4 Use in Agent -> exact Cloud coordinates, no connection mutation/fallback.
  const state = await fixture(page, { mixedSources: true });
  await page.goto("/w/default/models");
  await page.getByRole("button", { name: "shared-model", exact: true }).click();
  const dialog = page.getByRole("dialog");
  await expect(dialog.getByRole("button", { name: "Use in Agent", exact: true })).toBeDisabled();
  await expect(dialog.getByText("Technical details", { exact: true })).toHaveCount(1);
  await expect(dialog.getByText("Supplied through your Awaken Cloud account. No provider key is required here.", { exact: true })).toBeVisible();
  await dialog.getByRole("radio", { name: /^Alpha · Your provider connection \(BYOK\)/ }).check();
  await expect(dialog.getByRole("button", { name: "Test", exact: true })).toBeVisible();
  await dialog.getByRole("radio", { name: /^Beta · Awaken Cloud/ }).check();
  await expect(dialog.getByRole("button", { name: "Test", exact: true })).toHaveCount(0);
  await expect(dialog.getByText("beta.messages", { exact: true })).toHaveCount(0);
  await dialog.getByRole("button", { name: "Use in Agent", exact: true }).click();
  await openAgentConfiguration(page, "model");
  const picker = page.getByRole("combobox", { name: "Model", exact: true });
  await expect(picker.locator("option:checked")).toContainText("Awaken Cloud");
  await expect(picker.getByRole("option", { name: /Your provider connection \(BYOK\)/ })).toHaveCount(1);
  await selectAgentModel(page, "shared-model", { providerId: "alpha" });
  await expect(picker.locator("option:checked")).toContainText("Your provider connection (BYOK)");
  await selectAgentModel(page, "shared-model", { providerId: "beta" });
  await openAgentConfiguration(page, "source");
  const source = JSON.parse(await page.getByLabel("Agent JSON", { exact: true }).inputValue());
  expect(source.model.target.provider_id).toBe("beta");
  expect(source.model.target.protocol_endpoint_id).toBe("beta.messages");
  expect(state.posts).toEqual([]);
});

test("model read failure recovers through Models while preserving the Agent conversation", async ({ page }) => {
  // DT-RECOVER: R1 failed availability -> retained configuration and typed
  // read recovery, never a guessed missing provider key. R2 same query retry
  // succeeds -> select its exact Cloud source; human instructions, conversation
  // input and original composer node survive. No credential/publication write.
  const state = await fixture(page, { mixedSources: true, failedRead: true });
  await page.goto("/w/default/agents/new?view=design");
  await openAgentDesignAssistant(page);
  await openAgentConfiguration(page);
  await page.getByLabel("System instructions", { exact: true }).fill("Keep the original review boundary.");
  const composer = page.getByRole("textbox", { name: "Message to Assistant", exact: true });
  await composer.fill("Keep this unsent design request.");
  await expect(page.getByRole("button", { name: "Send", exact: true })).toBeDisabled();
  const original = await composer.elementHandle();
  await openAgentConfiguration(page, "model");
  await expect(page.getByText("Model availability could not be loaded. Open Models to retry without changing this draft.", { exact: true })).toBeVisible();
  await page.getByRole("button", { name: "Manage models", exact: true }).click();
  await expect(page.getByRole("dialog").getByRole("button", { name: "Try again", exact: true })).toBeVisible();
  state.failedRead = false;
  await page.getByRole("dialog").getByRole("button", { name: "Try again", exact: true }).click();
  await page.getByRole("button", { name: "shared-model", exact: true }).click();
  const detail = page.getByRole("dialog", { name: "shared-model", exact: true });
  await detail.getByRole("radio", { name: /^Beta · Awaken Cloud/ }).check();
  await detail.getByRole("button", { name: "Use in Agent", exact: true }).click();
  await expect(page.getByLabel("System instructions", { exact: true })).toHaveValue("Keep the original review boundary.");
  await expect(composer).toHaveValue("Keep this unsent design request.");
  expect(await original!.evaluate(element => element.isConnected)).toBe(true);
  await expect(page.getByRole("combobox", { name: "Model", exact: true }).locator("option:checked")).toContainText("Awaken Cloud");
  expect(state.posts).toEqual([]);
});

test("first-use model setup stays inside the original Agent design", async ({ page }) => {
  // DT-FIRST: no runnable source + human draft -> editable composer but no
  // Session dispatch. Go to Models uses the editor's existing Drawer; one
  // verified connection refreshes its canonical query and enables sending.
  // Selecting that source preserves the original input node and human fields.
  const state = await fixture(page, { empty: true });
  const sessions: string[] = [];
  page.on("request", request => { if (request.method() === "POST" && new URL(request.url()).pathname.endsWith("/sessions")) sessions.push(request.url()); });
  await page.goto("/w/default/agents/new?view=design");
  await openAgentDesignAssistant(page);
  await openAgentConfiguration(page);
  const composer = page.getByRole("textbox", { name: "Message to Assistant", exact: true });
  await composer.fill("Build a reviewer after model access is ready.");
  const original = await composer.elementHandle();
  await expect(page.getByRole("button", { name: "Send", exact: true })).toBeDisabled();
  await page.getByRole("button", { name: "Go to Models", exact: true }).click();
  await expect(page).toHaveURL(/\/agents\/new\?view=design$/);
  await page.getByRole("button", { name: "Add model access", exact: true }).click();
  const connection = page.getByRole("dialog", { name: "Configure model access", exact: true });
  await connection.getByRole("combobox", { name: "Provider", exact: true }).selectOption("beta");
  state.empty = false;
  await connection.getByRole("button", { name: "Verify & import models", exact: true }).click();
  await connection.getByRole("button", { name: "Return to model selection", exact: true }).click();
  await page.getByRole("button", { name: "shared-model", exact: true }).click();
  const detail = page.getByRole("dialog", { name: "shared-model", exact: true });
  await detail.getByRole("radio", { name: /^Beta/ }).check();
  await detail.getByRole("button", { name: "Use in Agent", exact: true }).click();
  await expect(composer).toHaveValue("Build a reviewer after model access is ready.");
  expect(await original!.evaluate(element => element.isConnected)).toBe(true);
  await expect(page.getByRole("button", { name: "Send", exact: true })).toBeEnabled();
  expect(sessions).toEqual([]);
  expect(state.posts).toHaveLength(1);
});

test("an existing Assistant Session survives a later model-directory outage", async ({ page, request }) => {
  // DT-SESSION: S1 one first send -> one real fixture-backed Session and a
  // frozen publication. S2 later directory failure -> retain THAT Session,
  // transcript and unsent input; catalog perception cannot replace execution
  // authority. S3 recovery/close -> same input node and no second create.
  const state = await fixture(page, { mixedSources: true });
  let creates = 0;
  page.on("request", r => { if (r.method() === "POST" && isApiRequest(r.url(), "/v1/sessions")) creates += 1; });
  await page.goto("/w/default/agents/new?view=design");
  await openAgentDesignAssistant(page);
  await openAgentConfiguration(page);
  const first = page.getByRole("textbox", { name: "Message to Assistant", exact: true });
  await first.fill("Reply with a short greeting. Do not edit any configuration.");
  await expect(page.getByRole("button", { name: "Send", exact: true })).toBeEnabled();
  const created = page.waitForResponse(r => r.request().method() === "POST" && isApiRequest(r.url(), "/v1/sessions"));
  await page.getByRole("button", { name: "Send", exact: true }).click();
  const response = await created;
  expect(response.ok()).toBe(true);
  const session = await response.json();
  await expect.poll(async () => {
    const r = await request.get(await workspaceApiPath(request, `/v1/sessions/${session.id}/events`), { headers: MANAGED_HEADERS });
    if (!r.ok()) return false;
    return ((await r.json()).data as Array<{ type?: string; stop_reason?: { type?: string } }>).some(e => e.type === "session.status_idle" && e.stop_reason?.type === "end_turn");
  }, { timeout: 20_000, message: "Owned fixture Session settles without leaving an active Run" }).toBe(true);
  const composer = page.getByRole("textbox", { name: "Message to Assistant", exact: true });
  await composer.fill("Keep this follow-up attached to the original Session.");
  const original = await composer.elementHandle();
  state.failedRead = true;
  // main.tsx owns a 30s discovery cache. Advance browser time past that
  // existing boundary before reopening Models; never mutate the query cache.
  await page.clock.install();
  await page.clock.fastForward(30_001);
  await openAgentConfiguration(page, "model");
  await page.getByRole("button", { name: "Manage models", exact: true }).click();
  const drawer = page.getByRole("dialog", { name: "Models", exact: true });
  await expect(drawer.getByRole("button", { name: "Try again", exact: true })).toBeVisible();
  expect(await original!.evaluate(element => element.isConnected)).toBe(true);
  await drawer.getByRole("button", { name: "Close", exact: true }).click();
  await expect(composer).toHaveValue("Keep this follow-up attached to the original Session.");
  expect(creates).toBe(1);
});

test("switching providers clears the previous write-only input", async ({ page }) => {
  // F5 entered key + provider switch -> both private input and command draft
  // reset, Verify disabled. The old provider's secret never appears attached
  // to the newly selected account and no connection command is sent.
  const state = await fixture(page, { betaReady: false });
  await page.goto("/w/default/models");
  await page.getByRole("button", { name: "Add model access", exact: true }).click();
  const dialog = page.getByRole("dialog");
  await dialog.getByRole("combobox", { name: "Provider", exact: true }).selectOption("beta");
  await dialog.getByLabel("API key (write-only)", { exact: true }).fill("inert-provider-beta");
  await expect(dialog.getByRole("button", { name: "Verify & import models", exact: true })).toBeEnabled();
  await dialog.getByRole("combobox", { name: "Provider", exact: true }).selectOption("alpha");
  await expect(dialog.getByLabel("API key (write-only)", { exact: true })).toHaveValue("");
  await expect(dialog.getByRole("button", { name: "Verify & import models", exact: true })).toBeDisabled();
  expect(state.posts).toEqual([]);
});
