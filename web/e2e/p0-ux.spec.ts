import AxeBuilder from "@axe-core/playwright";
import { expect, test, type Page } from "@playwright/test";
import { mkdirSync } from "node:fs";
import { join } from "node:path";
import { openSessionDetails } from "../record/support/ui-locators.mjs";

const SCREENSHOT_DIR = process.env.P0_UX_SCREENSHOT_DIR?.trim();

async function maybeCapture(page: Page, filename: string) {
  if (!SCREENSHOT_DIR) return;
  mkdirSync(SCREENSHOT_DIR, { recursive: true });
  await page.screenshot({ path: join(SCREENSHOT_DIR, filename), fullPage: true });
}

async function assertNoHorizontalOverflow(page: Page) {
  const overflow = await page.evaluate(() => document.documentElement.scrollWidth - document.documentElement.clientWidth);
  expect(overflow).toBeLessThanOrEqual(1);
}

async function assertNoSeriousA11yViolations(page: Page, context: string) {
  const result = await new AxeBuilder({ page })
    // Base UI Dialog mounts non-visible focus-guard sentinels (`aria-hidden="true" tabindex="0"`)
    // around non-modal inline CopilotDock panels; exclude those upstream sentinels here while
    // keeping full WCAG 2.1 AA checks on all product and @awaken/ui controls.
    .exclude("[data-base-ui-focus-guard]")
    .withTags(["wcag2a", "wcag2aa", "wcag21a", "wcag21aa"])
    .analyze();
  const blocking = result.violations.filter((v) => v.impact === "critical" || v.impact === "serious");
  expect(blocking, `${context}: ${blocking.map((v) => `${v.id} (${v.impact}): ${v.help}`).join("; ")}`).toEqual([]);
}

test("Sidebar collapses with live badges, persists across reload, and stays full-width at 390px mobile", async ({ page }) => {
  await page.setViewportSize({ width: 1440, height: 900 });
  await page.route(/\/v1\/(?:workspaces\/[^/]+\/)?config\/agents(?:\?|$)/, (route) => {
    if (route.request().method() !== "GET") return route.continue();
    return route.fulfill({
      status: 200,
      json: {
        data: [
          { id: "draft-a", name: "Draft A", model: "gpt-5", tools: [], plugins: [], published: false, archived_at: null },
          { id: "pub-b", name: "Published B", model: "gpt-5", tools: [], plugins: [], published: true, archived_at: null },
        ],
      },
    });
  });
  await page.route(/\/v1\/(?:workspaces\/[^/]+\/)?sessions(?:\?|$)/, (route) => {
    if (route.request().method() !== "GET") return route.continue();
    return route.fulfill({
      status: 200,
      json: {
        data: [
          {
            id: "ses_live_p0",
            type: "session",
            title: "Active Incident Triage",
            status: "running",
            agent: { id: "pub-b", name: "Published B", type: "agent", version: 1 },
            environment_id: "env_default",
            created_at: "2026-12-17T00:00:00Z",
            updated_at: "2026-12-17T00:00:00Z",
            archived_at: null,
          },
        ],
      },
    });
  });

  await page.goto("/w/default/overview");
  const sidebar = page.locator("aside.sidebar");
  await expect(sidebar).toBeVisible();
  await expect(sidebar.getByRole("link", { name: /Agents/ }).locator(".nav-badge")).toHaveText("1");
  await expect(sidebar.getByRole("link", { name: /Sessions/ }).locator(".nav-badge")).toHaveText("1");
  await maybeCapture(page, "01-overview-dark-1440.png");
  await assertNoSeriousA11yViolations(page, "Overview dark expanded");

  // Collapse sidebar -> width narrows, accessible link names remain intact, state persists across reload.
  await sidebar.getByRole("button", { name: "Collapse sidebar", exact: true }).click();
  await expect(sidebar).toHaveAttribute("data-collapsed", "true");
  await expect(sidebar.getByRole("link", { name: /Agents/ })).toBeVisible();
  await maybeCapture(page, "02-overview-collapsed-sidebar-1440.png");

  await page.reload();
  await expect(sidebar).toHaveAttribute("data-collapsed", "true");

  // Switch to 390px mobile while collapsed -> mobile nav must remain full viewport width with zero horizontal overflow!
  await page.setViewportSize({ width: 390, height: 844 });
  const mobileBox = await sidebar.boundingBox();
  expect(mobileBox).not.toBeNull();
  expect(Math.round(mobileBox!.width)).toBeGreaterThanOrEqual(388);
  await expect(sidebar.locator(".mobile-nav select")).toBeVisible();
  await assertNoHorizontalOverflow(page);
  await maybeCapture(page, "03-overview-mobile-390-collapsed.png");

  // Return to desktop and expand back cleanly.
  await page.setViewportSize({ width: 1440, height: 900 });
  await sidebar.getByRole("button", { name: "Expand sidebar", exact: true }).click();
  await expect(sidebar).not.toHaveAttribute("data-collapsed", "true");
});

