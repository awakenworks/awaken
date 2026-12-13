import { expect, test, type APIRequestContext, type Page } from "@playwright/test";
import { MANAGED_HEADERS } from "./betas";
import { DEFAULT_ENVIRONMENT_ID } from "../src/lib/api/client";
import { typedAgentTools } from "../test-support/agent-tools.mjs";
import { uploadConversationFile } from "./journeys/session-file.mjs";
import { SyntheticModelDirectory } from "./synthetic-model";
import { isApiRequest, logicalApiPath, workspaceApiPath } from "./workspace";

const models = new SyntheticModelDirectory();
const readonlyProfile = Boolean(process.env.SESSION_ENVIRONMENT_TIER && process.env.SESSION_ENVIRONMENT_TIER !== "local");
const ownedSessions: string[] = [];
test.beforeAll(async () => { await models.start(); });
test.afterAll(async () => { await models.stop(); });
test.afterEach(async ({ request }) => {
  // DT-CLEANUP: unused Preparing and completed Sessions both use the original
  // delete lifecycle owner. Archive is idle-only and cannot close an unused
  // preparation. Assert the owner's exact receipt, never infer from a 404.
  for (const id of ownedSessions.splice(0)) {
    const deleted = await request.delete(await workspaceApiPath(request, `/v1/sessions/${id}`), { headers: MANAGED_HEADERS });
    expect(deleted.ok(), await deleted.text()).toBe(true);
    expect(await deleted.json()).toEqual({ id, type: "session_deleted" });
  }
});

async function emptySession(request: APIRequestContext, readFiles = false, title?: string) {
  const id = `input-review-${Date.now()}`;
  const model = `inputs-${Date.now()}`;
  await models.configure(request, model, await workspaceApiPath(request, "/v1/config"));
  const configured = await request.put(await workspaceApiPath(request, `/v1/config/agents/${id}`), { data: {
    id, model: { id: model }, name: "Input reviewer", system: "Read the supplied file when asked.", tools: readFiles ? typedAgentTools(["read"]) : [], plugins: [], plugin_config: {}, context_policy: { kind: "keep_all" }, max_steps: 4,
  } });
  expect(configured.ok(), await configured.text()).toBe(true);
  const published = await request.post(await workspaceApiPath(request, `/v1/config/agents/${id}/publish`));
  expect(published.ok(), await published.text()).toBe(true);
  // DT-ENV: C1 published Agent + C2 server-seeded default Environment admit
  // this Session (E1); a missing default must fail the API assertion below
  // (E2). Use the same selection identity as the production UI.
  const created = await request.post(await workspaceApiPath(request, "/v1/sessions"), { headers: MANAGED_HEADERS, data: { agent: id, environment_id: DEFAULT_ENVIRONMENT_ID, ...(title ? { title } : {}) } });
  expect(created.ok(), await created.text()).toBe(true);
  const session = await created.json() as { id: string };
  ownedSessions.push(session.id);
  return { agent: id, model, session };
}

async function openConversationReferences(page: Page) {
  await page.getByRole("button", { name: "Add to conversation", exact: true }).click();
  await page.getByRole("menuitem", { name: "Reference a conversation", exact: true }).click();
  return page.getByRole("dialog", { name: "Reference a conversation", exact: true });
}

test("conversation uploads a visible checklist, preserves its draft and reloads the real filename", async ({ page, request }) => {
  // DT-UI R1: empty Session + selected local text -> an explicit content preview before sending;
  // accepted File+binding + applied revision -> ready. Reload -> original File
  // name from the catalog, same binding, no Agent-default mutation, no Run.
  const { agent, session } = await emptySession(request);
  await page.goto(`/w/default/sessions/${session.id}`);
  const composer = page.getByLabel("Message to agent", { exact: true });
  await composer.fill("Can we release? Check this checklist.");
  const uploaded = await uploadConversationFile({ page, expect, name: "release-checklist.txt", content: "Console: PASS\nExport: FAIL INV-204",
    onPreview: async (selected: import("@playwright/test").Locator) => {
      await expect(selected).toContainText("Export: FAIL INV-204");
      // DT-INSPECT current association -> exact mount/binding remains in
      // details. A historical message preview intentionally does not replace
      // its captured File identity with today's mutable association.
      const preview = page.getByRole("dialog", { name: "release-checklist.txt", exact: true });
      await preview.getByText("Details", { exact: true }).click();
      await expect(preview).toContainText("/mnt/files/release-checklist.txt");
    },
  });
  // DT-PREVIEW: uploaded input remains non-downloadable on the standard
  // SDK path; the bounded Console read uses original Workspace/File authority.
  const publicContent = await request.get(await workspaceApiPath(request, `/v1/files/${uploaded.id}/content`), { headers: { "anthropic-beta": "files-api-2025-04-14" } });
  expect(publicContent.status()).toBe(400);
  const foreign = await request.get(`/v1/workspaces/foreign-preview-workspace/awaken/files/${uploaded.id}/preview`);
  expect([403, 404]).toContain(foreign.status());
  await expect(composer).toHaveValue("Can we release? Check this checklist.");
  await expect(page.getByRole("region", { name: "Conversation inputs" }).getByText("release-checklist.txt", { exact: true })).toBeVisible();
  const resources = await request.get(await workspaceApiPath(request, `/v1/sessions/${session.id}/resources`), { headers: MANAGED_HEADERS });
  const original = (await resources.json()).data;
  expect(original).toHaveLength(1);
  await page.reload();
  await expect(page.getByLabel("Message to agent", { exact: true })).toHaveValue("Can we release? Check this checklist.");
  await expect(page.getByRole("region", { name: "Conversation inputs" }).getByText("release-checklist.txt", { exact: true })).toBeVisible();
  const reread = await request.get(await workspaceApiPath(request, `/v1/sessions/${session.id}/resources`), { headers: MANAGED_HEADERS });
  expect((await reread.json()).data).toEqual(original);
  const defaults = await request.get(await workspaceApiPath(request, `/v1/config/agents/${agent}/resources`));
  expect(defaults.status()).toBe(404);
  expect((await defaults.json()).code).toBe("not_found");
  const events = await request.get(await workspaceApiPath(request, `/v1/sessions/${session.id}/events`), { headers: MANAGED_HEADERS });
  expect((await events.json()).data.some((event: { type: string }) => event.type === "user.message")).toBe(false);
});

