import { openConsolePreferences } from "../record/support/ui-locators.mjs";
import AxeBuilder from "@axe-core/playwright";
import { expect, test, type APIRequestContext, type Page } from "@playwright/test";
import { SyntheticModelDirectory } from "./synthetic-model";
import { isApiRequest, workspaceApiPath } from "./workspace";
import { MANAGED_HEADERS, FILES_HEADERS } from "./betas";
import { executableModelSelection } from "../src/lib/agent-model-selection";
import { openAgentConfiguration, openAgentExecutionDetails, openAgentRunDialog, startAgentDraftPreview } from "./agent-editor-journey";
import type { ExecutableModelOption } from "../src/lib/api/types";

const models = new SyntheticModelDirectory();
test.beforeAll(async () => { await models.start(); });
test.afterAll(async () => { await models.stop(); });

async function fixture(request: APIRequestContext, exactSource = false) {
  const id = `test-versions-${Date.now()}`;
  const model = `${id}-model`;
  const workspace = await models.configure(request, model);
  let selection: ReturnType<typeof executableModelSelection> | { id: string } = { id: model };
  if (exactSource) {
    const response = await request.get(await workspaceApiPath(request, `/v1/config/executable-models?workspace_id=${encodeURIComponent(workspace)}`));
    expect(response.ok(), await response.text()).toBe(true);
    const rows = (await response.json() as ExecutableModelOption[]).filter(row => row.model_id === model && row.readiness === "ready");
    expect(rows).toHaveLength(1);
    selection = executableModelSelection(rows[0]);
  }
  const path = await workspaceApiPath(request, `/v1/config/agents/${id}`);
  const first = await request.put(path, { data: { id, name: "Version reviewer", model: selection, system: "Published first rules.", tools: [], plugins: [], plugin_config: {} } });
  expect(first.ok(), await first.text()).toBe(true);
  const publish = async () => {
    const saved = await (await request.get(path)).json();
    const response = await request.post(`${path}/publish`, { data: { source_revision: saved.generation } });
    expect(response.ok(), await response.text()).toBe(true);
    return (await response.json()).source_revision as number;
  };
  const v1 = await publish();
  const second = await request.put(path, { data: { ...(await (await request.get(path)).json()), system: "Published second rules." } });
  expect(second.ok(), await second.text()).toBe(true);
  const v2 = await publish();
  const later = await request.put(path, { data: { ...(await (await request.get(path)).json()), system: "Saved unpublished rules." } });
  expect(later.ok(), await later.text()).toBe(true);
  // Compare against the owner's canonical stored shape, including any
  // explicit default configuration fields; every authored narrowing remains.
  const storedSelection = (await (await request.get(path)).json()).model;
  if (exactSource) expect(storedSelection).toMatchObject(selection);
  return { id, path, v1, v2, selection: exactSource ? storedSelection : selection };
}

async function openTests(page: Page, id: string) {
  // C0 the Rust-owned capability response has identity/models/surfaces and no
  // client-invented version field; managed_runtime=true must keep Test visible.
  // This real-server path guards both local binary/UI compatibility and the
  // published-version checks below against a false unavailable projection.
  await page.goto(`/w/default/agents/${id}?view=design&section=instructions`);
  await expect(page.getByLabel("System instructions", { exact: true })).toHaveValue("Saved unpublished rules.");
  await expect(page.locator(".readiness-panel")).toHaveCount(0);
  await page.getByLabel("System instructions", { exact: true }).fill("Unsaved candidate rules.");
  // DT-ENTRY: direct header Test -> same mounted test workspace, unchanged
  // unsaved configuration and zero save/publish/model commands.
  await openAgentRunDialog(page);
  return page.getByRole("dialog", { name: "Try run", exact: true });
}