test("Overview Needs You covers running Sessions and blocked models with ?from=overview return loops", async ({ page }) => {
  await page.setViewportSize({ width: 1440, height: 900 });
  await page.route(/\/v1\/(?:workspaces\/[^/]+\/)?config\/executable-models(?:\?|$)/, (route) => {
    if (route.request().method() !== "GET") return route.continue();
    return route.fulfill({
      status: 200,
      json: [
        {
          model_id: "claude-sonnet-4-6",
          provider_id: "anthropic",
          readiness: "unavailable",
          reason: "missing_credential",
        },
      ],
    });
  });
  await page.route(/\/v1\/(?:workspaces\/[^/]+\/)?sessions(?:\?|$)/, (route) => {
    if (route.request().method() !== "GET") return route.continue();
    return route.fulfill({
      status: 200,
      json: {
        data: [
          {
            id: "ses_needs_you",
            type: "session",
            title: "Production Rollout Check",
            status: "running",
            agent: { id: "ops-agent", name: "Ops Agent", type: "agent", version: 1 },
            environment_id: "env_default",
            created_at: "2026-12-17T00:00:00Z",
            updated_at: "2026-12-17T00:00:00Z",
            archived_at: null,
          },
        ],
      },
    });
  });

  await page.goto("/w/default/overview");
  const needsYou = page.locator("section.needs-you-panel");
  await expect(needsYou).toBeVisible();
  await expect(needsYou).toContainText("No executable model is ready");
  await expect(needsYou).toContainText("Production Rollout Check");

  // Return loop 1: Overview -> Models -> Return to Overview.
  await needsYou.getByRole("link", { name: /Inspect models/ }).click();
  await expect(page).toHaveURL(/\/w\/default\/models\?from=overview$/);
  const returnBar = page.locator(".console-return-bar");
  await expect(returnBar).toBeVisible();
  await returnBar.getByRole("link", { name: "Return to Overview" }).click();
  await expect(page).toHaveURL(/\/w\/default\/overview$/);

  // Return loop 2: Overview -> Session -> Return to Overview.
  await needsYou.getByRole("link", { name: /Open Session/ }).click();
  await expect(page).toHaveURL(/\/w\/default\/sessions\/ses_needs_you\?from=overview$/);
  await expect(returnBar).toBeVisible();
  await returnBar.getByRole("link", { name: "Return to Overview" }).click();
  await expect(page).toHaveURL(/\/w\/default\/overview$/);
});

