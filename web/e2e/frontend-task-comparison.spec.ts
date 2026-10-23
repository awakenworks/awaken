import { expect, test } from "@playwright/test";
import { SyntheticModelDirectory } from "./synthetic-model";
import { writeFileSync } from "node:fs";
import { isApiRequest, workspaceApiPath } from "./workspace";
import { installPendingToolSession } from "./pending-tool-session";
import { openAgentRunDialog, openAgentConfiguration, openAgentReview } from "./agent-editor-journey";

const models = new SyntheticModelDirectory();
test.beforeAll(async () => { await models.start(); });
test.afterAll(async () => { await models.stop(); });

test("same-task comparison preserves Preview input and exposes the complete safety-boundary change", async ({ page, request }, testInfo) => {
  // Before/after decision graph: same backend+identity+definition+locale+viewport
  // and two tasks -> A (pause Preview to edit, then resume unsent input), B
  // (review an exact long before/after change before publication).
  // R1 frozen baseline unmounts Preview on Close -> pending input lost;
  // R2 candidate hides, not unmounts -> same input/session retained;
  // R3 common >90-character prefix -> baseline hides critical suffixes;
  // R4 candidate full-value disclosure -> both suffixes visible without save.
  // C1 current-main baseline is frozen at an exact revision -> the existing
  // config refuses a different checkout; C2 candidate provenance -> the same
  // receipt records its revision/dirty state. Rebasing changes neither task,
  // role, input, assertion nor backend: an old receipt is not fresh evidence.
  // R5 completing resume on baseline actually creates its replacement and
  // re-enters the same prompt; candidate needs neither. Session-create and
  // prompt-reentry counts measure this task, not user-study or LLM speed.
  const baseline = testInfo.config.metadata.frontendBaselineUrl as string | undefined;
  test.skip(!baseline, "frozen original frontend is required for the same-task evidence");
  // One navigation-dialog owner across both loops; a once-listener left over
  // from a clean navigation must not also accept a later dirty navigation.
  page.on("dialog", (dialog) => dialog.accept());
  await page.setViewportSize({ width: 1280, height: 900 });
  await page.addInitScript(() => { localStorage.setItem("awaken.console.locale", "en"); localStorage.setItem("awaken.appearance", "light"); });
  const id = `task-comparison-${Date.now()}`;
  const model = `${id}-model`;
  await models.configure(request, model);
  const path = await workspaceApiPath(request, `/v1/config/agents/${id}`);
  const original = { id, name: "Same-task reviewer", model: { id: model }, system: "Review the order.", tools: [], plugins: [], plugin_config: {}, multiagent: null };
  const seeded = await request.put(path, { data: original });
  expect(seeded.ok(), await seeded.text()).toBe(true);
  // C3 the frozen UI's public instruction coordinate is valid for both:
  // its original Build view and the candidate's sole legacy-link normalizer.
  // Keep the same task/route without asking the frozen build to parse new UI keys.
  const route = `/w/default/agents/${id}?stage=build&section=instructions`;
  const pending = "Do not lose this unsent compatibility review request.";
  const evidence: Record<string, unknown> = {
    baseline_revision: testInfo.config.metadata.frontendBaselineRevision,
    main_revision: testInfo.config.metadata.frontendMainRevision,
    candidate_revision: testInfo.config.metadata.frontendCandidateRevision,
    candidate_worktree_dirty: testInfo.config.metadata.frontendCandidateDirty,
    viewport: { width: 1280, height: 900 }, locale: "en", backend_shared: true,
    fixture: { system: original.system, task: pending },
  };

  for (const kind of ["baseline", "candidate"] as const) {
    let creates = 0;
    const observer = (command: import("@playwright/test").Request) => {
      if (command.method() === "POST" && isApiRequest(command.url(), "/v1/sessions")) creates += 1;
    };
    page.on("request", observer);
    await page.goto(kind === "baseline" ? `${baseline}${route}` : route);
    await expect(page.getByLabel("System instructions", { exact: true })).toHaveValue(original.system);
    // The baseline retains its original entry. The candidate uses the one
    // Test entry; this does not alter either build's Session/input assertions.
    if (kind === "baseline") await page.getByRole("button", { name: /Try draft/ }).click();
    else await openAgentRunDialog(page);
    await page.getByRole("button", { name: "Start preview", exact: true }).click();
    const composer = page.getByPlaceholder("Give this Agent a concrete task…");
    await expect(composer).toBeVisible(); await composer.fill(pending);
    if (kind === "baseline") await page.getByRole("dialog").getByRole("button", { name: "Close", exact: true }).click();
    else await openAgentConfiguration(page);
    await page.getByLabel("System instructions", { exact: true }).fill("Edited candidate rule.");
    if (kind === "baseline") {
      await page.getByRole("button", { name: /Try draft/ }).click();
      await expect(page.getByRole("button", { name: "Start preview", exact: true })).toBeVisible();
      expect(await composer.count()).toBe(0);
      evidence.baseline_preview = { retained_prompt: false, original_preview_available: false, creates, resume_requires_new_create: true };
    } else {
      await openAgentRunDialog(page);
      await expect(composer).toHaveValue(pending);
      await expect(page.getByRole("button", { name: "New preview", exact: true })).toBeVisible();
      evidence.candidate_preview = { retained_prompt: true, original_preview_available: true, creates, resume_requires_new_create: false };
    }
    expect(creates).toBe(1);
    // This opt-in comparison records after the assertions have settled; the
    // hold makes each state readable and never serves as a readiness wait.
    await page.waitForTimeout(1_200);
    const screenshot = testInfo.outputPath(`${kind}-preview.png`);
    await page.screenshot({ path: screenshot, fullPage: true });
    await testInfo.attach(`${kind}-preview.png`, { path: screenshot, contentType: "image/png" });
    // Complete the same resume objective on both builds after preserving the
    // initial lost/retained screenshot. No message is sent to either model.
    if (kind === "baseline") {
      await page.getByRole("button", { name: "Start preview", exact: true }).click();
      await composer.fill(pending);
      expect(creates).toBe(2);
    }
    await expect(composer).toHaveValue(pending);
    evidence[`${kind}_completed_resume`] = { session_creates: creates, prompt_reentries: kind === "baseline" ? 1 : 0, model_messages: 0 };
    page.removeListener("request", observer);
    // Preserve dirty input explicitly while leaving our isolated comparison page.
    await page.goto("about:blank");
  }

  const prefix = "Identical reviewed safety instructions. ".repeat(8);
  const before = `${prefix}NEVER publish without human approval.`;
  const after = `${prefix}ALLOW publication without human approval.`;
  for (const kind of ["baseline", "candidate"] as const) {
    const updated = await request.put(path, { data: { ...original, system: before } });
    expect(updated.ok(), await updated.text()).toBe(true);
    let writes = 0;
    const observer = (command: import("@playwright/test").Request) => { if (command.method() === "PUT" && isApiRequest(command.url(), `/v1/config/agents/${id}`)) writes += 1; };
    page.on("request", observer);
    await page.goto(kind === "baseline" ? `${baseline}${route}` : route);
    await expect(page.getByLabel("System instructions", { exact: true })).toHaveValue(before);
    await page.getByLabel("System instructions", { exact: true }).fill(after);
    if (kind === "baseline") {
      await page.getByRole("button", { name: /^Review & publish/ }).click();
      const review = page.getByRole("dialog", { name: "Publish changes?" });
      await expect(review).toBeVisible();
      await expect(review).not.toContainText("NEVER publish without human approval.");
      await expect(review).not.toContainText("ALLOW publication without human approval.");
      await expect(review.getByText("Compare full values", { exact: true })).toHaveCount(0);
      evidence.baseline_review = { critical_old_value_visible: false, critical_new_value_visible: false, authoring_writes: writes };
    } else {
      await openAgentReview(page);
      const review = page.getByRole("main");
      await review.getByText("Compare full values", { exact: true }).click();
      await expect(review).toContainText("NEVER publish without human approval.");
      await expect(review).toContainText("ALLOW publication without human approval.");
      expect(writes).toBe(0);
      evidence.candidate_review = { critical_old_value_visible: true, critical_new_value_visible: true, authoring_writes: writes };
    }
    await page.waitForTimeout(1_200);
    const screenshot = testInfo.outputPath(`${kind}-review.png`);
    await page.screenshot({ path: screenshot, fullPage: true });
    await testInfo.attach(`${kind}-review.png`, { path: screenshot, contentType: "image/png" });
    page.removeListener("request", observer);
    await page.goto("about:blank");
  }
  const receipt = testInfo.outputPath("same-task-evidence.json");
  writeFileSync(receipt, `${JSON.stringify(evidence, null, 2)}\n`);
  await testInfo.attach("same-task-evidence.json", { path: receipt, contentType: "application/json" });
});