for (const protocol of ["ai-sdk", "ag-ui"] as const) for (const accepted of [false, true]) {
  test(`Preview handoff blocks old ${protocol} sends until replacement ${accepted ? "succeeds" : "fails"}`, async ({ page, request }) => {
    // DT-HANDOFF: C1 AI SDK/AG-UI; C2 replacement authorization pending;
    // C3 accepted/failed. R1 either protocol+C2 -> old send and switching are
    // disabled, Enter submits no old Run. R2 accepted -> exact new Session and
    // fresh composer; R3 failure -> same original Session, retained unsent input
    // and restored controls. No model or Agent save/publication command occurs.
    const { id } = await fixture(request);
    await openTests(page, id);
    const panel = await startAgentDraftPreview(page);
    if (protocol === "ag-ui") await panel.getByRole("button", { name: "AG-UI", exact: true }).click();
    const composer = panel.getByRole("textbox", { name: protocol === "ai-sdk" ? "Message to agent" : "Message to agent over AG-UI", exact: true });
    await expect(composer).toBeEditable();
    await composer.fill("Keep this unsent task in the original preview.");
    const link = panel.getByRole("link", { name: "Open full Session", exact: true });
    const previous = await link.getAttribute("href");
    let release: (() => void) | undefined;
    await page.route(url => isApiRequest(url.href, "/v1/sessions"), async route => {
      await new Promise<void>(resolve => { release = resolve; });
      if (accepted) await route.continue();
      else await route.fulfill({ status: 503, contentType: "application/json", body: JSON.stringify({ error: { type: "api_error", message: "Controlled replacement authorization unavailable" } }) });
    });
    const sent: string[] = [];
    page.on("request", command => {
      if (command.method() === "POST" && /\/(?:ai-sdk|ag-ui)\//.test(command.url())) sent.push(command.url());
    });
    await panel.getByRole("button", { name: "New preview", exact: true }).click();
    await expect.poll(() => Boolean(release)).toBe(true);
    await expect(composer).toBeDisabled();
    await expect(panel.getByRole("button", { name: "AI SDK", exact: true })).toBeDisabled();
    await page.keyboard.press("Enter");
    expect(sent).toEqual([]);
    release?.();
    if (accepted) {
      await expect(link).not.toHaveAttribute("href", previous!);
      await expect(panel.getByRole("textbox", { name: "Message to agent", exact: true })).toBeEditable();
    } else {
      await expect(panel).toContainText("Controlled replacement authorization unavailable");
      await expect(link).toHaveAttribute("href", previous!);
      await expect(composer).toBeEditable();
      await expect(composer).toHaveValue("Keep this unsent task in the original preview.");
    }
    expect(sent).toEqual([]);
  });
}

test("starting a Preview brings its task input into view without taking focus from later work", async ({ page, request }) => {
  // Cause/effect rules: F1 desktop explicit Start -> newly admitted Session
  // focuses its visible composer; F2 mobile explicit New preview -> the new
  // composer is at least half visible; F3 late create response after switching
  // to the editor -> keep focus on the chosen control. All rows cause zero published-
  // Agent writes or model messages; hidden panes remain mounted, not focused.
  const { id } = await fixture(request);
  const authoringWrites: string[] = [];
  page.on("request", (command) => {
    if (["PUT", "POST"].includes(command.method())
      && (isApiRequest(command.url(), `/v1/config/agents/${id}`) || isApiRequest(command.url(), `/v1/config/agents/${id}/publish`))) {
      authoringWrites.push(command.method());
    }
  });
  await page.setViewportSize({ width: 1280, height: 900 });
  const panel = await openTests(page, id);
  await panel.getByRole("button", { name: "Start preview", exact: true }).click();
  const composer = panel.getByRole("textbox", { name: "Message to agent" });
  await expect(composer).toBeFocused();
  await expect(composer).toBeInViewport({ ratio: 0.5 });

  await page.setViewportSize({ width: 390, height: 844 });
  await panel.getByRole("button", { name: "New preview", exact: true }).click();
  await expect(composer).toBeFocused();
  await expect(composer).toBeInViewport({ ratio: 0.5 });

  let releaseCreate: (() => void) | undefined;
  await page.route((url) => isApiRequest(url.href, "/v1/sessions"), async (route) => {
    await new Promise<void>((resolve) => { releaseCreate = resolve; });
    await route.continue();
  });
  const created = page.waitForResponse((response) => response.request().method() === "POST"
    && isApiRequest(response.url(), "/v1/sessions"));
  await panel.getByRole("button", { name: "New preview", exact: true }).click();
  // Leave the run dialog through its Close button; a late create keeps focus there.
  await openAgentConfiguration(page);
  const design = page.getByRole("button", { name: "Try run", exact: true });
  await design.focus();
  await expect.poll(() => Boolean(releaseCreate)).toBe(true);
  releaseCreate?.();
  await created;
  await expect(design).toBeFocused();
  expect(authoringWrites).toEqual([]);
});

test("test conversation keeps protocol events behind an explicit disclosure", async ({ page, request }) => {
  // DT-DETAILS: D1 a new preview -> task input visible, raw events closed;
  // D2 explicit inspection -> original inspector opens; D3 close/reopen ->
  // keep the same unsent task and Session, with no model/configuration command.
  // D4 initial observation records inner protocol disclosures; the same outer
  // Execution details control still opens and closes the inspector.
  // This tests presentation against the real service, not model output quality.
  const { id } = await fixture(request);
  const panel = await openTests(page, id);
  await panel.getByRole("button", { name: "Start preview", exact: true }).click();
  const details = panel.locator(".agent-test-execution-details");
  await expect(details).not.toHaveAttribute("open");
  const composer = panel.getByRole("textbox", { name: "Message to agent" });
  await composer.fill("Keep this test task while inspecting execution.");
  const commands: string[] = [];
  page.on("request", command => {
    if (["POST", "PUT", "DELETE"].includes(command.method())) commands.push(command.url());
  });
  const disclosure = await openAgentExecutionDetails(page);
  await expect(details).toHaveAttribute("open", "");
  await expect(details.getByText("GET_STREAM", { exact: true })).toBeVisible();
  await disclosure.click();
  await expect(details).not.toHaveAttribute("open");
  await openAgentExecutionDetails(page);
  await expect(composer).toHaveValue("Keep this test task while inspecting execution.");
  expect(commands).toEqual([]);
});

for (const approved of [false, true]) test(`Preview ${approved ? "approval" : "denial"} resumes a real native write with the same tool identity`, async ({ page, request }) => {
  // DT-NATIVE-APPROVAL: P1 a controlled model requests one real native write,
  // always_ask -> no output before the decision; P2 Allow -> one successful
  // correlated tool result and exact governed File bytes; P3 Deny -> error
  // result and no File. The actual SDK/HTTP/permission/runtime/File owners run;
  // this is controlled inference, not a real-provider intelligence claim.
  // P4 SDK preview text can precede durable history projection. Completion
  // requires the original GET to observe exactly one correlated tool result;
  // polling that read never retries the approval, creates a Session, or accepts
  // a preview frame as a committed result.
  // P5 once the new preview accepts text after its initial observation, the
  // first Enter must submit that text and reach the same approval.
  const directory = new SyntheticModelDirectory(parsed => {
    const result = (parsed.messages ?? []).flatMap((message: any) => Array.isArray(message.content) ? message.content : [])
      .some((part: any) => part.type === "tool_result");
    return result ? { text: "The original tool decision has settled." }
      : { tool: { id: "native-preview-write", name: "write", input: { file_path: "/mnt/session/outputs/approval-note.txt", content: "NATIVE-PREVIEW-APPROVAL" } } };
  });
  await directory.start();
  try {
    const id = `native-approval-${Date.now()}`;
    const model = `${id}-model`;
    await directory.configure(request, model);
    const path = await workspaceApiPath(request, `/v1/config/agents/${id}`);
    const created = await request.put(path, { data: { id, name: "Native approval test", model: { id: model },
      system: "Request one test note write, then report the decision.", plugins: [], plugin_config: {},
      tools: [{ type: "agent_toolset_20260401", configs: [{ name: "write", type: "write", enabled: true, permission_policy: { type: "always_ask" } }], default_config: { enabled: false, permission_policy: { type: "always_ask" } } }] } });
    expect(created.ok(), await created.text()).toBe(true);
    await page.goto(`/w/default/agents/${id}?view=test`);
    const admitted = page.waitForRequest(command => command.method() === "POST" && isApiRequest(command.url(), "/v1/application-access-tokens"));
    await page.getByRole("button", { name: "Start preview", exact: true }).click();
    const sessionId = (await admitted).postDataJSON().thread_bindings[0].managed_session_id;
    const panel = page.locator('.agent-preview-conversation:not([hidden])');
    const input = panel.getByRole("textbox", { name: "Message to agent", exact: true });
    await input.fill("Prepare the reviewed test note.");
    await expect(input).toHaveValue("Prepare the reviewed test note.");
    await input.press("Enter");
    await expect(panel.getByRole("button", { name: "Allow", exact: true })).toBeVisible({ timeout: 30_000 });
    const files = async () => {
      const response = await request.get(await workspaceApiPath(request, `/v1/files?scope_id=${encodeURIComponent(sessionId)}`), { headers: FILES_HEADERS });
      expect(response.ok(), await response.text()).toBe(true);
      return (await response.json()).data as Array<{ id: string; filename: string }>;
    };
    expect((await files()).some(file => file.filename === "approval-note.txt")).toBe(false);
    await panel.getByRole("button", { name: approved ? "Allow" : "Deny", exact: true }).click();
    await expect(panel).toContainText("The original tool decision has settled.", { timeout: 30_000 });
    let uses: any[] = [], results: any[] = [];
    await expect.poll(async () => {
      const events = await request.get(await workspaceApiPath(request, `/v1/sessions/${sessionId}/events`), { headers: MANAGED_HEADERS });
      expect(events.ok(), await events.text()).toBe(true);
      const rows = (await events.json()).data;
      uses = rows.filter((event: any) => event.type === "agent.tool_use" && event.name === "write");
      results = rows.filter((event: any) => event.type === "agent.tool_result" && event.tool_use_id === uses[0]?.id);
      return { uses: uses.length, results: results.length };
    }).toEqual({ uses: 1, results: 1 });
    expect(Boolean(results[0].is_error)).toBe(!approved);
    if (approved) {
      await expect.poll(async () => (await files()).filter(file => file.filename === "approval-note.txt").length).toBe(1);
      const file = (await files()).find(file => file.filename === "approval-note.txt")!;
      const content = await request.get(await workspaceApiPath(request, `/v1/files/${file.id}/content`), { headers: FILES_HEADERS });
      expect(content.ok()).toBe(true); expect(await content.text()).toBe("NATIVE-PREVIEW-APPROVAL");
    } else expect((await files()).some(file => file.filename === "approval-note.txt")).toBe(false);
  } finally { await directory.stop(); }
});

for (const exactSource of [false, true]) test(`published tests execute the selected immutable version and keep unsaved Draft edits${exactSource ? " with an exact Catalog source" : ""}`, async ({ page, request }) => {
  // DT-PT: C1 two published versions + later saved/unsaved Draft -> selection
  // is history, not current Draft generation; C2 explicit v1 + start -> exact
  // backend Session v1/system; C3 target/mode navigation -> preserve the old
  // conversation and dirty inputs; C4 no implicit config/publish writes;
  // C5 the same admitted conversation owner focuses the published task input.
  // C6 a published Catalog endpoint target projects on the Managed wire API
  // from its frozen publication (ManagedProjectionPolicy::RequiresPublication)
  // with an explicit canonical `;endpoint=` reference, while configuration
  // history retains its full authored selection; neither publication testing
  // nor comparison may strip the endpoint to make it fit.
  const { id, path, v1, v2, selection } = await fixture(request, exactSource);
  if (exactSource) {
    const history = await request.get(`${path}/versions?limit=1`);
    expect(history.ok(), await history.text()).toBe(true);
    expect((await history.json()).data[0].model).toEqual(selection);
    const managed = await request.get(await workspaceApiPath(request, `/v1/agents/${id}/versions`), { headers: MANAGED_HEADERS });
    expect(managed.ok(), await managed.text()).toBe(true);
    const managedVersions = await managed.json();
    expect(managedVersions.data.length).toBeGreaterThanOrEqual(2);
    const projectedModel = managedVersions.data[0].model;
    const projectedId = typeof projectedModel === "string" ? projectedModel : projectedModel?.id;
    expect(projectedId).toContain(";endpoint=");
  }
  let authoringWrites = 0;
  page.on("request", (command) => { if (["PUT", "POST"].includes(command.method())
    && (isApiRequest(command.url(), `/v1/config/agents/${id}`) || isApiRequest(command.url(), `/v1/config/agents/${id}/publish`))) authoringWrites += 1; });
  const panel = await openTests(page, id);
  const targets = panel.getByRole("group", { name: "Agent test targets" });
  await targets.getByRole("button", { name: "Published version", exact: true }).click();
  const versions = panel.getByRole("combobox", { name: "Published version", exact: true });
  await expect(versions).toHaveValue(String(v2));
  await versions.selectOption(String(v1));
  const created = page.waitForResponse((response) => response.request().method() === "POST" && isApiRequest(response.url(), "/v1/sessions"));
  await panel.getByRole("button", { name: "Start published test" }).click();
  const response = await created; expect(response.ok(), await response.text()).toBe(true);
  const session = await response.json();
  expect(session.agent.id).toBe(id); expect(session.agent.version).toBe(v1);
  expect(session.agent.system).toBe("Published first rules.");
  await expect(panel.getByRole("log", { name: "Published test conversation" })).toBeVisible();
  await expect(panel.getByRole("textbox", { name: "Message to agent" })).toBeFocused();
  await panel.getByPlaceholder("Give this Agent a concrete task…").fill("Kept published prompt.");
  await targets.getByRole("button", { name: "Try the draft", exact: true }).click();
  await expect(panel.getByRole("button", { name: "Start preview", exact: true })).toBeVisible();
  await targets.getByRole("button", { name: "Published version", exact: true }).click();
  await expect(panel.getByPlaceholder("Give this Agent a concrete task…")).toHaveValue("Kept published prompt.");
  await openAgentConfiguration(page);
  await expect(page.getByLabel("System instructions", { exact: true })).toHaveValue("Unsaved candidate rules.");
  expect((await (await request.get(path)).json()).system).toBe("Saved unpublished rules.");
  if (exactSource) expect((await (await request.get(path)).json()).model).toEqual(selection);
  expect(authoringWrites).toBe(0);
});

test("paired comparison runs the same task with exact version receipts and survives response loss", async ({ page, request }, testInfo) => {
  // DT-CMP: D1 fixed task + Environment + exact publication -> real two-Session
  // execution and identical initial event batches; D2 published create commits
  // but its response is lost -> Draft receipt stays; D3 retry -> original
  // idempotency payload, same published Session, no Draft re-execution;
  // D4 presentation/locale changes -> same results/task and zero authoring writes.
  const { id, path, v2 } = await fixture(request);
  const panel = await openTests(page, id);
  await panel.getByRole("group", { name: "Agent test targets" }).getByRole("button", { name: "Compare versions" }).click();
  const task = "Compare this identical order review task.";
  await panel.getByRole("textbox", { name: "Comparison task" }).fill(task);
  await expect(panel.getByRole("button", { name: "Run comparison" })).toBeDisabled();
  await panel.getByRole("checkbox", { name: /two real Runs/ }).check();
  const creates: Array<{ body: any; key: string | undefined }> = [];
  let lost = true;
  let acceptedPublicationId = "";
  await page.route((url) => isApiRequest(url.href, "/v1/sessions"), async (route) => {
    if (route.request().method() !== "POST") return route.continue();
    const body = route.request().postDataJSON();
    creates.push({ body, key: route.request().headers()["idempotency-key"] });
    const response = await route.fetch();
    expect(response.ok(), await response.text()).toBe(true);
    if (typeof body.agent === "object" && body.agent.id === id && lost) {
      acceptedPublicationId = (await response.json()).id; lost = false;
      await route.abort("failed"); return;
    }
    await route.fulfill({ response });
  });
  await panel.getByRole("button", { name: "Run comparison" }).click();
  const draft = panel.getByRole("region", { name: "Draft comparison result" });
  await expect(draft.getByRole("link", { name: "Open full Session" })).toBeVisible();
  await expect(panel.getByText(/One setup request failed/)).toBeVisible();
  const retry = panel.getByRole("button", { name: "Retry original comparison setup" });
  await expect(retry).toBeEnabled();
  await retry.click();
  const published = panel.getByRole("region", { name: "Published comparison result" });
  await expect(published.getByRole("link", { name: "Open full Session" })).toHaveAttribute("href", new RegExp(`${acceptedPublicationId}$`));
  const draftCalls = creates.filter(({ body }) => typeof body.agent === "string");
  const pubCalls = creates.filter(({ body }) => typeof body.agent === "object");
  expect(draftCalls).toHaveLength(1); expect(pubCalls).toHaveLength(2);
  expect(pubCalls[0].body.agent).toEqual({ id, type: "agent", version: v2 });
  expect(pubCalls[0].key).toBe(pubCalls[1].key); expect(pubCalls[0].body).toEqual(pubCalls[1].body);
  expect(draftCalls[0].body.environment_id).toBe(pubCalls[0].body.environment_id);
  expect(draftCalls[0].body.initial_events).toEqual(pubCalls[0].body.initial_events);
  const draftId = (await draft.getByRole("link", { name: "Open full Session" }).getAttribute("href"))!.split("/").at(-1)!;
  const readDraft = await request.get(await workspaceApiPath(request, `/v1/sessions/${draftId}`), { headers: MANAGED_HEADERS });
  expect(readDraft.ok(), await readDraft.text()).toBe(true);
  const draftSession = await readDraft.json();
  expect(draftSession.agent.system).toBe("Unsaved candidate rules.");
  for (const sessionId of [draftId, acceptedPublicationId]) {
    const events = await request.get(await workspaceApiPath(request, `/v1/sessions/${sessionId}/events`), { headers: MANAGED_HEADERS });
    expect(events.ok(), await events.text()).toBe(true);
    const data = (await events.json()).data as Array<{ type: string; content?: Array<{ text?: string }> }>;
    expect(data.filter((event) => event.type === "user.message").map((event) => event.content?.map(({ text }) => text).join(""))).toEqual([task]);
    await expect.poll(async () => (await (await request.get(await workspaceApiPath(request, `/v1/sessions/${sessionId}/events`), { headers: MANAGED_HEADERS })).json()).data
      .some((event: { type: string }) => event.type === "agent.message")).toBe(true);
  }
  await page.setViewportSize({ width: 390, height: 844 });
  await openConsolePreferences(page);
  await page.getByRole("combobox", { name: "Language", exact: true }).selectOption("ar");
  await expect(page.locator("html")).toHaveAttribute("dir", "rtl");
  await expect(page.getByRole("textbox", { name: "مهمة المقارنة", exact: true })).toHaveValue(task);
  expect(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth)).toBe(true);
  const a11y = await new AxeBuilder({ page }).withTags(["wcag2a", "wcag2aa", "wcag21a", "wcag21aa"]).analyze();
  expect(a11y.violations.filter(({ impact }) => impact === "serious" || impact === "critical")).toEqual([]);
  expect((await (await request.get(path)).json()).system).toBe("Saved unpublished rules.");
  expect(creates).toHaveLength(3);
  await page.screenshot({ path: testInfo.outputPath("comparison-mobile-rtl.png"), fullPage: true });
});