test("SessionDetail collapses consecutive completed tool calls in ToolCallGroup, preserves error cards, and returns from AgentEditor", async ({ page }) => {
  await page.setViewportSize({ width: 1440, height: 900 });
  const sid = "ses_tool_group_p0";
  await page.route(new RegExp(`/v1/(?:workspaces/[^/]+/)?sessions/${sid}(?:\\?|$)`), (route) => {
    if (route.request().method() !== "GET") return route.continue();
    return route.fulfill({
      status: 200,
      json: {
        id: sid,
        type: "session",
        title: "Repository Audit Run",
        status: "idle",
        agent: {
          id: "audit-agent",
          name: "Audit Agent",
          type: "agent",
          version: 2,
          model: { id: "claude-sonnet-4-6" },
          tools: [{ type: "agent_toolset_20260401" }],
          mcp_servers: [],
          skills: [],
        },
        environment_id: "env_default",
        created_at: "2026-12-17T00:00:00Z",
        updated_at: "2026-12-17T00:00:00Z",
        archived_at: null,
        metadata: {},
        resources: [],
        outcome_evaluations: [],
        stats: {},
        usage: {},
        vault_ids: [],
      },
    });
  });
  await page.route(new RegExp(`/v1/(?:workspaces/[^/]+/)?sessions/${sid}/events(?:\\?|$)`), (route) => {
    if (route.request().method() !== "GET") return route.continue();
    return route.fulfill({
      status: 200,
      json: {
        data: [
          { id: "ev_u1", type: "user.message", content: [{ type: "text", text: "Audit config files and check write guard." }] },
          { id: "ev_t1", type: "agent.tool_use", name: "read", input: { file_path: "Cargo.toml" } },
          { id: "ev_r1", type: "agent.tool_result", tool_use_id: "ev_t1", content: [{ type: "text", text: "[workspace]" }], is_error: false },
          { id: "ev_t2", type: "agent.tool_use", name: "grep", input: { pattern: "awaken-ui" } },
          { id: "ev_r2", type: "agent.tool_result", tool_use_id: "ev_t2", content: [{ type: "text", text: "Cargo.toml:31" }], is_error: false },
          { id: "ev_t3", type: "agent.tool_use", name: "list_skills", input: {} },
          { id: "ev_r3", type: "agent.tool_result", tool_use_id: "ev_t3", content: [{ type: "text", text: "[]" }], is_error: false },
          { id: "ev_t4", type: "agent.tool_use", name: "bash", input: { command: "rm -rf /tmp/test" } },
          { id: "ev_r4", type: "agent.tool_result", tool_use_id: "ev_t4", content: [{ type: "text", text: "Blocked by state machine policy." }], is_error: true },
          { id: "ev_a1", type: "agent.message", content: [{ type: "text", text: "Inspection completed; unsafe write command was blocked." }] },
          { id: "ev_idle", type: "session.status_idle", stop_reason: { type: "end_turn" }, stop_details: null },
        ],
      },
    });
  });

  await page.goto(`/w/default/sessions/${sid}?from=overview`);
  const group = page.locator(".ui-chat-tool-group");
  await expect(group).toBeVisible();
  const groupToggle = group.locator("> button");
  await expect(groupToggle).toHaveAttribute("aria-expanded", "false");
  await expect(groupToggle).toContainText("3 tool calls · read, grep, list_skills");

  // Error tool call stays standalone and immediately inspectable outside the collapsed group.
  const failedCard = page.locator('section[data-tool="bash"]');
  await expect(failedCard).toBeVisible();
  await expect(failedCard).toContainText("error");
  await maybeCapture(page, "04-session-tool-group-collapsed-1440.png");
  await assertNoSeriousA11yViolations(page, "SessionDetail with ToolCallGroup");

  // Expand ToolCallGroup -> all 3 read-only tool cards appear cleanly.
  await groupToggle.click();
  await expect(groupToggle).toHaveAttribute("aria-expanded", "true");
  await expect(group.locator(".ui-chat-tool")).toHaveCount(3);
  await maybeCapture(page, "05-session-tool-group-expanded-1440.png");

  // Open Trace -> Configuration disclosure -> click Agent config link -> arrives on AgentEditor with Return to Session bar!
  await openSessionDetails(page, "Configuration");
  await page.getByRole("navigation", { name: "Open current Agent configuration" }).getByRole("link", { name: /Model & instructions/ }).click();
  await expect(page).toHaveURL(new RegExp(`/w/default/agents/audit-agent\\?view=design&section=instructions&from=session%3A${sid}$`));
  const returnBar = page.locator(".console-return-bar");
  await expect(returnBar).toBeVisible();
  await returnBar.getByRole("link", { name: "Return to Session" }).click();
  await expect(page).toHaveURL(new RegExp(`/w/default/sessions/${sid}$`));
});