test("a lost attach response observes the accepted original File without another upload", async ({ page, request }) => {
  // DT-UI R2: real backend commits attach, network response is lost -> GET the
  // exact File/path, close as accepted; one upload and one durable binding.
  const { session } = await emptySession(request);
  let uploads = 0;
  page.on("request", (request) => { if (request.method() === "POST" && logicalApiPath(request.url()) === "/v1/files") uploads++; });
  await page.route(`**/sessions/${session.id}/resources`, async (route) => {
    if (route.request().method() !== "POST") return route.continue();
    const response = await route.fetch(); expect(response.ok()).toBe(true);
    await route.abort("connectionreset");
  });
  await page.goto(`/w/default/sessions/${session.id}`);
  await uploadConversationFile({ page, expect, name: "receipt.txt", content: "retained" });
  expect(uploads).toBe(1);
  const resources = await request.get(await workspaceApiPath(request, `/v1/sessions/${session.id}/resources`), { headers: MANAGED_HEADERS });
  expect((await resources.json()).data).toHaveLength(1);
});

test("configuration inspection retains the published Session after its Agent draft changes", async ({ page, request }, testInfo) => {
  // DT-UI R3: Session pinned to publication1 + later draft2 -> original
  // Environment and max_steps=4 remain visible through the real read route.
  // Inspecting and reloading dispatch no user turn and cannot replace the pin.
  const { agent, session } = await emptySession(request);
  const path = await workspaceApiPath(request, `/v1/awaken/sessions/${session.id}/execution-evidence?include_inspection=true`);
  const originalResponse = await request.get(path);
  expect(originalResponse.ok(), await originalResponse.text()).toBe(true);
  const original = await originalResponse.json();
  expect(original.configuration.publication.max_steps).toBe(4);
  const draftPath = await workspaceApiPath(request, `/v1/config/agents/${agent}`);
  const draft = await (await request.get(draftPath)).json();
  const edited = await request.put(draftPath, { data: { generation: draft.generation, model: draft.model, name: draft.name, system: draft.system, tools: draft.tools, plugins: [], plugin_config: {}, context_policy: { kind: "keep_all" }, max_steps: 99 } });
  expect(edited.ok(), await edited.text()).toBe(true);
  await page.goto(`/w/default/sessions/${session.id}?view=configuration`);
  const details = page.getByRole("region", { name: "Execution details", exact: true });
  await details.getByText("Frozen Environment", { exact: true }).click();
  await expect(details).toContainText(original.configuration.environment.environment_id);
  await details.getByText("Step & delegation limits", { exact: true }).click();
  await expect(details).toContainText('"max_steps": 4');
  await expect(details).not.toContainText('"max_steps": 99');
  await expect(details).toContainText("No committed Runs yet.");
  const reread = await (await request.get(path)).json();
  expect(reread.configuration).toEqual(original.configuration);
  expect(reread.runs).toEqual([]);
  await page.screenshot({ path: testInfo.outputPath("original-session-configuration.png"), fullPage: true });
});

