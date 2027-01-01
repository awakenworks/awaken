import { expect, test, type Page } from "@playwright/test";
import { authoringFixture } from "./authoring-fixture";
import { logicalApiPath, navigateAppPath } from "./workspace";
import { NAV, navPath } from "../src/lib/navigation/paths";
import en from "../src/locales/en";
import zh from "../src/locales/zh";
import ja from "../src/locales/ja";
import ar from "../src/locales/ar";
import AxeBuilder from "@axe-core/playwright";

async function dreamComparisonFixture(page: Page) {
  await authoringFixture(page); const state = { failed: true };
  await page.route("**/v1/**", async route => {
    const path = logicalApiPath(route.request().url()).split("?")[0];
    if (path === "/v1/dreams/dream-a") return route.fulfill({ json: {
      id: "dream-a", type: "dream", status: "completed", created_at: "2026-11-04T00:00:00Z",
      inputs: [{ type: "memory_store", memory_store_id: "source-store" }, { type: "sessions", session_ids: [] }],
      outputs: [{ type: "memory_store", memory_store_id: "output-store" }], model: { id: "m" },
      usage: { input_tokens: 0, output_tokens: 0, cache_creation_input_tokens: 0, cache_read_input_tokens: 0 },
    } });
    if (path === "/v1/memory_stores/source-store/memories" && state.failed) return route.fulfill({ status: 503, json: { code: "unavailable", detail: "Comparison read fixture" } });
    if (/^\/v1\/memory_stores\/(source|output)-store\/memories$/.test(path)) return route.fulfill({ json: { data: [], next_page: null } });
    return route.fallback();
  });
  return state;
}

const cases = [
  { key: "agents", api: "/v1/config/agents", empty: "No agents yet." },
  { key: "sessions", api: "/v1/sessions", empty: "No Sessions yet." },
  { key: "environments", api: "/v1/environments", empty: "No Environments yet." },
  { key: "deployments", api: "/v1/deployments", empty: "No Deployments yet." },
  { key: "files", api: "/v1/files", empty: "No input files yet." },
  { key: "artifacts", api: "/v1/files", empty: "No artifacts yet." },
  { key: "vaults", api: "/v1/vaults", empty: "No Vaults yet." },
  { key: "webhooks", api: "/v1/config/webhook-subscriptions", empty: "No webhook endpoints" },
] as const;
for (const item of cases) test(`${item.key} read failure is recoverable and never claims an empty Workspace`, async ({ page }) => {
  // Cause/effect graph: failed read != successful empty result. DT-R1 503 + no
  // cached rows -> one diagnostic+read retry, zero empty/create guidance; DT-R2
  // explicit read retry succeeds empty -> genuine empty state. This same rule
  // crosses all existing collection owners, including both FileCatalog views.
  await authoringFixture(page);
  let failed = true, reads = 0, writes = 0;
  await page.route("**/v1/**", async route => {
    if (logicalApiPath(route.request().url()).split("?")[0] !== item.api) return route.fallback();
    if (route.request().method() !== "GET") { writes++; return route.fulfill({ status: 409 }); }
    reads++;
    return failed ? route.fulfill({ status: 503, json: { code: "unavailable", detail: "Collection read fixture" } }) : route.fulfill({ json: { data: [], next_page: null } });
  });
  await page.goto(navPath(NAV.find(entry => entry.key === item.key)!, "default"));
  const failure = page.getByRole("alert").filter({ hasText: "Collection read fixture" });
  await expect(failure).toBeVisible();
  await expect(page.getByText(item.empty, { exact: false })).toHaveCount(0);
  failed = false;
  await failure.getByRole("button", { name: "Try again", exact: true }).click();
  await expect(page.getByText(item.empty, { exact: false }).first()).toBeVisible();
  expect(reads).toBeGreaterThan(1); expect(writes).toBe(0);
});

test("Session destinations are ordinary keyboard-focusable links", async ({ page }) => {
  // DT-LINK: a readable row exposes its exact encoded route as an anchor, so
  // keyboard and open-in-new-tab use the same destination as a pointer click.
  // Copy/archive controls do not inherit an incidental mouse-only row action.
  await authoringFixture(page);
  await page.route(/\/v1(?:\/workspaces\/[^/]+)?\/sessions(?:\?|$)/, route => route.fulfill({ json: { data: [{ id: "session-with-evidence", type: "session", title: "Review customer notes", status: "idle", agent: { id: "reviewer", name: "Reviewer" } }], has_more: false } }));
  await page.goto("/w/default/sessions");
  const link = page.getByRole("link", { name: "Review customer notes", exact: true });
  await expect(link).toHaveAttribute("href", "/w/default/sessions/session-with-evidence?from=sessions");
  await link.focus(); await expect(link).toBeFocused();
});