test("Agents list filters by Published and Drafts status buckets and persists selection in URL", async ({ page }) => {
  await page.setViewportSize({ width: 1440, height: 900 });
  await page.route(/\/v1\/(?:workspaces\/[^/]+\/)?config\/agents(?:\?|$)/, (route) => {
    if (route.request().method() !== "GET") return route.continue();
    return route.fulfill({
      status: 200,
      json: {
        data: [
          { id: "pub-alpha", name: "Published Alpha", model: "gpt-5", tools: [], plugins: [], published: true, archived_at: null },
          { id: "draft-beta", name: "Draft Beta", model: "gpt-5", tools: [], plugins: [], published: false, archived_at: null },
        ],
      },
    });
  });

  await page.goto("/w/default/agents");
  const table = page.locator("table.ui-data-grid__table");
  await expect(page.getByText("All (2)")).toBeVisible();
  await expect(page.getByText("Published (1)")).toBeVisible();
  await expect(page.getByText("Drafts (1)")).toBeVisible();
  await maybeCapture(page, "06-agents-buckets-1440.png");
  await assertNoSeriousA11yViolations(page, "Agents status buckets");

  await page.getByText("Published (1)").click();
  await expect(page).toHaveURL(/status=published/);
  await expect(table.getByRole("link", { name: "Published Alpha" })).toBeVisible();
  await expect(table.getByRole("link", { name: "Draft Beta" })).toHaveCount(0);

  await page.reload();
  await expect(table.getByRole("link", { name: "Published Alpha" })).toBeVisible();
  await expect(table.getByRole("link", { name: "Draft Beta" })).toHaveCount(0);

  await page.getByText("Drafts (1)").click();
  await expect(page).toHaveURL(/status=draft/);
  await expect(table.getByRole("link", { name: "Draft Beta" })).toBeVisible();
  await expect(table.getByRole("link", { name: "Published Alpha" })).toHaveCount(0);
});

