import { responseBody } from "../support/ui-locators.mjs";
// Build an API-compatibility Agent from an unsaved draft, run one real contract
// review, and only then publish the exact Agent snapshot.
import { closeAgentDrawers, openAgentConfiguration, openAgentDisclosure, openAgentExecutionDetails, openAgentReview, openAgentRunDialog } from "../../e2e/agent-editor-journey.ts";
import { LIVE_MODEL_ID, LIVE_MODEL_LABEL, LIVE_MODEL_PROVIDER, configureLiveModel } from "../support/models.mjs";
import { BACKEND, requireJson, requireOk } from "../support/control-plane.mjs";

const RUN = Date.now();
const AGENT_ID = `api-compatibility-${String(RUN).slice(-4)}`;
const MODEL_ID = LIVE_MODEL_ID;
const FIELD_ONLY_SYSTEM =
  "Only review response field removals. Ignore enum changes in this draft: do not list or assess any status values. " +
  "Return one short paragraph naming removed fields, client impact, and proposed field migration. Use only the supplied facts. Do not call tools or approve release.";
const SYSTEM =
  "Review only the supplied API change. Use five short paragraphs: Compatibility, Breaking changes, Client impact, Migration actions, Publish decision. Keep each label and its content in the same paragraph; separate paragraphs with one blank line. No separate headings or lists. " +
  "Name removed fields and old/new enum values exactly. Migration actions needs two separately named proposals: retain the removed field through deprecation or version its removal; update client enum handlers with an explicit old-to-new mapping. " +
  "Mark remedies as proposed, never completed. Do not invent replacement fields or approval. No tools, delegation, added facts or preamble. Stay under 100 words. In each Migration actions proposal, repeat the affected field name literally from the supplied input.";
const FIRST_TASK = "API change set: GET /v1/tasks/{id} removes result_url; status changes from pending, running, completed to queued, running, succeeded, failed; no compatibility alias or migration note is provided. Assess whether this contract is safe to publish.";

// The same real-model finding is checked in AI SDK Preview, AG-UI's follow-up,
// and the exact published-version test. Accept equivalent unsafe decisions,
// but never let the heading "Breaking changes" alone certify the decision.
export const UNSAFE_COMPATIBILITY_PATTERN = /(?<!\bnot\s)\bincompatible\b|\b(?:not\s+backward\s+compatible|not\s+safe|unsafe\s+to\s+publish|do\s+not\s+publish)\b|Compatibility\s*:\s*BREAKING|不可发布|不应发布/i;

/** Bounded to this fixed contract: a generic failure is not an enum finding. */
export function mentionsStatusValues(text) {
  const value = "(?:pending|running|completed|queued|succeeded|failed)";
  const literal = new RegExp("[`\\\"']" + value + "[`\\\"']", "i");
  const sequence = new RegExp("\\b" + value + "\\b\\s*(?:,|/|→|->|=>|\\bto\\b|\\bbecomes?\\b)\\s*\\b" + value + "\\b", "i");
  return literal.test(text) || sequence.test(text) || text.split(/[.!?;\n]/).some(clause =>
    /\b(?:status|enums?)\b/i.test(clause) && new RegExp("\\b" + value + "\\b", "i").test(clause));
}