for (const withFile of [false, true]) test(withFile
  ? "a readonly File is prepared by the original Run before model inspection"
  : "an executed model attempt is inspected from its original committed Run", async ({ page, request }, testInfo) => {
  test.setTimeout(90_000);
  test.skip(withFile && !readonlyProfile,
    "Physical readonly-file acceptance requires an enforcing Namespace or container profile; Local/Workdir cannot qualify it.");
  // DT-UI R4: selected inputs may still await lazy preparation; canonical
  // Session/Event admission must allow the first Send to enter preparation.
  // One browser-submitted request -> one real runtime Run against
  // the controlled HTTP model fixture. Read the committed model journal and
  // inspect that exact Run/model/backend; polling only reads and never resends.
  // This proves runtime-to-browser projection, not external model quality.
  // DT-PROFILE: model-only executes on the portable default; readonly File
  // execution must use an enforcing substrate. The required Namespace run
  // executes both cases, with zero skips and the same preparation authority.
  const { model, session } = await emptySession(request, withFile);
  await page.goto(`/w/default/sessions/${session.id}`);
  if (withFile) await uploadConversationFile({ page, expect, name: "run-input.txt", content: "Acknowledge this selected input." });
  await page.getByLabel("Message to agent", { exact: true }).fill("Return a short acknowledgement.");
  await page.getByRole("button", { name: "Send", exact: true }).click();
  const path = await workspaceApiPath(request, `/v1/awaken/sessions/${session.id}/execution-evidence?include_inspection=true`);
  const selected = await request.get(path);
  expect(selected.ok(), await selected.text()).toBe(true);
  const selectedBackend = (await selected.json()).backend_ref;
  expect(selectedBackend).toBeTruthy();
  let evidence: { runs: Array<{ run_id: string; model_operations: Array<{ model: string; backend: string; phase: string }>; model_requests: Array<{ is_error: boolean }> }> };
  try { await expect.poll(async () => {
    const response = await request.get(path);
    if (!response.ok()) return [];
    evidence = await response.json();
    if (!evidence!.runs.some(run => run.model_requests.some(completion => !completion.is_error))) return [];
    return evidence!.runs.flatMap(run => run.model_operations ?? []).filter(operation => operation.phase === "returned").map(operation => [operation.model, operation.backend]);
  }, { timeout: 45_000 }).toEqual([[model, selectedBackend]]); }
  catch (error) {
    await testInfo.attach("original-execution-evidence.json", { body: JSON.stringify(evidence!), contentType: "application/json" });
    const events = await request.get(await workspaceApiPath(request, `/v1/sessions/${session.id}/events`), { headers: MANAGED_HEADERS });
    await testInfo.attach("original-session-events.json", { body: await events.body(), contentType: "application/json" });
    const fleet = await request.get("/v1/workers/readiness");
    await testInfo.attach("original-worker-readiness.json", { body: await fleet.body(), contentType: "application/json" });
    throw error;
  }
  expect(evidence!.runs).toHaveLength(1);
  const inputs = await request.get(await workspaceApiPath(request, `/v1/awaken/sessions/${session.id}/resources`));
  const applied = await inputs.json();
  expect(applied.phase).toBe("active");
  expect(applied.applied_revision).toBe(applied.desired_revision);
  expect(applied.resources).toHaveLength(withFile ? 1 : 0);
  await page.goto(`/w/default/sessions/${session.id}?view=configuration`);
  const details = page.getByRole("region", { name: "Execution details", exact: true });
  await details.getByText(evidence!.runs[0]!.run_id, { exact: true }).click();
  await expect(details).toContainText("Returned");
  await expect(details).toContainText(model);
  await expect(details).toContainText("complete provider request is not available");
  await page.screenshot({ path: testInfo.outputPath("original-run-model-attempt.png"), fullPage: true });
});


