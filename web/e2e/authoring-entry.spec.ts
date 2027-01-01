import { installPendingToolSession } from "./pending-tool-session";
import { openConsolePreferences } from "../record/support/ui-locators.mjs";
import { openAgentConfiguration, openAgentDesignAssistant, openAgentFirstRun, openAgentReview, openAgentRunDialog, saveAgentDraft, setAgentApiId } from "./agent-editor-journey";
import { expect, test, type Page } from "@playwright/test";
import en from "../src/locales/en";
import zh from "../src/locales/zh";
import ja from "../src/locales/ja";
import ar from "../src/locales/ar";
import { logicalApiPath, navigateAppPath as navigateAuthoringPath } from "./workspace";
import { PRESETS } from "../src/components/agent/state-machine-presets";

import { assistantSessionFixture, authoringFixture, previewFixture } from "./authoring-fixture";


for (const locale of ["en", "zh", "ja", "ar"] as const) test(`${locale} failed page code reloads the same Agent without an operation retry`, async ({ page }) => {
  // DT-LOAD: L1 initial lazy module unavailable -> a localized recoverable
  // page inside the original shell, no config/Session command or raw stack.
  // L2 transport restored + explicit reload -> the same path/query and saved
  // Agent, with no operation replay. Locale x browser/phone covers the actual
  // entry-module failure; all owner responses remain the existing fixture.
  // L3 the manual retry can itself lose one dependency (ja): the new bounded
  // window recovers the same page, without the exhausted record from L1.
  // The built preview also covers WebKit's failed-modulepreload cache: recovery
  // must execute the restored module, never accept another error projection.
  const state = await authoringFixture(page);
  const catalog: Record<string, string> = { en, zh, ja, ar }[locale];
  const t = (key: string) => catalog[key] ?? key;
  await page.addInitScript(value => localStorage.setItem("awaken.console.locale", value), locale);
  let unavailable = true;
  let manualInterruptions = 0;
  const editor = /\/(?:src\/surfaces\/agent-editor\.tsx|assets\/agent-editor-[^/]+\.js)$/;
  const dependency = /\/src\/components\/agent\/agent-field-focus\.ts$/;
  await page.route(url => editor.test(url.pathname) || locale === "ja" && dependency.test(url.pathname), route => {
    const modulePath = new URL(route.request().url()).pathname;
    if (unavailable && editor.test(modulePath)) return route.abort("failed");
    // Vite serves the dependency separately. The built editor contains it
    // within its compiled chunk, so the same failure is injected there.
    if (!unavailable && locale === "ja" && manualInterruptions === 0
      && (dependency.test(modulePath) || modulePath.startsWith("/assets/"))) {
      manualInterruptions += 1;
      return route.abort("failed");
    }
    return route.continue();
  });
  const path = "/w/default/agents/entry-reviewer?view=design&section=instructions";
  await page.goto(path);
  await expect(page.getByText(t("This page could not load"), { exact: true })).toBeVisible();
  await expect(page.getByRole("banner")).toBeVisible();
  // L4 the retained shell names the account and Workspace navigation in the
  // same locale; these labels must survive a page failure and remain usable.
  await expect(page.getByRole("complementary", { name: t("Workspace navigation"), exact: true })).toBeVisible();
  await expect(page.getByRole("button", {
    name: t("Account: {value0}").replace("{value0}", t("Local operator")), exact: true,
  })).toBeVisible();
  await expect(page.getByText("Unexpected Application Error!", { exact: true })).toHaveCount(0);
  expect(state.writes).toEqual([]);
  if ((locale === "en" && test.info().project.name === "chromium")
    || (locale === "ar" && test.info().project.name.endsWith("mobile"))) {
    await page.screenshot({ path: test.info().outputPath(`page-recovery-${locale}.png`), fullPage: true });
  }
  unavailable = false;
  await page.getByRole("button", { name: t("Reload page"), exact: true }).click();
  await expect(page.getByLabel(t("Name"), { exact: true })).toHaveValue("Saved reviewer");
  expect(manualInterruptions).toBe(locale === "ja" ? 1 : 0);
  expect(new URL(page.url()).pathname + new URL(page.url()).search).toBe(path);
  expect(state.writes).toEqual([]);
});

for (const result of ["authoring", "other-agent", "unavailable"] as const) test(`draft handoff ${result} restores only its admitted authoring Session`, async ({ page }, info) => {
  // DT-HANDOFF: H1 exact authoring Session -> original history on entry/reload,
  // no create/model/write; H2 another Agent's Session -> refuse composition;
  // H3 owner read failure -> show failure, never create a replacement. URL
  // transports only an identity; ordinary Session authorization still owns it.
  const state = await authoringFixture(page);
  state.draft.name = "Customer follow-up email drafting assistant";
  await page.addInitScript(() => {
    const target = window as unknown as { __draftScopeEvents: unknown[] }; target.__draftScopeEvents = [];
    window.addEventListener("awaken:agent-draft-changed", event => target.__draftScopeEvents.push((event as CustomEvent).detail));
  });
  const sid = "authoring-handoff-1";
  const sessionStats = await assistantSessionFixture(page, {
    id: sid, unavailable: result === "unavailable", agentId: result === "authoring" ? "__admin_assistant" : "entry-reviewer",
    events: () => [
      { id: "original-request", type: "user.message", created_at: "2026-10-28T00:00:00Z",
        content: [{ type: "text", text: "Create a customer follow-up Agent." }] },
      { id: "draft-tool", type: "agent.tool_use", name: "admin_draft_agent", input: { id: state.draft.id }, processed_at: "2026-10-28T00:00:01Z" },
      { id: "draft-result", type: "agent.tool_result", tool_use_id: "draft-tool", is_error: false, content: [{ type: "text", text: "Draft saved" }], processed_at: "2026-10-28T00:00:02Z" },
      { id: "draft-reply", type: "agent.message", content: [{ type: "text", text: "Your customer follow-up email drafting assistant is saved. Review this draft before publication." }] },
    ]
  });
  await page.goto(`/w/default/agents/entry-reviewer?view=review&assistant_session=${sid}`);
  if (result === "authoring") {
    // DT-EVENT-PRODUCER: the real Transcript -> successful tool/result pair ->
    // AssistantPanel -> original FAB emitter supplies the required Workspace.
    // No generation is fabricated from the tool's prose result or UI epoch.
    await expect.poll(() => page.evaluate(() => (window as unknown as { __draftScopeEvents: unknown[] }).__draftScopeEvents))
      .toContainEqual(expect.objectContaining({ workspaceId: "default", id: state.draft.id, paths: [], tool: "admin_draft_agent", sessionId: sid }));
    const assistant = page.locator('.assistant-fab-panel');
    await expect(assistant).toContainText("Create a customer follow-up Agent.");
    // DT-RAIL: the authoring Session link opens the global Console Assistant
    // beside the editor; reopening it, including after reload, restores the
    // same history/composer without any owner command.
    await openAgentDesignAssistant(page);
    await expect(assistant.getByRole("textbox", { name: "Message to Assistant", exact: true })).toBeVisible();
    // G1 active compact conversation -> no repeated starter questions/banner;
    // G2 long returned Agent name -> readable card/button and no horizontal
    // rail/transcript overflow. This catches the actual 25%-rail regression.
    await expect(assistant.getByRole("list", { name: "Suggested questions" })).toHaveCount(0);
    await expect(assistant.getByText("Using existing Workspace configuration", { exact: true })).toHaveCount(0);
    await expect(assistant.getByRole("button", { name: "Open in editor", exact: true })).toBeVisible();
    expect(await assistant.evaluate(element => element.scrollWidth <= element.clientWidth)).toBe(true);
    expect(await assistant.locator('.ui-chat-list__viewport').evaluate(element => element.scrollWidth <= element.clientWidth)).toBe(true);
    await page.screenshot({ path: info.outputPath("authoring-layout.png"), fullPage: true });
    await page.reload();
    await openAgentDesignAssistant(page);
    await expect(assistant).toContainText("Create a customer follow-up Agent.");
    await openAgentConfiguration(page);
    await expect(assistant).toContainText("Create a customer follow-up Agent.");
    expect(sessionStats.eventReads).toBeGreaterThan(0);
  } else {
    await expect(page.locator('.assistant-fab-panel')).toContainText(result === "other-agent"
      ? "This Session is not an authoring conversation." : "Authoring history unavailable", { timeout: 20_000 });
    await expect(page.locator('.assistant-fab-panel textarea')).toHaveCount(0);
    expect(sessionStats.eventReads).toBe(0);
  }
  expect(state.writes).toEqual([]);
});

test("new Agent tests lead with the draft and keep publication inputs behind an explicit disclosure", async ({ page }) => {
  // DT-TEST-INTENT: R1 new Agent + Test -> draft target and closed publication
  // form; R2 explicit disclosure -> first task editable; R3 Configure/Test
  // round-trip -> same authored task and disclosure choice, zero execution.
  const state = await authoringFixture(page);
  await page.goto("/w/default/agents/new?view=test");
  // DT-ACTION: a clean new Agent leads with the existing Assistant entry;
  // Try run and Publish remain explicit secondary actions. The direct Test
  // intent still opens the draft and never starts a run automatically.
  await expect(page.getByRole("button", { name: "Try run", exact: true })).toHaveAttribute("data-variant", "secondary");
  await expect(page.getByRole("button", { name: "Create with Assistant", exact: true })).toHaveAttribute("data-variant", "primary");
  await expect(page.getByRole("button", { name: "Publish", exact: true })).toHaveAttribute("data-variant", "secondary");
  await expect(page.getByRole("dialog", { name: "Try run", exact: true })).toBeVisible();
  await expect(page.getByRole("group", { name: "Agent test targets", exact: true }).getByRole("button", { name: "Try the draft", exact: true })).toHaveAttribute("aria-pressed", "true");
  await expect(page.getByLabel("Task sent to the new Session", { exact: true })).toBeHidden();
  await openAgentFirstRun(page);
  await page.getByLabel("Task sent to the new Session", { exact: true }).fill("Keep this explicit publication task.");
  await openAgentConfiguration(page);
  await openAgentFirstRun(page);
  await expect(page.getByLabel("Task sent to the new Session", { exact: true })).toHaveValue("Keep this explicit publication task.");
  // DT-SAVED-READ: an unsaved new Agent has no VersionedDraft to reobserve.
  await openAgentReview(page);
  await expect(page.getByRole("button", { name: "Read saved draft again", exact: true })).toBeDisabled();
  expect(state.writes).toEqual([]);
});

for (const decision of ["allow", "deny", "lost-ack", "parallel", "repeat"] as const) test(`preview approval ${decision} uses the same SDK tool decision`, async ({ page }) => {
  // DT-APPROVAL: A1 pending + Allow/Deny -> one approval-responded continuation,
  // exact assistant message/call identity, no new user message or config write.
  // A2 two pending calls -> no continuation until both are decided. A3 lost
  // continuation response -> retain decisions and explicitly retry identical
  // messages and an unsent next task. A4 double click -> one continuation.
  // Completed provider output causes no automatic extra request.
  // This is controlled HTTP exercising the actual SDK/browser composition;
  // Native protocol/permission tests remain the server-execution authority.
  const requests: any[] = [];
  const calls = decision === "parallel" ? ["write-one", "write-two"] : ["write-one"];
  let committedMessages: unknown[] = [];
  const approvalParts = () => calls.map((id, index) => ({ type: "tool-write", toolName: "write", toolCallId: id,
    state: "approval-requested", providerExecuted: true, input: { file_path: `/outputs/note-${index}.txt`, content: "Review this exact write before deciding." }, approval: { id } }));
  let releaseInitial!: () => void;
  const initialReady = new Promise<void>(resolve => { releaseInitial = resolve; });
  const stream = (events: object[]) => events.map(event => `data: ${JSON.stringify(event)}\n\n`).join("") + "data: [DONE]\n\n";
  const { state } = await previewFixture(page, {
    // Native encoder history marks only its sole Pending as approval-requested.
    // This controlled SDK parallel row intentionally tests SDK composition,
    // not two concurrent native Await tickets. Each declared source is explicit;
    // no browser infers current authority from the SDK approval id/raw input.
    history: route => route.fulfill({ json: { items: committedMessages } }),
    currentRequests: () => calls.map((id, index) => ({ tool_use_id: null, request: {
      thread_id: "controlled-preview-session", run_id: `fixture-sdk-run-${index}`, thread_version: 17,
      awaiting_cursor: `${7002 + index}`, reason: "ToolPermission", call_id: id, correlation_id: `request-${id}`, tool_id: "write", deadline_ms: null,
      source_message_id: "assistant-approval", review: { kind: "arguments", arguments_json: JSON.stringify(approvalParts()[index]!.input, null, 2) },
    } })),
    run: async route => {
    requests.push(route.request().postDataJSON());
    if (requests.length === 1 && decision === "lost-ack") await initialReady;
    if (requests.length === 2 && decision === "lost-ack") return route.abort("failed");
    committedMessages = [...requests[0].messages.filter((message: any) => message.role === "user"), {
      id: "assistant-approval", role: "assistant", parts: requests.length === 1 ? approvalParts() : [
        ...approvalParts().map((part, index) => decision === "deny" || decision === "parallel" && index === 1
          ? { ...part, state: "output-denied", approval: { id: part.toolCallId, approved: false } }
          : { ...part, state: "output-available", output: { accepted: true } }),
        { type: "text", text: "The exact tool decision was processed." },
      ],
    }];
    const events = requests.length === 1
      ? [
        { type: "start", messageId: "assistant-approval" }, { type: "start-step" },
        ...calls.flatMap((id, index) => [
          { type: "tool-input-available", toolCallId: id, toolName: "write", providerExecuted: true, input: { file_path: `/outputs/note-${index}.txt`, content: "Review this exact write before deciding." } },
          { type: "tool-approval-request", toolCallId: id, approvalId: id },
        ]),
        { type: "finish-step" }, { type: "finish", finishReason: "tool-calls" },
      ]
      : [
        { type: "start", messageId: "assistant-approval" }, { type: "start-step" },
        ...calls.map((id, index) => decision === "deny" || decision === "parallel" && index === 1
          ? { type: "tool-output-denied", toolCallId: id }
          : { type: "tool-output-available", toolCallId: id, output: { accepted: true }, providerExecuted: true }),
        { type: "text-start", id: "decision-result" },
        { type: "text-delta", id: "decision-result", delta: "The exact tool decision was processed." },
        { type: "text-end", id: "decision-result" }, { type: "finish-step" }, { type: "finish", finishReason: "stop" },
      ];
    await route.fulfill({ headers: { "content-type": "text/event-stream", "x-vercel-ai-ui-message-stream": "v1" }, body: stream(events) });
  } });
  await page.goto("/w/default/agents/entry-reviewer?view=test");
  await page.getByRole("button", { name: "Start preview", exact: true }).click();
  const panel = page.locator('.agent-preview-conversation:not([hidden])');
  const task = panel.getByRole("textbox", { name: "Message to agent", exact: true });
  await task.fill("Prepare one reviewed test artifact."); await task.press("Enter");
  if (decision === "lost-ack") {
    await expect.poll(() => requests.length).toBe(1);
    await task.fill("Keep this next task draft.");
    releaseInitial();
  }
  await expect(panel.getByRole("button", { name: "Allow", exact: true })).toHaveCount(calls.length);
  await expect(panel.getByLabel("Tool input").first()).toContainText("/outputs/note-0.txt");
  await expect(task).toBeDisabled();
  if (decision === "parallel") {
    await panel.getByRole("button", { name: "Allow", exact: true }).first().click();
    await expect(panel.getByRole("button", { name: "Deny", exact: true })).toHaveCount(1);
    expect(requests).toHaveLength(1);
    await panel.getByRole("button", { name: "Deny", exact: true }).click();
  } else if (decision === "repeat") await panel.getByRole("button", { name: "Allow", exact: true }).dblclick();
  else await panel.getByRole("button", { name: decision === "deny" ? "Deny" : "Allow", exact: true }).click();
  if (decision === "lost-ack") {
    await expect(page.getByText("Your original tool decision is kept. Retry it to confirm the result.", { exact: true })).toBeVisible();
    await page.getByRole("button", { name: "Try again", exact: true }).click();
  }
  await expect(panel).toContainText("The exact tool decision was processed.");
  await expect(task).toBeEnabled();
  expect(requests).toHaveLength(decision === "lost-ack" ? 3 : 2);
  const continuation = requests[1].messages.at(-1);
  expect(continuation.id).toBe("assistant-approval");
  const parts = continuation.parts.filter((part: any) => part.type === "tool-write");
  expect(parts.map((part: any) => [part.toolCallId, part.state, part.approval.approved]))
    .toEqual(calls.map((id, index) => [id, "approval-responded", decision !== "deny" && !(decision === "parallel" && index === 1)]));
  expect(requests[1].messages.filter((message: any) => message.role === "user")).toHaveLength(1);
  if (decision === "lost-ack") {
    expect(requests[2].messages).toEqual(requests[1].messages);
    await expect(task).toHaveValue("Keep this next task draft.");
  }
  expect(state.writes).toEqual([]);
});

