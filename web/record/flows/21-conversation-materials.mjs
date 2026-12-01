import { configureLiveModel, LIVE_MODEL_ID } from "../support/models.mjs";
import { putAgent, publishAgent, createManagedSession, requireJson, BACKEND } from "../support/control-plane.mjs";
import { MANAGED_HEADERS } from "../support/betas.mjs";
import { typedAgentTools } from "../../test-support/agent-tools.mjs";
import { uploadConversationFile } from "../../e2e/journeys/session-file.mjs";
import { responseBody } from "../support/ui-locators.mjs";

export const story = {
  title: "把文件和上次讨论，加入现在的对话",
  job: "Combine a real uploaded workshop note with selected earlier conversation messages",
  stakes: "A new conversation needs the actual agreed facts, without retyping a long prompt or silently changing the Agent.",
  handoff: "The reader can inspect each supplied file and the selected source conversation after the answer and after detaching an input.",
  promise: "Use one composer plus to add a note and a selected discussion, then check the grounded workshop plan.",
  effect: "Original Files and official message attachment references retain immutable source identities; the current Session alone receives the added inputs.",
  aha: "接上资料，继续工作。",
  next_step: "带上自己的文件，从输入框的加号开始。",
  loyalty: "The original Session and Files authorities own the inputs, message history and source links.",
  satisfaction: "The plan preserves Thursday,45minutes and the sales audience while flagging unconfirmed demo-data access and the meeting link.",
  advocacy: "A colleague can open the original selected conversation instead of trusting a pasted summary.",
};
let source, target;
const agent = "workshop-note-assistant";
const notes = "Customer workshop note\nDemo-data access is not approved yet.\nThe meeting link is not confirmed.\n";
const first = "Thursday, 45 minutes, for the sales team. Summarize our workshop plan.";
const question = "Use these materials. Summarize the plan and what still needs confirming.";
export async function prepare({ page }) {
  await configureLiveModel(page);
  await putAgent(page, agent, { id: agent, name: "Workshop assistant", model: { id: LIVE_MODEL_ID },
    system: "Summarize the customer's workshop using only facts from the current user message and any supplied documents. Reply in exactly two sections: Agreed facts; Still to confirm. Keep any stated day, duration and audience. Missing details remain unconfirmed. No files are required to summarize the user's own message. End after the confirmation list; omit commentary about actions performed or not performed. Use at most 90 words.",
    tools: typedAgentTools(["read"]), mcp_servers: [], skills: [], plugins: [], plugin_config: {}, multiagent: null, max_steps: 6, context_policy: { kind: "keep_all" } });
  await publishAgent(page, agent);
  source = await createManagedSession(page, { agent, title: "Customer workshop discussion" }, MANAGED_HEADERS);
  target = await createManagedSession(page, { agent, title: "Prepare the customer workshop" }, MANAGED_HEADERS);
}
export async function run({ page, goto, intro, say, type, click, beat, expect, runtimeCheckpoint, checkpoint, aha }) {
  await goto(`/w/default/sessions/${source.id}`);
  await intro("把文件和上次讨论，接进当前对话。", "从一次客户培训讨论开始，再合并资料继续工作。");
  await say("虚构客户资料，真实模型；已准备只读助手，不发送邀请或申请权限。", 5000);
  let input = page.getByRole("textbox", { name: "Message to agent", exact: true });
  await type(input, first, { delay: 38 });
  await runtimeCheckpoint("the source discussion commits real visible facts", async () => {
    await expect(page.getByRole("button", { name: "Send", exact: true })).toBeEnabled();
    await input.press("Enter");
    // DT-W1: no attachments + day/duration/audience in the user message ->
    // summarize those known facts; never invent a prerequisite document. The
    // original live preflight requested documents despite these exact inputs.
    await expect(responseBody(page.locator('[data-role="assistant"]').last())).toContainText(/Thursday/i, { timeout: 150_000 });
    await expect(page.getByRole("log", { name: "Session conversation", exact: true })).toHaveAttribute("aria-busy", "false", { timeout: 30_000 });
    const sourceText = await responseBody(page.locator('[data-role="assistant"]').last()).innerText();
    expect(sourceText).toMatch(/45/); expect(sourceText).toMatch(/sales/i);
    expect(sourceText).not.toMatch(/\b(?:I|we) (?:still )?(?:need|require)[^.?!]{0,100}\b(?:documents|materials)\b/i);
  }, { requireStreaming: true });
  await beat("这段真实讨论保留了周四、45分钟和销售团队。", page.locator('[data-role="assistant"]').last(), 4700);
  await say("现在换到一个新对话，把说明和这段讨论一起带过去。", 3600);
  await goto(`/w/default/sessions/${target.id}`);
  input = page.getByRole("textbox", { name: "Message to agent", exact: true });
  await type(input, question, { delay: 38 });
  const file = await uploadConversationFile({ page, expect, click, name: "workshop-notes.txt", content: notes,
    onPreview: async selected => { await expect(selected).toContainText("meeting link"); await beat("从加号上传说明，原问题仍在，不必先修改Agent。", selected, 4700); } });
  await click(page.getByRole("button", { name: "Add to conversation", exact: true }));
  await click(page.getByRole("menuitem", { name: "Reference a conversation", exact: true }));
  const picker = page.getByRole("dialog", { name: "Reference a conversation", exact: true });
  const sourceChoice = picker.getByLabel("Source conversation", { exact: true });
  // A fresh installation has only this one eligible earlier conversation.
  // Use visible pointer travel and real selection keys, then verify its exact
  // identity instead of changing an off-camera selection programmatically.
  await expect(sourceChoice.locator('option:not([value=""])')).toHaveCount(1);
  await click(sourceChoice);
  await sourceChoice.press("Home");
  await sourceChoice.press("ArrowDown");
  await sourceChoice.press("Enter");
  await expect(sourceChoice).toHaveValue(source.id);
  await click(picker.getByRole("checkbox", { name: /^You Thursday/ }));
  await beat("只选需要的消息；保存为只读快照，保留来源。", picker, 5000);
  await click(picker.getByRole("button", { name: "Add selected messages", exact: true }));
  await expect(picker).toBeHidden();
  await expect(page.getByRole("region", { name: "Conversation inputs" }).locator(".session-inputs__item")).toHaveCount(2);
  await expect(page.getByRole("button", { name: "Send", exact: true })).toBeEnabled();
  await expect(input).toHaveValue(question);
  await runtimeCheckpoint("the same question uses the original note and selected conversation snapshot", async () => {
    await input.press("Enter");
    const answer = responseBody(page.locator('[data-role="assistant"]').last());
    await expect(answer).toContainText(/Thursday/i, { timeout: 150_000 });
    await expect(page.getByRole("log", { name: "Session conversation", exact: true })).toHaveAttribute("aria-busy", "false", { timeout: 30_000 });
    const text = await answer.innerText();
    expect(text).toMatch(/45/); expect(text).toMatch(/sales/i); expect(text).toMatch(/demo|data/i); expect(text).toMatch(/link|meeting/i);
    // DT-W2: notes establish only access/link status. Invitation or booking
    // status is not supplied; actual refused takes added those unknown facts.
    expect(text).not.toMatch(/\b(?:no invitations?|nothing|no other arrangements)\b[^.?!]{0,100}\b(?:sent|booked|arranged|made)\b/i);
  }, { requireStreaming: true });
  await beat("已知安排与待确认事项分开列出，结论能对照资料。", page.locator('[data-role="assistant"]').last(), 5200);
  const eventsPath = `${BACKEND}/v1/sessions/${target.id}/events`;
  const before = (await requireJson(await page.request.get(eventsPath, { headers: MANAGED_HEADERS }), "submitted materials")).data.find(event => event.type === "user.message");
  await checkpoint("original user event keeps the exact uploaded File and snapshot references", async () => {
    expect(before.content[0]).toEqual({ type: "text", text: question });
    expect(before.content.some(block => block.type === "document" && block.source?.file_id === file.id)).toBe(true);
    expect(before.content.filter(block => block.type === "document" && block.source?.type === "file")).toHaveLength(2);
  });
  await click(page.getByRole("region", { name: "Conversation inputs" }).getByRole("button", { name: "Remove from conversation: workshop-notes.txt", exact: true }));
  await page.reload();
  const submitted = page.locator('.message-attachments[aria-label="Submitted materials"]');
  await expect(submitted.getByRole("button", { name: "workshop-notes.txt", exact: true })).toBeVisible();
  await checkpoint("detaching the current File does not rewrite the original message", async () => {
    const after = (await requireJson(await page.request.get(eventsPath, { headers: MANAGED_HEADERS }), "retained materials")).data.find(event => event.id === before.id);
    expect(after).toEqual(before);
  });
  await click(submitted.getByRole("button", { name: /^Conversation -/ }));
  await expect(page.getByRole("link", { name: /Open source conversation/ })).toHaveAttribute("href", `/w/default/sessions/${encodeURIComponent(source.id)}`);
  await beat("之后移除关联，历史消息仍能查看当时提交的资料和来源。", page.getByRole("dialog"), 5000);
  await click(page.getByRole("dialog").getByRole("button", { name: "Close", exact: true }));
  const latest = page.getByRole("button", { name: "Latest", exact: true });
  if (await latest.isVisible()) await click(latest);
  await checkpoint("the closing work view shows the completed grounded plan", async () => {
    await expect(responseBody(page.locator('[data-role="assistant"]').last())).toBeInViewport({ ratio: 1 });
  });
  await aha(story.aha, 3800);
}