test("the composer plus, drop and paste share one multi-file path without sending or changing the draft", async ({ page, request }, testInfo) => {
  // DT-ADD C1 plus picker multi-select/C2 drop/C3 file paste -> the SAME
  // upload+item binding path, one File each. C4 unchanged multiline draft ->
  // retained; no submit -> zero user events/default changes. Mobile menu must
  // remain reachable and fit. Binary uploads do not claim model format support.
  const { session } = await emptySession(request);
  let browserUploads = 0;
  page.on("request", request => { if (request.method() === "POST" && logicalApiPath(request.url()) === "/v1/files") browserUploads++; });
  await page.goto(`/w/default/sessions/${session.id}`);
  const composer = page.getByLabel("Message to agent", { exact: true });
  const draft = "Prepare a customer workshop.\nKeep my exact text.\n";
  await composer.fill(draft);
  await page.getByRole("button", { name: "Add to conversation", exact: true }).click();
  const chooser = page.waitForEvent("filechooser");
  await page.getByRole("menuitem", { name: "Upload files", exact: true }).click();
  await (await chooser).setFiles(["first", "second"].map(name => ({ name: `${name}.txt`, mimeType: "text/plain", buffer: Buffer.from(name) })));
  const inputs = page.getByRole("region", { name: "Conversation inputs" });
  for (const name of ["first.txt", "second.txt"]) await expect(inputs.getByText(name, { exact: true })).toBeVisible();
  for (const [event, name] of [["drop", "dropped.txt"], ["paste", "pasted.txt"]] as const) {
    await page.evaluate(({ event, name }) => {
      const data = new DataTransfer(); data.items.add(new File([name], name, { type: "text/plain" }));
      const target = document.querySelector('textarea[aria-label="Message to agent"]')!;
      if (event === "drop") target.dispatchEvent(new DragEvent("drop", { bubbles: true, cancelable: true, dataTransfer: data }));
      else {
        // Gecko intentionally drops clipboardData passed to an untrusted
        // ClipboardEvent constructor. Supply the standard event payload
        // explicitly: this tests the handler + real upload, not OS clipboard.
        const paste = new ClipboardEvent("paste", { bubbles: true, cancelable: true });
        Object.defineProperty(paste, "clipboardData", { value: data });
        target.dispatchEvent(paste);
      }
    }, { event, name });
    await expect(inputs.getByText(name, { exact: true })).toBeVisible();
  }
  await expect(composer).toHaveValue(draft);
  await expect.poll(async () => (await (await request.get(await workspaceApiPath(request, `/v1/sessions/${session.id}/resources`), { headers: MANAGED_HEADERS })).json()).data.length).toBe(4);
  // DT-PASTE-COLLISION: two ordinary clipboard images share image.png but
  // have distinct File identities. Preserve both mount paths; preview actual
  // raster bytes through the same bounded File owner, without a model turn.
  for (let image = 0; image < 2; image++) {
    await page.evaluate(() => {
      const bytes = Uint8Array.from(atob("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGMQicr7DwADPgHcOcymiAAAAABJRU5ErkJggg=="), char => char.charCodeAt(0));
      const data = new DataTransfer(); data.items.add(new File([bytes], "image.png", { type: "image/png" }));
      const event = new ClipboardEvent("paste", { bubbles: true, cancelable: true });
      Object.defineProperty(event, "clipboardData", { value: data });
      document.querySelector('textarea[aria-label="Message to agent"]')!.dispatchEvent(event);
    });
  }
  await expect.poll(async () => (await (await request.get(await workspaceApiPath(request, `/v1/sessions/${session.id}/resources`), { headers: MANAGED_HEADERS })).json()).data.length).toBe(6);
  const bound = (await (await request.get(await workspaceApiPath(request, `/v1/sessions/${session.id}/resources`), { headers: MANAGED_HEADERS })).json()).data;
  expect(new Set(bound.map((resource: { mount_path: string }) => resource.mount_path)).size).toBe(6);
  await inputs.getByRole("button", { name: "image.png", exact: true }).first().click();
  const imagePreview = page.getByRole("dialog", { name: "image.png", exact: true });
  await expect(imagePreview.getByRole("img", { name: "image.png", exact: true })).toBeVisible();
  await expect.poll(() => imagePreview.getByRole("img").evaluate((image: HTMLImageElement) => image.naturalWidth)).toBe(1);
  await imagePreview.getByRole("button", { name: "Close", exact: true }).click();
  // DT-LIBRARY: existing Workspace inputs + explicit multi-selection ->
  // preserve both original File ids, zero new uploads. Unsupported inline
  // format -> readable boundary, zero preview-byte request or file mutation.
  const prefix = `library-${session.id.replace(/[^a-zA-Z0-9_-]/g, "-")}`;
  const libraryFiles: Array<{ id: string; filename: string }> = [];
  for (const [suffix, mimeType] of [["note.txt", "text/plain"], ["sample.bin", "application/octet-stream"]] as const) {
    const response = await request.post(await workspaceApiPath(request, "/v1/files"), { headers: { "anthropic-beta": "files-api-2025-04-14" }, multipart: { file: { name: `${prefix}-${suffix}`, mimeType, buffer: Buffer.from("existing original bytes") } } });
    expect(response.ok(), await response.text()).toBe(true); libraryFiles.push(await response.json());
  }
  const beforeLibrary = browserUploads;
  await page.getByRole("button", { name: "Add to conversation", exact: true }).click();
  await page.getByRole("menuitem", { name: "Choose existing files", exact: true }).click();
  const library = page.getByRole("dialog", { name: "Choose existing files", exact: true });
  await library.getByLabel("Search files", { exact: true }).fill(prefix);
  await expect(library.getByRole("checkbox")).toHaveCount(2);
  for (const checkbox of await library.getByRole("checkbox").all()) await checkbox.check();
  await library.getByRole("button", { name: "Add selected files", exact: true }).click();
  await expect(library).toBeHidden();
  await expect.poll(async () => {
    const response = await request.get(await workspaceApiPath(request, `/v1/sessions/${session.id}/resources`), { headers: MANAGED_HEADERS });
    return (await response.json()).data.filter((resource: { file_id: string }) => libraryFiles.some(file => file.id === resource.file_id)).length;
  }).toBe(2);
  expect(browserUploads).toBe(beforeLibrary);
  let binaryPreviews = 0; const binary = libraryFiles.find(file => file.filename.endsWith(".bin"))!;
  page.on("request", request => { if (isApiRequest(request.url(), `/v1/awaken/files/${binary.id}/preview`)) binaryPreviews++; });
  await inputs.getByRole("button", { name: binary.filename, exact: true }).click();
  const binaryPreview = page.getByRole("dialog", { name: binary.filename, exact: true });
  await expect(binaryPreview).toContainText("Inline preview is unavailable for this format. The original file is unchanged.");
  expect(binaryPreviews).toBe(0);
  await binaryPreview.getByRole("button", { name: "Close", exact: true }).click();
  await expect(composer).toHaveValue(draft);
  const events = await request.get(await workspaceApiPath(request, `/v1/sessions/${session.id}/events`), { headers: MANAGED_HEADERS });
  expect((await events.json()).data.filter((event: { type: string }) => event.type === "user.message")).toEqual([]);
  await page.setViewportSize({ width: 390, height: 844 });
  // DT-NARROW: three ordinary English tab labels fit this viewport. The
  // secondary usage action may wrap; it cannot steal width and clip Trace.
  const tabs = page.getByRole("navigation", { name: "Session views", exact: true });
  expect(await tabs.evaluate(element => element.scrollWidth <= element.clientWidth + 1)).toBe(true);
  await page.getByRole("button", { name: "Add to conversation", exact: true }).click();
  await expect(page.getByRole("menu")).toBeVisible();
  expect(await page.evaluate(() => document.documentElement.scrollWidth > innerWidth)).toBe(false);
  await page.screenshot({ path: testInfo.outputPath("composer-inputs-mobile.png"), fullPage: true });
});