for (const locale of ["en", "zh", "ja", "ar"] as const) test(`${locale} first task starts empty and an explicit template supplies an inspectable example`, async ({ page }, testInfo) => {
  // DT-FIRST-RESULT: R1 no template -> empty first task and blocked publish/run;
  // R2 explicit template selection -> labelled illustrative input/result;
  // R3 user edits + Configure/Test round-trip -> exact task retained.
  // Locale x desktop/phone includes RTL; below two readable card widths the
  // grid must use one column, and example copy must fit the viewport. This
  // catches competing container/media rules reintroducing narrow two-up cards.
  // None of these actions executes work.
  const state = await authoringFixture(page);
  const catalog: Record<string, string> = { en, zh, ja, ar }[locale];
  const t = (key: string) => catalog[key] ?? key;
  await page.addInitScript((value) => localStorage.setItem("awaken.console.locale", value), locale);
  await page.goto("/w/default/agents/entry-reviewer?view=test");
  await openAgentFirstRun(page, t);
  const task = page.getByLabel(t("Task sent to the new Session"), { exact: true });
  await expect(task).toHaveValue("");
  await expect(page.getByRole("button", { name: t("Review, publish & run"), exact: true })).toBeDisabled();
  await openAgentConfiguration(page, "instructions", t);
  await page.locator("summary").filter({ hasText: t("Start from a template") }).click();
  const template = page.locator(".template-card").filter({ has: page.getByText(t("Task assistant"), { exact: true }) });
  await expect(template).toContainText(t("Illustrative example result"));
  const layout = await template.evaluate((card) => ({ card: card.getBoundingClientRect().width, grid: card.parentElement!.getBoundingClientRect().width }));
  if (layout.grid < 520) expect(layout.card).toBeCloseTo(layout.grid, 0);
  expect(await page.evaluate(() => document.documentElement.scrollWidth)).toBeLessThanOrEqual(page.viewportSize()!.width);
  if ((locale === "en" && testInfo.project.name === "chromium") || (locale === "ar" && testInfo.project.name.endsWith("mobile"))) {
    await page.screenshot({ path: testInfo.outputPath(`first-result-template-${locale}.png`), fullPage: true });
  }
  await template.click();
  await openAgentFirstRun(page, t);
  for (const input of ["R1", "R2", "R3", "120"]) await expect(task).toHaveValue(new RegExp(input));
  const authored = `${await task.inputValue()}\nKeep my additional acceptance condition.`;
  await task.fill(authored);
  await openAgentConfiguration(page, "instructions", t);
  await openAgentFirstRun(page, t);
  await expect(task).toHaveValue(authored);
  expect(state.writes).toEqual([]);
});

test("model policy stays quiet by default and setting search reveals the exact retained control", async ({ page }) => {
  // DT-POLICY-FOCUS: R1 retained custom inference -> closed, visible custom
  // summary; R2 existing setting search -> opens disclosure and focuses exact
  // field; R3 local edit -> same source value, no save/model/Session command.
  const state = await authoringFixture(page);
  state.draft.inference = { effort: "high" };
  await page.goto("/w/default/agents/entry-reviewer?view=design");
  const effort = page.getByRole("combobox", { name: "Reasoning effort", exact: true });
  await expect(effort).toBeHidden();
  await openAgentConfiguration(page, "model");
  await expect(page.locator("summary").filter({ hasText: "Model execution policy" })).toContainText("Custom settings");
  await page.getByRole("button", { name: "Find a setting", exact: true }).click();
  const dialog = page.getByRole("dialog", { name: "Find a setting", exact: true });
  await dialog.getByLabel("Search configuration fields").fill("inference.effort");
  await dialog.getByRole("button", { name: /inference.effort/ }).click();
  await expect(effort).toBeFocused();
  await expect(effort).toHaveValue("high");
  await effort.selectOption("medium");
  await openAgentConfiguration(page, "source");
  expect(JSON.parse(await page.getByLabel("Agent JSON", { exact: true }).inputValue()).inference.effort).toBe("medium");
  expect(state.writes).toEqual([]);
});

test("failed checks reveal exact fields and retain the first task through correction", async ({ page }) => {
  // DT-REPAIR R1 owner issue + closed disclosure -> exact field revealed and
  // focused; R2 edit -> old checked state invalidated; R3 fresh check -> fresh
  // result; R4 Configure/Test round-trip -> same first-task text and target.
  // Only the two explicit validation commands may run; no save/publish/model.
  const state = await authoringFixture(page);
  let checks = 0;
  await page.route(/\/config\/agents\/entry-reviewer\/validate$/, (route) => {
    checks += 1;
    const value = route.request().postDataJSON();
    return route.fulfill({ json: { valid: value.max_steps === 12,
      issues: value.max_steps === 12 ? [] : [{ path: "max_steps", message: "Use the agreed test step limit." }] } });
  });
  await page.goto("/w/default/agents/entry-reviewer?view=design");
  await openAgentFirstRun(page);
  const task = page.getByLabel("Task sent to the new Session", { exact: true });
  await task.fill("Keep this business task while repairing configuration.");
  await openAgentReview(page); await page.getByRole("button", { name: "Check draft", exact: true }).click();
  await expect(page.getByText("Needs input", { exact: true })).toBeVisible();
  await openAgentReview(page);
  await page.getByRole("button", { name: "Open field", exact: true }).press("Enter");
  const limit = page.getByLabel("Awaken step limit · optional", { exact: true });
  await expect(limit).toBeVisible(); await expect(limit).toBeFocused();
  await limit.fill("12");
  await expect(page.getByText("Needs input", { exact: true })).toBeHidden();
  await openAgentReview(page); await page.getByRole("button", { name: "Check draft", exact: true }).click();
  await expect(page.getByText("Draft checked", { exact: true })).toBeVisible();
  await openAgentConfiguration(page, "instructions");
  await page.getByLabel("Name", { exact: true }).fill("Still the same task");
  await expect(page.getByText("Draft checked", { exact: true })).toBeHidden();
  await openAgentFirstRun(page);
  await expect(task).toHaveValue("Keep this business task while repairing configuration.");
  expect(checks).toBe(2); expect(state.writes).toEqual([]);
});

test("setting search focuses collapsed controls repeatedly and falls back to the retained source", async ({ page }) => {
  // DT-LOCATE R1 search closes its modal -> focus moves to exact native field;
  // R2 repeat same coordinate -> refocus; R3 field without a dedicated control
  // -> same Source editor; closing both the retained configuration Drawer
  // and search Dialog resolves the same explicit destination, including after
  // Activity connects Source. R4 navigation/reveal -> zero owner commands.
  const state = await authoringFixture(page);
  state.draft.plugin_config = { unadvertised_settings: { retained: "keep" } };
  await page.goto("/w/default/agents/entry-reviewer?view=design");
  for (let attempt = 0; attempt < 2; attempt += 1) {
    await page.getByRole("button", { name: "Find a setting", exact: true }).click();
    const dialog = page.getByRole("dialog", { name: "Find a setting", exact: true });
    await dialog.getByLabel("Search configuration fields").fill("max_steps");
    await dialog.getByRole("button", { name: /max_steps/ }).click();
    await expect(dialog).toBeHidden();
    await expect(page.getByLabel("Awaken step limit · optional", { exact: true })).toBeFocused();
  }
  await page.getByRole("button", { name: "Find a setting", exact: true }).click();
  const dialog = page.getByRole("dialog", { name: "Find a setting", exact: true });
  await dialog.getByLabel("Search configuration fields").fill("unadvertised_settings.retained");
  await dialog.getByRole("button", { name: /unadvertised_settings.retained/ }).click();
  const source = page.getByLabel("Agent JSON", { exact: true });
  await expect(source).toBeFocused();
  expect(JSON.parse(await source.inputValue()).plugin_config.unadvertised_settings).toEqual({ retained: "keep" });
  expect(state.writes).toEqual([]);
});

test("preview refusal returns to configuration and keeps the original task without retrying", async ({ page }) => {
  // DT-PREVIEW-REPAIR R1 explicit preview refused -> original error/action;
  // R2 review configuration -> exact model control after the closing run
  // Drawer restores focus through the same field ref (never its old opener),
  // retained first task; R3
  // return to Test -> same error, no implicit preview/Session/save request.
  const state = await authoringFixture(page);
  let previews = 0;
  await page.route(/\/config\/agent-previews\/preview-/, (route) => {
    previews += 1;
    return route.fulfill({ status: 409, json: { type: "https://awaken.dev/problems/agent_preview_unresolvable",
      code: "agent_preview_unresolvable", title: "Preview refused", detail: "Fixture preview is unavailable." } });
  });
  await page.goto("/w/default/agents/entry-reviewer?view=test");
  await openAgentFirstRun(page);
  const task = page.getByLabel("Task sent to the new Session", { exact: true });
  await task.fill("Keep the intended business result.");
  const targets = page.getByRole("group", { name: "Agent test targets", exact: true });
  await targets.getByRole("button", { name: "Try the draft", exact: true }).click();
  await page.getByRole("button", { name: "Start preview", exact: true }).click();
  await expect(page.getByRole("alert").filter({ hasText: "Fixture preview is unavailable." })).toBeVisible();
  await page.getByRole("button", { name: "Review configuration", exact: true }).click();
  await expect(page.getByLabel("Model", { exact: true })).toBeFocused();
  await openAgentFirstRun(page);
  await expect(task).toHaveValue("Keep the intended business result.");
  await targets.getByRole("button", { name: "Try the draft", exact: true }).click();
  await expect(page.getByRole("button", { name: "Review configuration", exact: true })).toBeVisible();
  expect(previews).toBe(1); expect(state.writes).toEqual([]);
});

test("incomplete MCP setup returns to its own connection controls without running", async ({ page }) => {
  // DT-BLOCKER R1 missing MCP policy + Test intent -> actionable setup;
  // R2 repair -> integrations topic and form control, never the Tools topic or
  // an external management link; R3 no navigation-triggered owner command.
  const state = await authoringFixture(page);
  state.draft.mcp_servers = [{ type: "url", name: "office", url: "https://mcp.example.test" }];
  await page.goto("/w/default/agents/entry-reviewer?view=test");
  await page.getByRole("button", { name: "Complete test setup", exact: true }).click();
  await expect(page.getByRole("dialog", { name: "Skills & MCP", exact: true })).toBeVisible();
  await expect(page.getByLabel("Transport", { exact: true })).toBeFocused();
  await expect(page.getByRole("button", { name: "Save draft", exact: true }).and(page.locator(":enabled"))).toHaveCount(0);
  expect(state.writes).toEqual([]);
});

test("a direct Test entry checks collaboration before its configuration pane is shown", async ({ page }) => {
  // DT-HIDDEN R1 never-opened Configure + missing Advisor model -> no preview;
  // R2 explicit repair -> exact Advisor field; R3 correction -> admission is
  // refreshed from the same draft without visiting another validation pane.
  const state = await authoringFixture(page);
  state.draft.multiagent = { type: "coordinator", agents: [{ type: "advisor", model: "" }] };
  await page.goto("/w/default/agents/entry-reviewer?view=test");
  await page.getByRole("button", { name: "Complete test setup", exact: true }).click();
  const model = page.getByLabel("Advisor model", { exact: true });
  await expect(model).toBeFocused();
  await expect(page.getByRole("button", { name: "Save draft", exact: true }).and(page.locator(":enabled"))).toHaveCount(0);
  await model.fill("review-model");
  await expect(page.getByRole("button", { name: "Save draft", exact: true })).toBeEnabled();
  await openAgentRunDialog(page);
  await expect(page.getByRole("button", { name: "Start preview", exact: true })).toBeVisible();
  expect(state.writes).toEqual([]);
});

for (const failure of ["tool", "conversation", "conversation_edited", "ag_ui"] as const) test(`${failure} failure repairs configuration while retaining the original preview`, async ({ page }) => {
  // DT-RUN-REPAIR R1 committed tool error -> Tools repair; R2 transport failure
  // -> configuration repair and retained composer; R2b newer text before the
  // late failure -> preserve newer text; R2c AG-UI rejection -> same recovery;
  // R3 on phone the recovery action must receive an ordinary pointer click
  // without the following inspector intercepting it; return from Configure ->
  // original Session, input/error and no automatic retry or new execution.
  // These synthetic protocol receipts qualify rendering, never provider IO.
  let release!: () => void;
  const held = new Promise<void>((resolve) => { release = resolve; });
  const { state, stats } = await previewFixture(page, {
    sdkMessages: failure === "tool" ? [{ id: "controlled-tool-error", role: "assistant", parts: [{ type: "tool-read", toolCallId: "controlled-call", state: "output-error", input: {}, errorText: "Fixture tool refused." }] }] : [],
    run: async route => { if (failure === "conversation_edited") await held; await route.fulfill({ status: 503, body: "Fixture model is unavailable." }); },
  });
  await page.goto("/w/default/agents/entry-reviewer?view=test");
  await page.getByRole("button", { name: "Start preview", exact: true }).click();
  if (failure === "ag_ui") await page.getByRole("group", { name: "Preview protocol", exact: true }).getByRole("button", { name: "AG-UI", exact: true }).click();
  const composer = page.getByRole("textbox", { name: failure === "ag_ui" ? "Message to agent over AG-UI" : "Message to agent", exact: true });
  await expect(composer).toBeVisible();
  // Both protocols share one accurate effects notice for the visible test,
  // while hidden retained targets cannot duplicate the current warning.
  await expect(page.getByText("Tests may use model credits and run real tools. External changes are not automatically rolled back.", { exact: true }).filter({ visible: true })).toHaveCount(1);
  const retained = failure === "tool" ? "Keep my next request while I repair the tool."
    : failure === "conversation_edited" ? "Newer text typed while waiting." : "Keep this recovery message.";
  if (failure !== "tool") {
    await composer.fill("Keep this recovery message.");
    await composer.press("Enter");
    if (failure === "conversation_edited") {
      await expect.poll(() => stats.runRequests).toBe(1);
      await composer.fill(retained); release();
    }
    await expect(page.getByText("Preview failed", { exact: true })).toBeVisible();
    await expect(composer).toHaveValue(retained);
  } else {
    await expect(page.getByText("Fixture tool refused.", { exact: true })).toBeVisible();
    await composer.fill(retained);
  }
  await page.getByRole("button", { name: "Review configuration", exact: true }).click();
  if (failure === "tool") await expect(page.getByRole("dialog", { name: "Tools & permissions", exact: true })).toBeVisible();
  else await expect(page.getByLabel("Model", { exact: true })).toBeFocused();
  await openAgentRunDialog(page);
  await expect(composer).toHaveValue(retained);
  expect(stats.sessions).toBe(1); expect(stats.runRequests).toBe(failure !== "tool" ? 1 : 0); expect(state.writes).toEqual([]);
});

