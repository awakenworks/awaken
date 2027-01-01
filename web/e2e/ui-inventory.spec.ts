import { expect, test } from "@playwright/test";
import { openAgentRunDialog, openAgentConfiguration } from "./agent-editor-journey";

import AxeBuilder from "@axe-core/playwright";
import { AGENTS_LOCALES } from "../src/i18n";
import { NAV, hasSurface, navPath, visibleNavigation } from "../src/lib/navigation/paths";
import { authoredAgents } from "../src/lib/visible-agents";
import { betaForPath } from "../src/lib/api/client";

// The existing UI inventory owns page presentation checks for ordinary and
// production acceptance. NAV and capability discovery select the same pages;
// no parallel route list or second all-page audit is maintained. Real acceptance
// selects these read-only cases and disables private capture in its config.
for (const variant of [{ locale: "en", width: 1440, height: 1000 }, { locale: "en", width: 390, height: 844 }, { locale: "en", width: 768, height: 1024 }, { locale: "zh", width: 390, height: 844 }, { locale: "ja", width: 1440, height: 1000 }, { locale: "ar", width: 1280, height: 900 }, { locale: "ar", width: 390, height: 844 }] as const) {
  test(`all available pages have coherent landmarks and accessible controls (${variant.locale}, ${variant.width}px)`, async ({ page, request }, testInfo) => {
    test.setTimeout(240_000);
    // DT-PAGE: each discovered page × desktop/phone/RTL -> reachable main+one
    // primary heading, no runtime render exception, no horizontal document
    // overflow, and no serious/critical automated WCAG violation. Capability
    // absence is recorded separately, never treated as successful page access.
    // Landing and available real detail views share the same rules. Missing
    // fixture data is an explicit exclusion, never a passed detail view;
    // mutation recovery and real provider tasks have their own journey tests.
    await page.setViewportSize({ width: variant.width, height: variant.height });
    await page.addInitScript(locale => { localStorage.setItem("awaken.console.locale", locale); }, variant.locale);
    const capabilityRead = await request.get("/v1/config/capabilities");
    expect(capabilityRead.ok()).toBe(true);
    const capabilities = await capabilityRead.json();
    const navigation = visibleNavigation(capabilities);
    const sessions = await (await request.get("/v1/sessions", { headers: { "anthropic-beta": betaForPath("/v1/sessions")! } })).json();
    const targets: Array<{ key: string; path: string }> = navigation.map(item => ({ key: item.key, path: navPath(item, "default") }));
    const excludedDetails: string[] = [];
    targets.push({ key: "new-agent", path: "/w/default/agents/new" });
    if (sessions.data?.[0]?.id) targets.push({ key: "session-detail", path: `/w/default/sessions/${encodeURIComponent(sessions.data[0].id)}` });
    else excludedDetails.push("session-detail: no real Session in this fixture");
    const agentRead = await request.get("/v1/config/agents");
    expect(agentRead.ok()).toBe(true);
    const agent = authoredAgents((await agentRead.json()).data)[0];
    if (agent) targets.push({ key: "agent-detail", path: `/w/default/agents/${encodeURIComponent(agent.id)}` });
    else excludedDetails.push("agent-detail: no authored Agent in this fixture");
    if (hasSurface(capabilities, "managed_runtime")) {
      targets.push({ key: "assistant", path: "/w/default/assistant" });
      const runtimeRead = await request.get("/v1/capabilities");
      expect(runtimeRead.ok()).toBe(true);
      if ((await runtimeRead.json()).dreams?.enabled) {
        const dreamRead = await request.get("/v1/dreams?limit=1", { headers: { "anthropic-beta": betaForPath("/v1/dreams")! } });
        expect(dreamRead.ok()).toBe(true);
        const dream = (await dreamRead.json()).data?.[0];
        if (dream) targets.push({ key: "dream-detail", path: `/w/default/memory/dreams/${encodeURIComponent(dream.id)}` });
        else excludedDetails.push("dream-detail: no real Dream in this fixture");
      } else excludedDetails.push("dream-detail: capability unavailable");
    }
    const findings: unknown[] = [];
    const exceptions: string[] = [];
    page.on("pageerror", error => exceptions.push(error.message));
    const pendingReads = new Set<unknown>();
    let lastRead = Date.now();
    let inspectedPath = "";
    page.on("request", request => {
      if (["fetch", "xhr"].includes(request.resourceType()) && request.method() === "GET"
        && new URL(request.url()).pathname.startsWith("/v1/")
        && !request.headers()["accept"]?.includes("text/event-stream")
        && new URL(request.frame().url()).pathname === inspectedPath) {
        pendingReads.add(request); lastRead = Date.now();
      }
    });
    for (const event of ["requestfinished", "requestfailed"] as const) page.on(event, request => {
      if (pendingReads.delete(request)) lastRead = Date.now();
    });
    for (const target of targets) {
      const before = exceptions.length;
      // DT-PAGE-READ: a late poll from the previous document can start after
      // reset but before the next navigation commits. Bind tracked reads to
      // the document pathname at request time; only the inspected page's
      // initial reads are prerequisites. Keep every axe/page/locale rule.
      inspectedPath = target.path.split("?")[0]!;
      pendingReads.clear();
      lastRead = Date.now();
      await page.goto(target.path);
      const definition = AGENTS_LOCALES.find(locale => locale.id === variant.locale)!;
      await expect(page.locator("html")).toHaveAttribute("lang", "htmlLang" in definition ? definition.htmlLang : definition.id);
      await expect(page.locator("html")).toHaveAttribute("dir", variant.locale === "ar" ? "rtl" : "ltr");
      await expect(page.getByRole("main")).toBeVisible();
      await expect(page.getByRole("heading", { level: 1 })).toHaveCount(1);
      // Header chrome can mount before a lazy route. Require actual route
      // content and the existing shared loading owners to settle; matching an
      // English loading string falsely passed in translated/normalized copy.
      const main = page.getByRole("main");
      await expect(main.locator(".content-inner > :not(.page-purpose)")).not.toHaveCount(0);
      await expect(main.locator(".ui-skeleton-bar, .ui-state--loading")).toHaveCount(0);
      await expect.poll(() => pendingReads.size === 0 && Date.now() - lastRead >= 250,
        { message: "initial owner reads must settle before page inspection", timeout: 15_000 }).toBe(true);
      // SSE and later ordinary polling do not block this observation. This is
      // presentation readiness, not provider or business acceptance.
      await page.waitForFunction(() => document.fonts.status === "loaded");
      const axe = await new AxeBuilder({ page }).withTags(["wcag2a", "wcag2aa", "wcag21a", "wcag21aa"]).analyze();
      const overflow = await page.evaluate(() => document.documentElement.scrollWidth > innerWidth + 1);
      const violations = axe.violations.map(item => ({ id: item.id, impact: item.impact, nodes: item.nodes.map(node => ({ target: node.target, summary: node.failureSummary })) }));
      findings.push({ ...target, overflow, renderErrors: exceptions.slice(before), violations });
      if (variant.locale === "en") await page.screenshot({ path: testInfo.outputPath(`${target.key}.png`), fullPage: false });
    }
    await testInfo.attach("page-audit", { contentType: "application/json", body: Buffer.from(JSON.stringify({ variant, excluded: NAV.filter(item => !navigation.some(available => available.key === item.key)).map(item => item.key), excludedDetails, findings }, null, 2)) });
    const failures = (findings as {key: string; overflow: boolean; renderErrors: string[]; violations: {impact: string}[]}[]).filter(item => item.overflow || item.renderErrors.length || item.violations.some(violation => ["serious", "critical"].includes(violation.impact)));
    expect(failures).toEqual([]);
  });
}

