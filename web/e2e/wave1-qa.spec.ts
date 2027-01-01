import { expect, test } from "@playwright/test";

test("CommandPalette resets query on close/reopen, restores focus on Escape, and ignores CJK IME Enter", async ({ page }) => {
  await page.goto("/w/default/overview");
  const trigger = page.locator("button.search-box");
  await expect(trigger).toBeVisible();

  // 1. Trigger click -> type query -> Escape closes and restores focus to trigger.
  await trigger.click();
  const palette = page.getByRole("dialog", { name: "Command palette", exact: true });
  const combobox = palette.getByRole("combobox");
  await expect(combobox).toBeFocused();
  await combobox.fill("Models");
  await expect(combobox).toHaveValue("Models");

  await page.keyboard.press("Escape");
  await expect(palette).toHaveCount(0);
  await expect(trigger).toBeFocused();

  // 2. Re-open via trigger -> query was reset.
  await trigger.click();
  await expect(palette).toBeVisible();
  await expect(combobox).toHaveValue("");

  // 3. Close via parent shortcut toggle (Ctrl+K) while query is non-empty -> reopen resets query.
  await combobox.fill("Sessions");
  await expect(combobox).toHaveValue("Sessions");
  await page.keyboard.press("Control+k");
  await expect(palette).toHaveCount(0);

  await page.keyboard.press("Control+k");
  await expect(palette).toBeVisible();
  await expect(combobox).toHaveValue("");

  // 4. CJK IME composing Enter does NOT navigate or close the palette.
  await combobox.fill("Models");
  await expect(palette.getByRole("option", { name: /^Models\b/ })).toBeVisible();
  const urlBeforeIme = page.url();
  await combobox.evaluate((input) => {
    const event = new KeyboardEvent("keydown", {
      key: "Enter",
      bubbles: true,
      cancelable: true,
      isComposing: true,
    });
    Object.defineProperty(event, "keyCode", { value: 229 });
    input.dispatchEvent(event);
  });
  await expect(palette).toBeVisible();
  expect(page.url()).toBe(urlBeforeIme);

  // 5. Real Enter activates the matched route.
  await page.keyboard.press("Enter");
  await expect(palette).toHaveCount(0);
  await expect(page).toHaveURL(/\/w\/default\/models$/);
});