for (const id of ["memory", "fixture_extension"] as const) test(`${id} uses one lossless plugin disable and explicit clear path`, async ({ page }) => {
  // DT-PLUGIN-BROWSER: public controlled metadata + authored overrides -> both
  // the Memory topic and extension utility use the same local transform.
  // Disable/reenable retains exact inputs; explicit Clear removes only that
  // section. Views and edits create no command, Session, model or publication.
  // The extension fixture proves UI composition, not a production plugin.
  const state = await authoringFixture(page);
  const settings = { instructions: "Keep exact authored instructions.\n", selector_instructions: "Keep the independent selector" };
  state.draft.plugins = [id]; state.draft.plugin_config = { [id]: settings, retained_other: { flag: true } };
  state.plugins = [{ id, config_sections: [id], config_schema: { type: "object", properties: {
    instructions: { type: "string", title: "Configured instructions", format: "textarea" },
  } } }];
  const section = id === "memory" ? "knowledge" : "extensions";
  const title = id === "memory" ? "Memory extraction & recall tuning" : id;
  await page.goto(`/w/default/agents/entry-reviewer?view=design&section=${section}`);
  const toggle = page.getByRole("switch", { name: title, exact: true });
  await expect(page.getByLabel("Configured instructions")).toHaveValue(settings.instructions);
  await toggle.uncheck();
  await expect(page.getByText("Settings are retained while this behavior is disabled. They do not become executable until it is enabled and published.", { exact: true })).toBeVisible();
  await toggle.check();
  await expect(page.getByLabel("Configured instructions")).toHaveValue(settings.instructions);
  await toggle.uncheck();
  await openAgentConfiguration(page, "source");
  const source = page.getByLabel("Agent JSON", { exact: true });
  const disabled = JSON.parse(await source.inputValue());
  expect(disabled.plugins).not.toContain(id); expect(disabled.plugin_config[id]).toEqual(settings);
  await openAgentConfiguration(page, section);
  await page.getByRole("button", { name: `Clear custom settings for ${title}`, exact: true }).click();
  await openAgentConfiguration(page, "source");
  const cleared = JSON.parse(await source.inputValue());
  expect(cleared.plugin_config[id]).toBeUndefined();
  expect(cleared.plugin_config.retained_other).toEqual({ flag: true });
  expect(state.writes).toEqual([]);
});

test("an acknowledged new Agent save retains its first task while another target resets it", async ({ page }) => {
  // E2/E7: actual Save callback receives the creation receipt -> canonical
  // new-to-saved handoff keeps UI buffers; ordinary same-workspace target change
  // resets them and hydrates that target. Typed id text alone cannot authorize
  // this retention. The same rule covers Environment and selected run target;
  // a creation receipt does not represent a new editor instance. These owner
  // replies exercise UI sequencing, not storage.
  const state = await authoringFixture(page);
  state.environments = [{ id: "env-retained", type: "environment", name: "Retained environment", config: { type: "self_hosted" }, metadata: {}, created_at: "2026-11-03T00:00:00Z", updated_at: "2026-11-03T00:00:00Z" }];
  await page.route(/\/config\/agents\/created-reviewer$/, (route) => {
    if (route.request().method() !== "PUT") return route.fallback();
    state.writes.push(logicalApiPath(route.request().url()));
    state.draft = { ...route.request().postDataJSON(), id: "created-reviewer", generation: 1, published: false };
    return route.fulfill({ json: { id: "created-reviewer", generation: 1 } });
  });
  await page.goto("/w/default/agents/new?view=design&section=instructions");
  await setAgentApiId(page, "created-reviewer");
  await openAgentFirstRun(page);
  await page.getByRole("combobox", { name: "Test Environment", exact: true }).selectOption("env-retained");
  const task = page.getByLabel("Task sent to the new Session", { exact: true });
  await task.fill("Keep this task after saving the Agent.");
  await saveAgentDraft(page);
  await expect(page).toHaveURL(/\/agents\/created-reviewer$/u);
  const run = await openAgentRunDialog(page);
  await expect(run.getByRole("button", { name: "Publish and run", exact: true })).toHaveAttribute("aria-pressed", "true");
  await expect(run.getByRole("combobox", { name: "Test Environment", exact: true })).toHaveValue("env-retained");
  await expect(task).toHaveValue("Keep this task after saving the Agent.");
  state.draft = { ...state.draft, id: "other-reviewer", name: "Other reviewer", system: "Other role.", generation: 9 };
  await navigateAuthoringPath(page, "/w/default/agents/other-reviewer?view=design");
  await expect(page.getByLabel("Name", { exact: true })).toHaveValue("Other reviewer");
  await openAgentFirstRun(page);
  await expect(page.getByRole("combobox", { name: "Test Environment", exact: true })).toHaveValue("env_default");
  await expect(task).not.toHaveValue("Keep this task after saving the Agent.");
  expect(state.writes).toEqual(["/v1/config/agents/created-reviewer"]);
});

for (const { heldStep, next } of [
  { heldStep: "config", next: "workspace" }, { heldStep: "publish", next: "workspace" },
  { heldStep: "session", next: "workspace" }, { heldStep: "session", next: "edits" },
] as const) test(`a late ${heldStep} response preserves the original run when the next target is ${next}`, async ({ page }) => {
  // E7/DT-SCOPE: config/resources/validation/publication/session all retain
  // their original scope. Leaving during config or publication prevents the
  // not-yet-requested next effect; a Session already requested remains in its
  // original scope and its late receipt cannot redirect/overwrite the new
  // editor. Confirmation uses the ordinary guard, with no route/PEP bypass.
  const state = await authoringFixture(page);
  let release!: () => void;
  const waitForRelease = new Promise<void>((resolve) => { release = resolve; });
  const writes: { method: string; path: string }[] = [];
  page.on("request", (request) => {
    if (!["GET", "HEAD"].includes(request.method())) writes.push({ method: request.method(), path: new URL(request.url()).pathname });
  });
  await page.route("**/v1/**", async (route) => {
    const request = route.request(); const path = logicalApiPath(request.url());
    if (request.method() === "GET") return route.fallback();
    const step = path === "/v1/sessions" ? "session" : path.endsWith("/publish") ? "publish" : path === "/v1/config/agents/entry-reviewer" ? "config" : "other";
    if (step === heldStep) await waitForRelease;
    if (path.endsWith("/resources")) return route.fulfill({ json: request.postDataJSON() });
    if (path.endsWith("/validate")) return route.fulfill({ json: { valid: true, issues: [] } });
    if (step === "publish") return route.fulfill({ json: { agent_id: "entry-reviewer", source_revision: 2, fingerprint: "fixture-publication" } });
    if (step === "session") return route.fulfill({ json: { id: "original-session" } });
    if (step === "config") return route.fulfill({ json: { id: "entry-reviewer", generation: 2 } });
    return route.fallback();
  });
  try {
  await page.goto("/w/default/agents/entry-reviewer?view=design&memory_store=review-notes");
  await expect(page.locator(".entity-title")).toContainText("Saved reviewer");
  await expect(page.getByText("Dream output added to the Agent resource draft.", { exact: true })).toBeVisible();
  // The original Memory handoff opens Configure; return to its retained first task.
  await openAgentFirstRun(page);
  await page.getByLabel("Task sent to the new Session", { exact: true }).fill("Check the supplied release notes.");
  await page.getByRole("button", { name: "Review, publish & run", exact: true }).click();
  const heldRequest = page.waitForRequest((request) => request.method() !== "GET" && logicalApiPath(request.url()) === (heldStep === "session" ? "/v1/sessions" : `/v1/config/agents/entry-reviewer${heldStep === "publish" ? "/publish" : ""}`));
  await page.getByRole("dialog").getByRole("button", { name: "Publish & run", exact: true }).click();
  await heldRequest;
  const originalPrefix = writes[0]!.path.slice(0, -"/config/agents/entry-reviewer".length);
  if (next === "workspace") state.draft = { ...state.draft, name: "Other Workspace reviewer", system: "Other Workspace instructions.", generation: 77 };
  page.once("dialog", (dialog) => dialog.accept());
  await navigateAuthoringPath(page, next === "workspace" ? "/w/other/agents/entry-reviewer?view=design&section=instructions"
    : "/w/default/agents/entry-reviewer?view=design&memory_store=new-review-notes");
  if (next === "workspace") await expect(page.getByLabel("System instructions", { exact: true })).toHaveValue("Other Workspace instructions.");
  else await expect(page.getByLabel("Mount path", { exact: true }).nth(1)).toHaveValue("/mnt/memory/new-review-notes");
  const response = page.waitForResponse((result) => result.request().method() !== "GET" && logicalApiPath(result.url()) === (heldStep === "session" ? "/v1/sessions" : `/v1/config/agents/entry-reviewer${heldStep === "publish" ? "/publish" : ""}`));
  release(); await response;
  if (next === "workspace") {
    await openAgentConfiguration(page, "source");
    await openAgentConfiguration(page, "source");
    await expect(page.getByLabel("Agent JSON", { exact: true })).toHaveValue(/"generation": 77/);
    expect(new URL(page.url()).pathname).toBe("/w/other/agents/entry-reviewer");
  } else {
    await expect(page.getByRole("link", { name: "Open created Session", exact: true })).toHaveAttribute("href", /original-session/u);
    await expect(page.getByText("unsaved", { exact: true })).toBeVisible();
    await expect(page.getByLabel("Mount path", { exact: true }).nth(1)).toHaveValue("/mnt/memory/new-review-notes");
    expect(new URL(page.url()).pathname).toBe("/w/default/agents/entry-reviewer");
  }
  expect(writes.every((request) => request.path.startsWith(`${originalPrefix}/`))).toBe(true);
  if (heldStep !== "session") expect(writes.some((request) => request.path.endsWith("/sessions"))).toBe(false);
  if (heldStep === "config") expect(writes).toHaveLength(1);
  } finally { release(); }
});

test("discarding edits before choosing a cached Agent hydrates that exact target", async ({ page }) => {
  // E2/E7: cache B, edit A, explicitly confirm leaving A, return to cached B
  // while its optional refresh is held. The new target hydrates from its exact
  // cache; old dirty/conflict guards and source buffers cannot keep A or blank
  // defaults visible. No save or validation is implied by this navigation.
  const state = await authoringFixture(page);
  const original = state.draft;
  const other = { ...original, id: "cached-reviewer", name: "Cached reviewer", system: "Cached target instructions.", generation: 9 };
  state.draft = other;
  await page.goto("/w/default/agents/cached-reviewer?view=design&section=instructions");
  await expect(page.getByLabel("System instructions", { exact: true })).toHaveValue(other.system);
  state.draft = original;
  await navigateAuthoringPath(page, "/w/default/agents/entry-reviewer?view=design&section=instructions");
  await expect(page.getByLabel("System instructions", { exact: true })).toHaveValue(original.system);
  await page.getByLabel("System instructions", { exact: true }).fill("Unsaved instructions in A.");
  state.draft = other;
  let release!: () => void;
  const held = new Promise<void>((resolve) => { release = resolve; });
  await page.route(/\/config\/agents\/cached-reviewer$/, async (route) => { await held; return route.fallback(); });
  try {
    page.once("dialog", (dialog) => dialog.accept());
    await navigateAuthoringPath(page, "/w/default/agents/cached-reviewer?view=design&section=instructions");
    await expect(page.getByLabel("System instructions", { exact: true })).toHaveValue(other.system);
    expect(state.writes).toEqual([]);
  } finally { release(); }
});

test("progressive views preserve invalid source and restore draft actions only after repair", async ({ page }) => {
  // E2/E4 decision table: valid saved source -> edit invalid JSON -> leave
  // source/Advanced -> return -> repair. Every switch retains the exact text;
  // invalid input keeps Save/Check disabled even when another section validates.
  // A form edit after repair must appear in source without an implicit write.
  const state = await authoringFixture(page);
  await page.goto("/w/default/agents/entry-reviewer?view=design&section=source");
  const raw = page.getByLabel("Agent JSON", { exact: true });
  await expect(raw).toHaveValue(/Saved instructions/);
  const valid = await raw.inputValue();
  const invalid = `${valid}\n, unfinished source`;
  await raw.fill(invalid);
  const save = page.getByRole("button", { name: "Save draft", exact: true });
  await expect(save).toBeDisabled();
  await openAgentConfiguration(page, "orchestration");
  await expect(save).toBeDisabled();
  await openAgentFirstRun(page);
  await expect(save).toBeDisabled();
  await openAgentConfiguration(page, "source");
  await expect(raw).toHaveValue(invalid);
  await raw.fill(valid);
  await expect(save).toBeEnabled();
  await openAgentConfiguration(page);
  await page.getByLabel("System instructions", { exact: true }).fill("A form edit must reach the same source.");
  await openAgentConfiguration(page, "source");
  await expect(raw).toHaveValue(/A form edit must reach the same source/);
  expect(state.writes).toEqual([]);
});

test("progressive views retain the unsent first task and an invalid client schema", async ({ page }) => {
  // E2/E4: unsent task + two custom tools, one invalid schema. Stage/section
  // changes and renaming preserve buffers; removing a different tool keeps the
  // invalid buffer attached to the survivor. Removing the invalid tool clears
  // its own error. Only explicit user edits change the same local draft.
  const state = await authoringFixture(page);
  state.draft = { ...state.draft, tools: ["first", "second"].map((name) => ({
    type: "custom" as const, name, description: name,
    input_schema: { type: "object", properties: {} },
  })) };
  await page.goto("/w/default/agents/entry-reviewer?view=design");
  await openAgentFirstRun(page);
  const task = page.getByLabel("Task sent to the new Session", { exact: true });
  await task.fill("Keep my unsent business request.");
  await openAgentConfiguration(page);
  await openAgentConfiguration(page, "tools");
  await page.getByText("Advanced ToolSet and recovery configuration", { exact: true }).click();
  const schemas = page.getByLabel("Input JSON Schema", { exact: true });
  await schemas.nth(1).fill('{ "type": "object", "properties": unfinished');
  const save = page.getByRole("button", { name: "Save draft", exact: true });
  await expect(save).toBeDisabled();
  await page.getByLabel("Tool name", { exact: true }).nth(1).fill("renamed-second");
  await expect(schemas.nth(1)).toHaveValue('{ "type": "object", "properties": unfinished');
  await openAgentConfiguration(page, "instructions");
  await openAgentFirstRun(page);
  await expect(task).toHaveValue("Keep my unsent business request.");
  await expect(save).toBeDisabled();
  await openAgentConfiguration(page);
  await openAgentConfiguration(page, "tools");
  await expect(schemas.nth(1)).toHaveValue('{ "type": "object", "properties": unfinished');
  await schemas.nth(1).fill('{ "type": "object", "properties": {} }');
  await expect(save).toBeEnabled();
  await schemas.nth(1).fill('{ "type": "object", "properties": unfinished');
  await expect(save).toBeDisabled();
  await page.getByRole("button", { name: "Remove client tool 1", exact: true }).click();
  await expect(schemas).toHaveCount(1);
  await expect(schemas).toHaveValue('{ "type": "object", "properties": unfinished');
  await expect(save).toBeDisabled();
  await page.getByRole("button", { name: "Remove client tool 1", exact: true }).click();
  await expect(save).toBeEnabled();
  expect(state.writes).toEqual([]);
});