/** This story's two input changes need two actionable, named remedies. */
export function hasSeparateMigrationActions(text) {
  const section = text.match(/Migration actions?\b\s*:?\s*([\s\S]*?)(?=Publish decision|$)/i)?.[1] ?? "";
  // One action vocabulary for both changes; visible clauses, rather than word
  // order or a 100-character window, bind a proposal to its named subject.
  const action = /\b(?:restore|retain|keep|reintroduce|deprecate|remove|update|handl(?:e|ing)|stop|cease|drop|discontinue|map(?:ping)?|accept(?:ing)?|migrat(?:e|ing)|preserve|expose|version|support|validate|test|move|switch)\b/i;
  const clauses = section.split(/[.;\n]/);
  const hasAction = (subject) => clauses.some((clause) => subject.test(clause) && action.test(clause));
  // A real review names the field before a semicolon and tells clients to
  // stop requiring "it" immediately afterwards. Bind only that adjacent
  // explicit client action; a notice alone or detached generic advice fails.
  const removedFieldAction = hasAction(/\bresult_url\b/i) || clauses.some((clause, index) =>
    /\bresult_url\b/i.test(clause)
      && /\bclients?\s+(?:must|should|need to)\s+(?:stop|cease)\s+(?:requiring|consuming|reading)\s+(?:it|that field)\b/i.test(clauses[index + 1] ?? "")
      && !/\b(?:status|enums?|pending|completed|queued|succeeded|failed)\b/i.test(clauses[index + 1] ?? ""));
  // A positive migration verb plus a literal value conversion is concrete.
  // Translating prose or merely reporting absent mappings supplies no remedy.
  const enumConversion = /\b(?<!\bnot\s)(?:translat(?:e(?:s|d)?|ing)|publish(?:ing)?)\b[^.;\n]*\b(?:pending|completed|queued|succeeded|failed)[`"']?\s*(?:→|->|=>|\bto\b|\binto\b)\s*[`"']?(?:pending|completed|queued|succeeded|failed)\b/i;
  return removedFieldAction
    && (hasAction(/\b(?:status|enums?|pending|completed|queued|succeeded|failed)\b/i)
      || clauses.some(clause => enumConversion.test(clause)));
}

async function assertCompatibilityFinding(answer, expect, timeout = 5_000) {
  // Markdown headings are separate visible blocks. textContent concatenates
  // "Compatibility" + "Not backward compatible", losing the word boundary.
  await expect(answer).toContainText(UNSAFE_COMPATIBILITY_PATTERN, { timeout, useInnerText: true });
  await expect(answer).toContainText(/result_url/i);
  await expect(answer).toContainText(/status|enum|pending|completed/i);
  for (const value of ["pending", "completed", "queued", "succeeded", "failed"]) {
    await expect(answer).toContainText(new RegExp(`\\b${value}\\b`, "i"));
  }
  expect(hasSeparateMigrationActions(await answer.innerText()), "separate proposed migration work for each supplied breaking change").toBe(true);
}

export const story = {
  next_step: "Try the reviewer on an API change from your project.",
  job: "Build and correct an API compatibility reviewer",
  stakes: "A removed response field and renamed status values can break existing clients if a reusable reviewer overlooks either contract change.",
  handoff: "The result is a reviewed Agent revision and a compatibility brief that names both client breaks and the migration work required before the API change ships.",
  promise: "Build and test an API compatibility reviewer entirely in the Console before publishing it.",
  effect: "A field-only draft misses the enum change; correcting its instructions invalidates the old preview, and a fresh test qualifies the complete reviewer before publication.",
  aha: "The published reviewer catches both client breaks before the API change ships.",
  loyalty: "The reviewer can improve in Preview, while only the examined version becomes reusable.",
  satisfaction: "The first run produces an actionable compatibility decision after the configuration is complete.",
  advocacy: "A contract diff becomes a migration brief that another developer can verify.",
};

export async function prepare({ page }) {
  await configureLiveModel(page);
}

export async function run({ page, goto, say, clearCaption, intro, checkpoint, runtimeCheckpoint, aha, expect, click, type, wait, beat }) {
  await goto("/w/default/agents/new?view=design");
  await intro(
    "Build an Agent to catch breaking API changes before release.",
    "Test a removed field and renamed statuses; fix a missed check before publishing.",
  );
  await say("Fixed contract data. Preview, response, events, and publication are live.", 3600);
  await openAgentConfiguration(page, "instructions", undefined, click);

  await expect(page.getByPlaceholder("coding-agent")).toBeVisible();
  await type(page.getByPlaceholder("coding-agent"), AGENT_ID);
  await type(page.getByPlaceholder("Coding Assistant"), "API compatibility reviewer");
  const systemInstructions = page.getByLabel(/System instructions|系统指令/);
  await click(systemInstructions);
  await type(systemInstructions, FIELD_ONLY_SYSTEM, { sequentialLimit: 1024, delay: 12 });
  await beat(
    "This first draft checks removed fields. Our task also needs status review.",
    systemInstructions,
    2600,
  );
  await openAgentConfiguration(page, "model", undefined, click);
  await click(page.getByRole("button", { name: "Manage models", exact: true }));
  await click(page.getByRole("button", { name: MODEL_ID, exact: true }));
  const modelDetail = page.getByRole("dialog", { name: MODEL_ID, exact: true });
  const dialect = LIVE_MODEL_PROVIDER === "vertex" ? "vertex_gemini" : "open_ai_chat";
  await click(modelDetail.getByRole("radio", { name: new RegExp(`${LIVE_MODEL_LABEL}.*Native Awaken.*${dialect}`) }));
  await beat("Choose the model and access source here, then continue this same Agent draft.", modelDetail, 3200);
  await click(modelDetail.getByRole("button", { name: "Use in Agent", exact: true }));
  await openAgentConfiguration(page, "model", undefined, click);
  const selectedModel = JSON.parse(await page.getByLabel("Model", { exact: true }).inputValue());
  await say("Model, reasoning, speed, and limits belong to this Agent revision.", 3000);
  await openAgentDisclosure(page, "Model execution policy", click);
  await page.getByLabel(/Reasoning effort|推理强度/).selectOption("medium");
  await page.getByLabel(/Inference speed|推理速度/).selectOption("standard");
  await click(page.getByText(/Advanced step limit|高级步数上限/, { exact: true }));
  await type(page.getByLabel(/Awaken step limit|Awaken 步数上限/), "10");
  await click(page.getByRole("button", { name: /Keep last N|保留最近 N 条/ }));
  await type(page.getByLabel(/Messages kept|保留消息数/), "18");

  await openAgentConfiguration(page, "tools", undefined, click);
  await expect(page.locator(".agent-tool-catalog input:checked")).toHaveCount(0);
  await beat(
    "This text-only reviewer grants no tools or protected actions.",
    page.getByText(/Executable tools|可执行工具/, { exact: true }),
    2800,
  );
  await openAgentConfiguration(page, "integrations", undefined, click);
  await beat(
    "Skills, MCP, and credential sources are reviewable here.",
    page.getByRole("heading", { name: /MCP integrations|MCP 集成/, exact: true }),
    2800,
  );

  await openAgentConfiguration(page, "orchestration", undefined, click);
  const recursiveAgent = page.getByLabel(/Built-in auxiliary Agent|内置辅助 Agent/);
  if (await recursiveAgent.isChecked()) await click(recursiveAgent);
  await expect(recursiveAgent).not.toBeChecked();
  await say("This contract review stays with one Agent. Delegation is off.", 2600);
  await openAgentConfiguration(page, "model", undefined, click);
  await openAgentDisclosure(page, "Context compaction strategy", click);
  const compactionSwitch = page.getByRole("switch", { name: /Configure|配置/ });
  if (!(await compactionSwitch.isChecked())) await click(compactionSwitch);
  await type(page.getByLabel(/Trigger window \(tokens\)|触发窗口（token）/), "32000");
  await type(page.getByLabel(/Recent messages kept verbatim|原文保留的最近消息/), "8");
  await beat(
    "Long work keeps recent messages exact and summarizes older context.",
    page.getByRole("heading", { name: /Context compaction strategy|上下文压缩策略/, exact: true }),
    2800,
  );
  await openAgentReview(page, undefined, click);
  await beat(
    "The release diff shows exactly what new Sessions will inherit.",
    page.getByRole("heading", { name: /Agent configuration changes|Agent 配置差异/, exact: true }),
    2600,
  );

  await openAgentConfiguration(page, "instructions", undefined, click);

  await checkpoint("the compatibility reviewer remains an unsaved draft before Preview", async () => {
    await expect(page.getByText(/^unsaved$|^未保存$/)).toBeVisible();
    const config = await page.request.get(`${BACKEND}/v1/config/agents/${AGENT_ID}`);
    expect(config.status()).toBe(404);
  });

  await say("Run the draft before anyone can start a Session from it.", 2400);
  await openAgentRunDialog(page, undefined, click);
  await beat(
    "Preview uses an isolated snapshot. The published Agent remains unchanged.",
    page.getByText(/isolated, temporary snapshot|隔离的临时快照/),
    2600,
  );
  const previewRequest = page.waitForRequest(
    (request) => request.method() === "POST" && /\/config\/agent-previews\/preview-/.test(new URL(request.url()).pathname),
    { timeout: 60_000 },
  );
  await click(page.getByRole("button", { name: /Start preview|开始预览/ }));
  const previewDraft = (await previewRequest).postDataJSON();
  expect(previewDraft.config.max_steps).toBe(10);
  expect(previewDraft.config.multiagent ?? null).toBeNull();
  expect(previewDraft.config.inference).toEqual({ effort: "medium", speed: "standard" });
  expect(previewDraft.config.context_policy).toEqual({ kind: "keep_last", keep_last: 18 });
  expect(previewDraft.config.compaction).toEqual({ window: 32000, keep_recent: 8 });
  await checkpoint("an isolated Preview starts without saving the Agent", async () => {
    await expect(page.locator(".agent-preview-chat__identity").getByText("AI SDK", { exact: true })).toBeVisible();
    await expect(page.getByText(/Test the behavior you just configured|测试刚刚配置的行为/)).toBeVisible();
    const config = await page.request.get(`${BACKEND}/v1/config/agents/${AGENT_ID}`);
    expect(config.status()).toBe(404);
  });
  const ask = page.getByLabel(/^Message to agent$|^给 Agent 的消息$/);
  await type(ask, FIRST_TASK, { delay: 3 });
  // Protocol Preview owns a visible conversation panel per transport. Scope the
  // result to the active AI SDK panel so hidden AG-UI history and other editor
  // surfaces cannot satisfy this runtime proof.
  const answer = page.locator('.agent-preview-conversation:not([hidden]) [data-role="assistant"]').last();
  // Repair-loop decision table: R1 field-only instructions + the complete fixed
  // input -> visible field finding, enum values unreviewed, no saved Agent;
  // R2 edit the same instructions -> retain the old history, mark it stale;
  // R3 explicit New preview -> capture the changed snapshot and resubmit the
  // identical input; only this fresh result may qualify the repaired draft.
  // R4 corrected AI SDK/AG-UI/published requests -> painted partial text before
  // completion, then the complete semantic result. The observer starts before
  // Enter; buffered-only AG-UI rendering must fail this same runtime guard.
  // The deliberately short, incomplete baseline is a semantic contrast, not
  // a streaming feature claim; a genuinely fast answer keeps its real speed.
  await runtimeCheckpoint("the field-only draft leaves the status changes unreviewed", async () => {
    await ask.press("Enter");
    await expect(answer).toBeVisible({ timeout: 300_000 });
    await expect(page.getByRole("log", { name: /^Preview conversation$|^预览对话$/ })).toHaveAttribute("aria-busy", "false", { timeout: 300_000 });
    await expect(answer).toContainText(/result_url/i);
    expect(mentionsStatusValues(await responseBody(answer).innerText()), "the incomplete baseline must not review the changed status values").toBe(false);
    expect(previewDraft.config.system).toBe(FIELD_ONLY_SYSTEM);
  });
  await beat("The first result covers the field, but leaves the status change unreviewed.", answer, 3200);
  await openAgentConfiguration(page, "instructions", undefined, click);
  await type(systemInstructions, SYSTEM, { sequentialLimit: 1024, delay: 12 });
  await beat("Correct the review scope in these same System instructions.", systemInstructions, 2600);
  await openAgentRunDialog(page, undefined, click);
  await checkpoint("the edited draft retains its old history and marks that result stale", async () => {
    await expect(page.getByText(/The draft changed after this preview started\.|草稿在本次预览开始后发生了变化/)).toBeVisible();
    await expect(page.locator('.agent-preview-conversation:not([hidden])').getByText(FIRST_TASK, { exact: true })).toBeVisible();
    await expect(answer).toContainText(/result_url/i);
  });
  await say("This result is stale. Start a new preview for these edits.", 2800);
  const correctedPreview = page.waitForRequest(
    (request) => request.method() === "POST" && /\/config\/agent-previews\/preview-/.test(new URL(request.url()).pathname),
    { timeout: 60_000 },
  );
  await click(page.getByRole("button", { name: /New preview|新预览/, exact: true }));
  expect((await correctedPreview).postDataJSON().config.system).toBe(SYSTEM);
  await expect(page.getByText(/The draft changed after this preview started\.|草稿在本次预览开始后发生了变化/)).toHaveCount(0);
  await type(ask, FIRST_TASK, { delay: 3 });
  await say("Use the identical contract input to verify the corrected scope.", 2600);
  await runtimeCheckpoint("the real model identifies both client-breaking contract changes", async () => {
    await ask.press("Enter");
    await expect(answer).toBeVisible({ timeout: 300_000 });
    // The answer may arrive before the AI SDK transport's terminal frame. Do not
    // present a partial response as complete; wait for the stream to settle.
    await expect(page.getByRole("log", { name: /^Preview conversation$|^预览对话$/ })).toHaveAttribute("aria-busy", "false", { timeout: 300_000 });
    await expect(answer).toContainText(/Compatibility/i, { timeout: 300_000 });
    await expect(answer).toContainText(/Breaking changes/i);
    await assertCompatibilityFinding(answer, expect, 300_000);
    await expect(answer).toContainText(/not safe|do not publish|unsafe to publish|不可发布|不应发布/i);
  }, { requireStreaming: true });
  const removedField = responseBody(answer).locator("p,li").filter({ hasText: /result_url/ }).first();
  const changedStatuses = responseBody(answer).locator("p,li").filter({ hasText: /status|enum/i })
    .filter({ hasText: /pending|completed|queued|succeeded/ }).first();
  await checkpoint("the corrected Preview visibly explains both affected fields", async () => {
    await removedField.scrollIntoViewIfNeeded();
    await expect(removedField).toBeInViewport({ ratio: 0.99 });
  });
  await beat("The corrected review catches the removed result_url field.", removedField, 4000);
  await changedStatuses.scrollIntoViewIfNeeded();
  await expect(changedStatuses).toBeInViewport({ ratio: 0.99 });
  await beat("It also reviews the changed status values.", changedStatuses, 4000);

  await say("Now inspect the same Session through AG-UI.", 2200);
  await click(page.getByRole("button", { name: "AG-UI", exact: true }));
  const activeProtocolPreview = page.locator('.agent-preview-conversation:not([hidden])');
  const agUiComposer = page.getByLabel(/Message to agent over AG-UI|通过 AG-UI 给 Agent 的消息/);
  await checkpoint("AG-UI opens the same Preview history and its API key guide", async () => {
    await expect(agUiComposer).toBeVisible({ timeout: 60_000 });
    await expect(activeProtocolPreview.getByText(FIRST_TASK, { exact: true })).toBeVisible();
    await expect(activeProtocolPreview.locator('[data-role="assistant"]').first()).toContainText(/result_url/i);
    await expect(activeProtocolPreview.locator('[data-role="assistant"]').first()).toContainText(/status|pending|completed/i);
    await expect(page.getByRole("link", { name: /Connection and API key guide|连接与 API Key 指南/ }))
      .toHaveAttribute("href", /\/w\/default\/protocols(?:\?[^#]*)?#protocol-ag-ui$/);
  });
  const agUiAnswers = activeProtocolPreview.locator('[data-role="assistant"]');
  const priorAssistantCount = await agUiAnswers.count();
  await type(
    agUiComposer,
    "Using only the earlier result, restate the compatibility decision using the same five headings. Give one migration action specifically for the removed result_url field and a separate action for the renamed status enum values. Name the affected fields and values; generic alias or documentation advice alone is not actionable.",
    { delay: 3 },
  );
  // The shared history already contains the AI SDK answer. Wait for AG-UI to
  // append a new answer instead of letting `.last()` match that older result
  // while the second run is still in flight.
  const agUiAnswer = agUiAnswers.nth(priorAssistantCount);
  await runtimeCheckpoint("AG-UI preserves the decision and exposes its real lifecycle events", async () => {
    await agUiComposer.press("Enter");
    await expect(agUiAnswers).toHaveCount(priorAssistantCount + 1, { timeout: 300_000 });
    await expect(activeProtocolPreview.getByRole("log", { name: /AG-UI preview conversation|AG-UI 预览对话/ })).toHaveAttribute("aria-busy", "false", { timeout: 300_000 });
    await assertCompatibilityFinding(agUiAnswer, expect);
    await expect(agUiAnswer).toContainText(/result_url|alias|mapping|migration note|映射|兼容别名|迁移说明/i);
    await expect(agUiAnswer).toContainText(/status|enum|new values|update clients|状态|枚举|更新客户端/i);
    await openAgentExecutionDetails(page, undefined, click);
    await expect(page.locator(".agent-preview-event code").filter({ hasText: /^RUN_STARTED$/ })).toBeVisible({ timeout: 60_000 });
    await expect(page.locator(".agent-preview-event code").filter({ hasText: /^RUN_FINISHED$/ })).toBeVisible({ timeout: 60_000 });
  }, { requireStreaming: true });
  await beat(
    "One Preview Session holds the result; AG-UI exposes its lifecycle.",
    page.locator(".agent-preview-events"),
    3200,
  );
  await openAgentConfiguration(page, "instructions", undefined, click);
  await checkpoint("returning from Test preserves the exact unsaved Agent draft", async () => {
    await expect(page.getByLabel(/System instructions|系统指令/)).toHaveValue(SYSTEM);
    const config = await page.request.get(`${BACKEND}/v1/config/agents/${AGENT_ID}`);
    expect(config.status()).toBe(404);
  });

  await say("Publish the reviewed draft as an immutable revision for new Sessions.", 2600);
  await closeAgentDrawers(page, undefined, click);
  await click(page.locator(".agent-editor-header").getByRole("button", { name: /^Publish$|^发布$/ }));
  const publishModal = page.getByRole("dialog", { name: /Publish changes|发布改动/ });
  let savedConfig;
  await checkpoint("the confirmation shows the exact reviewed Agent version", async () => {
    await expect(publishModal.getByText(/No auxiliary Agents are included\.|未包含辅助 Agent。/, { exact: true })).toBeVisible();
    await expect(publishModal.getByText(/built-in auxiliary · inherited|内置辅助.*继承/)).toHaveCount(0);
    await expect(publishModal.getByText(/The draft passed all checks|草稿已通过所有检查/)).toBeVisible();
    await expect(publishModal.getByText(/Version used by new Sessions|新 Session 使用的版本/)).toBeVisible();
    savedConfig = await requireJson(await page.request.get(`${BACKEND}/v1/config/agents/${AGENT_ID}`), "Preview Agent readback");
    expect(savedConfig.model).toEqual(selectedModel);
    expect(savedConfig.inference).toEqual({ effort: "medium", speed: "standard" });
    expect(savedConfig.context_policy).toEqual({ kind: "keep_last", keep_last: 18 });
    expect(savedConfig.compaction).toEqual({ window: 32000, keep_recent: 8 });
    expect(savedConfig.multiagent ?? null).toBeNull();
  });

  const isPublishRequest = (request) =>
    new URL(request.url()).pathname.endsWith(`/config/agents/${AGENT_ID}/publish`) &&
    request.method() === "POST";
  const publishRequest = page.waitForRequest(isPublishRequest, { timeout: 60_000 });
  const publishResponse = page.waitForResponse(
    (response) => isPublishRequest(response.request()),
    { timeout: 60_000 },
  );
  await click(publishModal.getByRole("button", { name: /Publish|发布/, exact: true }));
  await publishRequest;
  const publishedHttp = await publishResponse;
  expect(publishedHttp.ok()).toBeTruthy();
  const published = await publishedHttp.json();

  await checkpoint("the publication freezes the exact reviewed Agent revision", async () => {
    const publicationResponse = await page.request.get(
      `${BACKEND}/v1/config/publications/${published.fingerprint}`,
    );
    await requireOk(publicationResponse, "Preview publication readback");
    const publication = await publicationResponse.json();
    expect(publication.source_revision).toBe(savedConfig.generation);
    await expect(page.getByText(new RegExp(published.fingerprint.slice(0, 12)))).toBeVisible();
    await expect(page.getByText(/^unsaved$|^未保存$/)).toHaveCount(0);
  });

  await say("Test this exact publication. The draft stays separate.", 3000);
  const tests = await openAgentRunDialog(page, undefined, click);
  await click(tests.getByRole("group", { name: /Agent test targets|Agent 测试目标/ }).getByRole("button", { name: /Published version|已发布版本/, exact: true }));
  const publishedTest = tests.getByRole("region", { name: /Published version|已发布版本/, exact: true });
  await tests.getByRole("combobox", { name: /Published version|已发布版本/, exact: true }).selectOption(String(savedConfig.generation));
  const testedSessionResponse = page.waitForResponse((response) => response.request().method() === "POST"
    && new URL(response.url()).pathname.endsWith("/sessions"), { timeout: 60_000 });
  await click(publishedTest.getByRole("button", { name: /Start published test|启动已发布版本测试/, exact: true }));
  const testedSession = await requireJson(await testedSessionResponse, "Published test Session receipt");
  await checkpoint("the published test starts the exact immutable version without saving another draft", async () => {
    expect(testedSession.agent.id).toBe(AGENT_ID);
    expect(testedSession.agent.version).toBe(savedConfig.generation);
    expect(testedSession.agent.system).toBe(SYSTEM);
    await expect(publishedTest.getByRole("log", { name: /Published test conversation|已发布版本测试对话/ })).toBeVisible();
    const currentDraft = await requireJson(await page.request.get(`${BACKEND}/v1/config/agents/${AGENT_ID}`), "Published test draft readback");
    expect(currentDraft.generation).toBe(savedConfig.generation);
    expect(currentDraft.system).toBe(SYSTEM);
  });
  const publishedComposer = publishedTest.getByLabel(/^Message to agent$|^给 Agent 的消息$/);
  await type(publishedComposer, FIRST_TASK, { delay: 3 });
  const publishedAnswer = publishedTest.locator('.agent-preview-conversation:not([hidden]) [data-role="assistant"]').last();
  await runtimeCheckpoint("the reusable publication completes the same real compatibility task", async () => {
    await publishedComposer.press("Enter");
    await expect(publishedAnswer).toBeVisible({ timeout: 300_000 });
    await expect(publishedTest.getByRole("log", { name: /Published test conversation|已发布版本测试对话/ })).toHaveAttribute("aria-busy", "false", { timeout: 300_000 });
    await expect(publishedAnswer).toContainText(/Compatibility/i);
    await assertCompatibilityFinding(publishedAnswer, expect);
    await expect(publishedAnswer).toContainText(/not safe|do not publish|unsafe to publish|不可发布|不应发布/i);
  }, { requireStreaming: true });
  await goto(`/w/default/sessions/${testedSession.id}`);
  const completeFinding = responseBody(page.locator('[data-role="assistant"]').last());
  await checkpoint("the complete compatibility finding fits the full Session result view", async () => {
    await expect(completeFinding).toBeVisible({ timeout: 15_000 });
    await assertCompatibilityFinding(completeFinding, expect);
    await completeFinding.scrollIntoViewIfNeeded();
    await expect(completeFinding).toBeInViewport({ ratio: 0.99 });
  });
  await beat("Both client breaks and their migration actions are here.", completeFinding, 6500);
  await clearCaption();
  await aha(story.aha, 4200);
  await wait(900);
  await clearCaption();
}