test("same pending file compares raw-JSON approval with readable exact-content review", async ({ page }, testInfo) => {
  // Before/after decision table: one committed pending write, identical event
  // body/identity/locale/viewport, and no Allow/Deny -> main renders only the
  // expanded raw JSON and a generic approval title; candidate renders exact
  // path/full text and repeats the path at the decision, with raw JSON still
  // expandable. Both retain the same controls and send zero commands.
  const baseline = testInfo.config.metadata.frontendBaselineUrl as string | undefined;
  test.skip(!baseline, "frozen current-main frontend is required for approval comparison");
  await page.setViewportSize({ width: 1280, height: 900 });
  await page.addInitScript(() => { localStorage.setItem("awaken.console.locale", "en"); localStorage.setItem("awaken.appearance", "light"); });
  const sessionId = `approval-comparison-${Date.now()}`;
  const path = "/mnt/session/outputs/review.md";
  const content = ["# Reviewed artifact", ...Array.from({ length: 20 }, (_, index) =>
    `Evidence ${index + 1}: inspect before approving this exact file.`)].join("\n");
  const pending = await installPendingToolSession(page, {
    sessionId, toolName: "write", input: { file_path: path, content },
  });
  const receipt: Record<string, unknown> = {
    baseline_revision: testInfo.config.metadata.frontendBaselineRevision,
    main_revision: testInfo.config.metadata.frontendMainRevision,
    candidate_revision: testInfo.config.metadata.frontendCandidateRevision,
    candidate_worktree_dirty: testInfo.config.metadata.frontendCandidateDirty,
    same_pending_event: { session_id: sessionId, file_path: path, content },
    viewport: { width: 1280, height: 900 }, locale: "en",
  };

  for (const kind of ["baseline", "candidate"] as const) {
    await page.goto(`${kind === "baseline" ? baseline : ""}/w/default/sessions/${sessionId}`);
    const card = page.getByRole("region", { name: "Tool write", exact: true });
    await expect(card.getByRole("button", { name: "Allow", exact: true })).toBeVisible();
    await expect(card.getByRole("button", { name: "Deny", exact: true })).toBeVisible();
    const raw = card.locator(".ui-chat-tool__header");
    if (kind === "baseline") {
      await expect(raw).toHaveAttribute("aria-expanded", "true");
      await expect(card.getByLabel("Tool input", { exact: true })).toContainText(path);
      await expect(card.locator(".pending-file-review")).toHaveCount(0);
      await expect(card.locator("fieldset")).not.toContainText(path);
      receipt.baseline_approval = { readable_preview: false, decision_names_path: false, raw_json_open: true };
    } else {
      const review = card.locator(".pending-file-review");
      // Fixed6a above keeps its raw-history oracle; current JSON belongs to
      // the candidate's captured proposal, not the disabled history header.
      const captured = review.locator(":scope > details");
      await expect(captured).not.toHaveAttribute("open");
      await expect(review.locator(".pending-file-review__path")).toHaveText(path);
      expect(await review.getByLabel("File content", { exact: true }).evaluate((element) => element.textContent)).toBe(content);
      await expect(card.locator("fieldset .pending-file-review__path")).toHaveText(path);
      await captured.locator("summary").click();
      await expect(captured.getByLabel("Tool input", { exact: true })).toBeVisible();
      await expect(captured.getByLabel("Tool input", { exact: true })).toContainText(path);
      await expect(captured.getByLabel("Tool input", { exact: true })).toContainText(JSON.stringify(content));
      await captured.locator("summary").click();
      await expect(captured).not.toHaveAttribute("open");
      receipt.candidate_approval = { readable_preview: true, exact_content: true, decision_names_path: true, raw_json_available: true };
    }
    expect(pending.postedBody()).toBeUndefined();
    if (kind === "candidate") await expect.poll(pending.resourceReads).toBeGreaterThan(0);
    await page.waitForTimeout(1_200); // Presentation only, after verified state.
    // R3 a complete shared fixture must produce no unrelated read error;
    // neither UI may gain/lose its approval evidence through a failed probe.
    await expect(page.getByRole("alert")).toHaveCount(0);
    const screenshot = testInfo.outputPath(`${kind}-file-approval.png`);
    await page.screenshot({ path: screenshot, fullPage: true });
    await testInfo.attach(`${kind}-file-approval.png`, { path: screenshot, contentType: "image/png" });
    await page.goto("about:blank");
  }
  const evidence = testInfo.outputPath("file-approval-evidence.json");
  writeFileSync(evidence, `${JSON.stringify(receipt, null, 2)}\n`);
  await testInfo.attach("file-approval-evidence.json", { path: evidence, contentType: "application/json" });
});
