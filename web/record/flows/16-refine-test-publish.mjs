import { openAgentRunDialog, closeAgentDrawers, openAgentDesignAssistant, startAgentDraftPreview, saveAgentDraft, openAgentConfiguration } from "../../e2e/agent-editor-journey.ts";
import { configureLiveModel } from "../support/models.mjs";
import { BACKEND, requireJson } from "../support/control-plane.mjs";
import { COURSE_AGENT as DEFAULT_COURSE_AGENT, CLAIM, POLICY_CLAUSE_PATTERN, preparePolicyAgent, waitForPolicyResult, policyVerdictAnchor, concisePolicyVerdictMatches, configurePolicyReadOnly, policyToolsAreReadOnly } from "../support/standalone-course.mjs";
import { approveUntilRevision } from "../support/agent-authoring.mjs";
import { responseBody } from "../support/ui-locators.mjs";

export const story = {
  title: "03 · 对话修改，验证后再发布",
  job: "Refine the expense reviewer and publish only the retested revision",
  stakes: "An earlier successful result cannot qualify instructions that changed afterwards.",
  handoff: "An immutable publication is traced to the exact reviewed and freshly tested draft revision.",
  promise: "Keep the creation conversation, request a shorter verdict and retest before publishing.",
  effect: "A natural-language edit updates the same Agent, marks the old trial stale and requires an explicit fresh preview before publication.",
  aha: "修改已重新验证，发布的是这次检查过的版本。",
  next_step: "下一集：检查模型、工具、文件和运行证据。",
  loyalty: "Conversation, field controls and test evidence act on one authoritative draft.",
  satisfaction: "The fresh answer still cites STAY-180 and the USD30 overage.",
  advocacy: "A colleague can inspect the exact source revision instead of trusting an old answer.",
};
export async function prepare({ page }) { await configureLiveModel(page); await preparePolicyAgent(page); }
export async function run({ page, goto, intro, say, beat, type, click, checkpoint, runtimeCheckpoint, aha, expect, wait, agentId = DEFAULT_COURSE_AGENT, reuseExistingTrial = false, omitDetails }) {
  const COURSE_AGENT = agentId;
  const path = `/w/default/agents/${COURSE_AGENT}`;
  if (new URL(page.url()).pathname !== path) await goto(path);
  await intro("把费用结论改得更简洁，再验证和发布。", "同一份草稿，同一条测试输入，检查修改效果。");
  await say("虚构费用样例；修改、模型试跑和版本保存均为实际操作。", 5000);
  await say("起点：已准备费用审核草稿和只读政策文件，本集集中演示修改。", 4700);
  let preview = await openAgentRunDialog(page, undefined, click);
  if (!reuseExistingTrial) preview = await startAgentDraftPreview(page, false, click);
  const trial = async (revised = false) => {
    const message = preview.getByRole("textbox", { name: "Message to agent", exact: true });
    await expect(message).toBeVisible(); await type(message, CLAIM, { delay: 38 });
    await runtimeCheckpoint("the same claim is evaluated using the current draft", async () => {
      await message.press("Enter");
      await expect(responseBody(preview.locator('[data-role="assistant"]').last())).toContainText(POLICY_CLAUSE_PATTERN, { timeout: 150_000 });
      const href = await preview.getByRole("link", { name: "Open full Session", exact: true }).getAttribute("href");
      await waitForPolicyResult(page, href.split("/").pop(), expect);
      await expect(preview.locator('.agent-preview-conversation:not([hidden]) [role="log"]')).toHaveAttribute("aria-busy", "false", { timeout: 30_000 });
    }, { requireStreaming: !revised });
    return !revised || concisePolicyVerdictMatches(await responseBody(preview.locator('[data-role="assistant"]').last()).innerText());
  };
  if (!reuseExistingTrial) await trial();
  const read = () => page.request.get(`${BACKEND}/v1/config/agents/${COURSE_AGENT}`).then(response => requireJson(response, "same draft revision"));
  let revised;
  const refineAndTest = async (feedback) => {
  await closeAgentDrawers(page, undefined, click);
  await openAgentDesignAssistant(page);
  const input = page.locator(".assistant-fab-panel").getByRole("textbox", { name: "Message to Assistant", exact: true });
  const before = await read();
  await type(input, feedback, { delay: 38 });
  await runtimeCheckpoint("natural feedback revises the same Agent", async () => {
    await expect(page.locator(".assistant-fab-panel").getByRole("button", { name: "Send", exact: true })).toBeEnabled({ timeout: 60_000 });
    const sent = page.waitForResponse(response => response.request().method() === "POST" && /\/sessions\/[^/]+\/events$/.test(new URL(response.url()).pathname));
    await input.press("Enter");
    const response = await sent;
    const accepted = await requireJson(response, "authoring request acknowledgement");
    const acceptedId = accepted.data[0]?.id;
    if (!acceptedId) throw new Error("Authoring request has no accepted Event identity");
    // Reuse the existing authoring wait over the owner's changed generation
    // and complete visible Session activity projection. A bounded first event
    // page cannot witness a later request in a long authoring conversation.
    await approveUntilRevision(page, read, before.generation, click, wait);
    const candidate = page.locator(".assistant-fab-panel").getByRole("button", { name: "Open in editor", exact: true });
    await expect(candidate.last()).toBeVisible({ timeout: 30_000 }); await click(candidate.last());
  });
  // DT-POST-EDIT-GRANT: an AI patch may propose bash/action tools despite
  // readonly intent. Revisit the same public settings, restore the selected
  // boundary, save once, and verify it BEFORE creating/testing/publishing a
  // new preview. This is visible operator review, not hidden data repair.
  const reviewBoundary = async () => {
    await configurePolicyReadOnly({ page, click, agentId: COURSE_AGENT, configureModel: false });
    await saveAgentDraft(page, undefined, click);
  };
  const proposed = await read();
  // The config contract permits a retained string/slot or an explicit target.
  // Compare the original binding itself; do not invent another model-ID mapper
  // or silently retarget an output-only edit to a different reference shape.
  expect(proposed.model, "an output-only change must preserve the selected model binding").toEqual(before.model);
  const needsRepair = !policyToolsAreReadOnly(proposed);
  if (needsRepair) {
    if (omitDetails) await omitDetails("Restore the selected read-only boundary; shown fully in tutorial03", reviewBoundary);
    else await reviewBoundary();
  }
  // An unchanged safe patch needs inspection, not redundant toggle/save work.
  revised = needsRepair ? await read() : proposed;
  await openAgentConfiguration(page, "tools", undefined, click);
  await beat("修改后再次核对权限；本例只保留只读工具。", page.locator(".agent-tool-catalog"), 3800);
  await closeAgentDrawers(page, undefined, click);
  expect(policyToolsAreReadOnly(revised), "the actual revised draft must retain the read-only boundary").toBe(true);
  preview = await openAgentRunDialog(page, undefined, click);
  await checkpoint("old evidence is explicitly stale after the edit", async () => {
    await expect(preview).toContainText("The draft changed after this preview started.");
  });
  await beat("旧结果仍可查看，但不能代表这次修改。重新试跑。", preview.getByText(/The draft changed after this preview started/), 4400);
  preview = await startAgentDraftPreview(page, true, click);
  return trial(true);
  };
  // DT-REFINE-LOOP: facts/IO/model/readonly checks always remain mandatory.
  // R1 concise current result -> review publication. R2 grounded but long and
  // one feedback request remains -> visibly edit the SAME definition, invalidate
  // old evidence and retest the SAME input. R3 still long after2 -> refuse.
  // Runtime/authorization/ambiguous acknowledgement errors are never caught
  // here and never become another submit or a substituted result.
  const feedbacks = [
    "Change this Agent: use four short labeled lines: clause, nightly cap, overage, human review. Keep other settings unchanged.",
    "The verdict is still too long. Use four labeled lines: clause, cap, overage, human review. Keep other settings unchanged.",
  ];
  let concise = false;
  for (const [index, feedback] of feedbacks.entries()) {
    if (index) await say("答案仍太长；回到同一条定义继续修改。", 3600);
    concise = await refineAndTest(feedback);
    if (concise) break;
  }
  await checkpoint("the current refined answer is a concise grounded finding", async () => {
    expect(concise, "the verified current result must meet the requested brevity before publication").toBe(true);
  });
  // Same readable-finding contract as first creation; the actual concise
  // business result must enter the viewport before publication review.
  const finding = await policyVerdictAnchor(preview.locator('[data-role="assistant"]').last());
  await beat("相同输入再次得到条款和超额金额，再决定发布。", finding, 4700);
  await expect(finding).toBeInViewport();
  await closeAgentDrawers(page, undefined, click);
  await click(page.locator(".agent-editor-header").getByRole("button", { name: "Publish", exact: true }));
  const dialog = page.getByRole("dialog", { name: "Publish changes?", exact: true });
  await beat("发布前检查改动；已有工作不会被静默换成新版本。", dialog, 4500);
  const publishing = page.waitForResponse(response => response.request().method() === "POST" && new URL(response.url()).pathname.endsWith(`/agents/${COURSE_AGENT}/publish`));
  await click(dialog.getByRole("button", { name: "Publish", exact: true }));
  let version;
  await checkpoint("publication freezes the retested source revision", async () => {
    const receipt = await requireJson(await publishing, "explicit publication");
    expect(receipt.installed).toBe(true); expect(receipt.source_revision).toBe(revised.generation);
    version = receipt.source_revision;
  });
  // DT-PUBLISH-READBACK: an acknowledged publication must end on the original
  // visible version history. The earlier Assistant reply is retained history,
  // not the authority for whether publication has since completed.
  const assistantToggle = page.locator(".topbar").getByRole("button", { name: "Console Assistant", exact: true });
  if (await assistantToggle.getAttribute("aria-expanded") === "true") await click(assistantToggle);
  await openAgentConfiguration(page, "review", undefined, click);
  const publication = page.getByRole("list", { name: "Published Agent versions", exact: true })
    .getByRole("listitem").filter({ has: page.getByText(`v${version}`, { exact: true }) });
  await checkpoint("the published revision is visible in the original version history", async () => {
    await expect(publication).toBeVisible();
    await expect(publication).toContainText("latest published");
  });
  await beat("这次版本已发布；现有工作保留原版本。", publication, 4300);
  await aha(story.aha, 3800);
  return { agentId, version };
}
