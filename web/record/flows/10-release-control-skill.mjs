import { responseBody } from "../support/ui-locators.mjs";
// One real-model Skill Journey serves the original proof and the public story.
import { closeAgentDrawers, openAgentConfiguration, openAgentRunDialog } from "../../e2e/agent-editor-journey.ts";
import { LIVE_MODEL_ID, configureLiveModel } from "../support/models.mjs";
import { customerCall, customerEmailProcedure, customerEmailTextMatches } from "../support/customer-follow-up.mjs";
import { MANAGED_HEADERS, SKILLS_HEADERS } from "../support/betas.mjs";
import { BACKEND, createOrReuseSkill, putAgent, requireJson, requireOk } from "../support/control-plane.mjs";

const RUN = Date.now();
const AGENT_ID = `customer-follow-up-writer-${RUN}`;
const SKILL_NAME = `customer-follow-up-${RUN}`;
const SKILL_TEXT = `---
name: ${SKILL_NAME}
description: Use when drafting customer follow-up emails from confirmed call notes.
---
# Customer follow-up

${customerEmailProcedure}`;
const TASK = customerCall.confirmedRequest;
let prepared;

export const story = {
  next_step: "Try a short customer brief using your team's writing Skill.",
  job: "Reuse the team's customer follow-up writing procedure",
  stakes: "Short requests must preserve confirmed dates, useful next actions and private internal notes.",
  handoff: "A reviewed Skill produces a short customer email draft for a person to inspect and send.",
  promise: "Save the team's writing procedure once and apply it to a short customer brief.",
  effect: "The published Agent reads its Skill and drafts the email with the agreed scope, dates and assets.",
  aha: "One short brief becomes a useful email using the team's procedure.",
  loyalty: "Reuse the writing procedure without pasting it into every request.",
  satisfaction: "The email is ready for human review; internal staffing stays private.",
  advocacy: "Inspect the bound procedure and compare the draft with its supplied facts.",
};

export async function prepare({ page }) {
  await configureLiveModel(page);
  const skill = await createOrReuseSkill(page, { headers: SKILLS_HEADERS, name: SKILL_NAME, text: SKILL_TEXT });
  await putAgent(page, AGENT_ID, {
    id: AGENT_ID, name: "Customer follow-up writer", model: { id: LIVE_MODEL_ID },
    system: "When a relevant Skill is listed in your context, read its SKILL.md with the read tool, then follow its instructions exactly. Do not call any other tool.",
    tools: [{ type: "agent_toolset_20260401",
      configs: [{ name: "read", enabled: true, permission_policy: { type: "always_allow" } }],
      default_config: { enabled: false, permission_policy: { type: "always_ask" } },
    }], mcp_servers: [], skills: [], plugins: [],
    plugin_config: {}, context_policy: { kind: "keep_all" }, max_steps: 4,
  });
  prepared = { skill };
}

