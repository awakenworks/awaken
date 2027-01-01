import { expect, test, type Page } from "@playwright/test";
import { previewFixture } from "./authoring-fixture";
import { logicalApiPath } from "./workspace";
import type { Environment } from "../src/lib/api/types";
import en from "../src/locales/en";
import zh from "../src/locales/zh";
import ja from "../src/locales/ja";
import ar from "../src/locales/ar";
import { readFile } from "node:fs/promises";

async function integrationFixture(page: Page, lifecycle?: "disabled_at" | "archived_at") {
  const context = await previewFixture(page, { session: { agent: { id: "entry-reviewer", version: 7, name: "Published reviewer" }, environment_id: "env/test" } });
  const publication = { ...context.state.draft, version: 7, published: true };
  const environment = { id: "env/test", type: "environment", name: "Integration environment", config: { type: "self_hosted" }, metadata: {}, created_at: "2026-11-03T00:00:00Z", updated_at: "2026-11-03T00:00:00Z" } satisfies Environment;
  context.state.environments = [environment];
  context.state.catalog = [context.state.draft];
  await page.route("**/v1/**", route => {
    const path = logicalApiPath(route.request().url());
    if (route.request().method() !== "GET") return route.fallback();
    if (path === "/v1/config/agents/entry-reviewer/versions") return route.fulfill({ json: { data: [{ ...publication, version: 8, ...(lifecycle ? { [lifecycle]: "2026-11-03T00:00:00Z" } : {}) }, publication] } });
    return route.fallback();
  });
  return context;
}

for(const protocol of ["ai-sdk","ag-ui"] as const)test(`editing integration coordinates retains ${protocol} and its native client`,async({page})=>{
  // DT-METHOD G9 selected method + context edits / automatic head selection /
  // exact old publication -> same hash and protocol-specific client after each
  // transition and reload. No navigation may silently fall back to Managed;
  // all guide reads and edits produce zero execution/configuration writes.
  const {state,stats}=await integrationFixture(page);
  Object.assign(state.draft,{version:8,published:true});
  await page.goto(`/w/default/protocols#protocol-${protocol}`);
  const expected=protocol==="ai-sdk"?"DefaultChatTransport":"HttpAgent";
  const code=page.locator(".protocol-example pre");
  await expect(code).toContainText(expected);
  await page.getByRole("combobox",{name:"Environment",exact:true}).selectOption("env/test");
  await expect(page).toHaveURL(new RegExp(`#protocol-${protocol}$`));
  await page.getByRole("combobox",{name:"Agent",exact:true}).selectOption("entry-reviewer");
  await expect(page.getByRole("combobox",{name:"Published version",exact:true})).toHaveValue("8");
  await expect(page).toHaveURL(new RegExp(`#protocol-${protocol}$`));
  await page.getByRole("combobox",{name:"Published version",exact:true}).selectOption("7");
  await expect(code).toContainText(expected);await expect(code).toContainText('"version":7');
  await page.reload();await expect(code).toContainText(expected);
  await expect(page).toHaveURL(new RegExp(`#protocol-${protocol}$`));
  expect(stats.sessions).toBe(0);expect(state.writes).toEqual([]);
});