for (const width of [390, 1440]) test(`Agent destinations remain native links at ${width}px`, async ({ page }) => {
  // DT-AGENT-LINK: desktop table/mobile card x readable Agent -> one exact,
  // encoded anchor. Copying its id is independent; focus/new-tab behavior
  // requires no synthetic row-button navigation or mutation.
  const state = await authoringFixture(page);
  state.catalog.push({ ...state.draft, id: "reviewer / east", name: "Customer reviewer" });
  await page.setViewportSize({ width, height: 900 });
  await page.goto("/w/team%20space/agents");
  const link = page.getByRole("link", { name: "Customer reviewer", exact: true });
  await expect(link).toHaveAttribute("href", "/w/team%20space/agents/reviewer%20%2F%20east");
  await link.focus(); await expect(link).toBeFocused();
  expect(await link.evaluate(element => element.tagName)).toBe("A");
  expect(state.writes).toEqual([]);
});


test("an unconfirmed Session creation freezes the task and retries the same identity", async ({ page }) => {
  // DT-CREATE: unknown POST result -> task/options locked, dismissal refused;
  // explicit retry -> exact original body+idempotency header. A known ACK then
  // releases the existing navigation guard before opening that one Session.
  const state = await authoringFixture(page);
  state.catalog.push({ ...state.draft, published: true });
  const requests: Array<{ body: unknown; key?: string }> = [];
  await page.route(/\/v1(?:\/workspaces\/[^/]+)?\/sessions(?:\?|$)/, async route => {
    if (route.request().method() === "GET") return route.fulfill({ json: { data: [] } });
    requests.push({ body: route.request().postDataJSON(), key: route.request().headers()["idempotency-key"] });
    return requests.length === 1 ? route.fulfill({ status: 503, json: { detail: "Unknown create fixture" } }) : route.fulfill({ json: { id: "session-acknowledged" } });
  });
  await page.goto("/w/default/sessions");
  await page.getByRole("button", { name: "New session", exact: true }).click();
  const dialog = page.getByRole("dialog", { name: /New session/ });
  await dialog.getByRole("combobox", { name: "Agent", exact: true }).selectOption(state.draft.id);
  await dialog.getByLabel("Task · optional", { exact: true }).fill("Review the customer notes.");
  await dialog.getByRole("button", { name: "Create", exact: true }).click();
  await expect(dialog.getByRole("button", { name: "Retry the same request", exact: true })).toBeVisible();
  await expect(dialog.getByLabel("Task · optional", { exact: true })).toBeDisabled();
  await dialog.press("Escape"); await expect(dialog).toBeVisible();
  await dialog.getByRole("button", { name: "Retry the same request", exact: true }).click();
  await expect(page).toHaveURL(/\/sessions\/session-acknowledged$/);
  expect(requests).toHaveLength(2); expect(requests[1]).toEqual(requests[0]); expect(requests[0].key).toBeTruthy();
});


test("an unknown page preserves the requested Workspace and offers an explicit return", async ({ page }) => {
  // DT-NOT-FOUND: unknown route in Workspace A -> retain address+scope and show
  // repair action; explicit return -> A's overview, never the default Workspace.
  await authoringFixture(page);
  await page.goto("/w/team%20space/page-that-does-not-exist");
  await expect(page.getByText("Page not found", { exact: true })).toBeVisible();
  await expect(page).toHaveURL(/team%20space\/page-that-does-not-exist$/);
  await page.getByRole("button", { name: "Return to overview", exact: true }).click();
  await expect(page).toHaveURL(/\/w\/team%20space\/overview$/);
});


test("Dream comparison never reports no changes when a store read failed", async ({ page }) => {
  // DT-COMPARE: source failure + successful empty output -> no zero-change
  // claim. Explicit read retry + both complete empty stores -> genuine no
  // changes. This is a comparison of current stores, not a frozen historical
  // diff; the scope remains visible with the result.
  const state = await dreamComparisonFixture(page);
  await page.goto("/w/default/memory/dreams/dream-a");
  const failure = page.getByRole("alert").filter({ hasText: "Comparison read fixture" });
  await expect(failure).toBeVisible();
  await expect(page.getByText("No content changes detected.", { exact: true })).toHaveCount(0);
  await expect(page.getByText("These stores may have been edited since this Dream ran.", { exact: true })).toBeVisible();
  state.failed = false; await failure.getByRole("button", { name: "Try again", exact: true }).click();
  await expect(page.getByText("No content changes detected.", { exact: true })).toBeVisible();
});


