import { openConsolePreferences } from "../record/support/ui-locators.mjs";
import { expect, test } from "@playwright/test";
import { MEMORY_HEADERS } from "./betas";
import { workspaceApiPath } from "./workspace";

const rows = [
  ["en", "Diagnostic details", "This Workspace does not authorize the requested action.", "The request conflicts with current data. Review the latest data before retrying.", "This data could not be loaded. Try again when the service is available."],
  ["zh", "诊断详情", "当前工作区未授权此操作。", "请求与当前数据冲突。重试前请先检查最新数据。", "暂时无法加载这些数据。服务恢复后请重试。"],
  ["ja", "診断情報", "このワークスペースでは、この操作が許可されていません。", "現在のデータと要求が競合しています。最新のデータを確認してから再試行してください。", "データを読み込めませんでした。サービスが利用可能になったら再試行してください。"],
  ["ar", "تفاصيل التشخيص", "مساحة العمل هذه لا تسمح بالإجراء المطلوب.", "يتعارض الطلب مع البيانات الحالية. راجع أحدث البيانات قبل إعادة المحاولة.", "تعذر تحميل هذه البيانات. أعد المحاولة عندما تصبح الخدمة متاحة."],
] as const;

for (const [locale, diagnostics, ...summaries] of rows) for (const [index, status] of [403, 409, 503].entries()) {
  test(`${locale} HTTP ${status} keeps one localized alert and exact diagnostic evidence`, async ({ page }) => {
    // B1 locale x authz/conflict/dependency -> action-specific localized primary
    // copy, one alert, no automatic write/retry command. Original React Query
    // read retries are unchanged. This failed GET uses the existing read-only
    // 503 summary; command uncertainty keeps its separate operation-status
    // advice in the owning unit cases. B2 keyboard disclosure -> exact code/detail
    // and correlation survive, markup stays text. B3 recovered server + reload
    // -> the same route becomes usable; no second capabilities authority.
    await page.setViewportSize({ width: locale === "ar" ? 400 : 1280, height: 900 });
    await page.addInitScript(value => localStorage.setItem("awaken.console.locale", value), locale);
    let fault = true;
    let writes = 0;
    page.on("request", request => {
      if (["POST", "PUT", "PATCH", "DELETE"].includes(request.method()) && request.url().includes("/v1/")) writes += 1;
    });
    await page.route(/\/config\/capabilities(?:\?|$)/, route => fault ? route.fulfill({
      status,
      headers: { "x-request-id": "diagnostic-request-1" },
      json: { error: { type: "stable_problem", message: "<script>backend diagnostic sentinel</script>" } },
    }) : route.continue());
    await page.goto("/w/default/sessions");
    const notice = page.getByRole("alert");
    await expect(notice).toHaveCount(1);
    await expect(notice).toContainText(summaries[index]);
    await expect(notice).toContainText("diagnostic-request-1");
    const details = notice.locator("details");
    await expect(details).not.toHaveAttribute("open");
    await expect(details.locator("p")).not.toBeVisible();
    const disclosure = notice.locator("summary");
    await expect(disclosure).toHaveText(diagnostics);
    await disclosure.focus();
    await page.keyboard.press("Enter");
    await expect(details).toHaveAttribute("open", "");
    await expect(details.locator("code")).toHaveText("stable_problem");
    await expect(details.locator("p")).toHaveText("<script>backend diagnostic sentinel</script>");
    await expect(details.locator("script")).toHaveCount(0);
    await page.keyboard.press("Enter");
    await expect(details).not.toHaveAttribute("open");
    expect(writes).toBe(0);
    await expect.poll(() => page.evaluate(() => document.documentElement.scrollWidth <= innerWidth)).toBe(true);
    fault = false;
    await page.reload();
    await expect(page).toHaveURL(/\/w\/default\/sessions$/);
    await expect(page.getByRole("alert")).toHaveCount(0);
    await expect(page.locator(".page-purpose h1")).toBeVisible();
    expect(writes).toBe(0);
  });
}