test("Sessions list supports bucket counts, SearchField Escape/clear, Combobox clearable filter, and empty state", async ({ page }) => {
  await page.setViewportSize({ width: 1440, height: 900 });
  await page.route(/\/v1\/(?:workspaces\/[^/]+\/)?sessions(?:\?|$)/, (route) => {
    if (route.request().method() !== "GET") return route.continue();
    return route.fulfill({
      status: 200,
      json: {
        data: [
          {
            id: "ses_alpha",
            type: "session",
            title: "Alpha Billing Audit",
            status: "running",
            agent: { id: "billing-agent", name: "Billing Agent", type: "agent", version: 1 },
            environment_id: "env_default",
            created_at: "2026-12-17T00:00:00Z",
            updated_at: "2026-12-17T00:00:00Z",
            archived_at: null,
          },
          {
            id: "ses_beta",
            type: "session",
            title: "Beta Docs Sync",
            status: "idle",
            agent: { id: "docs-agent", name: "Docs Agent", type: "agent", version: 1 },
            environment_id: "env_default",
            created_at: "2026-12-17T00:00:00Z",
            updated_at: "2026-12-17T00:00:00Z",
            archived_at: null,
          },
        ],
      },
    });
  });

  await page.goto("/w/default/sessions");
  await expect(page.getByText("All (2)")).toBeVisible();
  await expect(page.getByText("Running (1)")).toBeVisible();
  await maybeCapture(page, "07-sessions-filters-dark-1440.png");
  await assertNoSeriousA11yViolations(page, "Sessions filters");

  // SearchField filter + Escape key clears search cleanly.
  const search = page.getByPlaceholder("Filter sessions…");
  await search.fill("Billing");
  await expect(page.getByText("Alpha Billing Audit")).toBeVisible();
  await expect(page.getByText("Beta Docs Sync")).toHaveCount(0);
  await search.press("Escape");
  await expect(search).toHaveValue("");
  await expect(page.getByText("Beta Docs Sync")).toBeVisible();

  // SearchField zero-match empty state + inline × clear button.
  await search.fill("nonexistent-session-xyz");
  await expect(page.getByText("Alpha Billing Audit")).toHaveCount(0);
  await page.getByRole("button", { name: "Clear search", exact: true }).click();
  await expect(page.getByText("Alpha Billing Audit")).toBeVisible();

  // Combobox Agent filter + clearable × button restores full list.
  const agentBox = page.getByPlaceholder("All agents");
  await agentBox.click();
  await page.getByRole("option", { name: /Docs Agent/ }).click();
  await expect(page.getByText("Beta Docs Sync")).toBeVisible();
  await expect(page.getByText("Alpha Billing Audit")).toHaveCount(0);
  await page.locator(".sessions-agent-combobox").getByRole("button", { name: "Clear", exact: true }).click();
  await expect(page.getByText("Alpha Billing Audit")).toBeVisible();
  await page.keyboard.press("Escape");
  await expect(page.locator(".ui-combobox__popup")).toHaveCount(0);

  // Mobile 390px layout check on Sessions filter controls.
  await page.setViewportSize({ width: 390, height: 844 });
  await expect.poll(() => page.evaluate(() => document.documentElement.scrollWidth - document.documentElement.clientWidth)).toBeLessThanOrEqual(1);
  await assertNoHorizontalOverflow(page);
  await maybeCapture(page, "08-sessions-mobile-390.png");
});

test("Wide-screen Assistant dock covers Escape priority (CommandPalette & Drawer), dismissible context switch, Escape close, and full-page jump", async ({ page }) => {
  await page.setViewportSize({ width: 1440, height: 900 });
  await page.goto("/w/default/overview");

  await page.locator(".topbar").getByRole("button", { name: "Console Assistant", exact: true }).click();
  const panel = page.locator(".assistant-fab-panel");
  await expect(panel).toBeVisible();

  // Wide desktop dock pins flush to the right edge below the 52px topbar.
  const box = await panel.boundingBox();
  expect(box).not.toBeNull();
  expect(Math.round(box!.y)).toBe(52);
  expect(Math.round(box!.x + box!.width)).toBe(1440);
  await maybeCapture(page, "09-overview-assistant-docked-1440.png");
  await assertNoSeriousA11yViolations(page, "Docked Console Assistant");

  // 1. Escape closes CommandPalette first without closing docked Assistant.
  await page.keyboard.press("Control+k");
  const palette = page.getByRole("dialog", { name: "Command palette", exact: true });
  await expect(palette).toBeVisible();
  await page.keyboard.press("Escape");
  await expect(palette).toHaveCount(0);
  await expect(panel).toBeVisible();

  // 2. SPA navigation to Agents -> New agent keeps dock open, announces context switch, and Dismiss clears the strip.
  await page.locator("aside.sidebar").getByRole("link", { name: /Agents/ }).click();
  await expect(page).toHaveURL(/\/w\/default\/agents$/);
  await expect(panel).toBeVisible();
  const switchNotice = panel.locator(".ui-copilot-dock__context-switch");
  await expect(switchNotice).toBeVisible();
  await page.getByRole("button", { name: /New agent/ }).click();
  await expect(page).toHaveURL(/\/w\/default\/agents\/new$/);
  await expect(panel).toBeVisible();
  await expect(switchNotice).toContainText("Context switched to Agent.");
  await maybeCapture(page, "10-agent-editor-assistant-docked-1440.png");
  await switchNotice.getByRole("button", { name: "Dismiss", exact: true }).click();
  await expect(switchNotice).toHaveCount(0);

  // 3. Opening a ContextDrawer (Model settings) and pressing Escape closes only the drawer, not the docked Assistant.
  await page.locator(".context-panel").getByRole("button", { name: /Model/ }).click();
  const drawer = page.locator(".context-drawer[data-open]");
  await expect(drawer).toBeVisible();
  await page.keyboard.press("Escape");
  await expect(drawer).toHaveCount(0);
  await expect(panel).toBeVisible();

  // 4. Focusing inside the docked Assistant and pressing Escape (with no higher overlay) closes it cleanly.
  await panel.locator("button.assistant-fab-x").focus();
  await page.keyboard.press("Escape");
  await expect(panel).not.toBeVisible();

  // 5. Re-open and click "Open full page" -> navigates to /w/default/assistant.
  await page.locator(".topbar").getByRole("button", { name: "Console Assistant", exact: true }).click();
  await expect(panel).toBeVisible();
  await panel.getByRole("button", { name: "Open full page", exact: true }).click();
  await expect(page).toHaveURL(/\/w\/default\/assistant$/);
});

