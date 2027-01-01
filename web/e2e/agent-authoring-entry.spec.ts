import { expect, test, type Page } from "@playwright/test";
import { readFileSync } from "node:fs";
import { openAgentConfiguration } from "./agent-editor-journey";
import { previewFixture, authoringFixture } from "./authoring-fixture";
import { logicalApiPath, navigateAppPath } from "./workspace";

test("an inherited tool policy can become an explicit no-tools draft without executing", async ({ page }) => {
  // DT-DEFAULT-TOOLS: absent selection -> Runtime defaults, never no authority;
  // explicit Disable all -> canonical typed disabled set in the same draft.
  // Merely changing that policy performs no save, publication or Session call.
  const state = await authoringFixture(page);
  await page.route(/\/v1(?:\/workspaces\/[^/]+)?\/capabilities(?:\?|$)/, route => route.fulfill({ json: {
    tools: [], plugins: [], runtimes: [], toolsets: [{ type: "agent_toolset_20260401", members: [],
      default_config: { enabled: true, permission_policy: { type: "always_ask" } } }],
  } }));
  await page.goto("/w/default/agents/new");
  const row = page.locator(".agent-context-panel").getByRole("button", { name: /^Tools\b/ });
  await expect(row).toContainText("Runtime defaults");
  await openAgentConfiguration(page, "tools");
  await page.getByRole("button", { name: "Disable all tools", exact: true }).click();
  await openAgentConfiguration(page, "source");
  const config = JSON.parse(await page.getByLabel("Agent JSON", { exact: true }).inputValue());
  expect(config.tools).toEqual([{ type: "agent_toolset_20260401", default_config: { enabled: false, permission_policy: { type: "always_ask" } }, configs: [] }]);
  expect(state.writes).toEqual([]);
});

for (const variant of [{ locale: "en", width: 1440 }, { locale: "en", width: 390 }, { locale: "zh", width: 390 }, { locale: "ja", width: 390 }, { locale: "ar", width: 1280 }, { locale: "ar", width: 390 }] as const) test(`Agent creation exposes its original conversation and readable context (${variant.locale}, ${variant.width})`, async ({ page }) => {
  // DT-ENTRY: missing model + managed runtime -> explicit authoring entry,
  // editable retained prompt and no automatic Session/configuration write.
  // Close/reopen -> the same composer survives. DT-LAYOUT: desktop, phone and
  // RTL + long missing-route status -> status below the value, never taking
  // its column width or overlapping the visible model label.
  const state = await authoringFixture(page);
  await page.route(/\/config\/executable-models(?:\?|$)/, route => route.fulfill({ json: [] }));
  await page.setViewportSize({ width: variant.width, height: 1000 });
  await page.addInitScript(locale => localStorage.setItem("awaken.console.locale", locale), variant.locale);
  const messages = JSON.parse(readFileSync(new URL(`../src/locales/${variant.locale}/authoring.json`, import.meta.url), "utf8"));
  await page.goto("/w/default/agents/new");
  const row = page.locator('.ui-context-panel__row[data-status="attention"]').first();
  const value = await row.locator(".ui-context-panel__value").boundingBox();
  const status = await row.locator(".ui-context-panel__status").boundingBox();
  expect(value).not.toBeNull(); expect(status).not.toBeNull();
  expect(status!.y).toBeGreaterThanOrEqual(value!.y + value!.height - 1);
  expect(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth + 1)).toBe(true);
  const launch = page.locator(".agent-editor-header").getByRole("button", { name: messages["Create with Assistant"], exact: true });
  await launch.click();
  const panel = page.locator(".assistant-fab-panel");
  const composer = panel.getByRole("textbox");
  await composer.fill("Help me summarize customer emails.");
  const original = await composer.elementHandle();
  await panel.locator(".assistant-fab-x").click();
  await launch.click();
  await expect(composer).toHaveValue("Help me summarize customer emails.");
  expect(await original!.evaluate(node => node.isConnected)).toBe(true);
  expect(state.writes).toEqual([]);
});

test("Control-only authoring keeps manual configuration without an unavailable Assistant entry", async ({ page }) => {
  // DT-ENTRY-NO-RUNTIME: no execution surface -> no natural-language execution
  // offer and no hidden session creation; the original form remains usable.
  const state = await authoringFixture(page, false);
  await page.goto("/w/default/agents/new");
  await expect(page.locator(".agent-editor-header").getByRole("button", { name: "Create with Assistant", exact: true })).toHaveCount(0);
  await expect(page.getByLabel("System instructions", { exact: true })).toBeEditable();
  expect(state.writes).toEqual([]);
});