test("a selected conversation snapshot is immutable and message attachments survive later detachment", async ({ page, request }, testInfo) => {
  test.setTimeout(120_000);
  // DT-REFERENCE C1 accessible same-Workspace committed source, C2 explicit
  // selected messages -> one immutable File; cancel -> zero uploads. C3 send
  // -> official File document + submitted reference in ORIGINAL user event.
  // C4 later detach/reload -> history retains exact File identity/content.
  // No copying of tools/reasoning; unit DT-QUOTE owns those negative partitions.
  // DT-QUOTE-NAME: an ordinary title with punctuation is retained verbatim
  // inside the snapshot/source link while its generated File name satisfies
  // the original Files API. Neither punctuation nor truncation loses content.
  const title = "Workshop: Sales / follow-up?";
  const source = await emptySession(request, false, title), target = await emptySession(request);
  const sourceMessage = "Thursday, 45 minutes. The audience is the sales team.";
  const posted = await request.post(await workspaceApiPath(request, `/v1/sessions/${source.session.id}/events`), { headers: MANAGED_HEADERS, data: { events: [{ type: "user.message", content: [{ type: "text", text: sourceMessage }] }] } });
  expect(posted.ok()).toBe(true);
  // S0 the existing source Run must really settle before the Local prefix can
  // finish and delete it. POST acceptance is not completion; no extra warmup
  // message or forced terminal receipt replaces the original Session owner.
  await expect.poll(async () => (await (await request.get(await workspaceApiPath(request, `/v1/sessions/${source.session.id}`), { headers: MANAGED_HEADERS })).json()).status, { timeout: 45_000 }).toBe("idle");
  await page.goto(`/w/default/sessions/${target.session.id}`);
  const composer = page.getByLabel("Message to agent", { exact: true });
  const draft = "Use the earlier discussion. What still needs confirming?";
  await composer.fill(draft);
  let uploads = 0;
  page.on("request", request => { if (request.method() === "POST" && logicalApiPath(request.url()) === "/v1/files") uploads++; });
  const openReference = async () => {
    const dialog = await openConversationReferences(page);
    await dialog.getByLabel("Source conversation", { exact: true }).selectOption(source.session.id);
    await dialog.getByRole("checkbox", { name: new RegExp("^You Thursday, 45 minutes") }).check();
    return dialog;
  };
  let dialog = await openReference();
  await dialog.getByRole("button", { name: "Cancel", exact: true }).click(); expect(uploads).toBe(0);
  dialog = await openReference();
  await dialog.getByRole("button", { name: "Add selected messages", exact: true }).click();
  await expect(dialog).toBeHidden();
  const inputs = page.getByRole("region", { name: "Conversation inputs" });
  await expect(inputs.locator(".session-inputs__item button").first()).toContainText("Conversation -");
  await expect(page.getByRole("button", { name: "Send", exact: true })).toBeEnabled();
  await expect(composer).toHaveValue(draft); expect(uploads).toBe(1);
  const resources = await request.get(await workspaceApiPath(request, `/v1/sessions/${target.session.id}/resources`), { headers: MANAGED_HEADERS });
  const original = (await resources.json()).data[0];
  const contentPath = await workspaceApiPath(request, `/v1/awaken/files/${original.file_id}/preview`);
  const originalBytes = await request.get(contentPath, { headers: { "anthropic-beta": "files-api-2025-04-14" } });
  expect(originalBytes.ok()).toBe(true); const snapshot = await originalBytes.text();
  expect(snapshot).toContain(sourceMessage); expect(snapshot).toContain(source.session.id);
  expect(snapshot).toContain(title);
  // DT-DRAFT R1 reload after association -> exact draft + explicit references
  // survive together. R2 a later turn without a new selection -> no repeated
  // File document; the original Session association remains available.
  await page.reload();
  await expect(composer).toHaveValue(draft);
  await expect(page.getByRole("button", { name: "Send", exact: true })).toBeEnabled();
  // DT-PROFILE S1 Local -> original immutable File/API/draft assertions above,
  // no physical readonly claim. S2 enforcing profile -> every original Send,
  // two-turn, detach/history and delete oracle below. The frontend gate selects
  // this SAME case under Namespace; Local cannot satisfy frozen readonly input.
  if (!readonlyProfile) return;
  await page.getByRole("button", { name: "Send", exact: true }).click();
  const submitted = page.locator('.message-attachments[aria-label="Submitted materials"]');
  await expect(submitted).toBeVisible({ timeout: 45_000 });
  await expect(composer).toHaveValue("");
  await expect(page.getByRole("button", { name: "Send", exact: true })).toBeDisabled();
  // Wait for settled canonical admission, without sending another message.
  await expect.poll(async () => (await (await request.get(await workspaceApiPath(request, `/v1/sessions/${target.session.id}`), { headers: MANAGED_HEADERS })).json()).status, { timeout: 45_000 }).toBe("idle");
  // DT-PROFILE S2: an idle aggregate without the original processed Event is
  // not a second-turn permit. Wait for both the exact input receipt and its
  // later idle Event, then require the browser's canonical admission to open.
  await expect.poll(async () => {
    const response = await request.get(await workspaceApiPath(request, `/v1/sessions/${target.session.id}/events`), { headers: MANAGED_HEADERS });
    const events = (await response.json()).data as Array<{ id: string; type: string; processed_at?: string | null }>;
    const input = events.findIndex((event) => event.type === "user.message");
    return input >= 0 && Boolean(events[input].processed_at)
      && events.slice(input + 1).some((event) => event.type === "session.status_idle");
  }, { timeout: 45_000, intervals: [1000, 5000, 10000] }).toBe(true);
  await composer.fill("Thanks. Keep this as a draft plan.");
  await expect(page.getByRole("button", { name: "Send", exact: true })).toBeEnabled({ timeout: 45_000 });
  await page.getByRole("button", { name: "Send", exact: true }).click();
  await expect.poll(async () => {
    const response = await request.get(await workspaceApiPath(request, `/v1/sessions/${target.session.id}/events`), { headers: MANAGED_HEADERS });
    return (await response.json()).data.filter((event: { type: string }) => event.type === "user.message").length;
  }, { timeout: 45_000 }).toBe(2);
  await expect.poll(async () => (await (await request.get(await workspaceApiPath(request, `/v1/sessions/${target.session.id}`), { headers: MANAGED_HEADERS })).json()).status, { timeout: 45_000 }).toBe("idle");
  await inputs.getByRole("button", { name: /^Remove from conversation:/ }).click();
  await expect(inputs.locator(".session-inputs__item")).toHaveCount(0);
  await page.reload(); await expect(submitted).toBeVisible();
  const events = await request.get(await workspaceApiPath(request, `/v1/sessions/${target.session.id}/events`), { headers: MANAGED_HEADERS });
  const users = (await events.json()).data.filter((event: { type: string }) => event.type === "user.message");
  const user = users[0];
  expect(users[1].content).toEqual([{ type: "text", text: "Thanks. Keep this as a draft plan." }]);
  expect(user.content[0]).toEqual({ type: "text", text: draft });
  expect(user.content).toContainEqual(expect.objectContaining({ type: "document", source: { type: "file", file_id: original.file_id } }));
  expect(await (await request.get(contentPath, { headers: { "anthropic-beta": "files-api-2025-04-14" } })).text()).toBe(snapshot);
  await submitted.getByRole("button").first().click();
  await expect(page.getByRole("link", { name: /Open source conversation/ })).toHaveAttribute("href", `/w/default/sessions/${encodeURIComponent(source.session.id)}`);
  await page.screenshot({ path: testInfo.outputPath("original-message-reference.png"), fullPage: true });
});


