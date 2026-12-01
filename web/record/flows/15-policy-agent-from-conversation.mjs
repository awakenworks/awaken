import { openAgentConfiguration, saveAgentDraft, startAgentDraftPreview } from "../../e2e/agent-editor-journey.ts";
import { configureLiveModel } from "../support/models.mjs";
import { responseBody } from "../support/ui-locators.mjs";
import { BACKEND, requireJson } from "../support/control-plane.mjs";
import { CLAIM, POLICY, POLICY_NAME, POLICY_CLAUSE_PATTERN, waitForPolicyResult, policyVerdictAnchor, sessionEvents, configurePolicyReadOnly, policyToolsAreReadOnly } from "../support/standalone-course.mjs";

export const story = {
  title: "02 · 一句话创建，上传政策后试跑",
  job: "Create a hotel expense reviewer through conversation and test an uploaded policy",
  stakes: "An expense answer must use the uploaded policy rather than an invented reimbursement limit.",
  handoff: "An unpublished Agent and its real policy-read Session are ready for review and improvement.",
  promise: "Ask for an expense reviewer, upload the policy on camera and check a concrete claim.",
  effect: "Awaken authors the draft; a real File upload is mounted read-only and the real model reads it before stating the overage.",
  aha: "210 美元住宿费超标 30 美元，结论有政策依据。",
  next_step: "下一集：对话修改、重新测试，再发布。",
  loyalty: "The creation conversation stays available while configuring and trying the same Agent.",
  satisfaction: "STAY-180 and the USD30 exception are verified against actual successful read events.",
  advocacy: "The viewer sees where the policy came from and what the Agent actually used.",
};
export async function prepare({ page }) { await configureLiveModel(page); }
export async function run({ page, goto, intro, say, beat, type, click, checkpoint, runtimeCheckpoint, aha, expect, omitDetails }) {
  await goto("/w/default/agents/new");
  await intro("让 Agent 按公司的酒店政策审核一笔费用。", "描述任务，上传政策，检查真实试跑结果。");
  await say("虚构政策，真实上传、创作和模型试跑。", 5000);
  await click(page.getByRole("button", { name: "Create with Assistant", exact: true }));
  const assistant = page.locator(".assistant-fab-panel");
  const input = assistant.getByRole("textbox", { name: "Message to Assistant", exact: true });
  // DT-INPUT-SOURCE: the policy is an attached File; the claim amount is typed
  // in chat, with no claim File. Keep that distinction in the actual request.
  // The unchanged runtime/read-event/verdict checks below must still pass;
  // unsupported file requirements or a blocked policy read cannot be admitted.
  await type(input, "Create a hotel expense checker. Use an attached policy and the amount I type; flag overages for me to review.", { delay: 34 });
  const candidate = assistant.getByRole("button", { name: "Open in editor", exact: true });
  await runtimeCheckpoint("a short natural request creates the actual Agent draft", async () => {
    await expect(assistant.getByRole("button", { name: "Send", exact: true })).toBeEnabled({ timeout: 60_000 });
    const created = page.waitForResponse(response => response.request().method() === "POST" && /\/sessions$/.test(new URL(response.url()).pathname), { timeout: 90_000 });
    await input.press("Enter");
    const session = await requireJson(await created, "authoring Session");
    let events;
    await expect.poll(async () => {
      events = await sessionEvents(page, session.id);
      if (events.some(event => event.type === "session.error")) throw new Error("Real authoring failed");
      return events.some(event => event.type === "session.status_idle");
    }, { timeout: 150_000, intervals: [1000] }).toBe(true);
    if (!events.some(event => event.type === "agent.tool_use" && event.name === "admin_draft_agent")) {
      await type(input, "Use USD. Flag exceptions for me to review.", { delay: 34 });
      await input.press("Enter");
    }
    await expect(candidate.last()).toBeVisible({ timeout: 150_000 });
  });
  await click(candidate.last());
  const id = decodeURIComponent(new URL(page.url()).pathname.split("/").pop());
  expect(id).not.toBe("new");
  const configureReadOnly = () => configurePolicyReadOnly({ page, click, agentId: id });
  if (omitDetails) await omitDetails("Model and read-only tool setup; shown completely in tutorial 02", configureReadOnly);
  else await configureReadOnly();
  await beat("模型和只读权限已配置；逐项设置见教程。", page.locator(".agent-context-panel"), 3500);
  await openAgentConfiguration(page, "knowledge", undefined, click);
  await click(page.getByRole("button", { name: "attach a file", exact: true }));
  const choosing = page.waitForEvent("filechooser");
  await click(page.getByRole("button", { name: /^Upload/ }).last());
  await (await choosing).setFiles({ name: POLICY_NAME, mimeType: "text/plain", buffer: Buffer.from(POLICY) });
  await expect(page.getByRole("button", { name: POLICY_NAME, exact: true })).toBeVisible();
  await page.getByLabel("Access", { exact: true }).selectOption("read_only");
  await type(page.getByLabel("Instructions for this resource (optional)", { exact: true }), "This travel expense policy governs the submitted hotel claim. Read its provided input path, even if workspace glob results are empty.", { delay: 28 });
  await beat("这就是本次使用的政策文件；只读挂载，不修改原件。", page.getByRole("button", { name: POLICY_NAME, exact: true }), 4300);
  await saveAgentDraft(page, undefined, click);
  // DT-READONLY: the saved actual draft, not the authoring reply, must keep
  // the selected read-only boundary before any model trial starts.
  expect(policyToolsAreReadOnly(await requireJson(await page.request.get(`${BACKEND}/v1/config/agents/${encodeURIComponent(id)}`), "saved read-only draft"))).toBe(true);
  const preview = await startAgentDraftPreview(page, false, click);
  const message = preview.getByRole("textbox", { name: "Message to agent", exact: true });
  await expect(message).toBeVisible();
  await type(message, CLAIM, { delay: 40 });
  await runtimeCheckpoint("the actual policy read supports the USD30 exception", async () => {
    await message.press("Enter");
    const answer = responseBody(preview.locator('[data-role="assistant"]').last());
    await expect(answer).toContainText(POLICY_CLAUSE_PATTERN, { timeout: 150_000 });
    await expect(answer).toContainText("30");
    const href = await preview.getByRole("link", { name: "Open full Session", exact: true }).getAttribute("href");
    await waitForPolicyResult(page, href.split("/").pop(), expect);
    await expect(preview.locator('.agent-preview-conversation:not([hidden]) [role="log"]')).toHaveAttribute("aria-busy", "false", { timeout: 30_000 });
  }, { requireStreaming: true });
  await checkpoint("the candidate is still a draft rather than an automatic publication", async () => {
    const draft = await requireJson(await page.request.get(`${BACKEND}/v1/config/agents/${encodeURIComponent(id)}`), "authored candidate");
    expect(draft.published).toBeFalsy();
  });
  // DT-READABLE-FINDING: a committed verdict may precede a tall retained
  // tool trail. Both long/short answers must show the actual USD30 finding
  // before the result caption; successful IO or a visible tool card is not it.
  const finding = await policyVerdictAnchor(preview.locator('[data-role="assistant"]').last());
  await beat("结果指出政策条款和超额金额；尚未提交报销或付款。", finding, 5000);
  await expect(finding).toBeInViewport();
  await aha(story.aha, 3800);
  return { agentId: id };
}