test("equal Memory ids in another Workspace never retain the previous drawer or content", async ({ page }) => {
  // DT-MEMORY-SCOPE: A open + navigate to B -> close A's local drawer; B open
  // while its content read is pending -> no A content, even for the same id;
  // B read committed -> only B bytes. In-app navigation retains QueryClient so
  // a page reload cannot conceal an incorrectly shared cache.
  await authoringFixture(page);
  let release = () => {};
  const barrier = new Promise<void>(resolve => { release = resolve; });
  await page.route("**/v1/**", async route => {
    const path = logicalApiPath(route.request().url()).split("?")[0];
    const foreign = new URL(route.request().url()).pathname.includes("/team-b/");
    if (path === "/v1/memory_stores") return route.fulfill({ json: { data: [{ id: "shared-store", name: foreign ? "B store" : "A store" }], next_page: null } });
    if (path === "/v1/memory_stores/shared-store/memories") {
      if (foreign) await barrier;
      return route.fulfill({ json: { data: [{ id: "note", path: "notes.md", content: foreign ? "B private note" : "A private note", content_size_bytes: 14 }], next_page: null } });
    }
    return route.fallback();
  });
  await page.goto("/w/team-a/memory");
  await page.getByRole("button", { name: "Open", exact: true }).click();
  const drawer = page.getByRole("dialog");
  await drawer.getByText("View content", { exact: true }).click();
  await expect(drawer.getByText("A private note", { exact: true })).toBeVisible();
  await navigateAppPath(page, "/w/team-b/memory");
  await expect(page.getByRole("dialog")).toHaveCount(0);
  const requested = page.waitForRequest(request => request.url().includes("/team-b/memory_stores/shared-store/memories"));
  await page.getByRole("button", { name: "Open", exact: true }).click();
  await requested;
  await expect(page.getByRole("dialog").getByText("A private note", { exact: true })).toHaveCount(0);
  release();
  await page.getByRole("dialog").getByText("View content", { exact: true }).click();
  await expect(page.getByRole("dialog").getByText("B private note", { exact: true })).toBeVisible();
});

for (const [locale, width] of [["en", 1440], ["zh", 390], ["ja", 1440], ["ar", 390]] as const) {
  test(`saved Agent details are readable without a production fixture (${locale})`, async ({ page }) => {
    // DT-DETAIL A1 saved configuration x desktop/phone/RTL -> original disabled
    // identity, readable retained name, one heading and no serious WCAG issue.
    // Merely reading cannot save, publish or create a Session. This is explicit
    // controlled presentation evidence, not a real Agent publication acceptance.
    const state = await authoringFixture(page);
    await page.addInitScript(value => localStorage.setItem("awaken.console.locale", value), locale);
    await page.setViewportSize({ width, height: 1000 });
    await page.goto(`/w/default/agents/${state.draft.id}`);
    const identity = page.getByRole("textbox", { name: { en, zh, ja, ar }[locale]["Agent ID"], exact: true });
    await expect(identity).toHaveValue(state.draft.id); await expect(identity).toBeDisabled();
    await expect(page.getByRole("textbox", { name: { en, zh, ja, ar }[locale]["Name"], exact: true })).toHaveValue(state.draft.name);
    await expect(page.getByRole("heading", { level: 1 })).toHaveCount(1);
    const audit = await new AxeBuilder({ page }).withTags(["wcag2a", "wcag2aa", "wcag21a", "wcag21aa"]).analyze();
    expect(audit.violations.filter(item => ["serious", "critical"].includes(item.impact ?? ""))).toEqual([]);
    expect(await page.evaluate(() => document.documentElement.scrollWidth > innerWidth + 1)).toBe(false);
    expect(state.writes).toEqual([]);
  });

  test(`Dream detail presentation remains accessible (${locale})`, async ({ page }) => {
    // DT-DETAIL D1 completed Dream + complete empty source/output x locale/width
    // -> actual summary/comparison DOM, one heading and no serious WCAG issue.
    // This complements the failed-read case; no real Dream/model run is claimed.
    const state = await dreamComparisonFixture(page); state.failed = false;
    await page.addInitScript(value => localStorage.setItem("awaken.console.locale", value), locale);
    await page.setViewportSize({ width, height: 1000 });
    await page.goto("/w/default/memory/dreams/dream-a");
    await expect(page.locator(".dream-summary-grid")).toBeVisible();
    await expect(page.getByText({ en, zh, ja, ar }[locale]["No content changes detected."], { exact: true })).toBeVisible();
    await expect(page.getByRole("heading", { level: 1 })).toHaveCount(1);
    const audit = await new AxeBuilder({ page }).withTags(["wcag2a", "wcag2aa", "wcag21a", "wcag21aa"]).analyze();
    expect(audit.violations.filter(item => ["serious", "critical"].includes(item.impact ?? ""))).toEqual([]);
    expect(await page.evaluate(() => document.documentElement.scrollWidth > innerWidth + 1)).toBe(false);
  });
}