test("Agent configuration exposes every controllable capability by user intent", async ({ page }, testInfo) => {
  await page.setViewportSize({ width: 1280, height: 900 });
  await page.goto("/w/default/agents/new?view=design");
  await expect(page.getByRole("button", { name: "Try run", exact: true })).toBeVisible();
  await expect(page.getByRole("button", { name: "Publish", exact: true })).toBeVisible();
  const panel = page.getByRole("complementary", { name: "This Agent uses", exact: true });
  for (const row of ["Model", "Tools", "MCP servers", "Skills", "Memory & files", "Run Environment", "Required secrets"]) {
    await expect(panel.getByRole("button", { name: new RegExp(`^${row.replace("&", "\\&")}(\\s|$)`) })).toBeVisible();
  }

  // The human-readable API identity is directly visible in the original form;
  // there is no one-field disclosure or second generated-id editor.
  await expect(page.getByPlaceholder("coding-agent")).toBeVisible();
  await expect(page.getByLabel("Name", { exact: true })).toBeVisible();

  // The first run (task and Environment) belongs to the one run dialog.
  await openAgentRunDialog(page);
  await expect(page.getByLabel("Task sent to the new Session")).toBeHidden();
  await page.getByRole("button", { name: "Publish and run", exact: true }).click();
  await expect(page.getByLabel("Task sent to the new Session")).toBeVisible();
  await expect(page.getByLabel("Test Environment", { exact: true })).toBeVisible();
  await openAgentConfiguration(page);
  // The existing UI inventory also owns the exact editor capture: real rendered
  // controls, controlled local data, no fabricated interface or production claim.
  await expect(page.locator("main .ui-skeleton-bar, main .ui-state--loading")).toHaveCount(0);
  await testInfo.attach("agent-editor-desktop.png", {
    body: await page.screenshot({ fullPage: true }), contentType: "image/png",
  });

  // Every capability lives in a context-panel drawer or under Advanced.
  await openAgentConfiguration(page, "model");
  await expect(page.getByText(/Context window policy/)).toBeVisible();
  await page.getByRole("switch", { name: "Auto-compaction" }).check();
  const compact = page.locator(".behavior-card", { hasText: "Auto-compaction" });
  await expect(compact.getByText("Compaction instructions", { exact: true })).toBeVisible();
  await expect(compact.locator("textarea").first()).toBeVisible();

  await openAgentConfiguration(page, "knowledge");
  const memory = page.locator(".behavior-card", { hasText: "Memory extraction & recall tuning" });
  await memory.getByRole("switch").check();
  await expect(memory.getByText("Extraction task prompt", { exact: true })).toBeVisible();
  await expect(memory.locator("textarea").first()).toBeVisible();

  await openAgentConfiguration(page, "orchestration");
  await page.getByRole("switch", { name: "Agent behavior state machine" }).check();
  const machine = page.locator(".behavior-card", { hasText: "Agent behavior state machine" });
  await expect(machine.getByRole("button", { name: /Background-task reminder/ })).toBeVisible();
  await expect(machine.getByRole("button", { name: /Todo reminder/i })).toBeVisible();

  await openAgentConfiguration(page, "tools");
  // Typed ToolSet authoring owns permissions after the legacy editor removal.
  await expect(page.getByText("Permission preset", { exact: true })).toBeVisible();
  // The tool ID is stable; its current catalog description is product copy.
  await expect(page.getByRole("checkbox", { name: /^bash\b/ })).toBeVisible();
  // Advanced policies are collapsed initially; expansion exposes the same
  // canonical tool controls without adding another authoring surface.
  await page.getByText("Advanced tool presentation and background policies", { exact: true }).click();
  await expect(page.getByRole("button", { name: /override an MCP tool/ })).toBeVisible();

  await openAgentConfiguration(page, "integrations");
  await expect(page.getByRole("heading", { name: "MCP integrations" })).toBeVisible();
  await expect(page.getByRole("link", { name: "MCP connection and ToolSet guide" }))
    .toHaveAttribute("href", "https://awakenworks.com/docs/agents/protocols/mcp/");
  await expect(page.getByRole("heading", { name: "Skill bindings" })).toBeVisible();
  // I5 unsaved binding + named X control -> only that draft row is removed;
  // no publication or server mutation is needed to exercise this local action.
  await page.getByRole("button", { name: "Skill", exact: true }).click();
  const removeSkill = page.getByRole("button", { name: "Remove Skill 1", exact: true });
  await expect(removeSkill.locator('svg[data-icon="X"]')).toHaveAttribute("aria-hidden", "true");
  await removeSkill.click();
  await expect(removeSkill).toHaveCount(0);
  await expect(page.getByText(/state only the goal/)).toBeVisible();

  // The lossless source view is a utility of the same configuration.
  await openAgentConfiguration(page, "source");
  await expect(page.getByLabel("Agent JSON")).toBeVisible();
  await expect(page.getByText(/Lossless Agent object view/)).toBeVisible();

  const runDialog = await openAgentRunDialog(page);
  await runDialog.getByRole("button", { name: "Try the draft", exact: true }).click();
  await expect(page.getByText(/Complete the runnable fields to Try/)).toBeVisible();
});