test("Memory conflict keeps the exact editor and explicit save/retry boundary", async ({ page, request }) => {
  // M1 real store + new memory -> original editor/managed endpoint. M2 409
  // save failure -> same mounted draft fields, one failure, no automatic save.
  // M3 explicit second save -> one real persisted memory, same path/content;
  // M4 read 503 -> one query failure + caller-owned retry, then real content.
  const endpoint = await workspaceApiPath(request, "/v1/memory_stores");
  const created = await request.post(endpoint, { headers: MEMORY_HEADERS, data: { name: `error-recovery-${Date.now()}` } });
  expect(created.ok()).toBe(true);
  const store = await created.json();
  let saveFault = true;
  let readFault = false;
  let saves = 0;
  await page.route(new RegExp(`/memory_stores/${store.id}/memories(?:\\?|$)`), route => {
    if (route.request().method() === "POST") {
      saves += 1;
      if (saveFault) return route.fulfill({ status: 409, json: { error: { type: "conflict", message: "memory version changed" } } });
    } else if (readFault) {
      return route.fulfill({ status: 503, json: { error: { type: "unavailable", message: "memory read unavailable" } } });
    }
    return route.continue();
  });
  await page.goto(`/w/default/memory?store=${store.id}`);
  await page.getByRole("button", { name: "New memory", exact: true }).click();
  const editor = page.getByRole("dialog").filter({ has: page.getByLabel("Path", { exact: true }) });
  const path = editor.getByLabel("Path", { exact: true });
  const content = editor.getByLabel("Content", { exact: true });
  await path.fill("notes/recovery.md");
  await content.fill("Keep the exact unsaved memory.");
  const original = await content.elementHandle();
  await editor.getByRole("button", { name: "Save", exact: true }).click();
  await expect(editor.getByRole("alert")).toContainText("The request conflicts with current data.");
  expect(saves).toBe(1);
  await expect(path).toHaveValue("notes/recovery.md");
  await expect(content).toHaveValue("Keep the exact unsaved memory.");
  expect(await content.evaluate((node, before) => node === before, original)).toBe(true);
  saveFault = false;
  await editor.getByRole("button", { name: "Save", exact: true }).click();
  await expect(editor).toHaveCount(0);
  expect(saves).toBe(2);
  const memories = await request.get(`${endpoint}/${store.id}/memories?view=full&limit=100`, { headers: MEMORY_HEADERS });
  expect(memories.ok()).toBe(true);
  expect((await memories.json()).data).toEqual([expect.objectContaining({ path: "/notes/recovery.md", content: "Keep the exact unsaved memory." })]);
  readFault = true;
  await page.reload();
  await expect(page.getByRole("alert")).toContainText("A dependency is temporarily unavailable.");
  readFault = false;
  await page.getByRole("alert").getByRole("button", { name: "Try again", exact: true }).click();
  await expect(page.getByRole("alert")).toHaveCount(0);
  await expect(page.getByText("recovery.md", { exact: false })).toBeVisible();
  expect(saves).toBe(2);
});

test("Dream automation initial read failure is recoverable instead of permanent loading", async ({ page, request }) => {
  // P1 real MemoryStore + failed policy read + no draft -> one failure, never
  // an indefinite loading view. P2 explicit Retry -> the real default policy
  // and original fields; P3 local guidance edit -> no save/enable side effect.
  const endpoint = await workspaceApiPath(request, "/v1/memory_stores");
  const created = await request.post(endpoint, { headers: MEMORY_HEADERS, data: { name: `policy-recovery-${Date.now()}` } });
  expect(created.ok()).toBe(true);
  const store = await created.json();
  let fault = true;
  let writes = 0;
  await page.route(new RegExp(`/memory-stores/${store.id}/dream-policy(?:\\?|$)`), route => {
    if (route.request().method() !== "GET") writes += 1;
    return fault && route.request().method() === "GET"
      ? route.fulfill({ status: 503, json: { error: { type: "unavailable", message: "policy read unavailable" } } })
      : route.continue();
  });
  await page.goto(`/w/default/memory?store=${store.id}`);
  await page.getByRole("dialog").getByRole("button", { name: "Automation", exact: true }).click();
  await expect(page.getByRole("alert")).toContainText("A dependency is temporarily unavailable.");
  await expect(page.getByText("Loading automation…", { exact: true })).toHaveCount(0);
  expect(writes).toBe(0);
  fault = false;
  await page.getByRole("alert").getByRole("button", { name: "Try again", exact: true }).click();
  const guidance = page.getByLabel("Recurring guidance", { exact: true });
  await expect(guidance).toBeVisible();
  await guidance.fill("Retain human-authored recurring guidance.");
  await expect(guidance).toHaveValue("Retain human-authored recurring guidance.");
  expect(writes).toBe(0);
});