test("an ambiguous upload retains its exact replay identity and the original draft", async ({ page, request }) => {
  // DT-UNKNOWN C1 upload response lost after File creation -> uncertain card,
  // no attach/automatic replay; C2 original draft stays; C3 explicit check
  // replays the SAME idempotent File upload, retrieves the original File id
  // and binds it once. It never allocates or deletes a possible replacement.
  const { session } = await emptySession(request);
  let uploads = 0; const keys: string[] = []; const ids: string[] = [];
  await page.route(/\/v1(?:\/workspaces\/[^/]+)?\/files$/, async route => {
    if (route.request().method() !== "POST") return route.continue();
    uploads++; keys.push(route.request().headers()["idempotency-key"]!);
    const result = await route.fetch(); expect(result.ok()).toBe(true); ids.push((await result.json()).id);
    if (uploads === 1) await route.abort("connectionreset"); else await route.fulfill({ response: result });
  });
  await page.goto(`/w/default/sessions/${session.id}`);
  const input = page.getByLabel("Message to agent", { exact: true }); await input.fill("Keep this original request.");
  await page.getByRole("button", { name: "Add to conversation", exact: true }).click();
  const chooser = page.waitForEvent("filechooser"); await page.getByRole("menuitem", { name: "Upload files", exact: true }).click();
  await (await chooser).setFiles({ name: "ambiguous.txt", mimeType: "text/plain", buffer: Buffer.from("possible original upload") });
  const inputs = page.getByRole("region", { name: "Conversation inputs" });
  await expect(inputs).toContainText("The upload result is unconfirmed.");
  await expect(inputs.getByRole("button", { name: "Try again", exact: true })).toHaveCount(0);
  await expect(input).toHaveValue("Keep this original request."); expect(uploads).toBe(1);
  await expect(page.getByRole("button", { name: "Send", exact: true })).toBeDisabled();
  await inputs.getByRole("button", { name: "Check original upload", exact: true }).click();
  await expect(inputs.getByText("ambiguous.txt", { exact: true })).toBeVisible();
  await expect(page.getByRole("button", { name: "Send", exact: true })).toBeEnabled();
  expect(uploads).toBe(2); expect(keys[0]).toBeTruthy(); expect(keys[1]).toBe(keys[0]); expect(ids[1]).toBe(ids[0]);
  const events = await request.get(await workspaceApiPath(request, `/v1/sessions/${session.id}/events`), { headers: MANAGED_HEADERS });
  expect((await events.json()).data.some((event: { type: string }) => event.type === "user.message")).toBe(false);
});