// Cause/effect inventory: each authoritative aggregate exposes exactly one primary
// creation/setup entry and its complete pre-commit form. Provider setup owns model
// connection; inference credentials owns Claude setup-token; no MCP catalog parallel
// path is expected.
test("Primary create flows disclose their required configuration before commit", async ({ page }) => {
  const flows = [
    { path: "/w/default/environments", button: /New environment/, heading: /New environment/ },
    { path: "/w/default/memory", button: /New memory store/, heading: /New memory store/ },
    { path: "/w/default/sessions", button: /New session/, heading: /New session/ },
    { path: "/w/default/deployments", button: /New deployment/, heading: /New deployment/ },
    { path: "/w/default/models#models-advanced", button: /Claude Code setup token/, heading: /Add Claude Code setup token/ },
  ];
  for (const flow of flows) {
    await page.goto(flow.path);
    await page.getByRole("button", { name: flow.button }).click();
    const modal = page.getByRole("dialog");
    await expect(modal.getByRole("heading", { name: flow.heading })).toBeVisible();
    await expect(modal.locator("input,textarea,select,button").first()).toBeVisible();
  }

  await page.goto("/w/default/models");
  await expect(page.getByRole("button", { name: "Add model access", exact: true })).toBeVisible();

  await page.goto("/w/default/protocols");
  const consoleOrigin = new URL(page.url()).origin;
  const connectionAddresses = page.locator(".connection-address");
  await expect(connectionAddresses.nth(0)).toContainText(consoleOrigin);
  await expect(connectionAddresses.nth(1)).toContainText(`${consoleOrigin}/v1/sessions`);
  const copyBase = connectionAddresses.nth(0).getByRole("button", { name: "Copy Base URL" });
  await expect(copyBase).toBeVisible();
  // I4 clipboard permission granted + foreground page -> same control reports localized copied state,
  // with the shared Check replacing Copy and no character-based glyph override.
  await expect(copyBase.locator('svg[data-icon="Copy"]')).toHaveAttribute("aria-hidden", "true");
  await page.context().grantPermissions(["clipboard-read", "clipboard-write"]);
  await page.bringToFront();
  await copyBase.click();
  await expect(connectionAddresses.nth(0).getByRole("button", { name: "Copied" })
    .locator('svg[data-icon="Check"]')).toBeVisible();
  for (const protocol of ["Managed Agents", "Vercel AI SDK", "AG-UI", "A2A", "MCP Server"]) {
    await page.getByRole("navigation", { name: "Integration method" }).getByRole("link", { name: protocol, exact: true }).click();
    await expect(page.getByRole("region", { name: protocol, exact: true })).toBeVisible();
  }
  // A2A federation is a section of Developer integrations; its old address lands there.
  await page.goto("/w/default/a2a-servers");
  await expect(page).toHaveURL(/\/protocols#a2a-federation$/);
  await expect(page.getByRole("button", { name: "Inspect published card", exact: true })).toBeVisible();
  // Settings folded into the account menu and Models & credentials → Advanced.
  await page.goto("/w/default/settings");
  await expect(page).toHaveURL(/\/models#models-advanced$/);
  await expect(page.locator("details#models-advanced")).toHaveAttribute("open", "");
  // Topology decision table: embedded IAM mounts Access and its token action;
  // explicit no-login hides the navigation item. A direct link remains stable
  // and explains that the capability is unavailable, so a bookmark or copied
  // URL does not disappear into an unrelated page.
  await page.goto("/w/default/access");
  await expect(page).toHaveURL(/\/w\/default\/access$/);
  await expect(page.locator(".sidebar").getByRole("link", { name: "Access keys", exact: true, includeHidden: true })).toHaveCount(0);
  await expect(page.getByRole("heading", { name: "Not available in this deployment" })).toBeVisible();
  await expect(page.getByRole("button", { name: "Return to overview" })).toBeVisible();
  await expect(page.getByRole("button", { name: "Review available configuration" })).toBeVisible();
});

test("Protocol connection addresses stay readable on a narrow viewport", async ({ page }) => {
  await page.setViewportSize({ width: 390, height: 844 });
  await page.goto("/w/default/protocols");

  await expect(page.locator(".connection-address").nth(0).getByRole("button", { name: "Copy Base URL" })).toBeVisible();
  await expect(page.locator(".connection-address").nth(1).getByRole("button", { name: "Copy endpoint" })).toBeVisible();
  await expect.poll(() => page.evaluate(() => document.documentElement.scrollWidth <= window.innerWidth))
    .toBe(true);
});

test("shared command dialog preserves search, navigation and dismissal", async ({ page }) => {
  // R1 open -> focused input + bounded shared dialog; R2 query -> matching
  // product route; R3 Escape -> closed; R4 selection -> navigation + closed.
  await page.goto("/w/default/agents");
  const trigger = page.getByRole("button", { name: /Search/ }).first();
  // I3 shared search/close geometry retains open, keyboard focus, Escape and
  // route selection behavior. The package owns exhaustive SVG geometry checks.
  await expect(trigger.locator('svg[data-icon="Search"]')).toHaveAttribute("aria-hidden", "true");
  await trigger.click();
  const dialog = page.getByRole("dialog", { name: "Command palette" });
  const search = dialog.getByPlaceholder("Search pages and workflows…");
  await expect(search).toBeFocused();
  await search.fill("Sessions");
  await expect(dialog.getByRole("option", { name: /Sessions/ }).first()).toBeVisible();
  await page.keyboard.press("Escape");
  await expect(dialog).toHaveCount(0);
  await trigger.click();
  await search.fill("Sessions");
  await dialog.getByRole("option", { name: /Sessions/ }).first().click();
  await expect(page).toHaveURL(/\/sessions$/);
  await expect(dialog).toHaveCount(0);
});