test("Dream policy refresh preserves unsaved guidance and requires an explicit conflict choice", async ({ page, request }) => {
  // R1 pristine real policy -> edit locally, zero UI writes. R2 another client
  // commits a different policy + explicit refresh -> keep the same text node
  // and local value, expose conflict, block Save. R3 choose server -> adopt the
  // real stored value without a UI PUT. R4 a second conflict + Keep my edits
  // -> one explicit frozen PUT; server readback confirms only that chosen body.
  const created = await request.post(await workspaceApiPath(request, "/v1/memory_stores"), {
    headers: MEMORY_HEADERS,
    data: { name: `policy-conflict-${Date.now()}` },
  });
  expect(created.ok()).toBe(true);
  const store = await created.json();
  const policyEndpoint = await workspaceApiPath(request, `/v1/awaken/memory-stores/${store.id}/dream-policy`);
  const initialResponse = await request.get(policyEndpoint);
  expect(initialResponse.ok()).toBe(true);
  const initial = await initialResponse.json();
  let uiWrites = 0;
  page.on("request", (sent) => {
    if (sent.method() === "PUT" && sent.url().includes(`/memory-stores/${store.id}/dream-policy`)) uiWrites += 1;
  });
  await page.goto(`/w/default/memory?store=${store.id}`);
  await page.getByRole("dialog").getByRole("button", { name: "Automation", exact: true }).click();
  const guidance = page.getByLabel("Recurring guidance", { exact: true });
  await expect(guidance).toBeVisible();
  await guidance.fill("local unsaved guidance");
  const remote = async (instructions: string) => {
    const response = await request.put(policyEndpoint, { data: {
      enabled: false,
      interval_seconds: initial.interval_seconds,
      min_new_sessions: initial.min_new_sessions,
      max_sessions: initial.max_sessions,
      model: initial.model,
      instructions,
    } });
    expect(response.ok()).toBe(true);
  };
  await remote("first remote guidance");
  await page.getByRole("button", { name: "Check for server updates" }).click();
  await expect(page.getByText("Automation changed on the server")).toBeVisible();
  await expect(guidance).toHaveValue("local unsaved guidance");
  await expect(page.getByRole("button", { name: "Save automation" })).toBeDisabled();
  expect(uiWrites).toBe(0);
  await page.getByRole("button", { name: "Use server settings" }).click();
  await expect(guidance).toHaveValue("first remote guidance");
  expect(uiWrites).toBe(0);
  await guidance.fill("local chosen guidance");
  await remote("second remote guidance");
  await page.getByRole("button", { name: "Check for server updates" }).click();
  await expect(page.getByText("Automation changed on the server")).toBeVisible();
  await page.getByRole("button", { name: "Keep my edits and allow save" }).click();
  const saved = page.waitForResponse((response) => response.request().method() === "PUT"
    && response.url().includes(`/memory-stores/${store.id}/dream-policy`));
  await page.getByRole("button", { name: "Save automation" }).click();
  const receipt = await saved;
  expect(receipt.ok()).toBe(true);
  expect(receipt.request().postDataJSON().instructions).toBe("local chosen guidance");
  expect(uiWrites).toBe(1);
  const readback = await request.get(policyEndpoint);
  expect(readback.ok()).toBe(true);
  expect((await readback.json()).instructions).toBe("local chosen guidance");
  await expect(guidance).toHaveValue("local chosen guidance");
});