export async function run({ page, goto, intro, say, clearCaption, checkpoint, runtimeCheckpoint, aha, expect, click, type, wait, beat }) {
  if (!prepared) throw new Error("Skill story preparation did not create its owned Skill and Agent");
  const { skill } = prepared;
  await goto(`/w/default/agents/${AGENT_ID}`);
  await intro(
    "Reuse your team's customer follow-up procedure for the next email.",
    "Attach the writing procedure, then draft an email from sample notes.",
  );
  await say("Controlled test data; the Skill read and model response are live.", 3400);
  await openAgentConfiguration(page, "integrations", undefined, click);
  await click(page.getByRole("button", { name: /\+?\s*Skill$/ }));
  await page.getByLabel("Skill", { exact: true }).selectOption(skill.id);

  let savedConfig;
  await checkpoint("the Draft carries the delivered Skill binding", async () => {
    await expect(page.getByLabel("Skill", { exact: true })).toHaveValue(skill.id);
  });
  await beat("One Skill keeps the team's email-writing procedure.", page.getByLabel("Skill", { exact: true }), 3000);
  await closeAgentDrawers(page, undefined, click);
  await click(page.locator(".agent-editor-header").getByRole("button", { name: /^Publish$|^发布$/ }));
  const review = page.getByRole("dialog", { name: /Publish changes|发布改动/ });
  savedConfig = await requireJson(await page.request.get(`${BACKEND}/v1/config/agents/${AGENT_ID}`), "Skill Agent readback");
  expect(savedConfig.skills).toEqual([{ type: "custom", skill_id: skill.id, version: "latest" }]);

  await checkpoint("the final human review names the exact bound Skill", async () => {
    await expect(review.getByRole("region", { name: /Skill bindings|Skill 绑定/ })).toContainText(skill.id);
    await expect(review.getByText(/Version used by new Sessions|新 Session 使用的版本/)).toBeVisible();
  });
  await beat("Review the exact Skill binding before making it reusable.", review, 3000);
  const isPublishRequest = (request) => request.method() === "POST"
    && new URL(request.url()).pathname.endsWith(`/config/agents/${AGENT_ID}/publish`);
  const publicationResponse = page.waitForResponse((response) => isPublishRequest(response.request()), { timeout: 60_000 });
  await click(review.getByRole("button", { name: /Publish|发布/, exact: true }));
  const published = await requireJson(await publicationResponse, "Skill publication");
  await checkpoint("the published snapshot retains the reviewed Skill selector", async () => {
    const publication = await requireJson(await page.request.get(`${BACKEND}/v1/config/publications/${published.fingerprint}`), "Skill publication readback");
    expect(publication.source_revision).toBe(savedConfig.generation);
    expect(publication.snapshot.resolved_spec.plugin_config.agent.skills)
      .toEqual([{ type: "custom", skill_id: skill.id, version: "latest" }]);
  });

  await say("Use a short customer brief to test the published procedure.", 3200);
  const tests = await openAgentRunDialog(page, undefined, click);
  await click(tests.getByRole("group", { name: /Agent test targets|Agent 测试目标/ }).getByRole("button", { name: /Published version|已发布版本/, exact: true }));
  const publishedTest = tests.getByRole("region", { name: /Published version|已发布版本/, exact: true });
  await tests.getByRole("combobox", { name: /Published version|已发布版本/, exact: true }).selectOption(String(savedConfig.generation));
  const sessionResponse = page.waitForResponse((response) =>
    new URL(response.url()).pathname.endsWith("/sessions") && response.request().method() === "POST",
  );
  await click(publishedTest.getByRole("button", { name: /Start published test|启动已发布版本测试/, exact: true }));
  const session = await requireJson(await sessionResponse, "Skill published Session create");
  expect(session.agent.id).toBe(AGENT_ID);
  expect(session.agent.version).toBe(savedConfig.generation);
  const composer = publishedTest.getByLabel(/^Message to agent$|^给 Agent 的消息$/);
  await type(composer, TASK, { sequentialLimit: 240, delay: 24 });
  await composer.press("Enter");
  const answer = publishedTest.locator('.agent-preview-conversation:not([hidden]) [data-role="assistant"]').last();
  await runtimeCheckpoint("the real Agent reads the Skill and drafts the customer email", async () => {
    await expect(answer).toBeVisible({ timeout: 300_000 });
    await expect(publishedTest.getByRole("log", { name: /Published test conversation|已发布版本测试对话/ })).toHaveAttribute("aria-busy", "false", { timeout: 300_000 });
    expect(customerEmailTextMatches(await answer.innerText())).toBe(true);
    const response = await page.request.get(`${BACKEND}/v1/sessions/${session.id}/events`, { headers: MANAGED_HEADERS });
    await requireOk(response, "Skill Session events readback");
    const events = (await response.json()).data;
    const read = events.find((event) => event.type === "agent.tool_use" && event.name === "read"
      && /SKILL\.md/.test(JSON.stringify(event.input ?? {})));
    expect(read).toBeTruthy();
    expect(events.some((event) => event.type === "agent.tool_result" && event.tool_use_id === read.id && event.is_error !== true)).toBe(true);
    expect(events.some((event) => event.type === "agent.tool_use" && event.name === "write")).toBe(false);
  });
  await goto(`/w/default/sessions/${session.id}`);
  const completeEmail = responseBody(page.locator('[data-role="assistant"]').last());
  await checkpoint("the complete Skill-written email is visible in the same Session", async () => {
    await expect(completeEmail).toBeVisible({ timeout: 15_000 });
    expect(customerEmailTextMatches(await completeEmail.innerText())).toBe(true);
    await completeEmail.scrollIntoViewIfNeeded();
    await expect(completeEmail).toBeInViewport({ ratio: 0.99 });
  });
  await beat("The email keeps confirmed dates and the customer's next action.", completeEmail, 6000);
  await clearCaption();
  await aha(story.aha, 4400);
  await wait(900);
  await clearCaption();
}