test("invalid source keeps its manual edit fence during an Assistant refresh", async ({ page }) => {
  // E4/E7: invalid unsaved source + completed Assistant write -> original
  // merge/CAS owner keeps human fields and reports the conflict. No clean GET
  // replaces the buffer or enables Save, even when the source pane is hidden.
  const state = await authoringFixture(page);
  await page.goto("/w/default/agents/entry-reviewer?view=design&section=source");
  const raw = page.getByLabel("Agent JSON", { exact: true });
  await expect(raw).toHaveValue(/Saved instructions/);
  const invalid = `${await raw.inputValue()} unfinished`;
  await raw.fill(invalid);
  await openAgentConfiguration(page);
  state.draft = { ...state.draft, system: "Assistant replacement", generation: 2 };
  await page.evaluate(() => window.dispatchEvent(new CustomEvent("awaken:agent-draft-changed", { detail: { workspaceId: "default", id: "entry-reviewer", paths: ["system"] } })));
  await openAgentReview(page);
  await expect(page.locator(".agent-workspace__main")).toContainText("Your unsaved edits were kept");
  await openAgentConfiguration(page);
  await openAgentConfiguration(page, "source");
  await expect(raw).toHaveValue(invalid);
  await expect(page.getByRole("button", { name: "Save draft", exact: true }).and(page.locator(":enabled"))).toHaveCount(0);
  expect(state.writes).toEqual([]);
});

test("progressive specialist configuration survives a live language change", async ({ page }) => {
  // E2/E3: an explicit specialist handoff seeds its original defaults once.
  // Later human collaboration/budget choices + locale/RTL switch retain every
  // byte of authored configuration. Presentation must not re-run route seeding.
  const state = await authoringFixture(page);
  await page.goto("/w/default/agents/new?parent=parent-reviewer&stage=advanced&section=source");
  const raw = page.getByLabel("Agent JSON", { exact: true });
  await expect(raw).toHaveValue(/Specialist created for parent-reviewer/);
  const config = { ...JSON.parse(await raw.inputValue()), id: "human-specialist",
    multiagent: { type: "coordinator", agents: [{ type: "self" }] },
    delegation_limits: { max_depth: 3, max_parallel: 2, max_total: 9 } };
  expect(config.metadata).not.toHaveProperty("awaken.parent_agent_id");
  expect(config.metadata).not.toHaveProperty("awaken.agent_role");
  await raw.fill(JSON.stringify(config, null, 2));
  await openAgentFirstRun(page);
  await openConsolePreferences(page);
  await page.getByRole("combobox", { name: "Language", exact: true }).selectOption("ar");
  await expect(page.locator("html")).toHaveAttribute("dir", "rtl");
  await page.keyboard.press("Escape");
  const t = (key: string) => (ar as Record<string, string>)[key] ?? key;
  await openAgentConfiguration(page, "source", t);
  await openAgentConfiguration(page, "source", t);
  expect(JSON.parse(await page.getByLabel(t("Agent JSON"), { exact: true }).inputValue())).toEqual(config);
  expect(state.writes).toEqual([]);
});

test("native rosters can reuse published Agents regardless of old grouping metadata", async ({ page }) => {
  // DT-RELATION: a published human Agent remains visible/eligible with no
  // metadata or a historical different-parent marker. Current/self/already
  // selected, unpublished and internal model fixtures are not new candidates.
  // Add changes only multiagent; legacy metadata is preserved, never rewritten.
  const state = await authoringFixture(page);
  state.draft = { ...state.draft, metadata: { note: "keep this" } };
  const shared = { ...state.draft, id: "shared-specialist", name: "Shared specialist", published: true,
    multiagent: null, metadata: { "awaken.parent_agent_id": "another-agent", "awaken.agent_role": "auxiliary" } };
  state.catalog = [state.draft, shared, { ...shared, id: "unpublished", name: "Draft specialist", published: false },
    { ...shared, id: "internal", name: "Internal model probe", metadata: { "awaken.internal": "model-test" } }];
  await page.goto("/w/default/agents");
  // The canonical responsive grid retains desktop and mobile representations.
  // Assert the one visible row/card rather than selecting a hidden duplicate.
  const visibleShared = page.getByText("Shared specialist", { exact: true }).filter({ visible: true });
  await expect(visibleShared).toHaveCount(1);
  await expect(visibleShared).toBeVisible();
  const mobileOpen = page.getByRole("article").filter({ has: page.getByText("Saved reviewer", { exact: true }) }).getByRole("button", { name: "Open", exact: true });
  if (await mobileOpen.isVisible()) await mobileOpen.click();
  else await page.getByText("Saved reviewer", { exact: true }).filter({ visible: true }).click();
  await expect(page).toHaveURL(/\/agents\/entry-reviewer$/u);
  await openAgentConfiguration(page, "orchestration");
  const candidates = page.getByLabel("Add a published specialist", { exact: true });
  await expect(candidates.locator('option[value="shared-specialist"]')).toHaveCount(1);
  for (const id of ["entry-reviewer", "unpublished", "internal"]) await expect(candidates.locator(`option[value="${id}"]`)).toHaveCount(0);
  await candidates.selectOption("shared-specialist");
  await page.getByRole("button", { name: "Add", exact: true }).click();
  await openAgentConfiguration(page, "source");
  const config = JSON.parse(await page.getByLabel("Agent JSON", { exact: true }).inputValue());
  expect(config.multiagent.agents).toEqual(["shared-specialist", { type: "self" }]);
  expect(config.metadata).toEqual({ note: "keep this" });
  expect(state.writes).toEqual([]);
});

test("native Advisor configuration uses the same reviewed roster without becoming a delegate", async ({ page }) => {
  // DT-ADVISOR: absent -> add incomplete model blocks draft actions; repair ->
  // valid; toggle self off/on -> advisor unchanged; view/source/review -> exact
  // typed payload and model summary; remove -> no advisor left. No execution,
  // save or model request is implied by editing these supported public fields.
  const state = await authoringFixture(page);
  await page.goto("/w/default/agents/entry-reviewer?view=design&section=orchestration");
  await page.getByRole("button", { name: "Add Advisor", exact: true }).click();
  const save = page.getByRole("button", { name: "Save draft", exact: true });
  await expect(save).toBeDisabled();
  await page.getByLabel("Advisor model", { exact: true }).fill("review-model");
  await expect(save).toBeEnabled();
  await page.getByLabel("Built-in auxiliary Agent", { exact: true }).uncheck();
  await openAgentConfiguration(page, "source");
  const raw = page.getByLabel("Agent JSON", { exact: true });
  expect(JSON.parse(await raw.inputValue()).multiagent).toEqual({ type: "coordinator", agents: [{ type: "advisor", model: "review-model" }] });
  await openAgentReview(page);
  await expect(page.getByText("review-model", { exact: true })).toBeVisible();
  await openAgentConfiguration(page, "orchestration");
  await page.getByLabel("Built-in auxiliary Agent", { exact: true }).check();
  await expect(page.getByLabel("Advisor model", { exact: true })).toHaveValue("review-model");
  await page.getByRole("button", { name: "Remove Advisor", exact: true }).click();
  await expect(page.getByLabel("Advisor model", { exact: true })).toHaveCount(0);
  await expect(save).toBeEnabled();
  expect(state.writes).toEqual([]);
});

for (const cause of ["paired", "missing", "legacy", "ambiguous"] as const) test(`MCP ${cause} configuration changes only on an explicit policy edit`, async ({ page }) => {
  // E2/DT-MCP-REVIEW: valid raw ordering or malformed/legacy draft projection
  // -> opening bindings never patches the draft. Missing/retired policies need
  // an explicit existing typed ToolSet patch; duplicates cannot be guessed.
  // Invalid owner inputs are controlled UI fixtures, not persisted valid data.
  const state = await authoringFixture(page);
  const policy = { type: "mcp_toolset" as const, mcp_server_name: "docs", default_config: { enabled: false, permission_policy: { type: "always_ask" as const } }, configs: [] };
  state.draft = { ...state.draft, mcp_servers: [{ name: "docs", url: "https://docs.example.test/mcp" }],
    tools: cause === "missing" ? [] : cause === "ambiguous" ? [policy, policy] : [policy, "read"],
    plugin_config: cause === "legacy" ? { permission: { old: "keep until explicit review" }, retained: { value: 9 } } : {} };
  await page.goto("/w/default/agents/entry-reviewer?view=design&section=source");
  const raw = page.getByLabel("Agent JSON", { exact: true });
  await expect(raw).toHaveValue(/docs.example.test/);
  const before = JSON.parse(await raw.inputValue());
  await openAgentConfiguration(page);
  await openAgentConfiguration(page, "integrations");
  const apply = page.getByRole("button", { name: "Apply displayed MCP policies", exact: true });
  if (cause === "paired") await expect(apply).toHaveCount(0);
  else if (cause === "ambiguous") await expect(apply).toBeDisabled();
  else await expect(apply).toBeEnabled();
  await openAgentConfiguration(page, "source");
  expect(JSON.parse(await raw.inputValue())).toEqual(before);
  if (cause === "missing" || cause === "legacy") {
    await openAgentConfiguration(page, "integrations");
    await apply.click();
    await expect(page.getByRole("button", { name: "Save draft", exact: true })).toBeEnabled();
    await openAgentConfiguration(page, "source");
    const repaired = JSON.parse(await raw.inputValue());
    expect(repaired.tools.filter((tool: { type?: string }) => tool.type === "mcp_toolset")).toHaveLength(1);
    expect(repaired.plugin_config).not.toHaveProperty("permission");
    if (cause === "legacy") expect(repaired.plugin_config.retained).toEqual({ value: 9 });
    expect(repaired.mcp_servers).toEqual(before.mcp_servers);
  }
  expect(state.writes).toEqual([]);
});

for (const locale of ["en", "zh", "ja", "ar"] as const) test(`${locale} progressive custom settings stay discoverable without resetting the shared draft`, async ({ page }) => {
  // E1/E2/E3/E5: hidden custom settings + supported locale/mobile RTL -> exact
  // labels, source-only fields reachable, one field patch preserves all other
  // values, no write/model turn/run. Returning to Quickstart retains the notice.
  const catalog: Record<string, string> = { en, zh, ja, ar }[locale];
  const t = (key: string) => catalog[key] ?? key;
  const state = await authoringFixture(page);
  state.draft = { ...state.draft, inference: { effort: "high" }, tool_discovery: { max_results: 7 },
    metadata: { private: "summary-must-not-show-this" } };
  await page.addInitScript((value) => localStorage.setItem("awaken.console.locale", value), locale);
  await page.goto("/w/default/agents/entry-reviewer?view=design");
  // Retained custom settings are summarized under the single Advanced entry.
  await openAgentConfiguration(page, "orchestration", t);
  await expect(page.getByText(t("Additional configuration"), { exact: true })).toBeVisible();
  await expect(page.getByText("summary-must-not-show-this", { exact: true })).toHaveCount(0);
  // DT-DENSITY: policy detail is quiet initially but remains reachable by
  // keyboard/native disclosure. Opening it is presentation only: the exact
  // draft, repair destination and later test intent remain unchanged.
  const customConfiguration = page.locator(".agent-configuration-summary");
  await expect(customConfiguration).not.toHaveAttribute("open");
  await customConfiguration.locator("summary").click();
  await page.getByRole("button", { name: t("Tool discovery"), exact: true }).click();
  const raw = page.getByLabel(t("Agent JSON"), { exact: true });
  await expect(raw).toBeVisible();
  const before = JSON.parse(await raw.inputValue());
  await openAgentConfiguration(page, "instructions", t);
  await page.getByLabel(t("System instructions"), { exact: true }).fill("Only this field changes.");
  await openAgentConfiguration(page, "source", t);
  expect(JSON.parse(await raw.inputValue())).toEqual({ ...before, system: "Only this field changes." });
  await openAgentConfiguration(page, "knowledge", t);
  await openAgentConfiguration(page, "orchestration", t);
  await expect(page.getByText(t("Additional configuration"), { exact: true })).toBeVisible();
  expect(state.writes).toEqual([]);
  expect(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth)).toBe(true);
});

for (const locale of ["en", "zh", "ja", "ar"] as const) for (const width of [400, 1280]) {
  test(`${locale} ${width} plain Agent creation starts with a retained natural-language request`, async ({ page }) => {
    // Cause graph: plain new route + admitted runtime + locale x viewport;
    // user switches Describe/Configure/Review/Test with unsent NL and manual
    // instructions. E1 Describe first; E2 exact same composer DOM/value and
    // manual fields survive; E3 no Session, save or publish; E4 no overflow.
    // DT-ENTRY Cartesian rows cover both desktop/mobile and LTR/RTL roots.
    // The test process does not mount a Provider or load its lazy catalogs.
    // Read the same owning catalog explicitly instead of English fallback.
    const catalog: Record<string, string> = { en, zh, ja, ar }[locale];
    const t = (key: string) => catalog[key] ?? key;
    const state = await authoringFixture(page);
    await page.setViewportSize({ width, height: 900 });
    await page.addInitScript((value) => localStorage.setItem("awaken.console.locale", value), locale);
    await page.goto("/w/default/agents/new");
    await expect(page.locator("html")).toHaveAttribute("lang", { en: "en-US", zh: "zh-Hans", ja: "ja", ar: "ar" }[locale]);
    await expect(page.locator("html")).toHaveAttribute("dir", locale === "ar" ? "rtl" : "ltr");
    // The single page opens on the instructions; natural-language drafting is
    // the global Console Assistant, which keeps its composer across the page.
    await expect(page.getByLabel(t("System instructions"), { exact: true })).toBeVisible();
    await page.getByLabel(t("System instructions"), { exact: true }).fill("Keep the human approval boundary.");
    await openAgentReview(page, t);
    await expect(page.locator(".agent-design-review").filter({ visible: true })).toContainText("Keep the human approval boundary.");
    await openAgentRunDialog(page, t);
    await openAgentConfiguration(page, "instructions", t);
    await openAgentDesignAssistant(page, t);
    const composer = page.getByLabel(t("Message to Assistant"), { exact: true });
    await composer.fill("Review new orders, ask a human before approval, and keep my request.");
    const original = await composer.elementHandle();
    // Closing the assistant to work on the Agent keeps its unsent request.
    const toggle = page.locator(".topbar").getByRole("button", { name: t("Console Assistant"), exact: true });
    await toggle.click();
    await openAgentConfiguration(page, "tools", t);
    await openAgentConfiguration(page, "instructions", t);
    await toggle.click();
    await expect(composer).toHaveValue("Review new orders, ask a human before approval, and keep my request.");
    expect(await composer.evaluate((node, before) => node === before, original)).toBe(true);
    await expect.poll(() => page.evaluate(() => document.documentElement.scrollWidth <= innerWidth)).toBe(true);
    expect(state.writes).toEqual([]);
    if ((locale === "ar" && width === 400) || (locale === "en" && width === 1280)) {
      await page.screenshot({ path: test.info().outputPath("natural-language-entry.png"), fullPage: true });
    }
  });
}