test("a concurrent input change is reviewed before adding Memory and removal preserves its shared store", async ({ page, request }, testInfo) => {
  // DT-CAS C1 original observed inputs, C2 another client adds File ->409;
  // no automatic PUT or input loss. Explicit review -> show current File and
  // retain selected Memory; explicit Add -> merge with exact new revision.
  // Removing the binding preserves the File, Agent defaults and MemoryStore.
  const { session, agent } = await emptySession(request);
  const memoryHeaders = { "anthropic-beta": "agent-memory-2026-07-22" };
  const created = await request.post(await workspaceApiPath(request, "/v1/memory_stores"), { headers: memoryHeaders, data: { name: "Team workshop knowledge" } });
  expect(created.ok(), await created.text()).toBe(true); const memory = await created.json();
  await page.goto(`/w/default/sessions/${session.id}`);
  await page.getByRole("button", { name: "Add to conversation", exact: true }).click();
  await page.getByRole("menuitem", { name: "Memory store", exact: true }).click();
  const dialog = page.getByRole("dialog", { name: "Add to this conversation", exact: true });
  await dialog.getByLabel("Memory store", { exact: true }).selectOption(memory.id);
  const uploaded = await request.post(await workspaceApiPath(request, "/v1/files"), { headers: { "anthropic-beta": "files-api-2025-04-14" }, multipart: { file: { name: "concurrent.txt", mimeType: "text/plain", buffer: Buffer.from("Other client's selected material") } } });
  expect(uploaded.ok()).toBe(true); const file = await uploaded.json();
  const changed = await request.post(await workspaceApiPath(request, `/v1/sessions/${session.id}/resources`), { headers: MANAGED_HEADERS, data: { type: "file", file_id: file.id, mount_path: "/mnt/files/concurrent.txt" } });
  expect(changed.ok(), await changed.text()).toBe(true);
  let writes = 0; const wire: unknown[] = [];
  const observed = await (await request.get(await workspaceApiPath(request, `/v1/awaken/sessions/${session.id}/resources`))).json();
  page.on("request", request => { if (request.method() === "PUT" && isApiRequest(request.url(), `/v1/awaken/sessions/${session.id}/resources`)) { writes++; wire.push({ if_match: request.headers()["if-match"], body: request.postDataJSON() }); } });
  const response = page.waitForResponse(response => response.request().method() === "PUT" && isApiRequest(response.url(), `/v1/awaken/sessions/${session.id}/resources`));
  await dialog.getByRole("button", { name: "Add to conversation", exact: true }).click();
  const receipt = await response;
  expect(receipt.status()).toBe(409);
  await testInfo.attach("original-resource-cas.json", { body: JSON.stringify({ observed, wire, status: receipt.status(), receipt: await receipt.json() }), contentType: "application/json" });
  await expect(dialog.getByRole("button", { name: "Review current inputs", exact: true })).toBeVisible();
  await expect(dialog.getByLabel("Memory store", { exact: true })).toHaveValue(memory.id); expect(writes).toBe(1);
  await dialog.getByRole("button", { name: "Review current inputs", exact: true }).click();
  await expect(dialog).toContainText("concurrent.txt"); expect(writes).toBe(1);
  await dialog.getByRole("button", { name: "Add to conversation", exact: true }).click();
  await expect(dialog).toBeHidden();
  const inputs = page.getByRole("region", { name: "Conversation inputs" });
  await expect(inputs.getByText("Team workshop knowledge", { exact: true })).toBeVisible();
  await inputs.getByRole("button", { name: "Remove from conversation: Team workshop knowledge", exact: true }).click();
  await expect(inputs.getByText("Team workshop knowledge", { exact: true })).toHaveCount(0);
  await expect(inputs.getByText("concurrent.txt", { exact: true })).toBeVisible();
  expect((await request.get(await workspaceApiPath(request, `/v1/memory_stores/${memory.id}`), { headers: memoryHeaders })).ok()).toBe(true);
  expect((await request.get(await workspaceApiPath(request, `/v1/config/agents/${agent}/resources`))).status()).toBe(404);
});