for (const [locale, urlLabel, eventLabel, submitLabel, dismissLabel, diagnostics, denied] of [
  ["en", "Public HTTPS URL", "Event types · optional", "Create endpoint", "Dismiss notification", "Diagnostic details", "This Workspace does not authorize the requested action."],
  ["zh", "公网 HTTPS URL", "事件类型 · 可选", "创建端点", "关闭通知", "诊断详情", "当前工作区未授权此操作。"],
  ["ja", "パブリック HTTPS URL", "イベントの種類・オプション", "エンドポイントの作成", "通知を解除する", "診断情報", "このワークスペースでは、この操作が許可されていません。"],
  ["ar", "عنوان HTTPS عام", "أنواع الأحداث الاختيارية", "إنشاء نقطة نهاية", "إغلاق الإشعار", "تفاصيل التشخيص", "مساحة العمل هذه لا تسمح بالإجراء المطلوب."],
] as const) test(`${locale} write rejection retains input and persistent notification diagnostics`, async ({ page }) => {
  // T1 explicit PUT rejection -> one localized shared Toast, no nested alert
  // and no signing-secret success. T2 original 6s elapses -> error remains
  // available for diagnosis until dismissed; a controlled browser clock avoids
  // a sleep-based observation. T3 keyboard disclosure/dismiss -> same input
  // nodes/values and route. T4 an explicit second rejected write replaces the
  // prior notification, not an accumulating persistent overlay; no auto retry.
  await page.setViewportSize({ width: 400, height: 900 });
  await page.addInitScript(value => localStorage.setItem("awaken.console.locale", value), locale);
  let writes = 0;
  await page.route(/\/config\/webhook-subscriptions\/[^/?]+$/, route => {
    if (route.request().method() !== "PUT") return route.continue();
    writes += 1;
    return route.fulfill({ status: 403, headers: { "x-request-id": `webhook-request-${writes}` }, json: {
      error: { type: "permission_denied", message: "webhook diagnostic sentinel" },
    } });
  });
  await page.goto("/w/default/webhooks");
  const url = page.getByLabel(urlLabel, { exact: true });
  const events = page.getByLabel(eventLabel, { exact: true });
  await url.fill("https://retained.example.test/events");
  await events.fill("session.status_idled");
  const original = await url.elementHandle();
  const route = page.url();
  await page.clock.install();
  await page.getByRole("button", { name: submitLabel, exact: true }).click();
  const notice = page.getByRole("alert");
  await expect(notice).toHaveCount(1);
  await expect(notice.locator('[role="alert"]')).toHaveCount(0);
  await expect(notice).toContainText(denied);
  await expect(notice).toContainText("webhook-request-1");
  await page.mouse.move(0, 0);
  await page.clock.fastForward(6100);
  await expect(notice).toBeVisible();
  expect(writes).toBe(1);
  await page.getByRole("button", { name: submitLabel, exact: true }).click();
  await expect(notice).toHaveCount(1);
  await expect(notice).toContainText("webhook-request-2");
  expect(writes).toBe(2);
  await notice.getByText(diagnostics, { exact: true }).focus();
  await page.keyboard.press("Enter");
  await expect(notice).toContainText("webhook diagnostic sentinel");
  await expect(notice.locator("details p")).toBeVisible();
  await expect.poll(() => page.evaluate(() => document.documentElement.scrollWidth <= innerWidth)).toBe(true);
  // T6 document width alone cannot detect a hidden ancestor scrolling its
  // actual controls offscreen, especially after native RTL caret/focus changes.
  const boxes = await Promise.all([url.boundingBox(), events.boundingBox()]);
  if (boxes.some(box => box && (box.x < 0 || box.x + box.width > 400))) {
    await test.info().attach("notification-shell-geometry.json", { contentType: "application/json", body: JSON.stringify(await page.evaluate(() => {
      return ["html", "body", "#root", ".shell", ".dawn", ".topbar", ".shell-body", ".main", ".content", ".content-inner"]
        .map(selector => { const node = document.querySelector<HTMLElement>(selector); const box = node?.getBoundingClientRect();
          return { selector, x: box?.x, width: box?.width, scrollLeft: node?.scrollLeft, scrollWidth: node?.scrollWidth }; });
    })) });
  }
  for (const box of boxes) {
    expect(box).not.toBeNull();
    expect(box!.x).toBeGreaterThanOrEqual(0);
    expect(box!.x + box!.width).toBeLessThanOrEqual(400);
  }
  let currentDismiss = dismissLabel;
  let currentUrl = url;
  let currentEvents = events;
  if (locale === "en") {
    // T5 a mounted error notification follows the canonical language change;
    // its Error identity, diagnostics and unfinished form are not recreated.
    await openConsolePreferences(page);
    await page.getByRole("combobox", { name: "Language", exact: true }).selectOption("ja");
    await expect(notice).toContainText("このワークスペースでは、この操作が許可されていません。");
    await expect(notice.locator("summary")).toHaveText("診断情報");
    currentDismiss = "通知を解除する";
    currentUrl = page.getByLabel("パブリック HTTPS URL", { exact: true });
    currentEvents = page.getByLabel("イベントの種類・オプション", { exact: true });
  }
  await page.screenshot({ path: test.info().outputPath(`api-error-notification-${locale}.png`), fullPage: true });
  await notice.getByRole("button", { name: currentDismiss, exact: true }).focus();
  await page.keyboard.press("Enter");
  await expect(notice).toHaveCount(0);
  await expect(currentUrl).toHaveValue("https://retained.example.test/events");
  await expect(currentEvents).toHaveValue("session.status_idled");
  expect(await currentUrl.evaluate((node, before) => node === before, original)).toBe(true);
  expect(page.url()).toBe(route);
  expect(writes).toBe(2);
});