test("Control-only creation retains manual authoring without an executable hidden assistant", async ({ page }) => {
  // DT-CONTROL: runtime=false, including a requested Describe view -> Configure;
  // no hidden ensure/Session mutation, and manual identity/instructions work.
  const state = await authoringFixture(page, false);
  await page.goto("/w/default/agents/new?view=describe&section=instructions");
  await expect(page.getByRole("button", { name: "Try run", exact: true })).toHaveCount(0);
  await expect(page.getByRole("button", { name: "Console Assistant", exact: true })).toHaveCount(0);
  await setAgentApiId(page, "manual-control-agent");
  await page.getByLabel("System instructions", { exact: true }).fill("Keep manual authoring available.");
  await expect(page.getByLabel("Message to Assistant", { exact: true })).toHaveCount(0);
  expect(state.writes).toEqual([]);
});

test("direct Test returns to the missing configuration without losing human instructions", async ({ page }) => {
  // DT-REC1 exact edited Agent + explicit header Test -> same test surface,
  // no save/publish/Session; REC2 missing system -> setup action returns to the
  // original field. REC3 repaired local input -> remains on the same draft.
  const state = await authoringFixture(page);
  await page.goto("/w/default/agents/entry-reviewer?view=design&section=instructions");
  const instructions = page.getByLabel("System instructions", { exact: true });
  await expect(instructions).toHaveValue("Saved instructions.");
  await instructions.fill("");
  await openAgentRunDialog(page);
  await expect(page.getByText("Complete the runnable fields to Try", { exact: true })).toBeVisible();
  await page.getByRole("button", { name: "Complete test setup", exact: true }).click();
  await expect(instructions).toBeVisible(); await expect(instructions).toHaveValue("");
  await instructions.fill("Human repair stays here.");
  await openAgentRunDialog(page);
  await openAgentConfiguration(page);
  await expect(instructions).toHaveValue("Human repair stays here.");
  expect(state.writes).toEqual([]);
});

for (const dirty of [false, true]) test(`canonical Assistant refresh preserves review and human edits=${dirty}`, async ({ page }) => {
  // DT-REFRESH: completed authoring + clean/dirty local field -> one canonical
  // configuration read; exact assistant name retained, human conflict kept
  // when dirty. Query hydration must not reset the assistant merge/baseline.
  // Completion is simulated; no model or persistence claim is made here.
  const state = await authoringFixture(page);
  await page.goto("/w/default/agents/entry-reviewer?view=design&section=instructions");
  const instructions = page.getByLabel("System instructions", { exact: true });
  await expect(instructions).toHaveValue("Saved instructions.");
  if (dirty) await instructions.fill("Human instructions must survive.");
  const reads = state.reads;
  state.draft = { ...state.draft, name: "Assistant reviewer", system: "Assistant instructions.", generation: 2 };
  await page.evaluate(() => window.dispatchEvent(new CustomEvent("awaken:agent-draft-changed", { detail: { workspaceId: "default", id: "entry-reviewer", paths: ["system", "name"] } })));
  await expect(page.getByLabel("Name", { exact: true })).toHaveValue("Assistant reviewer");
  await expect(instructions).toHaveValue(dirty ? "Human instructions must survive." : "Assistant instructions.");
  await openAgentReview(page);
  const review = page.locator(".agent-workspace__main");
  await expect(review).toContainText("Assistant reviewer");
  if (dirty) await expect(review).toContainText("Your unsaved edits were kept");
  expect(state.reads - reads).toBe(1);
  expect(state.writes).toEqual([]);
});

for (const locale of ["en", "zh", "ja", "ar"] as const) test(`${locale} saved Assistant changes allow field choices without per-field writes`, async ({ page }, info) => {
  // DT-CHOICE-LOCALE: C1 the same saved Assistant observation; C2 human local
  // conflict; C3 locale/desktop or narrow RTL; C4 resources hint. R1 choose one
  // earlier and one saved value -> original editor values, no mutation/Run;
  // R2 resource review -> original resource drawer, no false config checkbox;
  // R3 all languages/widths -> readable shared controls without page overflow.
  const state = await authoringFixture(page);
  const catalog: Record<string, string> = { en, zh, ja, ar }[locale];
  const t = (key: string) => catalog[key] ?? key;
  await page.setViewportSize({ width: locale === "en" ? 1280 : 390, height: 900 });
  await page.addInitScript(value => localStorage.setItem("awaken.console.locale", value), locale);
  await page.goto("/w/default/agents/entry-reviewer?view=design&section=instructions");
  await expect(page.getByLabel(t("System instructions"), { exact: true })).toHaveValue("Saved instructions.");
  await page.getByLabel(t("System instructions"), { exact: true }).fill("Human local instructions.");
  state.draft = { ...state.draft, generation: 2, name: "Assistant saved name", system: "Assistant saved instructions." };
  await page.evaluate(() => window.dispatchEvent(new CustomEvent("awaken:agent-draft-changed", { detail: { workspaceId: "default", id: "entry-reviewer", paths: ["name", "system", "resources"] } })));
  await page.getByRole("button", { name: t("Review saved draft"), exact: true }).click();
  const choices = page.getByRole("region", { name: t("Saved draft choices"), exact: true });
  await expect(choices).toContainText(t("Saved draft comparison. Publication still requires your confirmation."));
  const field = (label: string) => choices.getByRole("group", { name: t("Review field {value0}").replace("{value0}", t(label)), exact: true });
  await field("Name").getByRole("button", { name: t("Use earlier local value"), exact: true }).click();
  await field("System instructions").getByRole("button", { name: t("Use the saved draft value"), exact: true }).click();
  await expect(field("Name")).toContainText(t("Using earlier local value"));
  await expect(field("System instructions")).toContainText(t("Using the saved draft value"));
  await expect(choices.getByRole("checkbox")).toHaveCount(0);
  expect(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth + 2)).toBe(true);
  await page.screenshot({ path: info.outputPath(`assistant-field-choices-${locale}.png`), fullPage: true, animations: "disabled" });
  await choices.getByRole("button", { name: t("Review Memory & files"), exact: true }).click();
  await expect(page.getByRole("dialog", { name: t("Memory & files"), exact: true })).toBeVisible();
  await openAgentConfiguration(page, "instructions", t);
  await expect(page.getByLabel(t("Name"), { exact: true })).toHaveValue("Saved reviewer");
  await expect(page.getByLabel(t("System instructions"), { exact: true })).toHaveValue("Assistant saved instructions.");
  expect(state.writes).toEqual([]);
});

for (const knownPaths of [true, false]) test(`saved draft field provenance stays honest with known paths=${knownPaths}`, async ({ page }) => {
  // DT-PROVENANCE: P1 a human system edit, P2 tool names only name, P3 another
  // writer's gen3 is what the post-tool GET observes. Known paths -> system is
  // local and has no tool-related choice; absent paths -> explicitly unknown
  // snapshot comparison. Saved values are never attributed to exact tool gen2;
  // technical details and CAS use the actual read generation 3.
  const state = await authoringFixture(page);
  await page.goto("/w/default/agents/entry-reviewer?view=design&section=instructions");
  await expect(page.getByLabel("System instructions", { exact: true })).toHaveValue("Saved instructions.");
  await page.getByLabel("System instructions", { exact: true }).fill("Human unsaved system");
  state.draft = { ...state.draft, generation: 3, name: "Concurrent saved name" };
  await page.evaluate(paths => window.dispatchEvent(new CustomEvent("awaken:agent-draft-changed", { detail: { workspaceId: "default", id: "entry-reviewer", paths } })), knownPaths ? ["name"] : []);
  await page.getByRole("button", { name: "Review saved draft", exact: true }).click();
  const review = page.getByRole("region", { name: "Saved draft choices", exact: true });
  const system = review.getByRole("group", { name: "Review field System instructions", exact: true });
  if (knownPaths) {
    await expect(system).toContainText("Using a local edit");
    await expect(system.getByRole("button")).toHaveCount(0);
  } else {
    await expect(review).toContainText("Saved draft comparison. Individual change attribution is unavailable.");
    await expect(system.getByRole("button", { name: "Use the saved draft value", exact: true })).toBeEnabled();
  }
  await expect(review).not.toContainText("saved Assistant value");
  await review.locator("summary").filter({ hasText: "Technical details" }).click();
  await expect(review).toContainText("Saved draft revision 3");
  expect(state.writes).toEqual([]);
});

test("a failed saved-draft reread preserves local choices and retries only its original read", async ({ page }) => {
  // DT-REREAD: R1 a chosen local value + transient GET failure -> retained
  // local input, stale choices disabled, original read can retry; R2 restored
  // GET at newer generation -> same input, actual new version, no command PUT,
  // publication, Session or fabricated Assistant completion event.
  const state = await authoringFixture(page);
  await page.goto("/w/default/agents/entry-reviewer?view=design&section=instructions");
  await expect(page.getByLabel("System instructions", { exact: true })).toHaveValue("Saved instructions.");
  state.draft = { ...state.draft, generation: 2, name: "Saved name after operation" };
  await page.evaluate(() => window.dispatchEvent(new CustomEvent("awaken:agent-draft-changed", { detail: { workspaceId: "default", id: "entry-reviewer", paths: ["name"] } })));
  await page.getByRole("button", { name: "Review saved draft", exact: true }).click();
  const review = page.getByRole("region", { name: "Saved draft choices", exact: true });
  const name = review.getByRole("group", { name: "Review field Name", exact: true });
  await name.getByRole("button", { name: "Use earlier local value", exact: true }).click();
  let failed = true, readFailures = 0;
  await page.route(url => logicalApiPath(url.href) === "/v1/config/agents/entry-reviewer", route => {
    if (!failed) return route.fallback();
    readFailures++;
    return route.fulfill({ status: 503, json: { error: { type: "unavailable", message: "Controlled saved draft read unavailable" } } });
  });
  const reread = page.getByRole("button", { name: "Read saved draft again", exact: true });
  await reread.click();
  await expect.poll(() => readFailures).toBeGreaterThan(0);
  await expect(reread).toBeEnabled();
  await expect(name.getByRole("button", { name: "Use earlier local value", exact: true })).toBeDisabled();
  await expect(page.getByLabel("Name", { exact: true })).toHaveValue("Saved reviewer");
  state.draft = { ...state.draft, generation: 3, name: "Recovered saved snapshot" };
  failed = false;
  await reread.click();
  await expect(name.getByRole("button", { name: "Use earlier local value", exact: true })).toBeEnabled();
  await review.locator("summary").filter({ hasText: "Technical details" }).click();
  await expect(review).toContainText("Saved draft revision 3");
  await expect(page.getByLabel("Name", { exact: true })).toHaveValue("Saved reviewer");
  expect(state.writes).toEqual([]);
});

test("unscoped and foreign Assistant events cannot read or replace this editor", async ({ page }) => {
  // DT-EVENT-SCOPE: same id + missing/foreign Workspace -> reject synchronously
  // before fetch/review/validation. A current editor's unsaved input survives;
  // internal events have no legacy missing-scope compatibility path.
  const state = await authoringFixture(page);
  await page.goto("/w/default/agents/entry-reviewer?view=design&section=instructions");
  await expect(page.getByLabel("System instructions", { exact: true })).toHaveValue("Saved instructions.");
  await page.getByLabel("System instructions", { exact: true }).fill("Keep current scope input");
  const reads = state.reads;
  for (const detail of [{ id: "entry-reviewer", paths: ["system"] }, { workspaceId: "other", id: "entry-reviewer", paths: ["system"] }]) {
    await page.evaluate(value => { window.dispatchEvent(new CustomEvent("awaken:agent-draft-changed", { detail: value })); }, detail);
    await page.evaluate(() => new Promise<void>(resolve => requestAnimationFrame(() => resolve())));
    expect(state.reads).toBe(reads);
    await expect(page.getByLabel("System instructions", { exact: true })).toHaveValue("Keep current scope input");
    await expect(page.getByRole("button", { name: "Review saved draft", exact: true })).toHaveCount(0);
  }
  expect(state.writes).toEqual([]);
});

test("a late Assistant observation cannot replace the same Agent id in another Workspace", async ({ page }) => {
  // DT-SCOPE: same Agent id + different route-owned Workspace + old read in
  // flight -> reset the old merge fence, hydrate only the new query, and ignore
  // the late old result. Scope changes do not imply save/validate/publication.
  // Browser-history navigation simulates the route change; fixture responses
  // are not authentication/authorization or cross-product acceptance evidence.
  const state = await authoringFixture(page);
  await page.goto("/w/default/agents/entry-reviewer?view=design&section=instructions");
  await expect(page.getByLabel("System instructions", { exact: true })).toHaveValue("Saved instructions.");
  let release!: () => void;
  let oldReadStarted = false;
  const delayed = new Promise<void>((resolve) => { release = resolve; });
  await page.route(/\/v1\/workspaces\/entry-fixture\/config\/agents\/entry-reviewer$/, async (route) => {
    oldReadStarted = true;
    await delayed;
    await route.fulfill({ json: { ...state.draft, name: "Old Workspace reviewer", system: "Old Workspace instructions." } });
  });
  await page.evaluate(() => window.dispatchEvent(new CustomEvent("awaken:agent-draft-changed", { detail: { workspaceId: "default", id: "entry-reviewer", paths: ["system", "name"] } })));
  await expect.poll(() => oldReadStarted).toBe(true);
  state.draft = { ...state.draft, name: "Other Workspace reviewer", system: "Other Workspace instructions." };
  await navigateAuthoringPath(page, "/w/other/agents/entry-reviewer?view=design&section=instructions");
  await expect(page.getByLabel("System instructions", { exact: true })).toHaveValue("Other Workspace instructions.");
  const oldObservation = page.waitForResponse((response) => new URL(response.url()).pathname === "/v1/workspaces/entry-fixture/config/agents/entry-reviewer");
  release(); await oldObservation;
  await expect(page.getByLabel("System instructions", { exact: true })).toHaveValue("Other Workspace instructions.");
  await expect(page.getByLabel("Name", { exact: true })).toHaveValue("Other Workspace reviewer");
  // DT-CHOICE-SCOPE: a delayed old comparison creates no selectable values in
  // the new Workspace's sole editor, even when its Agent id is the same.
  await expect(page.getByRole("region", { name: "Saved draft choices", exact: true })).toHaveCount(0);
  await expect(page.getByRole("button", { name: "Review saved draft", exact: true })).toHaveCount(0);
  expect(state.resourceReads).toContain("/v1/workspaces/other/config/agents/entry-reviewer/resources");
  expect(state.writes).toEqual([]);
});


test("Web Fetch has one productized configuration location", async ({ page }) => {
  // DT-WEB-LOCATION: advertised Web Fetch -> reachable under Build/Tools;
  // Advanced/Extensions -> no second editor for the same plugin. Navigation
  // retains the original draft without commands, Session or credential IO.
  const state = await authoringFixture(page);
  state.plugins = [{ id: "web_fetch", config_sections: ["web_fetch"], config_schema: { type: "object" } }];
  await page.goto("/w/default/agents/entry-reviewer?view=design&section=tools");
  await expect(page.getByRole("switch", { name: "Web fetch", exact: true })).toBeVisible();
  await openAgentConfiguration(page, "source");
  await openAgentConfiguration(page, "extensions");
  await expect(page.getByRole("switch", { name: "Web fetch", exact: true })).toHaveCount(0);
  await expect(page.getByText("No additional runtime plugins are advertised by this host.")).toBeVisible();
  expect(state.writes).toEqual([]);
});