test("the retained Assistant never covers run controls and Escape dismisses only the run drawer", async ({ page }) => {
  // DT-LAYERS: Assistant open + run drawer -> genuine pointer reaches Start
  // preview and the original Session command once; no force click or hidden
  // conversation reset. Escape while the run composer owns focus -> only its
  // drawer closes, leaving the original unsent Assistant prompt unchanged.
  // Without an explicit configuration-field intent, the same shared focus
  // owner restores the original Try run opener instead of a stale field ref.
  const { stats } = await previewFixture(page);
  await page.goto("/w/default/agents/new");
  await page.getByLabel("Agent ID", { exact: true }).fill("layer-check");
  await page.locator(".agent-editor-header").getByRole("button", { name: "Create with Assistant", exact: true }).click();
  const assistant = page.locator(".assistant-fab-panel");
  await assistant.getByRole("textbox").fill("Keep this authoring request.");
  await page.getByRole("button", { name: "Try run", exact: true }).click();
  const drawer = page.getByRole("dialog", { name: "Try run", exact: true });
  await drawer.getByRole("button", { name: "Start preview", exact: true }).click();
  const composer = drawer.getByRole("textbox", { name: "Message to agent", exact: true });
  await expect(composer).toBeEditable();
  expect(stats.sessions).toBe(1);
  await composer.focus();
  await expect(composer).toBeFocused();
  await page.keyboard.press("Escape");
  await expect(drawer).toBeHidden();
  await expect(page.getByRole("button", { name: "Try run", exact: true })).toBeFocused();
  await expect(assistant).toBeVisible();
  await expect(assistant.getByRole("textbox")).toHaveValue("Keep this authoring request.");
});

test("long tool descriptions cannot move the next pointer target",async({page})=>{
 // DT-POINTER P1 long preceding tool description + pointer hover/focus must
 // preserve the next checkbox position. P2 explicit removal -> disabled in
 // the same typed draft, zero save/publication/Session side effects. A hover
 // expansion changes hit coordinates between move/down/up and can lose clicks.
 const state=await authoringFixture(page);
 const names=["bash","read","write"];
 state.draft.tools=[{type:"agent_toolset_20260401",default_config:{enabled:false,permission_policy:{type:"always_ask"}},configs:names.map(name=>({name,enabled:true,permission_policy:{type:"always_ask"}}))}];
 await page.route(/\/v1(?:\/workspaces\/[^/]+)?\/capabilities(?:\?|$)/,route=>route.fulfill({json:{
  tools:names.map(id=>({id,description:("Detailed read-only capability explanation. ").repeat(30)})),plugins:[],runtimes:[],
  toolsets:[{type:"agent_toolset_20260401",members:names.map(name=>({name,controlled_modification:name!=="read"})),default_config:{enabled:true,permission_policy:{type:"always_ask"}}}],
 }}));
 await page.goto("/w/default/agents/entry-reviewer");await openAgentConfiguration(page,"tools");
 const catalog=page.locator(".agent-tool-catalog");const first=catalog.getByRole("checkbox",{name:/^bash\b/});const next=catalog.getByRole("checkbox",{name:/^write\b/});
 await page.mouse.move(4,4);const before=await next.boundingBox();expect(before).not.toBeNull();
 await first.hover();
 await expect.poll(async()=>Math.abs((await next.boundingBox())!.y-before!.y)).toBeLessThan(1);
 await next.uncheck();await expect(next).not.toBeChecked();
 await openAgentConfiguration(page,"source");
 const config=JSON.parse(await page.getByLabel("Agent JSON",{exact:true}).inputValue());
 const policy=config.tools.find((tool:{type?:string})=>tool.type==="agent_toolset_20260401");
 expect(policy.configs.find((tool:{name:string})=>tool.name==="write").enabled).toBe(false);expect(state.writes).toEqual([]);
});