test("history cursor and token failure retain exact published test identity", async ({ page, request }) => {
  // H1 the config endpoint guarantees newest-first pages -> loading older
  // history cannot replace the current selection; H2 Session ACK + token failure -> keep
  // prepared receipt; H3 retry -> same Session, no second create; H4 token is
  // narrow/bound to that exact Session, not a service/Workspace bearer.
  const { id, v1, v2 } = await fixture(request);
  await page.route((url) => isApiRequest(url.href, `/v1/config/agents/${id}/versions`), async (route) => {
    const response = await route.fetch();
    const body = await response.json();
    if (!new URL(route.request().url()).searchParams.has("page")) return route.fulfill({ json: { data: body.data.filter((row: { version: number }) => row.version === v2), next_page: String(v2) } });
    return route.fulfill({ response });
  });
  const panel = await openTests(page, id);
  await panel.getByRole("group", { name: "Agent test targets" }).getByRole("button", { name: "Published version", exact: true }).click();
  await expect(panel.getByRole("combobox", { name: "Published version", exact: true })).toHaveValue(String(v2));
  await panel.getByRole("button", { name: "Load more versions" }).click();
  let creates = 0;
  page.on("request", (command) => { if (command.method() === "POST" && isApiRequest(command.url(), "/v1/sessions")) creates += 1; });
  let first = true;
  const tokenBodies: Array<{ operations: string[]; protocols: string[]; thread_bindings: Array<{ managed_session_id: string }> }> = [];
  await page.route((url) => isApiRequest(url.href, "/v1/application-access-tokens"), async (route) => {
    tokenBodies.push(route.request().postDataJSON());
    if (first) { first = false; return route.fulfill({ status: 503, json: { error: { type: "api_error", message: "Synthetic token service unavailable" } } }); }
    return route.continue();
  });
  await panel.getByRole("button", { name: "Start published test" }).click();
  await expect(panel.getByRole("alert").filter({ hasText: "Synthetic token service unavailable" })).toBeVisible();
  const prepared = await panel.getByRole("link", { name: "Open prepared Session" }).getAttribute("href");
  await panel.getByRole("button", { name: "Start published test" }).click();
  await expect(panel.getByRole("log", { name: "Published test conversation" })).toBeVisible();
  expect(creates).toBe(1);
  expect(tokenBodies).toHaveLength(2); expect(tokenBodies[0]).toEqual(tokenBodies[1]);
  expect(tokenBodies[1].operations).toEqual(["thread.run", "thread.messages.read"]);
  expect(tokenBodies[1].protocols).toEqual(["ai-sdk", "ag-ui"]);
  expect(prepared).toContain(tokenBodies[1].thread_bindings[0].managed_session_id);
});