for (const locale of ["en", "zh", "ja", "ar"] as const) test(`${locale} setting search uses advertised fields and the existing editor without mutating a draft`, async ({ page }) => {
  // DT-SETTING-BROWSER: advertised but unconfigured recall bound -> keyboard
  // search navigates to Build/Knowledge; a source-only field -> same raw view.
  // No default insertion, save, validation, model or Session command occurs.
  const catalog: Record<string, string> = { en, zh, ja, ar }[locale];
  const t = (key: string) => catalog[key] ?? key;
  const state = await authoringFixture(page);
  await page.addInitScript((value) => localStorage.setItem("awaken.console.locale", value), locale);
  state.plugins = [{ id: "memory", config_sections: ["memory"], config_schema: { type: "object", properties: {
    max_entries: { type: "integer", title: "Recall entry limit", default: 8 },
  } } }];
  await page.goto("/w/default/agents/entry-reviewer?view=design");
  await page.getByRole("button", { name: t("Find a setting"), exact: true }).click();
  const search = page.getByRole("textbox", { name: t("Search configuration fields") });
  await search.fill("max_entries");
  await expect(page.getByRole("dialog").getByRole("button", { name: /Recall entry limit/ })).toBeVisible();
  await search.press("Enter");
  await expect(page.getByRole("textbox", { name: t("Search configuration fields") })).toHaveCount(0);
  await expect(page.getByRole("dialog", { name: t("Memory & files"), exact: true })).toBeVisible();
  await expect(page.getByRole("switch", { name: t("Memory extraction & recall tuning"), exact: true })).toBeVisible();
  await page.getByRole("button", { name: t("Find a setting"), exact: true }).click();
  await page.getByRole("textbox", { name: t("Search configuration fields") }).fill("tool_discovery");
  await page.getByRole("dialog").getByRole("button", { name: /tool_discovery/ }).click();
  const raw = JSON.parse(await page.getByRole("textbox", { name: t("Agent JSON") }).inputValue());
  expect(raw.plugin_config).toEqual({});
  expect(raw.system).toBe(state.draft.system);
  expect(state.writes).toEqual([]);
  expect(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth)).toBe(true);
});


test("one configuration workspace has no proficiency stages and retains first-run inputs when invalid source is discarded", async ({ page }) => {
  // DT-WORKSPACE: one loaded Agent + topic/task/source transitions -> same
  // definition and run buffer, one Name control and no old stage navigation.
  // Invalid whole source -> all draft actions blocked; explicit discard ->
  // last accepted definition restored, first task retained, zero commands.
  const state = await authoringFixture(page);
  await page.goto("/w/default/agents/entry-reviewer?view=design");
  await expect(page.getByRole("tablist")).toHaveCount(0);
  await expect(page.getByRole("complementary", { name: "This Agent uses", exact: true }).getByRole("button")).toHaveCount(7);
  await expect(page.getByLabel("Name", { exact: true })).toHaveCount(1);
  await openAgentFirstRun(page);
  const task = page.getByLabel("Task sent to the new Session", { exact: true });
  await task.fill("Retain this exact office task through source repair.");
  await openAgentConfiguration(page, "source");
  const source = page.getByLabel("Agent JSON", { exact: true });
  await expect(source).toHaveValue(/Saved instructions/);
  const accepted = JSON.parse(await source.inputValue());
  await source.fill("[]");
  await expect(page.getByRole("button", { name: "Save draft", exact: true }).and(page.locator(":enabled"))).toHaveCount(0);
  await expect(page.getByRole("alert")).toContainText("required type");
  await openAgentReview(page);
  await expect(page.getByRole("button", { name: "Check draft", exact: true })).toBeDisabled();
  await openAgentConfiguration(page, "source");
  await expect(source).toHaveValue("[]");
  await page.getByRole("button", { name: "Discard unapplied inputs", exact: true }).click();
  expect(JSON.parse(await source.inputValue())).toEqual(accepted);
  // Restored input no longer blocks saving (the action shows only with changes).
  await expect(page.getByRole("button", { name: "Save draft", exact: true }).and(page.locator(":disabled"))).toHaveCount(0);
  await openAgentFirstRun(page);
  await expect(task).toHaveValue("Retain this exact office task through source repair.");
  expect(state.writes).toEqual([]);
  await openAgentConfiguration(page, "instructions");
  await page.screenshot({ path: test.info().outputPath("single-configuration-workspace.png"), fullPage: true });
});

test("plugin fallback JSON participates in the same draft action gate across tasks", async ({ page }) => {
  // DT-PLUGIN-INPUT: two independent fallback buffers invalid -> block all
  // draft commands; repairing one cannot clear the other. Task/topic/source
  // navigation retains exact text and the last accepted definition. Both
  // repaired -> actions return. No default insertion or backend command.
  const state = await authoringFixture(page);
  state.draft.plugins = ["fixture_extension"];
  state.draft.plugin_config = { fixture_extension: { first: { value: 1 }, second: { value: 2 } } };
  state.plugins = [{ id: "fixture_extension", config_sections: ["fixture_extension"], config_schema: { type: "object", properties: {
    first: { title: "First payload", anyOf: [] }, second: { title: "Second payload", anyOf: [] },
  } } }];
  await page.goto("/w/default/agents/entry-reviewer?view=design&section=extensions");
  const first = page.getByLabel("First payload", { exact: true }); const second = page.getByLabel("Second payload", { exact: true });
  await first.fill("{"); await second.fill("[");
  const save = page.getByRole("button", { name: "Save draft", exact: true });
  await expect(save).toBeDisabled();
  await openAgentFirstRun(page); await expect(save).toBeDisabled();
  await openAgentConfiguration(page, "source");
  const accepted = JSON.parse(await page.getByLabel("Agent JSON", { exact: true }).inputValue());
  expect(accepted.plugin_config.fixture_extension).toEqual({ first: { value: 1 }, second: { value: 2 } });
  await openAgentConfiguration(page, "extensions");
  await expect(first).toHaveValue("{"); await expect(second).toHaveValue("[");
  await first.fill('{"fixed":1}'); await expect(save).toBeDisabled();
  await second.fill('{"fixed":2}'); await expect(save).toBeEnabled();
  await openAgentConfiguration(page, "source");
  const repaired = JSON.parse(await page.getByLabel("Agent JSON", { exact: true }).inputValue());
  expect(repaired.plugin_config.fixture_extension).toEqual({ first: { fixed: 1 }, second: { fixed: 2 } });
  expect(state.writes).toEqual([]);
});

test("state-machine dictionary JSON retains its editing identity when a machine is renamed", async ({ page }) => {
  // DT-SM-INPUT: invalid dictionary + rename + hidden task -> same unapplied
  // text and blocked actions. Structural removal is disabled until repair or
  // explicit discard, avoiding row-buffer substitution. Repair -> unblock;
  // unrelated authored fields survive the original visual projection.
  const state = await authoringFixture(page);
  state.draft.plugins = ["state_machine"];
  state.draft.plugin_config = { state_machine: { machines: [structuredClone(PRESETS[0]!.machine)], retained_note: "keep exact value" } };
  state.plugins = [{ id: "state_machine", config_sections: ["state_machine"], config_schema: { type: "object" } }];
  await page.goto("/w/default/agents/entry-reviewer?view=design&section=orchestration");
  await page.getByRole("button", { name: "Expand transitions", exact: true }).click();
  await page.locator("summary").filter({ hasText: "Conditions & durable update" }).first().click();
  const counter = page.getByLabel("Counter guards", { exact: true }).first();
  await counter.fill("{");
  const save = page.getByRole("button", { name: "Save draft", exact: true }); await expect(save).toBeDisabled();
  await expect(page.getByRole("button", { name: "Remove state machine", exact: true })).toBeDisabled();
  await page.getByLabel("Machine", { exact: true }).fill("renamed-machine");
  await expect(counter).toHaveValue("{");
  await openAgentFirstRun(page); await openAgentConfiguration(page, "orchestration");
  await expect(counter).toHaveValue("{"); await expect(save).toBeDisabled();
  await counter.fill("null"); await expect(save).toBeEnabled();
  await openAgentConfiguration(page, "source");
  const source = JSON.parse(await page.getByLabel("Agent JSON", { exact: true }).inputValue());
  expect(source.plugin_config.state_machine.retained_note).toBe("keep exact value");
  expect(source.plugin_config.state_machine.machines[0].name).toBe("renamed-machine");
  expect(state.writes).toEqual([]);
});

test("legacy editing links resolve to current tasks without a parallel stage editor", async ({ page }) => {
  // DT-LEGACY-LINK: old Advanced/Source -> sole source utility; old
  // Release -> existing Review. Both are presentation normalization only,
  // preserving identity and causing no save, Session or model command.
  const state = await authoringFixture(page);
  await page.goto("/w/default/agents/entry-reviewer?stage=advanced&section=source");
  await expect(page.getByLabel("Agent JSON", { exact: true })).toHaveValue(/Saved instructions/);
  await expect(page.getByRole("tablist")).toHaveCount(0);
  await navigateAuthoringPath(page, "/w/default/agents/entry-reviewer?stage=advanced&section=release");
  await expect(page.locator(".agent-design-review").filter({ visible: true })).toBeVisible();
  await expect(page.getByRole("group", { name: "Advanced settings" }).getByRole("button", { name: "Publish comparison", exact: true })).toHaveAttribute("aria-pressed", "true");
  expect(state.writes).toEqual([]);
});

test("unconfirmed tool decision freezes its exact note and retry across prefix advance and later requests", async ({ page }) => {
  // U1 unknown A -> both decisions/note locked; U2 same Await 17->22 retains
  // the original note; U3 later B reuses call/correlation but another Await
  // cursor -> no B proposal under A's note. U4 retry refusal cannot disprove
  // A; U5 decoded official ACK closes A and releases B with a clean note.
  // Exact POST body/key are compared, not reconstructed from current B reads.
  // Copy-only cause/effect: ordinary notes are sent only with Deny. The exact
  // accessible label states that scope; U1-U5 still own the independent unknown,
  // 403 and original-body/key replay outcomes without changing the typed note.
  await authoringFixture(page);
  const sessionId = "session-unconfirmed-tool-review-ui";
  const pending = await installPendingToolSession(page, { sessionId, toolName: "bash", input: { command: "original-A" } });
  const submissions: Array<{ body: unknown; key?: string }> = [];
  await page.route(new RegExp(`/sessions/${sessionId}/events$`), async route => {
    if (route.request().method() !== "POST") return route.fallback();
    submissions.push({ body: route.request().postDataJSON(), key: route.request().headers()["idempotency-key"] });
    if (submissions.length === 1) return route.abort("failed");
    if (submissions.length === 2) return route.fulfill({ status: 403, json: { error: { type: "permission_error", message: "Permission changed after the uncertain submission." } } });
    return route.fulfill({ json: {} });
  });
  await page.goto(`/w/default/sessions/${sessionId}`);
  const card = page.getByRole("region", { name: "Tool bash", exact: true });
  const note = card.getByRole("textbox", { name: "Denial note (optional)", exact: true });
  await expect(card.getByRole("button", { name: "Deny", exact: true })).toBeEnabled();
  await note.fill("Keep original A\nexact reason");
  await card.getByRole("button", { name: "Deny", exact: true }).click();
  await expect(page.getByRole("button", { name: "Retry original decision", exact: true })).toBeVisible();
  await expect(note).toBeDisabled();
  for (const action of ["Allow", "Deny"]) await expect(card.getByRole("button", { name: action, exact: true })).toBeDisabled();
  pending.current.version = 22;
  await card.getByRole("button", { name: "Read current request again", exact: true }).click();
  await expect(note).toHaveValue("Keep original A\nexact reason");
  pending.current.cursor = "8002";
  pending.current.review = { kind: "arguments", arguments_json: '{"command":"new-B-proposal"}' };
  await card.getByRole("button", { name: "Read current request again", exact: true }).click();
  await expect(card).toContainText("Original Deny decision receipt for bash is unconfirmed.");
  await expect(card).not.toContainText("new-B-proposal");
  await expect(note).toHaveValue("Keep original A\nexact reason");
  await page.getByRole("button", { name: "Retry original decision", exact: true }).click();
  await page.getByText("Diagnostic details", { exact: true }).click();
  await expect(page.getByText("Permission changed after the uncertain submission.", { exact: false })).toBeVisible();
  await expect(note).toBeDisabled();
  await page.getByRole("button", { name: "Retry original decision", exact: true }).click();
  await expect(page.getByRole("button", { name: "Retry original decision", exact: true })).toHaveCount(0);
  await expect(card).toContainText("new-B-proposal");
  await expect(note).toHaveValue("");
  await expect(note).toBeEnabled();
  expect(submissions).toHaveLength(3);
  expect(submissions[0]!.key).toBeTruthy();
  expect(submissions[1]).toEqual(submissions[0]);
  expect(submissions[2]).toEqual(submissions[0]);
});


test("privileged current-review failure preserves viewer progress and withdraws cached proposal authority", async ({ page }) => {
  // V1 successful privileged read -> original controls and note; V2 later
  // 403 with cached data -> neither response nor cached proposal is authority,
  // note retained. V3 ordinary progress GET remains readable; V4 explicit
  // retry restores the SAME current occurrence without replacing the note.
  // The denial-only label is presentation: V1-V4 retain the same text and
  // privileged-read refusal/recovery oracles, with no new submission behavior.
  await authoringFixture(page);
  const sessionId = "session-viewer-review-ui";
  const pending = await installPendingToolSession(page, { sessionId, toolName: "bash", input: { command: "captured-safe-operation" } });
  await page.goto(`/w/default/sessions/${sessionId}`);
  const card = page.getByRole("region", { name: "Tool bash", exact: true });
  const note = card.getByRole("textbox", { name: "Denial note (optional)", exact: true });
  await expect(card.getByRole("button", { name: "Allow", exact: true })).toBeEnabled();
  await note.fill("Keep this review note.");
  pending.current.failed = true;
  await expect(card.getByRole("button", { name: "Allow", exact: true })).toBeDisabled();
  await expect(card.getByRole("button", { name: "Deny", exact: true })).toBeDisabled();
  await expect(card).not.toContainText("captured-safe-operation");
  await expect(note).toHaveValue("Keep this review note.");
  await page.getByRole("link", { name: "Trace", exact: true }).click();
  const configuration = page.locator("details.session-trace-section").filter({ has: page.locator(":scope > summary").filter({ hasText: "Configuration" }) });
  await configuration.locator(":scope > summary").click();
  await expect(configuration).toContainText("Awaken native");
  expect(pending.current.baseReads).toBeGreaterThan(0);
  expect(pending.current.reviewReads).toBeGreaterThan(1);
  await page.getByRole("link", { name: "Conversation", exact: true }).click();
  pending.current.failed = false;
  await card.getByRole("button", { name: "Read current request again", exact: true }).click();
  await expect(card.getByRole("button", { name: "Allow", exact: true })).toBeEnabled();
  await expect(note).toHaveValue("Keep this review note.");
  expect(pending.postedBody()).toBeUndefined();
});

test("failed model directory read stays unknown and recovery preserves the unsent Agent draft", async ({ page }) => {
  // M1 directory read failure -> unknown configuration, neither Connected nor
  // a proven missing execution path; M2 original GET retry succeeds -> neutral
  // Execution configured. Both retain exact draft and perform zero writes or
  // provider probes. The service's catalog/credential join is not health proof.
  const state = await authoringFixture(page);
  let failed = true, reads = 0;
  await page.route(/\/config\/executable-models(?:\?|$)/, route => {
    reads++;
    return failed ? route.fulfill({ status: 503, json: { error: { type: "api_error", message: "Model directory read fixture" } } })
      : route.fulfill({ json: [{ model_id: "entry-fixture-model", readiness: "ready" }] });
  });
  await page.goto("/w/default/agents/entry-reviewer");
  const model = page.getByRole("complementary", { name: "This Agent uses", exact: true }).getByRole("button", { name: /^Model / });
  await expect(page.getByLabel("System instructions", { exact: true })).toHaveValue(state.draft.system);
  await page.getByLabel("System instructions", { exact: true }).fill("Keep my exact unsent configuration.");
  const error = page.getByRole("alert").filter({ has: page.getByRole("button", { name: "Try again", exact: true }) });
  await expect(error).toBeVisible();
  await expect(model).not.toContainText("Connected");
  await expect(model).not.toContainText("Needs attention");
  failed = false;
  await error.getByRole("button", { name: "Try again", exact: true }).click();
  await expect(model).toContainText("Execution configured");
  await expect(model).not.toContainText("Connected");
  await expect(page.getByLabel("System instructions", { exact: true })).toHaveValue("Keep my exact unsent configuration.");
  expect(reads).toBeGreaterThan(1); expect(state.writes).toEqual([]);
});