async function uploadRecoveryFixture(page: Page) {
  const state = await authoringFixture(page);
  const bindings = ["a", "b"].map(id => ({ binding_id: id, target: { kind: "file", id: `file-${id}` }, mount_path: `/mnt/${id}.txt`, access: "read_only" }));
  const metadata = new Map(["a", "b", "other"].map(id => [`file-${id}`, { id: `file-${id}`, filename: `${id}.txt` }]));
  const uploads: { filename: string; release: () => void }[] = [];
  const hiddenFiles = new Set<string>(), fileReads: string[] = [];
  const other = { fileId: "file-other" };
  await page.route("**/v1/**", async route => {
    const request = route.request(), path = logicalApiPath(request.url());
    if (path === "/v1/capabilities") return route.fulfill({ json: { tools: [], plugins: [], runtimes: [], toolsets: [], resource_inputs: {
      default_mounts: { file: "/mnt/files/input", memory_store: "/mnt/memory", repository: "/workspace/repo" },
    } } });
    if (path === "/v1/config/agents/other") return route.fulfill({ json: { ...state.draft, id: "other", name: "Other Agent" } });
    if (path.endsWith("/resources")) return route.fulfill({ json: { agent_id: path.includes("/other/") ? "other" : state.draft.id, revision: 1,
      inputs: path.includes("/other/") ? [{ ...bindings[0], binding_id: "other", target: { kind: "file", id: other.fileId } }] : bindings } });
    if (path === "/v1/files" && request.method() === "POST") {
      const filename = request.postDataBuffer()?.toString().match(/filename="([^"]+)"/)?.[1] ?? "missing";
      const id = `upload-${uploads.length + 1}`; metadata.set(id, { id, filename });
      let release!: () => void; const held = new Promise<void>(resolve => { release = resolve; });
      uploads.push({ filename, release }); await held;
      return route.fulfill({ status: 201, json: metadata.get(id) });
    }
    if (path.startsWith("/v1/files/")) {
      const id = path.split("/").pop()!; fileReads.push(id);
      return hiddenFiles.has(id) ? route.fulfill({ status: 404, json: { error: { message: "Metadata unavailable in this context" } } })
        : route.fulfill({ json: metadata.get(id) });
    }
    return route.fallback();
  });
  await page.goto("/w/default/agents/entry-reviewer"); await openAgentConfiguration(page, "knowledge");
  const choose = async (currentName: string, filename: string) => {
    const picking = page.waitForEvent("filechooser"); await page.getByRole("button", { name: currentName, exact: true }).click();
    await (await picking).setFiles({ name: filename, mimeType: "text/plain", buffer: Buffer.from("Controlled policy input") });
    await expect.poll(() => uploads.length).toBeGreaterThan(0);
  };
  return { state, uploads, choose, hiddenFiles, fileReads, other };
}

for (const remove of [false, true]) test(`late file upload preserves newer input edits (removed=${remove})`, async ({ page }) => {
  // DT-UPLOAD U1 pending A + edit B -> attach only A and retain B's edits.
  // U2 pending A + change its path -> retain that explicit path. U3 remove A
  // before acknowledgement -> no resurrection or replacement of B. File POST
  // is the only allowed effect; no Agent save/publication/Session is inferred.
  const { state, uploads, choose } = await uploadRecoveryFixture(page);
  await choose("a.txt", "fresh.txt");
  await page.getByLabel("Mount path", { exact: true }).nth(1).fill("/mnt/keep-b.txt");
  if (remove) await page.getByRole("button", { name: "Remove resource 1", exact: true }).click();
  else await page.getByLabel("Mount path", { exact: true }).first().fill("/mnt/operator-a.txt");
  const receipt = page.waitForResponse(r => r.request().method() === "POST" && logicalApiPath(r.url()) === "/v1/files");
  uploads[0].release(); await (await receipt).finished();
  await page.evaluate(() => new Promise<void>(resolve => requestAnimationFrame(() => requestAnimationFrame(() => resolve()))));
  await openAgentConfiguration(page, "knowledge");
  const paths = page.getByLabel("Mount path", { exact: true });
  await expect(paths).toHaveCount(remove ? 1 : 2);
  await expect(paths.nth(remove ? 0 : 1)).toHaveValue("/mnt/keep-b.txt");
  if (!remove) { await expect(paths.first()).toHaveValue("/mnt/operator-a.txt"); await expect(page.getByRole("button", { name: "fresh.txt", exact: true })).toBeVisible(); }
  expect(state.writes).toEqual([]);
});

test("an earlier file response cannot replace a newer choice for the same input", async ({ page }) => {
  // U4 same binding + two explicit selections + reverse response order -> the
  // latest selection stays attached; both confirmed blobs remain Files-owned.
  const { state, uploads, choose } = await uploadRecoveryFixture(page);
  await choose("a.txt", "older.txt"); await choose("a.txt", "newer.txt");
  await expect.poll(() => uploads.length).toBe(2);
  uploads[1].release(); await expect(page.getByRole("button", { name: "newer.txt", exact: true })).toBeVisible();
  const receipt = page.waitForResponse(r => r.request().method() === "POST" && logicalApiPath(r.url()) === "/v1/files");
  uploads[0].release(); await (await receipt).finished();
  await page.evaluate(() => new Promise<void>(resolve => requestAnimationFrame(() => requestAnimationFrame(() => resolve()))));
  await openAgentConfiguration(page, "knowledge");
  await expect(page.getByRole("button", { name: "newer.txt", exact: true })).toBeVisible();
  await expect(page.getByRole("button", { name: "older.txt", exact: true })).toHaveCount(0); expect(state.writes).toEqual([]);
});