for(const [protocol,library,client] of [
  ["managed","@anthropic-ai/sdk","openManagedSession"],
  ["ai-sdk"," ai@","DefaultChatTransport"],
  ["ag-ui","@ag-ui/client","HttpAgent"],
  ["a2a","@a2a-js/sdk","ClientFactory"],
  ["mcp","@modelcontextprotocol/sdk","StreamableHTTPClientTransport"],
  ["llm-gateway","@anthropic-ai/sdk","messages.create"],
])test(`${protocol} provides matching installation, prompt and complete downloadable instructions`,async({page})=>{
  // DT-GUIDE G10 selected protocol x exact publication -> matching installer,
  // native client, run command and generated guide. G11 copy/download -> the
  // same public coordinates with no credentials, writes or implicit tests.
  // SDK execution/permission behavior is verified by installed-client tests.
  const {state,stats}=await integrationFixture(page);
  await page.context().grantPermissions(["clipboard-read","clipboard-write"]);
  await page.goto(`/w/default/protocols?agent=entry-reviewer&version=7&environment=env%2Ftest#protocol-${protocol}`);
  await expect(page.getByRole("region",{name:"Install dependencies",exact:true})).toContainText(library);
  await expect(page.locator(".protocol-example pre")).toContainText(client);
  // Managed Agents owns the support.mjs companion; AI SDK and AG-UI use
  // native POST /v1/awaken/client-sessions without @anthropic-ai/sdk.
  const support = protocol === "managed"
    ? await readFile(new URL("../../examples/application/support.mjs", import.meta.url), "utf8") : undefined;
  if (support) {
    const companion = page.locator(`#protocol-${protocol} details`).filter({ has: page.locator("summary").filter({ hasText: /^support\.mjs$/ }) });
    await companion.locator("summary").click();
    expect(await companion.getByRole("region", { name: "support.mjs", exact: true }).textContent()).toBe(support);
    await expect(companion).toContainText("client.beta.sessions.create");
  }
  await expect(page.getByRole("region",{name:"Run command",exact:true})).toContainText("node --env-file=.env integration.mjs");
  const prompt=page.getByRole("button",{name:"Copy integration prompt",exact:true});
  await page.bringToFront();await prompt.click();
  const copied=await page.evaluate(()=>navigator.clipboard.readText());
  expect(copied).toContain(`"protocol": "${protocol}"`);
  if (support) expect(copied).toContain(JSON.stringify(support));
  if(["managed","ai-sdk","ag-ui"].includes(protocol)) {
    expect(copied).toContain('"agent_version": 7');
    expect(copied).toContain('"environment_id": "env/test"');
  } else {expect(copied).not.toContain('"agent_version"');}
  const downloadEvent=page.waitForEvent("download");
  await page.getByRole("button",{name:"Download integration guide",exact:true}).click();
  const download=await downloadEvent;
  expect(download.suggestedFilename()).toBe(`awaken-${protocol}-integration.md`);
  const markdown=await readFile((await download.path())!,"utf8");
  expect(markdown).toContain(library);expect(markdown).toContain(client);
  if (support) expect(markdown).toContain(support);
  expect(markdown).toContain("node --env-file=.env integration.mjs");
  expect(markdown).toContain("Troubleshooting");expect(markdown).toContain("401");
  expect(markdown).toContain(new URL(page.url()).origin);
  expect(stats.sessions).toBe(0);expect(state.writes).toEqual([]);
});

test("Agent design opens integration guidance for the same published version and Environment",async({page})=>{
  // DT-DESIGN G12 saved Agent + original published history head -> read-only
  // integration trigger opens the Quick Integrate Drawer for that immutable
  // publication, never the draft; the full protocol guide destination preserves
  // these coordinates in its code and coding prompt.
  const {stats}=await integrationFixture(page);
  await page.goto("/w/default/agents/entry-reviewer");
  const entry=page.getByRole("button",{name:"Integrate v8",exact:true});
  await expect(entry).toBeVisible();
  await entry.click();
  const fullGuide=page.getByRole("link",{name:"Open full protocol guide",exact:true});
  await expect(fullGuide).toBeVisible();
  const target=new URL((await fullGuide.getAttribute("href"))!,page.url());
  expect(target.searchParams.get("agent")).toBe("entry-reviewer");
  expect(target.searchParams.get("version")).toBe("8");
  expect(target.hash).toBe("#protocol-ai-sdk");
  await fullGuide.click();
  await expect(page.locator(".protocol-example pre")).toContainText('"version":8');
  await expect(page.getByRole("combobox", { name: "Environment", exact: true })).toHaveValue("env/test");
  await expect(page.getByRole("link", { name: "Verify this version", exact: true })).toBeVisible();
  await expect(page.getByRole("button",{name:"Copy integration prompt",exact:true})).toBeVisible();
  expect(stats.sessions).toBe(0);
});