test("conversation reference reads explain loading, empty history, retry and bounded selection", async ({ page, request }) => {
  test.setTimeout(180_000);
  // Cause/effect table, controlled read responses only:
  // R1 list pending -> loading + disabled source; R2 completed empty list ->
  // next-step help; R3 history503 -> explicit GET retry, retained draft, no
  // snapshot; R4 empty history -> explain how to supply message text;
  // R5 two messages -> Select all / Clear selection reflect the actual state;
  // R6 paged201 messages -> at most200 can be checked, clearing releases the bound;
  // R7 one message exceeds1MB -> actionable validation remains visible.
  // Constraints: no source means no history query; none of these read states
  // may upload a File or send a user event. The real snapshot-write test below
  // owns committed-message provenance and immutable File admission.
  const source = await emptySession(request, false, "Earlier discussion");
  const target = await emptySession(request);
  const sourceResponse = await request.get(await workspaceApiPath(request, "/v1/sessions/" + source.session.id), { headers: MANAGED_HEADERS });
  expect(sourceResponse.ok()).toBe(true);
  const sourceDocument = await sourceResponse.json();
  let listEmpty = true;
  type HistoryMode = "failed" | "empty" | "small" | "large" | "oversize"; let history: HistoryMode = "failed";
  let releaseList!: () => void;
  const listGate = new Promise<void>(resolve => { releaseList = resolve; });
  let uploads = 0;
  page.on("request", req => { if (req.method() === "POST" && logicalApiPath(req.url()) === "/v1/files") uploads++; });
  await page.route("**/*", async route => {
    const req = route.request(), path = logicalApiPath(req.url());
    if (req.method() !== "GET") return route.fallback();
    if (path === "/v1/sessions") {
      if (listEmpty) await listGate;
      return route.fulfill({ json: { data: listEmpty ? [] : [sourceDocument], next_page: null } });
    }
    if (path === "/v1/sessions/" + encodeURIComponent(source.session.id) + "/events") {
      if (history === "failed") return route.fulfill({ status: 503, contentType: "application/problem+json",
        body: JSON.stringify({ title: "History unavailable", status: 503, detail: "Try this original read again.", code: "temporary_unavailable" }) });
      const count = history === "empty" ? 0 : history === "large" ? 201 : history === "oversize" ? 1 : 2;
      const start = Number(new URL(req.url()).searchParams.get("page") ?? 0), end = Math.min(count, start + 100); return route.fulfill({ json: { next_page: end < count ? String(end) : null, data: Array.from({ length: count }, (_, index) => ({
        id: "quoted-" + index, type: "user.message", content: [{ type: "text", text: history === "oversize" ? "x".repeat(1_000_001) : "Known fact " + index }],
      })).slice(start, end) } });
    }
    return route.fallback();
  });
  const draft = "Keep my question while I choose materials.";
  await page.goto("/w/default/sessions/" + target.session.id);
  const composer = page.getByLabel("Message to agent", { exact: true });
  await composer.fill(draft);
  try {
    let dialog = await openConversationReferences(page);
    const chooser = dialog.getByLabel("Source conversation", { exact: true });
    await expect(dialog.getByRole("status").filter({ hasText: "Loading…" })).toBeVisible();
    await expect(chooser).toBeDisabled();
    releaseList();
    await expect(dialog.getByText("No other conversations in this Workspace. Start another conversation, then return here to reference its messages.", { exact: true })).toBeVisible();
    await expect(chooser).toBeDisabled();
    await dialog.getByRole("button", { name: "Cancel", exact: true }).click();

    listEmpty = false;
    await page.reload();
    await expect(composer).toHaveValue(draft);
    dialog = await openConversationReferences(page);
    await dialog.getByLabel("Source conversation", { exact: true }).selectOption(source.session.id);
    await expect(dialog.getByRole("button", { name: "Retry", exact: true })).toBeVisible();
    await expect(dialog.getByRole("button", { name: "Add selected messages", exact: true })).toBeDisabled();
    history = "empty";
    await dialog.getByRole("button", { name: "Retry", exact: true }).click();
    await expect(dialog.getByText("This conversation has no message text to reference yet. Choose another conversation or send a message there first.", { exact: true })).toBeVisible();
    await expect(composer).toHaveValue(draft);
    await dialog.getByRole("button", { name: "Cancel", exact: true }).click();

    const reopen = async (mode: HistoryMode) => {
      history = mode;
      await page.reload();
      const next = await openConversationReferences(page);
      await next.getByLabel("Source conversation", { exact: true }).selectOption(source.session.id);
      return next;
    };
    dialog = await reopen("small");
    await expect(dialog.getByRole("checkbox")).toHaveCount(2);
    await dialog.getByRole("button", { name: "Select all messages", exact: true }).click();
    await expect(dialog.getByRole("button", { name: "Add selected messages", exact: true })).toBeEnabled();
    await dialog.getByRole("button", { name: "Clear selection", exact: true }).click();
    await expect(dialog.getByRole("button", { name: "Add selected messages", exact: true })).toBeDisabled();
    await dialog.getByRole("button", { name: "Cancel", exact: true }).click();

    dialog = await reopen("large");
    const checks = dialog.getByRole("checkbox");
    await expect(checks).toHaveCount(201);
    await expect(dialog.getByRole("button", { name: "Select all messages", exact: true })).toHaveCount(0);
    for (let index = 0; index < 200; index++) await checks.nth(index).check();
    await expect(checks.nth(200)).toBeDisabled();
    await expect(dialog.getByRole("button", { name: "Add selected messages", exact: true })).toBeEnabled();
    await checks.first().uncheck();
    await expect(checks.nth(200)).toBeEnabled();
    await checks.nth(200).check();
    await expect(checks.first()).toBeDisabled();
    await dialog.getByRole("button", { name: "Clear selection", exact: true }).click();
    await expect(dialog.locator('input[type="checkbox"]:checked')).toHaveCount(0);
    await expect(checks.nth(200)).toBeEnabled();
    await dialog.getByRole("button", { name: "Cancel", exact: true }).click();

    dialog = await reopen("oversize");
    await dialog.getByRole("checkbox").check();
    await dialog.getByRole("button", { name: "Add selected messages", exact: true }).click();
    await expect(dialog.getByText("This selection is too large. Select fewer messages.", { exact: true })).toBeVisible();
    await dialog.getByRole("button", { name: "Cancel", exact: true }).click();
    await expect(composer).toHaveValue(draft);
    expect(uploads).toBe(0);
    const events = await request.get(await workspaceApiPath(request, "/v1/sessions/" + target.session.id + "/events"), { headers: MANAGED_HEADERS });
    expect((await events.json()).data.filter((event: { type: string }) => event.type === "user.message")).toHaveLength(0);
  } finally { releaseList(); }
});