test("client tool response requires its exact ExternalEvent and keeps the original custom-result wire", async ({ page }) => {
  // C1 actual producer kind ClientExecution -> ExternalEvent current proof;
  // C2 a ToolPermission proof cannot authorize this custom output; C3 restored
  // exact proof -> explicit custom result with the user's bytes, no Confirm,
  // no inferred execution result. This remains controlled HTTP/UI evidence.
  await authoringFixture(page);
  const sessionId = "session-current-client-result-ui";
  const pending = await installPendingToolSession(page, { sessionId, toolName: "browser_capture", toolType: "agent.custom_tool_use", input: { target: "public-page" } });
  const bodies: any[] = [];
  await page.route(new RegExp(`/sessions/${sessionId}/events$`), async route => {
    if (route.request().method() !== "POST") return route.fallback();
    const body = route.request().postDataJSON(); bodies.push(body);
    return route.fulfill({ json: { data: [{ id: "custom-response", ...body.events[0] }] } });
  });
  await page.goto(`/w/default/sessions/${sessionId}`);
  const card = page.locator('section[data-tool="browser_capture"]');
  const submit = card.getByRole("button", { name: "Submit result", exact: true });
  await expect(submit).toBeEnabled();
  pending.current.reason = "ToolPermission";
  await expect(submit).toBeDisabled();
  await expect(card.getByRole("button", { name: "Submit failure", exact: true })).toBeDisabled();
  pending.current.reason = "ExternalEvent";
  await card.getByRole("button", { name: "Read current request again", exact: true }).click();
  await expect(submit).toBeEnabled();
  await card.getByRole("textbox", { name: "Tool result", exact: true }).fill("Captured result\noriginal bytes");
  await submit.click();
  await expect.poll(() => bodies.length).toBe(1);
  expect(bodies[0]).toEqual({ events: [{ type: "user.custom_tool_result", custom_tool_use_id: "tool_1", content: [{ type: "text", text: "Captured result\noriginal bytes" }], is_error: false }] });
});

for (const locale of ["en", "ar"] as const) test(`${locale} phone current review keeps exact large JSON numbers and inert masked display`, async ({ page }) => {
  // J1 captured JSON text contains >2^53 integer -> inspect exact bytes, never
  // browser JSON roundtrip; J2 private historical input -> no current-review
  // fallback; J3 phone LTR/RTL -> bounded pre with LTR content and zero POST.
  await authoringFixture(page);
  const sessionId = `session-current-exact-json-${locale}`;
  const captured = '{\n  "amount": 9007199254740993,\n  "token": "[redacted]"\n}';
  const pending = await installPendingToolSession(page, { sessionId, toolName: "bash", input: { token: "private-history-sentinel" }, review: { kind: "arguments", arguments_json: captured } }); // awaken-allow(secret): test-only privacy sentinel, not a credential
  await page.addInitScript(value => localStorage.setItem("awaken.console.locale", value), locale);
  await page.setViewportSize({ width: 390, height: 844 });
  await page.goto(`/w/default/sessions/${sessionId}`);
  const catalog: Record<string,string> = locale === "en" ? en : ar;
  const card = page.locator('section[data-tool="bash"]');
  const exact = card.getByLabel(catalog["Tool input"] ?? "Tool input", { exact: true });
  await expect(exact).toHaveText(captured);
  expect(await exact.textContent()).toBe(captured);
  await expect(exact).toHaveAttribute("dir", "ltr");
  await expect(card).not.toContainText("private-history-sentinel");
  await expect(card.getByRole("button", { name: catalog.Allow ?? "Allow", exact: true })).toBeEnabled();
  expect(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth + 2)).toBe(true);
  expect(pending.postedBody()).toBeUndefined();
});


test("unknown A keeps its original disabled decision when different Event B and a known A result arrive", async ({ page }) => {
  // U6 B has a genuinely DIFFERENT public Event/Message source, while A's
  // execution result becomes known. Neither is A's POST receipt. Original A
  // choice/note/target remain disabled/visible; B has its own proposal and
  // cannot submit. Exact retry A ACK finally releases B, without copying note.
  // The canonical denial label replaces the broader decision label only; the
  // original user text and full deny_message POST below remain byte-exact.
  await authoringFixture(page);
  const sessionId = "session-different-source-unknown-ui";
  const pending = await installPendingToolSession(page, { sessionId, toolName:"bash", input:{command:"original-A"} });
  const posts: Array<{body:unknown;key?:string}> = [];
  await page.route(new RegExp(`/sessions/${sessionId}/events$`), route => {
    if (route.request().method()!=="POST") return route.fallback();
    posts.push({body:route.request().postDataJSON(),key:route.request().headers()["idempotency-key"]});
    return posts.length===1 ? route.abort("failed") : route.fulfill({json:{}});
  });
  await page.goto(`/w/default/sessions/${sessionId}`);
  const cards = page.getByRole("region",{name:"Tool bash",exact:true});
  const original = cards.nth(0);
  const note = original.getByRole("textbox",{name:"Denial note (optional)",exact:true});
  await expect(original.getByRole("button",{name:"Deny",exact:true})).toBeEnabled();
  await note.fill("Keep original A decision note.");
  await original.getByRole("button",{name:"Deny",exact:true}).click();
  await expect(page.getByRole("button",{name:"Retry original decision",exact:true})).toBeVisible();
  pending.current.cursor="8003"; pending.current.version=22;
  pending.current.replacement={eventId:"tool_B",sourceMessageId:"genuine-message-B",input:{command:"separate B proposal"}};
  await original.getByRole("button",{name:"Read current request again",exact:true}).click();
  await expect(cards).toHaveCount(2);
  await expect(original).toContainText("Decision receipt unconfirmed");
  await expect(original).toContainText("Original Deny decision receipt for bash is unconfirmed.");
  // The existing ToolCallCard's disclosure opens its independently observed
  // result; opening it must not settle the response receipt or replace note A.
  await original.getByRole("button",{name:"bash ask Decision receipt unconfirmed",exact:true}).click();
  await expect(original.getByText("Known result for A",{exact:true})).toBeVisible();
  await expect(original).not.toContainText("separate B proposal");
  await expect(note).toHaveValue("Keep original A decision note."); await expect(note).toBeDisabled();
  const next = cards.nth(1);
  await expect(next).toContainText("separate B proposal");
  for (const name of ["Allow","Deny"]) await expect(next.getByRole("button",{name,exact:true})).toBeDisabled();
  await expect(page.getByRole("button",{name:"Retry original decision",exact:true})).toBeVisible();
  expect(posts).toHaveLength(1);
  await page.getByRole("button",{name:"Retry original decision",exact:true}).click();
  await expect(page.getByRole("button",{name:"Retry original decision",exact:true})).toHaveCount(0);
  await expect(next.getByRole("button",{name:"Allow",exact:true})).toBeEnabled();
  await expect(next.getByRole("textbox",{name:"Denial note (optional)",exact:true})).toHaveValue("");
  expect(posts).toHaveLength(2); expect(posts[1]).toEqual(posts[0]);
  expect(posts[0]!.body).toEqual({events:[{type:"user.tool_confirmation",tool_use_id:"tool_1",result:"deny",deny_message:"Keep original A decision note."}]});
});

for (const locale of ["en","ar"] as const) test(`${locale} opaque current input remains explicitly Agent-reported on a phone`, async ({ page }) => {
  // R1 actual normalized public input, with no schema assertion, renders only
  // as exact text under Agent-reported input; R2 zero-argument values are not
  // fabricated missing data; R3 mobile/RTL bounded display and explicit controls
  // perform no operation until a human acts. This is controlled UI evidence.
  await authoringFixture(page);
  const sessionId=`session-reported-only-${locale}`;
  const input={command:"printf public-reported",options:{},values:[],empty:""};
  const reported_input_json=JSON.stringify(input,null,2);
  const pending=await installPendingToolSession(page,{sessionId,toolName:"opaque_execute",input,review:{kind:"operation",title:"Agent-reported command",operation_kind:"execute",reported_input_json,content:[],locations:[],allow:{option_id:"once",name:"Allow",scope:"once"},deny:{option_id:"deny",name:"Deny",scope:"once"}}});
  await page.addInitScript(value=>localStorage.setItem("awaken.console.locale",value),locale);
  await page.setViewportSize({width:390,height:844});
  await page.goto(`/w/default/sessions/${sessionId}`);
  const catalog:Record<string,string>=locale==="en"?en:ar;
  const card=page.locator('section[data-tool="opaque_execute"]');
  const reported=card.getByLabel(catalog["Agent-reported input"]??"Agent-reported input",{exact:true});
  await expect(reported).toHaveText(reported_input_json);
  expect(await reported.textContent()).toBe(reported_input_json);
  await expect(reported).toHaveAttribute("dir","ltr");
  await expect(card.getByRole("button",{name:"Allow",exact:true})).toBeEnabled();
  expect(await page.evaluate(()=>document.documentElement.scrollWidth<=innerWidth+2)).toBe(true);
  expect(pending.postedBody()).toBeUndefined();
});