test("Track B Rust Embedded SDK provides a first-class switcher, rendered Markdown preview, and clipboard copy", async ({ page }) => {
  const { state, stats } = await integrationFixture(page);
  await page.context().grantPermissions(["clipboard-read", "clipboard-write"]);
  await page.setViewportSize({ width: 390, height: 844 });
  await page.goto("/w/default/protocols");
  const trackBLink = page.getByRole("link", { name: "Rust Embedded SDK (Track B)", exact: true });
  await expect(trackBLink).toBeVisible();
  await trackBLink.click();
  await expect(page).toHaveURL(/#protocol-rust-embedded$/);
  await expect(trackBLink).toHaveAttribute("aria-current", "page");
  const card = page.getByRole("region", { name: "Rust Embedded SDK (Track B)", exact: true });
  await expect(card).toBeVisible();
  // Rendered Markdown preview (headings + code blocks), not raw Markdown syntax dump.
  const preview = card.locator(".protocol-markdown-preview");
  await expect(preview).toBeVisible();
  await expect(preview.locator("h1, h2").first()).toBeVisible();
  await expect(preview.locator("pre code").first()).toContainText("awaken-sdk");
  await expect(preview).not.toContainText("> **Scope (Track B)**");
  // Clipboard copy still delivers the full authoritative Markdown contract.
  await page.bringToFront();
  await card.getByRole("button", { name: "Copy Rust embedded guide", exact: true }).click();
  const copied = await page.evaluate(() => navigator.clipboard.readText());
  expect(copied).toContain("awaken-sdk");
  expect(copied).toContain("StreamSink");
  await expect.poll(() => page.evaluate(() => document.documentElement.scrollWidth <= innerWidth)).toBe(true);
  expect(stats.sessions).toBe(0);
  expect(state.writes).toEqual([]);
});

test("Code-first integration layout places runnable example before install steps and exposes Glass-Box TermHelp", async ({ page }) => {
  const { stats } = await integrationFixture(page);
  await page.setViewportSize({ width: 1440, height: 900 });
  await page.goto("/w/default/protocols?agent=entry-reviewer&version=7&environment=env%2Ftest#protocol-ai-sdk");
  const exampleBox = await page.getByRole("region", { name: "Runnable first-call example", exact: true }).boundingBox();
  const installBox = await page.getByRole("region", { name: "Install dependencies", exact: true }).boundingBox();
  expect(exampleBox).not.toBeNull();
  expect(installBox).not.toBeNull();
  // Code-first hierarchy: runnable copy-pasteable code precedes setup boilerplate.
  expect(exampleBox!.y).toBeLessThan(installBox!.y);
  // Progressive Glass-Box glossary popover opens & dismisses cleanly without bloating layout.
  const helpBtn = page.getByRole("button", { name: /Glossary help:/i }).first();
  await expect(helpBtn).toBeVisible();
  await helpBtn.click();
  const popover = page.locator(".ui-term-help__popover");
  await expect(popover).toBeVisible();
  await expect(popover).toContainText("Purpose");
  await expect(popover).toContainText("POST /v1/awaken/client-sessions");
  await page.keyboard.press("Escape");
  await expect(popover).toHaveCount(0);
  expect(stats.sessions).toBe(0);
});

test("Session detail header stays compact (<= 160px on desktop) and overflow-free on mobile", async ({ page }) => {
  await integrationFixture(page);
  await page.setViewportSize({ width: 1440, height: 900 });
  await page.goto("/w/default/sessions/sesn_preview_1");
  await expect(page.locator(".session-workbench-header")).toBeVisible();
  await expect(page.locator(".session-workbench-nav")).toBeVisible();
  const headerBox = await page.locator(".session-workbench-header").boundingBox();
  const navBox = await page.locator(".session-workbench-nav").boundingBox();
  expect(headerBox).not.toBeNull();
  expect(navBox).not.toBeNull();
  // Anti-clutter viewport law: header + tab chrome stays compact so conversation owns >= 80% of height.
  expect(headerBox!.height + navBox!.height).toBeLessThanOrEqual(160);
  await page.setViewportSize({ width: 390, height: 844 });
  await expect.poll(() => page.evaluate(() => document.documentElement.scrollWidth <= innerWidth)).toBe(true);
});

for (const width of [390, 1440]) test(`copying the exact developer example uses the shared icon control (${width}px)`, async ({ page }) => {
  // DT-COPY: phone/desktop + an exact published example -> one named Copy icon,
  // native clipboard contains precisely the displayed code, then the shared
  // Check feedback. Labels never become wrapped text inside a square icon
  // control. Copying performs no Session, credential or publication command.
  const { stats } = await integrationFixture(page);
  await page.setViewportSize({ width, height: 900 });
  await page.context().grantPermissions(["clipboard-read", "clipboard-write"]);
  await page.goto("/w/default/protocols?agent=entry-reviewer&version=7&environment=env%2Ftest");
  const example = page.getByRole("region", { name: "Runnable first-call example", exact: true });
  const copy = page.getByRole("button", { name: "Copy example", exact: true });
  await expect(copy.locator('svg[data-icon="Copy"]')).toBeVisible();
  await expect(copy).toHaveText("");
  const code = await example.textContent();
  await page.bringToFront(); await copy.click();
  await expect(page.getByRole("button", { name: "Copied", exact: true }).locator('svg[data-icon="Check"]')).toBeVisible();
  expect(await page.evaluate(() => navigator.clipboard.readText())).toBe(code);
  expect(stats.sessions).toBe(0);
});

for (const [query, method] of [["API", "Managed Agents"], ["AI SDK", "Vercel AI SDK"], ["AG-UI", "AG-UI"]]) test(`searching ${query} opens the one guide at ${method}`, async ({ page }) => {
  // G8 rename/consolidation retains developer discovery. Exact protocol search
  // opens that section directly; generic API opens the default. Keyboard Enter
  // activates the existing command palette, without creating a Session.
  const { stats } = await integrationFixture(page);
  await page.goto("/w/default/agents");
  await page.getByRole("button", { name: /Search/ }).first().click();
  const palette = page.getByRole("dialog", { name: "Command palette", exact: true });
  const search = palette.getByPlaceholder("Search pages and workflows…");
  await search.fill(query);
  await expect(palette.getByRole("option", { name: /^Developer integrations\b/ })).toBeVisible();
  await search.press("Enter");
  await expect(page.getByRole("region", { name: method, exact: true })).toBeVisible();
  expect(stats.sessions).toBe(0);
});

test("one guide hands the exact publication, environment and protocol to the existing workbench", async ({ page }) => {
  // DT-GUIDE G1 exact old version v7 while head=v8 -> code and test retain v7.
  // G2 read/method switch/navigation -> zero writes. G3 explicit Start -> one
  // canonical Session with exact coordinates, selected official transport.
  const { state, stats } = await integrationFixture(page);
  await page.goto("/w/default/protocols?agent=entry-reviewer&version=7&environment=env%2Ftest#protocol-ag-ui");
  await expect(page.getByRole("region", { name: "AG-UI", exact: true })).toBeVisible();
  await expect(page.getByRole("region", { name: "Managed Agents", exact: true })).toHaveCount(0);
  await expect(page.getByRole("combobox", { name: "Published version", exact: true })).toHaveValue("7");
  await expect(page.locator(".protocol-example pre.code-block")).toContainText('"version":7');
  await expect(page.locator(".protocol-example pre.code-block")).toContainText('environmentId = "env/test"');
  await page.getByRole("link", { name: "Verify this version", exact: true }).click();
  const workbench = page.getByRole("dialog", { name: "Try run", exact: true });
  await expect(workbench.getByRole("button", { name: "Published version", exact: true })).toHaveAttribute("aria-pressed", "true");
  await expect(workbench.getByRole("combobox", { name: "Published version", exact: true })).toHaveValue("7");
  await expect(workbench.getByLabel("Test Environment", { exact: true })).toHaveValue("env/test");
  expect(stats.sessions).toBe(0); expect(state.writes).toEqual([]);
  await workbench.getByRole("button", { name: "Start published test", exact: true }).click();
  await expect(workbench.getByRole("textbox", { name: "Message to agent over AG-UI", exact: true })).toBeVisible();
  expect(stats.sessions).toBe(1);
  expect(stats.sessionRequests[0]).toMatchObject({ agent: { id: "entry-reviewer", type: "agent", version: 7 }, environment_id: "env/test" });
  await expect(workbench.getByRole("link", { name: "Connection and API key guide", exact: true })).toHaveAttribute("href", "/w/default/protocols?agent=entry-reviewer&environment=env%2Ftest&version=7#protocol-ag-ui");
  expect(stats.runRequests).toBe(0);
});

for (const version of ["invalid", "9007199254740993", "999"]) {
  test(`an unavailable version ${version} never becomes latest or another Session`, async ({ page }) => {
    // G4 invalid, unsafe or absent publication -> retained raw coordinate,
    // actionable selection, no executable example or test CTA. Direct links
    // into the existing workbench also fail closed, never testing the draft.
    const { stats } = await integrationFixture(page);
    await page.goto(`/w/default/protocols?agent=entry-reviewer&version=${version}&environment=env%2Ftest#protocol-ai-sdk`);
    await expect(page.getByText("Choose a valid published version. The selected version is never replaced silently.", { exact: true })).toBeVisible();
    await expect(page.getByRole("combobox", { name: "Published version", exact: true })).toHaveValue(version);
    await expect(page.getByRole("link", { name: "Verify this version", exact: true })).toHaveCount(0);
    await expect(page.locator(".protocol-example pre.code-block")).toHaveCount(0);
    // Inbound MCP has its own export/token owner; an invalid Agent version
    // must not hide its discovery guide or silently rewrite that coordinate.
    await page.getByRole("navigation", { name: "Integration method" }).getByRole("link", { name: "MCP Server", exact: true }).click();
    await expect(page.locator(".protocol-example pre.code-block")).toContainText("AWAKEN_MCP_TOKEN");
    await expect(page.getByRole("link", { name: "Manage external MCP connections", exact: true })).toHaveAttribute("href", "/w/default/mcp");
    expect(new URL(page.url()).searchParams.get("version")).toBe(version);
    await page.goto(`/w/default/agents/entry-reviewer?view=test&target=published&version=${version}&environment=env%2Ftest`);
    await expect(page.getByRole("button", { name: "Start published test", exact: true })).toBeDisabled();
    expect(stats.sessions).toBe(0);
  });
}

for (const lifecycle of ["disabled_at", "archived_at"] as const) test(`${lifecycle} head blocks testing an older available publication`, async ({ page }) => {
  // G7 an older v7 is valid, but current aggregate lifecycle is inactive ->
  // explain the exact reason and withhold Session admission; no substitution
  // with another version/Agent and no lifecycle write from this guide.
  const { stats } = await integrationFixture(page, lifecycle);
  await page.goto("/w/default/protocols?agent=entry-reviewer&version=7&environment=env%2Ftest");
  await expect(page.getByText("This Agent is disabled or archived. Published tests cannot start new Sessions.", { exact: true })).toBeVisible();
  await expect(page.getByRole("link", { name: "Verify this version", exact: true })).toHaveCount(0);
  await expect(page.getByRole("combobox", { name: "Published version", exact: true })).toHaveValue("7");
  expect(stats.sessions).toBe(0);
});

test("method and advanced bookmarks stay in one guide without horizontal overflow", async ({ page }) => {
  // G5 method selection retains coordinates; G6 advanced/old A2A bookmarks
  // remain reachable. Small RTL and mobile screens expose copy controls with
  // bounded code overflow rather than expanding the document width.
  const { stats } = await integrationFixture(page);
  await page.setViewportSize({ width: 390, height: 844 });
  await page.goto("/w/default/protocols?agent=entry-reviewer&version=7&environment=env%2Ftest");
  await page.getByRole("navigation", { name: "Integration method" }).getByRole("link", { name: "Vercel AI SDK", exact: true }).click();
  await expect(page).toHaveURL(/version=7&environment=env%2Ftest#protocol-ai-sdk$/);
  await expect(page.getByRole("button", { name: "Copy endpoint", exact: true })).toBeVisible();
  await expect.poll(() => page.evaluate(() => document.documentElement.scrollWidth <= innerWidth)).toBe(true);
  await page.goto("/w/default/protocols#protocol-acp");
  await expect(page.getByText("Choose an acp:<id> model runtime on the Agent, then choose its Sandbox tier independently.", { exact: true })).toBeVisible();
  await page.goto("/w/default/a2a-servers");
  await expect(page.getByRole("button", { name: "Inspect published card", exact: true })).toBeVisible();
  expect(stats.sessions).toBe(0);
});

for (const locale of ["en", "zh", "ja", "ar"] as const) test(`${locale} mobile guide preserves readable code and the exact method`, async ({ page }, testInfo) => {
  // DT-LAYOUT: locale x narrow viewport, including RTL -> localized one-page
  // method selection and copy action, code remains LTR and scrolls internally.
  // No horizontal document overflow, hidden method cards or execution writes.
  await integrationFixture(page);
  const messages: Record<string, string> = { en, zh, ja, ar }[locale];
  const t = (key: string) => messages[key] ?? key;
  await page.addInitScript(value => localStorage.setItem("awaken.console.locale", value), locale);
  await page.setViewportSize({ width: 390, height: 844 });
  await page.goto("/w/default/protocols#protocol-ai-sdk");
  await expect(page.getByRole("navigation", { name: t("Integration method"), exact: true })).toBeVisible();
  await expect(page.getByRole("button", { name: t("Copy example"), exact: true })).toBeVisible();
  const code = page.locator(".protocol-example pre.code-block");
  await expect(code).toHaveCSS("direction", "ltr");
  expect(await code.evaluate(element => element.scrollHeight > element.clientHeight)).toBe(true);
  await expect.poll(() => page.evaluate(() => document.documentElement.scrollWidth <= innerWidth)).toBe(true);
  await page.screenshot({ path: testInfo.outputPath(`developer-integrations-${locale}-mobile.png`), fullPage: true });
  await page.getByRole("heading", { name: t("Runnable first-call example"), exact: true }).scrollIntoViewIfNeeded();
  await page.screenshot({ path: testInfo.outputPath(`developer-integrations-${locale}-example.png`) });
});