test("a file response from the previous Agent cannot edit the current Agent", async ({ page }) => {
  // U5 original upload + in-app target change before ACK -> preserve the new
  // Agent's original inputs. Leaving a page is not rollback of the Files POST;
  // it cannot authorize a cross-target resource edit or stale metadata receipt.
  const { uploads, choose } = await uploadRecoveryFixture(page);
  await choose("a.txt", "previous-agent.txt");
  await navigateAppPath(page, "/w/default/agents/other");
  await expect(page.getByLabel("Agent ID", { exact: true })).toHaveValue("other");
  await openAgentConfiguration(page, "knowledge");
  await expect(page.getByRole("button", { name: "other.txt", exact: true })).toBeVisible();
  const receipt = page.waitForResponse(r => r.request().method() === "POST" && logicalApiPath(r.url()) === "/v1/files");
  uploads[0].release(); await (await receipt).finished();
  await page.evaluate(() => new Promise<void>(resolve => requestAnimationFrame(() => requestAnimationFrame(() => resolve()))));
  await openAgentConfiguration(page, "knowledge");
  await expect(page.getByRole("button", { name: "other.txt", exact: true })).toBeVisible();
  await expect(page.getByRole("button", { name: "previous-agent.txt", exact: true })).toHaveCount(0);
});

test("a File receipt cannot turn a changed resource back into a File", async ({ page }) => {
  // U6 pending File + explicit kind change -> keep the new logical kind and
  // its advertised default path; neither blob acknowledgement nor old index
  // can undo the user's newer resource intent.
  const { uploads, choose } = await uploadRecoveryFixture(page);
  await choose("a.txt", "obsolete-file.txt");
  await page.getByLabel("Kind", { exact: true }).first().selectOption("memory_store");
  const receipt = page.waitForResponse(r => r.request().method() === "POST" && logicalApiPath(r.url()) === "/v1/files");
  uploads[0].release(); await (await receipt).finished();
  await page.evaluate(() => new Promise<void>(resolve => requestAnimationFrame(() => requestAnimationFrame(() => resolve()))));
  await openAgentConfiguration(page, "knowledge");
  await expect(page.getByLabel("Kind", { exact: true }).first()).toHaveValue("memory_store");
  await expect(page.getByLabel("Mount path", { exact: true }).first()).toHaveValue("/mnt/memory");
  await expect(page.getByRole("button", { name: "obsolete-file.txt", exact: true })).toHaveCount(0);
});

test("an unmounted upload cannot repopulate metadata for another authoring context", async ({ page }) => {
  // U7 original editor unmounts before ACK -> its callback cannot populate the
  // shared File cache. U8 another context references that id but its canonical
  // metadata read is unavailable -> perform that read, never show the earlier
  // context's cached filename. This controlled 404 is not IAM qualification.
  const { uploads, choose, other, hiddenFiles, fileReads } = await uploadRecoveryFixture(page);
  await choose("a.txt", "previous-context.txt");
  await navigateAppPath(page, "/w/default/agents");
  await expect(page.locator(".agent-workspace")).toHaveCount(0);
  const receipt = page.waitForResponse(r => r.request().method() === "POST" && logicalApiPath(r.url()) === "/v1/files");
  uploads[0].release(); await (await receipt).finished();
  await page.evaluate(() => new Promise<void>(resolve => requestAnimationFrame(() => requestAnimationFrame(() => resolve()))));
  other.fileId = "upload-1"; hiddenFiles.add("upload-1");
  await navigateAppPath(page, "/w/default/agents/other");
  await expect(page.getByLabel("Agent ID", { exact: true })).toHaveValue("other");
  await openAgentConfiguration(page, "knowledge");
  await expect.poll(() => fileReads.includes("upload-1")).toBe(true);
  await expect(page.getByRole("button", { name: "previous-context.txt", exact: true })).toHaveCount(0);
});

test("new attachments get distinct names within the advertised File directory", async ({ page }) => {
  // U9 two new placeholders + distinct acknowledged filenames -> distinct
  // capability-derived paths. U1/U2 already cover existing/manual addresses;
  // naming a new File must not restore the former fixed browser directory.
  const { uploads, choose } = await uploadRecoveryFixture(page);
  await page.getByRole("button", { name: "attach a file", exact: true }).click();
  await choose("Upload…", "policy.txt"); uploads[0].release();
  await expect(page.getByRole("button", { name: "policy.txt", exact: true })).toBeVisible();
  await page.getByRole("button", { name: "attach a file", exact: true }).click();
  await choose("Upload…", "invoice.txt"); await expect.poll(() => uploads.length).toBe(2); uploads[1].release();
  await expect(page.getByRole("button", { name: "invoice.txt", exact: true })).toBeVisible();
  await expect(page.getByLabel("Mount path", { exact: true }).nth(2)).toHaveValue("/mnt/files/policy.txt");
  await expect(page.getByLabel("Mount path", { exact: true }).nth(3)).toHaveValue("/mnt/files/invoice.txt");
});