test("CommandPalette surfaces cached active agents/sessions, excludes archived/internal agents, and respects managed_runtime gate", async ({ page }) => {
  await page.route(/\/v1\/(?:workspaces\/[^/]+\/)?config\/agents(?:\?|$)/, (route) => {
    if (route.request().method() !== "GET") return route.continue();
    return route.fulfill({
      status: 200,
      json: {
        data: [
          { id: "__admin_assistant", name: "Console Assistant", model: "gpt-5", tools: [], plugins: [], published: true, archived_at: null },
          { id: "internal-probe", name: "Internal Probe", model: "gpt-5", tools: [], plugins: [], published: false, metadata: { "awaken.internal": "model-test" } },
          { id: "archived-bot", name: "Archived Bot", model: "gpt-5", tools: [], plugins: [], published: true, archived_at: "2026-01-01T00:00:00Z" },
          { id: "qa-active-agent", name: "QA Active Agent", model: "gpt-5", tools: [], plugins: [], published: true, archived_at: null },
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
            id: "sess_archived_qa",
            type: "session",
            title: "Archived QA Session",
            status: "terminated",
            agent: { id: "qa-active-agent", type: "agent", version: 1 },
            environment_id: "env_local",
            created_at: "2026-01-01T00:00:00Z",
            updated_at: "2026-01-01T00:00:00Z",
            archived_at: "2026-01-01T00:00:00Z",
          },
          {
            id: "sess_live_qa",
            type: "session",
            title: "Live QA Session",
            status: "running",
            agent: { id: "qa-active-agent", type: "agent", version: 1 },
            environment_id: "env_local",
            created_at: "2026-01-02T00:00:00Z",
            updated_at: "2026-01-02T00:00:00Z",
            archived_at: null,
          },
        ],
      },
    });
  });

  // Populate both TanStack Query caches in the same SPA session via sidebar navigation.
  await page.goto("/w/default/agents");
  await expect(page.getByRole("link", { name: "QA Active Agent" }).first()).toBeVisible();
  await page.locator("aside.sidebar").getByRole("link", { name: "Sessions", exact: true }).click();
  await expect(page.getByText("Live QA Session").first()).toBeVisible();

  // Open palette: archived/internal agents excluded; active cached agent navigates to exact route.
  await page.locator("button.search-box").click();
  const palette = page.getByRole("dialog", { name: "Command palette", exact: true });
  await expect(palette.getByRole("option", { name: /QA Active Agent/ })).toBeVisible();
  await expect(palette.getByRole("option", { name: /Live QA Session/ })).toBeVisible();
  await expect(palette.getByRole("option", { name: /Console Assistant/ })).toHaveCount(0);
  await expect(palette.getByRole("option", { name: /Internal Probe/ })).toHaveCount(0);
  await expect(palette.getByRole("option", { name: /Archived Bot/ })).toHaveCount(0);
  await expect(palette.getByRole("option", { name: /Archived QA Session/ })).toHaveCount(0);

  await palette.getByRole("option", { name: /QA Active Agent/ }).click();
  await expect(page).toHaveURL(/\/w\/default\/agents\/qa-active-agent$/);

  // Cached active session navigates to exact /w/:ws/sessions/:sid route.
  await page.locator("button.search-box").click();
  await expect(palette).toBeVisible();
  await palette.getByRole("option", { name: /Live QA Session/ }).click();
  await expect(page).toHaveURL(/\/w\/default\/sessions\/sess_live_qa$/);

  // With managed_runtime disabled, runtime nav items and cached sessions are hidden.
  await page.route(/\/config\/capabilities(?:\?|$)/, (route) => route.fulfill({
    status: 200,
    json: {
      identity: { mode: "no-login", authenticated: true, cloud_login_enabled: false },
      models: { byok_enabled: false, local_catalog_enabled: true, cloud_models_enabled: false, profile_authoring_enabled: true },
      surfaces: { managed_runtime: false, access_management: false },
    },
  }));
  await page.goto("/w/default/overview");
  await page.locator("button.search-box").click();
  await expect(palette).toBeVisible();
  await expect(palette.getByRole("option", { name: /^Overview\b/ })).toBeVisible();
  await expect(palette.getByRole("option", { name: /^Models\b/ })).toBeVisible();
  await expect(palette.getByRole("option", { name: /^Sessions\b/ })).toHaveCount(0);
  await expect(palette.getByRole("option", { name: /^Deployments\b/ })).toHaveCount(0);
  await expect(palette.getByRole("option", { name: /^Memory\b/ })).toHaveCount(0);
});

test("ApiProblemNotice copies exact correlation ID, keeps single live region, and toggles Diagnostic details on click", async ({ page }) => {
  await page.addInitScript(() => {
    const writes: string[] = [];
    (window as unknown as { __copiedTexts: string[] }).__copiedTexts = writes;
    Object.defineProperty(navigator, "clipboard", {
      configurable: true,
      value: {
        writeText: async (text: string) => {
          writes.push(text);
        },
      },
    });
  });

  await page.route(/\/config\/capabilities(?:\?|$)/, (route) => route.fulfill({
    status: 503,
    headers: { "x-request-id": "corr-wave1-qa-42" },
    json: { error: { type: "qa_probe_fault", message: "synthetic outage detail" } },
  }));

  await page.goto("/w/default/sessions");
  const alert = page.getByRole("alert");
  await expect(alert).toHaveCount(1);
  await expect(alert.locator(".api-problem-notice__surface")).toHaveAttribute("aria-live", "off");
  await expect(alert).toContainText("Correlation ID: corr-wave1-qa-42");

  // 1-click CopyButton copies exact correlation ID and updates accessible label to Copied.
  const copyButton = alert.getByRole("button", { name: "Copy", exact: true });
  await copyButton.click();
  await expect(alert.getByRole("button", { name: "Copied", exact: true })).toBeVisible();
  const copied = await page.evaluate(() => (window as unknown as { __copiedTexts: string[] }).__copiedTexts);
  expect(copied).toEqual(["corr-wave1-qa-42"]);

  // Diagnostic details stays collapsed by default and opens/closes on click.
  const details = alert.locator("details.ui-problem-notice__diagnostic");
  await expect(details).not.toHaveAttribute("open");
  await details.locator("summary").click();
  await expect(details).toHaveAttribute("open", "");
  await expect(details.locator("code")).toHaveText("qa_probe_fault");
  await expect(details.locator("p")).toHaveText("synthetic outage detail");
  await details.locator("summary").click();
  await expect(details).not.toHaveAttribute("open");
});