test("Light theme, Chinese, and RTL Arabic visual & layout verification", async ({ page }) => {
  await page.setViewportSize({ width: 1440, height: 900 });
  await page.route(/\/v1\/(?:workspaces\/[^/]+\/)?sessions(?:\?|$)/, (route) => {
    if (route.request().method() !== "GET") return route.continue();
    return route.fulfill({
      status: 200,
      json: {
        data: [
          {
            id: "ses_rtl_1",
            type: "session",
            title: "Production Incident Review",
            status: "running",
            agent: { id: "ops-agent", name: "Ops Agent", type: "agent", version: 1 },
            environment_id: "env_default",
            created_at: "2026-12-17T00:00:00Z",
            updated_at: "2026-12-17T00:00:00Z",
            archived_at: null,
          },
        ],
      },
    });
  });

  await page.goto("/w/default/overview");
  await expect(page.locator("section.needs-you-panel")).toBeVisible();

  // Switch to Dark theme + Chinese via real Account preferences menu.
  await page.locator("button.identity-trigger").click();
  await page.getByRole("combobox", { name: "Language", exact: true }).selectOption("zh");
  await page.getByRole("combobox", { name: /Appearance|外观/ }).selectOption("dark");
  await page.keyboard.press("Escape");
  await expect(page.locator("html")).toHaveAttribute("data-theme", "dark");
  await expect(page.locator("section.needs-you-panel")).toContainText("需要关注");
  await assertNoHorizontalOverflow(page);
  await assertNoSeriousA11yViolations(page, "Overview Dark Chinese");
  await maybeCapture(page, "11-overview-dark-zh-1440.png");

  // Switch to Light theme + Arabic RTL + docked Assistant.
  await page.locator("button.identity-trigger").click();
  await page.getByRole("combobox", { name: /外观|Appearance/ }).selectOption("light");
  await page.getByRole("combobox", { name: /语言|Language/ }).selectOption("ar");
  await page.keyboard.press("Escape");
  await expect(page.locator("html")).toHaveAttribute("dir", "rtl");
  await expect(page.locator("html")).toHaveAttribute("data-theme", "light");
  await page.locator(".topbar button.assistant-fab").click();
  await expect(page.locator(".assistant-fab-panel")).toBeVisible();
  await assertNoHorizontalOverflow(page);
  await assertNoSeriousA11yViolations(page, "Overview Light Arabic RTL");
  await maybeCapture(page, "12-overview-light-ar-rtl-docked-1440.png");
});