for (const locale of ["en", "zh", "ja", "ar"] as const) {
  test(`${locale} resource recovery keeps one Environment intent and reads unkeyed uncertainty`, async ({ page }) => {
    // DT-ENV-RECOVERY: E1 policy acknowledgement -> one immutable v1, then one
    // atomic create command; E2 lost create response -> frozen original input;
    // E3 known commit/registration pending -> exact textual receipt + read;
    // E4 retry -> same key/payload, no second policy/bind; E5 unkeyed update
    // response unknown -> read only, never automatic/new POST. Four locales x
    // desktop/390px preserve keyboard dismissal, original draft and long input.
    const state = await authoringFixture(page);
    const catalog: Record<string, string> = { en, zh, ja, ar }[locale];
    const t = (key: string) => catalog[key] ?? key;
    await page.addInitScript(value => localStorage.setItem("awaken.console.locale", value), locale);
    const writes: { path: string; body: Record<string, unknown> }[] = [];
    let policy: Record<string, unknown>;
    // E6 legacy known identity without its original revision permits read +
    // close, not a claim of pending registration or an impossible result retry.
    const legacy = locale === "zh" || locale === "ar";
    let creates = 0, updates = 0, currentReads = 0, timingReads = 0;
    let releaseTiming!: () => void;
    const timingGate = new Promise<void>(resolve => { releaseTiming = resolve; });
    let releaseOtherReads!: () => void;
    const otherReads = new Promise<void>(resolve => { releaseOtherReads = resolve; });
    let holdDefaultDirectory = false;
    let releaseDefaultDirectory!: () => void;
    const defaultDirectory = new Promise<void>(resolve => { releaseDefaultDirectory = resolve; });
    const name = `Recovery ${"long-name-".repeat(12)} نهاية`;
    const environment = { id: "env-recovery", name, config: { type: "self_hosted" }, description: "original" };
    await page.route("**/v1/**", async route => {
      const path = logicalApiPath(route.request().url());
      const otherWorkspace = new URL(route.request().url()).pathname.includes("/workspaces/other/");
      if (path === "/v1/environments" && otherWorkspace) return route.fulfill({ json: { data: [{ ...environment, name: "Other Environment" }] } });
      if (path === "/v1/environments" && holdDefaultDirectory) {
        await defaultDirectory; return route.fulfill({ json: { data: state.environments } });
      }
      if (path === `/v1/environments/${environment.id}/work/stats`) {
        if (otherWorkspace) { await otherReads; return route.fulfill({ status: 503, body: "" }); }
        return route.fulfill({ json: { depth: 7, pending: 0, workers_polling: 1 } });
      }
      if (path === "/v1/awaken/sandbox-execution-policies") {
        const body = route.request().postDataJSON(); writes.push({ path, body });
        policy = { ...body, version: 1, config: { requests: {}, limits: {} } };
        return route.fulfill({ status: 201, json: policy });
      }
      if (path === "/v1/awaken/environments") {
        const body = route.request().postDataJSON(); writes.push({ path, body }); creates++;
        state.environments = [environment as typeof state.environments[number]];
        if (creates === 1) return route.abort("failed");
        if (creates === 2) return route.fulfill({ status: legacy ? 409 : 503, body: "", headers: {
          "x-awaken-command-status": "committed", "x-awaken-environment-id": environment.id,
          ...(!legacy ? { "x-awaken-environment-revision": "9007199254740993" } : {}), "x-should-retry": "false",
        } });
        return route.fulfill({ status: 201, json: environment });
      }
      if (path === `/v1/environments/${environment.id}`) {
        if (route.request().method() === "GET") { currentReads++; return route.fulfill({ json: environment }); }
        updates++; return route.abort("failed");
      }
      if (path.endsWith(`/environments/${environment.id}/sandbox-execution-policy`)) {
        if (otherWorkspace) { await otherReads; return route.fulfill({ status: 503, body: "" }); }
        await timingGate; timingReads++;
        return timingReads === 1 ? route.fulfill({ status: 503, body: "" })
          : route.fulfill({ json: { environment_id: environment.id, policy_id: policy.id, version: 1, provisioning: "on_tool_use" } });
      }
      return route.fallback();
    });
    await page.goto("/w/default/environments");
    await page.getByRole("button", { name: t("New environment"), exact: true }).click();
    const modal = page.getByRole("dialog", { name: t("New environment"), exact: true });
    await modal.getByLabel(t("Name"), { exact: true }).fill(name);
    await modal.getByRole("button", { name: t("self-hosted"), exact: true }).click();
    await modal.getByRole("button", { name: t("on first Hand tool"), exact: true }).click();
    await modal.getByRole("button", { name: t("Create"), exact: true }).click();
    await expect(modal.getByRole("button", { name: t("Retry the same request"), exact: true })).toBeVisible();
    await expect(modal.getByLabel(t("Name"), { exact: true })).toBeDisabled();
    await modal.press("Escape");
    await expect(modal).toBeVisible();
    await modal.getByRole("button", { name: t("Retry the same request"), exact: true }).click();
    const pendingReceipt = t("Environment {value0} revision {value1} was saved. Executable registration is still pending.").replace("{value0}", environment.id).replace("{value1}", "9007199254740993");
    if (legacy) {
      await expect(modal.getByText(t("Environment {value0} was saved. Read its current state before starting another request.").replace("{value0}", environment.id), { exact: true })).toBeVisible();
      await expect(modal.getByText(pendingReceipt, { exact: true })).toHaveCount(0);
      await expect(modal.getByRole("button", { name: t("Retry the same request"), exact: true })).toHaveCount(0);
    } else await expect(modal.getByText(pendingReceipt, { exact: true })).toBeVisible();
    await modal.getByRole("button", { name: t("Read current state"), exact: true }).click();
    await expect(modal.getByRole("heading", { name: t("Current Environment"), exact: true })).toBeVisible();
    if (legacy) {
      await modal.press("Escape");
      const closeReceipt = page.getByRole("alertdialog", { name: t("Close the saved Environment receipt?"), exact: true });
      await expect(closeReceipt.getByText(t("Read the current Environment before starting another request. This does not confirm the original result."), { exact: true })).toBeVisible();
      await expect(closeReceipt.getByText(t("The Environment is saved. Registration is pending; creating another Environment will not recover this request."), { exact: true })).toHaveCount(0);
      await closeReceipt.getByRole("button", { name: t("Close"), exact: true }).click();
    } else await modal.getByRole("button", { name: t("Retry the same request"), exact: true }).click();
    await expect(modal).toHaveCount(0);
    const row = page.getByRole("row").filter({ has: page.getByText(name, { exact: true }) });
    // T1 unread binding -> loading, never eager; T2 read failure -> unknown;
    // T3 explicit retry -> only the successfully observed provisioning value.
    await expect(row.getByText(t("Loading…"), { exact: true })).toBeVisible();
    await expect(row.getByText(t("eager"), { exact: true })).toHaveCount(0);
    releaseTiming();
    await expect(row.getByText(t("Unknown"), { exact: true })).toBeVisible();
    await expect(row.getByText(t("eager"), { exact: true })).toHaveCount(0);
    await row.getByRole("button", { name: t("Retry read"), exact: true }).click();
    await expect(row.getByText(t("first Hand tool"), { exact: true })).toBeVisible();
    await expect(row.getByText(t("Unknown"), { exact: true })).toHaveCount(0);
    expect(writes.map(write => write.path)).toEqual(["/v1/awaken/sandbox-execution-policies", ...Array(legacy ? 2 : 3).fill("/v1/awaken/environments")]);
    const original = writes[1].body;
    expect(writes.slice(1).map(write => write.body)).toEqual(Array(legacy ? 2 : 3).fill(original));
    expect(original.sandbox_policy).toEqual({ policy_id: policy!.id, version: 1 });
    expect(typeof original.command_id).toBe("string");
    await row.getByRole("button", { name: t("Edit"), exact: true }).click();
    const edit = page.getByRole("dialog", { name: `${t("Edit environment")} · ${name}`, exact: true });
    await edit.getByLabel(t("Description"), { exact: true }).fill("unconfirmed update");
    await edit.getByRole("button", { name: t("Save new revision"), exact: true }).click();
    await expect(edit.getByRole("button", { name: t("Read current state"), exact: true })).toBeVisible();
    await expect(edit.getByRole("button", { name: t("Save new revision"), exact: true })).toHaveCount(0);
    await expect(edit.getByLabel(t("Description"), { exact: true })).toHaveValue("unconfirmed update");
    await expect(edit.getByLabel(t("Description"), { exact: true })).toBeDisabled();
    // The create dialog read this id earlier. Its cached data is not a fresh
    // observation of this unkeyed update: require the explicit new read.
    await expect(edit.getByRole("heading", { name: t("Current Environment"), exact: true })).toHaveCount(0);
    await edit.getByRole("button", { name: t("Read current state"), exact: true }).click();
    await expect(edit.getByRole("heading", { name: t("Current Environment"), exact: true })).toBeVisible();
    expect(updates).toBe(1); expect(currentReads).toBe(2);
    await page.screenshot({ path: test.info().outputPath(`environment-recovery-${locale}.png`), fullPage: true });
    await edit.press("Escape");
    await page.getByRole("alertdialog", { name: t("Leave this unconfirmed Environment request?"), exact: true }).getByRole("button", { name: t("Leave"), exact: true }).click();
    await expect(edit).toHaveCount(0);
    expect(updates).toBe(1); expect(state.writes).toEqual([]);
    // S3 one cached Environment id in two Workspaces must not reuse its
    // provisioning or queue evidence while the second read is pending/failed.
    await expect(row.getByText(t("{value0} queued").replace("{value0}", "7"), { exact: true })).toBeVisible();
    await navigateAuthoringPath(page, "/w/other/environments");
    const otherRow = page.getByRole("row").filter({ has: page.getByText("Other Environment", { exact: true }) });
    await expect(otherRow.getByText(t("Loading…"), { exact: true })).toBeVisible();
    await expect(otherRow.getByText(t("first Hand tool"), { exact: true })).toHaveCount(0);
    await expect(otherRow.getByText(t("{value0} queued").replace("{value0}", "7"), { exact: true })).toHaveCount(0);
    releaseOtherReads();
    await expect(otherRow.getByText(t("Unknown"), { exact: true })).toBeVisible();
    await expect(otherRow.getByText(t("first Hand tool"), { exact: true })).toHaveCount(0);
    await expect(otherRow.getByText(t("{value0} queued").replace("{value0}", "7"), { exact: true })).toHaveCount(0);
    expect(updates).toBe(1); expect(creates).toBe(legacy ? 2 : 3); expect(state.writes).toEqual([]);
    // S4 in-app return before its fresh directory read completes must use only
    // this Workspace's retained directory, never a row observed in other.
    holdDefaultDirectory = true;
    await navigateAuthoringPath(page, "/w/default/environments");
    await expect(page.getByText("Other Environment", { exact: true })).toHaveCount(0);
    await expect(page.getByRole("row").filter({ has: page.getByText(name, { exact: true }) })).toBeVisible();
    releaseDefaultDirectory();
    expect(updates).toBe(1); expect(creates).toBe(legacy ? 2 : 3); expect(state.writes).toEqual([]);
  });

  test(`${locale} resource recovery revisits Memory Dream and MCP URL state without writes`, async ({ page }) => {
    // DT-RESOURCE-URL: M1 selected Store+tab -> reload/Back restores exact URL;
    // M2 dirty content -> rejected navigation retains exact bytes, no write;
    // M3 Dream detail -> Memory restores filters and original Store; M4 missing
    // Store/server -> explicit unavailable, no first-row fallback; M5 MCP
    // selection -> reload/Back restores only its identity, no secret/Session.
    const state = await authoringFixture(page);
    const catalog: Record<string, string> = { en, zh, ja, ar }[locale];
    const t = (key: string) => catalog[key] ?? key;
    await page.addInitScript(value => localStorage.setItem("awaken.console.locale", value), locale);
    const stores = [{ id: "store-a", name: "Original Store", description: "Source" }, { id: "store-output", name: "Output Store" }];
    const dream = { id: "dream-one", status: "failed", inputs: [{ type: "memory_store", memory_store_id: "store-a" }, { type: "sessions", session_ids: [] }], outputs: [{ memory_store_id: "store-output" }], model: { id: "controlled" }, usage: { input_tokens: 1, output_tokens: 1, cache_creation_input_tokens: 0, cache_read_input_tokens: 0 }, created_at: "2026-11-12T00:00:00Z" };
    const server = { key: "local:source", origin: "local", target_fingerprint: "original-target", default_matches_target: true, definition: { id: "source", name: "Original source", description: "Read configuration", transport: { type: "url", url: "https://example.invalid/mcp" } } };
    await page.route("**/v1/**", async route => {
      if (route.request().method() !== "GET") return route.fallback();
      const path = logicalApiPath(route.request().url());
      if (path === "/v1/memory_stores") return route.fulfill({ json: { data: new URL(route.request().url()).pathname.includes("/workspaces/other/") ? [{ id: "store-other", name: "Other Store" }] : stores } });
      if (/^\/v1\/memory_stores\/[^/]+\/(memories|memory_versions)$/.test(path)) return route.fulfill({ json: { data: [] } });
      if (path === "/v1/dreams") return route.fulfill({ json: { data: [dream], next_page: null } });
      if (path === "/v1/dreams/dream-one") return route.fulfill({ json: dream });
      if (path === "/v1/config/mcp-servers") return route.fulfill({ json: { revision: 1, catalog: { revision: 1, source_url: null }, servers: [new URL(route.request().url()).pathname.includes("/workspaces/other/")
        ? { ...server, target_fingerprint: "other-target", definition: { ...server.definition, name: "Other source" } } : server] } });
      return route.fallback();
    });
    const origin = "/w/default/memory?view=dreams&store=store-a&store_tab=dreams&dream_status=failed&dream_archived=1";
    await page.goto(origin);
    const drawer = page.getByRole("dialog", { name: t("{value0} · {value1}").replace("{value0}", "Original Store").replace("{value1}", t("Memory Store")), exact: true });
    await expect(drawer.getByRole("button", { name: t("Dreams"), exact: true })).toHaveAttribute("aria-pressed", "true");
    await drawer.getByRole("link", { name: t("Dream run"), exact: true }).click();
    await page.getByRole("button", { name: t("Memory"), exact: true }).click();
    await expect(drawer).toBeVisible();
    expect(new URL(page.url()).searchParams.get("store_tab")).toBe("dreams");
    expect(new URL(page.url()).searchParams.get("dream_status")).toBe("failed");
    await page.reload();
    await expect(drawer).toBeVisible();
    await drawer.getByRole("button", { name: t("History"), exact: true }).click();
    expect(new URL(page.url()).searchParams.get("store_tab")).toBe("history");
    await page.goBack();
    await expect(drawer.getByRole("button", { name: t("Dreams"), exact: true })).toHaveAttribute("aria-pressed", "true");
    await drawer.getByRole("button", { name: t("Content"), exact: true }).click();
    await drawer.getByRole("button", { name: t("New memory"), exact: true }).click();
    const editor = page.getByRole("dialog", { name: t("New memory"), exact: true });
    const draft = `exact draft \n${"long-payload-".repeat(100)} نهاية`;
    await editor.getByLabel(t("Content"), { exact: true }).fill(draft);
    const refused = page.waitForEvent("dialog");
    const back = page.goBack();
    const decision = await refused; expect(decision.type()).toBe("confirm"); expect(decision.message()).toBe(t("You have unsaved changes. Leave anyway?")); await decision.dismiss(); await back;
    await expect(editor.getByLabel(t("Content"), { exact: true })).toHaveValue(draft);
    expect(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth + 2)).toBe(true);
    await page.screenshot({ path: test.info().outputPath(`memory-draft-${locale}.png`), fullPage: true });
    await editor.press("Escape");
    const discard = page.getByRole("alertdialog", { name: t("Discard unsaved memory changes?"), exact: true });
    await discard.getByRole("button", { name: t("Discard"), exact: true }).click();
    await expect(editor).toHaveCount(0);
    await page.goto("/w/default/memory?store=missing");
    await expect(page.getByText(t("This Memory Store is not available in the current Workspace."), { exact: true })).toBeVisible();
    await expect(page.getByRole("dialog")).toHaveCount(0);
    await page.goto("/w/default/mcp?server=local%3Asource");
    await expect(page.locator('.mcp-detail').getByText("Original source", { exact: true })).toBeVisible();
    await page.reload();
    await expect(page.locator('.mcp-detail')).toBeVisible();
    await page.getByRole("button", { name: t("Back to server list"), exact: true }).click();
    expect(new URL(page.url()).searchParams.has("server")).toBe(false);
    await page.goBack();
    await expect(page.locator('.mcp-detail')).toBeVisible();
    // S1 identical server keys in another Workspace resolve its own target;
    // S2 an absent Store id must not retain the previous Workspace's Drawer.
    await navigateAuthoringPath(page, "/w/other/mcp?server=local%3Asource");
    await expect(page.locator('.mcp-detail').getByText("Other source", { exact: true })).toBeVisible();
    await expect(page.locator('.mcp-detail').getByText("Original source", { exact: true })).toHaveCount(0);
    await navigateAuthoringPath(page, "/w/other/memory?store=store-a");
    await expect(page.getByText(t("This Memory Store is not available in the current Workspace."), { exact: true })).toBeVisible();
    await expect(page.getByRole("dialog")).toHaveCount(0);
    await page.goto("/w/default/mcp?server=missing");
    await expect(page.getByText(t("This MCP server is not available in the current Workspace."), { exact: true })).toBeVisible();
    await expect(page.locator('.mcp-detail')).toHaveCount(0);
    await page.screenshot({ path: test.info().outputPath(`resource-url-${locale}.png`), fullPage: true });
    expect(state.writes).toEqual([]);
  });

  test(`${locale} resource recovery keeps Artifact provenance and truthful first result`, async ({ page }) => {
    // DT-RESULT-PROVENANCE: A1 default Folders and explicit List -> same exact
    // Session destination, keyboard reachable, long path retained. A2 merely
    // created Session -> run incomplete; A3 committed idle reply -> inspectable
    // result closes three fact milestones, never human acceptance; the fourth
    // destination remains an optional guide with no completion receipt.
    // Locale x 390px includes actual RTL; keyboard opens the first-reply
    // disclosure and the revealed optional guide must stay inside the viewport.
    // All original provenance/zero-write oracles remain; the count changes no fact.
    const state = await authoringFixture(page);
    state.catalog = [{ ...state.draft, published: true }];
    const catalog: Record<string, string> = { en, zh, ja, ar }[locale];
    const t = (key: string) => catalog[key] ?? key;
    await page.addInitScript(value => localStorage.setItem("awaken.console.locale", value), locale);
    let completed = false;
    await page.route("**/v1/**", route => {
      const path = logicalApiPath(route.request().url());
      if (path === "/v1/files") return route.fulfill({ json: { data: [{ id: "artifact-one", filename: `reports/${"long-".repeat(35)}result.md`, scope: { type: "session", id: "session-original" }, mime_type: "text/markdown", size_bytes: 123 }] } });
      if (path === "/v1/sessions") return route.fulfill({ json: { data: [{ id: "session-original", title: "Original run", agent: { id: state.draft.id, name: "Saved reviewer" }, status: "idle" }] } });
      if (path === "/v1/sessions/session-original/events") return route.fulfill({ json: { data: completed ? [{ id: "reply", type: "agent.message", content: [{ type: "text", text: "Recorded output" }] }] : [], next_page: null } });
      return route.fallback();
    });
    await page.goto("/w/default/artifacts");
    const link = page.getByRole("link", { name: t("Open Session"), exact: true });
    await expect(link).toHaveAttribute("href", "/w/default/sessions/session-original");
    await link.focus(); await expect(link).toBeFocused();
    await page.getByRole("button", { name: t("List"), exact: true }).click();
    await expect(link).toHaveAttribute("href", "/w/default/sessions/session-original");
    expect(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth)).toBe(true);
    if (locale === "ar") await expect(page.locator("html")).toHaveAttribute("dir", "rtl");
    await page.goto("/w/default/overview");
    await expect(page.getByText(t("{value0} of {value1} done").replace("{value0}", "2").replace("{value1}", "3"), { exact: true })).toBeVisible();
    await expect(page.getByText(t("First reply recorded"), { exact: true })).toHaveCount(0);
    await expect(page.getByRole("button", { name: t("Open Session"), exact: true })).toBeVisible();
    completed = true; await page.reload();
    const summary = page.locator("details.setup-checklist > summary");
    await expect(summary).toContainText(t("{value0} of {value1} done").replace("{value0}", "3").replace("{value1}", "3"));
    await expect(summary).toContainText(t("First reply recorded"));
    await summary.focus();
    await expect(summary).toBeFocused();
    await page.keyboard.press("Enter");
    await expect(page.getByText(t("A reply is recorded. Inspect it in the Session; this is not a review or acceptance receipt."), { exact: true })).toBeVisible();
    await expect(page.locator('.setup-checklist a[href="/w/default/sessions/session-original"]')).toBeVisible();
    await expect(page.getByRole("button", { name: t("Optional: connect your app"), exact: true })).toBeVisible();
    expect(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth)).toBe(true);
    await page.screenshot({ path: test.info().outputPath(`first-result-${locale}.png`), fullPage: true });
    expect(state.writes).toEqual([]);
  });
}
