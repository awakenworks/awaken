import { openConsolePreferences } from "../record/support/ui-locators.mjs";
import { expect, test } from "@playwright/test";
import AxeBuilder from "@axe-core/playwright";
import { workspaceApiPath } from "./workspace";
import { openAgentDisclosure, setAgentApiId } from "./agent-editor-journey";
import en from "../src/locales/en";
import zh from "../src/locales/zh";
import ja from "../src/locales/ja";
import ar from "../src/locales/ar";

for (const [locale, idLabel, nameLabel, instructionLabel] of [
  ["en", "Agent ID", "Name", "System instructions"],
  ["zh", "Agent ID", "名称", "系统指令"],
  ["ja", "Agent ID", "名前", "システム指示"],
  ["ar", "معرّف الوكيل", "الاسم", "تعليمات النظام"],
] as const) for (const existing of [false, true]) {
  test(`${locale} ${existing ? "saved" : "new"} identity fields reuse the labeled control owner`, async ({ page, request }) => {
    // I1 new x four locales -> explicitly labeled identity/name controls,
    // keyboard label activation and exact local values. I2 saved -> the SAME
    // identity control is disabled, never a second editable identity path.
    // I3 human edit -> local Draft only; no save/publication side effect.
    const id = `identity-label-${locale}-${Date.now()}`;
    if (existing) {
      const path = await workspaceApiPath(request, `/v1/config/agents/${id}`);
      expect((await request.put(path, { data: { id, name: "Saved identity", system: "Retain this role." } })).ok()).toBe(true);
    }
    let writes = 0;
    page.on("request", value => {
      if (["PUT", "POST"].includes(value.method()) && /\/config\/agents\//.test(value.url())) writes += 1;
    });
    await page.addInitScript(value => localStorage.setItem("awaken.console.locale", value), locale);
    await page.goto(`/w/default/agents/${existing ? id : "new"}?view=design&section=instructions`);
    const identity = page.getByLabel(idLabel, { exact: true });
    const name = page.getByLabel(nameLabel, { exact: true });
    await expect(identity).toBeVisible();
    await expect(name).toBeVisible();
    if (existing) {
      await expect(identity).toBeDisabled();
      await expect(identity).toHaveValue(id);
    } else {
      await expect(identity).toBeEnabled();
      await identity.fill(id);
    }
    const label = page.locator(`label[for="${await name.getAttribute("id")}"]`);
    await label.click();
    await expect(name).toBeFocused();
    await name.fill("Retained human name");
    await page.getByLabel(instructionLabel, { exact: true }).fill("Retained human role.");
    await expect(name).toHaveValue("Retained human name");
    await expect(identity).toHaveValue(id);
    expect(writes).toBe(0);
  });
}

for (const [locale, _help, title, instructions] of [
  ["en", "Page help", "Create Agent", "System instructions"],
  ["zh", "页面帮助", "创建 Agent", "系统指令"],
  ["ja", "ページの使い方", "Agent を作成", "システム指示"],
  ["ar", "مساعدة الصفحة", "إنشاء Agent", "تعليمات النظام"],
] as const) for (const width of [400, 1280]) {
  test(`${locale} ${width} editor header keeps the draft and first-screen actions`, async ({ page }) => {
    // H1 locale x viewport -> same compact header/title, no help disclosure.
    // H2 a context drawer opens and closes -> same input node, URL and unsaved
    // value, with no Agent authoring command. H3 mobile ->
    // real instructions/actions reach the first screen; no horizontal overflow.
    // The Cartesian rows cover LTR/RTL, lazy catalogs and both responsive roots.
    let writes = 0;
    page.on("request", request => {
      if (["PUT", "POST"].includes(request.method()) && /\/config\/agents\//.test(request.url())) writes += 1;
    });
    await page.setViewportSize({ width, height: 900 });
    await page.addInitScript(value => localStorage.setItem("awaken.console.locale", value), locale);
    await page.goto("/w/default/agents/new?view=design&section=instructions");
    await expect(page.getByRole("heading", { name: title, exact: true })).toBeVisible();
    // The editor owns its one h1; there is no page-help disclosure, and the
    // header carries exactly the two actions next to the title.
    await expect(page.locator(".page-help")).toHaveCount(0);
    await expect(page.getByRole("heading", { level: 1 })).toHaveCount(1);
    const header = page.locator(".agent-editor-header");
    await expect(header.locator("button[data-variant=primary]")).toHaveCount(1);
    const field = page.getByLabel(instructions, { exact: true });
    await field.fill("Keep this unfinished instruction through panel drawers.");
    const input = await field.elementHandle();
    const url = page.url();
    await page.locator(".content").evaluate(node => { node.scrollTop = 0; });
    const inputBox = await field.boundingBox();
    if (inputBox!.y + Math.min(inputBox!.height, 44) >= 900) {
      // Failure-only geometry identifies the authoritative layout consuming
      // the first screen. No field contents, API bodies or credentials enter it.
      await test.info().attach("first-screen-geometry.json", {
        contentType: "application/json",
        body: JSON.stringify(await page.evaluate(() => {
          const selectors = [".topbar", ".sidebar", ".page-purpose", ".workspace-overview",
            ".ui-design-workbench__modes", ".author-stage-controls", ".editor-section", ".ui-card"];
          return selectors.flatMap(selector => Array.from(document.querySelectorAll(selector))
            .map(node => { const box = node.getBoundingClientRect(); return { selector, y: box.y, height: box.height, width: box.width }; }));
        })),
      });
    }
    expect(inputBox!.y + Math.min(inputBox!.height, 44)).toBeLessThan(900);
    // Opening and closing a context drawer keeps the same input node and value.
    await page.locator(".agent-context-panel .ui-context-panel__row").first().click();
    await expect(page.locator(".context-drawer").filter({ visible: true })).toHaveCount(1);
    await page.keyboard.press("Escape");
    await expect(page.locator(".context-drawer").filter({ visible: true })).toHaveCount(0);
    await expect(field).toHaveValue("Keep this unfinished instruction through panel drawers.");
    expect(await field.evaluate((node, before) => node === before, input)).toBe(true);
    expect(page.url()).toBe(url);
    expect(writes).toBe(0);
    await expect.poll(() => page.evaluate(() => document.documentElement.scrollWidth <= innerWidth)).toBe(true);
  });
}

// L1 admitted stored locale -> translated control + matching document lang/dir;
// L2 invalid stored locale -> English fallback. Reload preserves the same result.
// These browser observations complement the deterministic SSR snapshot test.
for (const [stored, label, lang, dir] of [
  ["zh", "语言", "zh-Hans", "ltr"],
  ["ja", "言語", "ja", "ltr"],
  ["ar", "اللغة", "ar", "rtl"],
  ["invalid", "Language", "en-US", "ltr"],
] as const) {
  test(`Agents restores browser locale ${stored}`, async ({ page }) => {
    await page.addInitScript((locale) => localStorage.setItem("awaken.console.locale", locale), stored);
    await page.goto("/overview");
    await openConsolePreferences(page);
    const language = page.getByRole("combobox", { name: label, exact: true });
    await expect(language).toHaveValue(stored === "invalid" ? "en" : stored);
    await expect(page.locator("html")).toHaveAttribute("lang", lang);
    await expect(page.locator("html")).toHaveAttribute("dir", dir);
    await page.reload();
    await openConsolePreferences(page);
    await expect(language).toHaveValue(stored === "invalid" ? "en" : stored);
  });
}

// Agents integration table: legacy explicit preference -> prepaint migration;
// refresh -> same canonical preference; selecting system -> OS updates remain live.
// Pointer density comes from the family owner at every viewport.
// Language changes also update the document language used by assistive technology.
// Chinese + narrow chrome -> visible operable appearance control with bounded layout.
test("Agents migrates appearance and keeps the Chinese mobile chrome usable", async ({ page }) => {
  await page.addInitScript(() => {
    if (!localStorage.getItem("appearance-fixture-initialized")) {
      localStorage.setItem("awaken.console.theme", "dark");
      localStorage.setItem("awaken.console.locale", "zh");
      localStorage.setItem("appearance-fixture-initialized", "true");
    }
  });
  await page.emulateMedia({ colorScheme: "light" });
  await page.goto("/overview");
  await openConsolePreferences(page);
  const appearance = page.getByRole("combobox", { name: "外观" });
  await expect(appearance).toHaveValue("dark");
  await expect(page.locator("html")).toHaveAttribute("lang", "zh-Hans");
  await expect(page.locator("html")).toHaveAttribute("data-theme", "dark");
  await openConsolePreferences(page);
  const language = page.getByRole("combobox", { name: "语言" });
  const languageLabel = page.locator(".identity-menu .ui-field__label");
  await expect(language).toBeVisible();
  await expect(languageLabel).toHaveCSS("clip-path", "none");
  expect(await page.evaluate(() => localStorage.getItem("awaken.console.theme"))).toBeNull();
  await appearance.selectOption("light");
  await page.reload();
  await openConsolePreferences(page);
  await expect(appearance).toHaveValue("light");
  await appearance.selectOption("system");
  await page.emulateMedia({ colorScheme: "dark" });
  await expect(page.locator("html")).toHaveAttribute("data-theme", "dark");
  await page.setViewportSize({ width: 360, height: 780 });
  await expect(appearance).toBeVisible();
  // H4: translated compact language control at desktop and mobile -> the
  // label is visible inside Account, and the same native select keeps its
  // accessible name, selected locale and keyboard reachability.
  await expect(language).toBeVisible();
  await expect(language).toHaveValue("zh");
  await expect(languageLabel).toHaveCSS("clip-path", "none");
  await language.focus();
  await expect(language).toBeFocused();
  await expect(page.getByText(/正在加载页面/)).not.toBeVisible();
  expect(await appearance.evaluate((node) => getComputedStyle(node).getPropertyValue("--ui-control-height-md").trim()))
    .toBe(await page.evaluate(() => matchMedia("(pointer: coarse)").matches ? "44px" : "34px"));
  await expect.poll(() => page.evaluate(() => document.documentElement.scrollWidth <= innerWidth)).toBe(true);
  await page.screenshot({ path: "test-results/agents-appearance-mobile-zh.png", fullPage: true });
});

// Storage denial must not crash another presentation owner before the theme
// selector mounts. Explicit theme and language changes remain usable in memory.
test("Agents appearance remains usable when browser storage is blocked", async ({ page }) => {
  await page.addInitScript(() => {
    Object.defineProperty(window, "localStorage", { get() { throw new DOMException("blocked", "SecurityError"); } });
  });
  await page.emulateMedia({ colorScheme: "dark" });
  await page.goto("/overview");
  await openConsolePreferences(page);
  const appearance = page.getByRole("combobox", { name: "Appearance" });
  await expect(appearance).toHaveValue("system");
  await expect(page.locator("html")).toHaveAttribute("lang", "en-US");
  await appearance.selectOption("light");
  await expect(page.locator("html")).toHaveAttribute("data-theme", "light");
  await openConsolePreferences(page);
  await page.getByRole("combobox", { name: "Language" }).selectOption("zh");
  await openConsolePreferences(page);
  await expect(page.getByRole("combobox", { name: "外观" })).toHaveValue("light");
  await expect(page.locator("html")).toHaveAttribute("lang", "zh-Hans");
});

test("Arabic action labels preserve the unsaved Agent through locale and mode changes", async ({ page }, testInfo) => {
  // DT-AR: A1 pending human fields + Arabic admission -> meaningful Check/Try/
  // Save/unsaved labels, same values; A2 the canonical workbench Test/Configure
  // modes + ja/ar switch -> same Draft, no authoring command; A3 phone RTL -> bounded layout and no
  // serious/critical WCAG issues. Exact visible wording complements structural
  // catalog tests; it does not stand in for a native-language user study.
  const id = `arabic-action-${Date.now()}`;
  let writes = 0;
  page.on("request", (request) => {
    if (["PUT", "POST"].includes(request.method()) && new URL(request.url()).pathname.endsWith(`/config/agents/${id}`)) writes += 1;
  });
  await page.goto("/w/default/agents/new?view=design&section=instructions");
  await setAgentApiId(page, id);
  const instructions = "احتفظ بهذه المسودة العربية دون حفظ أو نشر تلقائي.";
  await page.getByLabel("System instructions", { exact: true }).fill(instructions);
  await openConsolePreferences(page);
  await page.getByRole("combobox", { name: "Language", exact: true }).selectOption("ar");
  await page.keyboard.press("Escape");
  await expect(page.locator("html")).toHaveAttribute("dir", "rtl");
  await expect(page.getByRole("heading", { name: "إنشاء Agent", exact: true })).toBeVisible();
  await expect(page.getByRole("heading", { level: 1 })).toHaveCount(1);
  await expect(page.getByRole("tablist")).toHaveCount(0);
  await expect(page.getByRole("complementary", { name: ar["This Agent uses"], exact: true })).toBeVisible();
  await expect(page.getByRole("button", { name: ar["Try run"], exact: true })).toBeVisible();
  await expect(page.getByRole("button", { name: "حفظ المسودة", exact: true })).toBeVisible();
  await expect(page.getByText("غير محفوظ", { exact: true })).toBeVisible();
  await page.getByRole("button", { name: ar["Try run"], exact: true }).click();
  await expect(page.getByRole("dialog", { name: ar["Try run"], exact: true })).toBeVisible();
  await page.keyboard.press("Escape");
  await expect(page.getByLabel("تعليمات النظام", { exact: true })).toHaveValue(instructions);
  await openConsolePreferences(page);
  await page.getByRole("combobox", { name: "اللغة", exact: true }).selectOption("ja");
  await expect(page.getByLabel("システム指示", { exact: true })).toHaveValue(instructions);
  await page.getByRole("combobox", { name: "言語", exact: true }).selectOption("ar");
  await page.keyboard.press("Escape");
  await page.setViewportSize({ width: 390, height: 844 });
  await expect(page.getByLabel("تعليمات النظام", { exact: true })).toHaveValue(instructions);
  expect(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth)).toBe(true);
  const accessibility = await new AxeBuilder({ page }).withTags(["wcag2a", "wcag2aa", "wcag21a", "wcag21aa"]).analyze();
  expect(accessibility.violations.filter(({ impact }) => impact === "serious" || impact === "critical")).toEqual([]);
  expect(writes).toBe(0);
  await page.screenshot({ path: testInfo.outputPath("arabic-authoring-actions.png"), fullPage: true });
});

test("candidate preserves the shell catalog and exceeds frozen main on Arabic and mobile reachability", async ({ page }, testInfo) => {
  // Before/after decision table, with the same backend, route, viewport and
  // stored preference: R1 frozen main keeps every canonical navigation value
  // but cannot admit Arabic and hides the mobile Assistant; R2 candidate keeps
  // those exact destinations, projects Arabic RTL copy, and exposes the same
  // Assistant capability. R3 an in-flight capability query intentionally hides
  // unadmitted surfaces; compare only after the existing readiness panel has
  // mounted on both sides, never interpret a loading shell as the final catalog.
  // Neither side performs a mutation; the complete equality remains exact.
  const baseline = testInfo.config.metadata.frontendBaselineUrl as string | undefined;
  test.skip(!baseline, "frozen main frontend URL is required for the comparison");
  await page.setViewportSize({ width: 390, height: 844 });
  await page.addInitScript(() => localStorage.setItem("awaken.console.locale", "ar"));
  let mutationCalls = 0;
  page.on("request", (request) => {
    if (!["GET", "HEAD"].includes(request.method())) mutationCalls += 1;
  });

  await page.goto(`${baseline}/w/default/overview`);
  await expect.poll(() => page.locator("html").evaluate((node) => getComputedStyle(node).direction)).toBe("ltr");
  await expect(page.getByRole("heading", { name: "Set up, run, and verify an Agent" })).toBeVisible();
  await expect(page.locator(".readiness-panel")).toBeVisible();
  const baselineDestinations = await page.getByRole("combobox", { name: "Page" })
    .locator("option").evaluateAll((options) => options.map((option) => (option as HTMLOptionElement).value));
  await expect(page.locator("button.assistant-fab")).toBeHidden();

  await page.goto("/w/default/overview");
  await expect(page.locator("html")).toHaveAttribute("dir", "rtl");
  await expect(page.getByRole("heading", { name: "إعداد وكيل وتشغيله والتحقق منه" })).toBeVisible();
  await expect(page.locator(".workspace-overview")).toBeVisible();
  const candidateDestinations = await page.getByRole("combobox", { name: "الصفحة" })
    .locator("option").evaluateAll((options) => options.map((option) => (option as HTMLOptionElement).value));
  // Quickstart and A2A intentionally left the rail and groups were reordered;
  // every other destination is still reachable.
  expect([...candidateDestinations].sort())
    .toEqual(baselineDestinations.filter((path) => !/\/(?:quickstart|a2a-servers|settings)$/.test(path)).sort());
  await expect(page.getByRole("button", { name: "مساعد وحدة التحكم" })).toBeVisible();
  expect(mutationCalls).toBe(0);
});