test("published create acknowledgement loss keeps one identity across a locale change", async ({ page, request }) => {
  // P1 create committed but response lost -> original body/key retained;
  // P2 only locale changes -> title is frozen, not a new business operation;
  // P3 retry ACK -> same real Session and exact publication, no duplicate.
  const { id, v2 } = await fixture(request);
  const panel = await openTests(page, id);
  await panel.getByRole("group", { name: "Agent test targets" }).getByRole("button", { name: "Published version", exact: true }).click();
  const calls: Array<{ body: unknown; key: string; id: string }> = [];
  await page.route((url) => isApiRequest(url.href, "/v1/sessions"), async (route) => {
    if (route.request().method() !== "POST") return route.continue();
    const response = await route.fetch();
    expect(response.ok(), await response.text()).toBe(true);
    calls.push({ body: route.request().postDataJSON(), key: route.request().headers()["idempotency-key"], id: (await response.json()).id });
    if (calls.length === 1) return route.abort("failed");
    await route.fulfill({ response });
  });
  await panel.getByRole("button", { name: "Start published test" }).click();
  await expect(panel.getByRole("alert")).toBeVisible();
  await openConsolePreferences(page);
  await page.getByRole("combobox", { name: "Language", exact: true }).selectOption("ja");
  await page.getByRole("dialog", { name: "試行", exact: true }).getByRole("button", { name: "公開済みバージョンのテストを開始" }).click();
  await expect(page.getByRole("log", { name: "公開済みバージョンのテスト会話" })).toBeVisible();
  expect(calls).toHaveLength(2);
  expect(calls[0]).toEqual(calls[1]);
  expect(calls[1].body).toMatchObject({ agent: { id, type: "agent", version: v2 } });
});
