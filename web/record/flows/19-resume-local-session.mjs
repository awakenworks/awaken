import { configureLiveModel } from "../support/models.mjs";
import { createManagedSession } from "../support/control-plane.mjs";
import { responseBody } from "../support/ui-locators.mjs";
import { MANAGED_HEADERS } from "../support/betas.mjs";
import { COURSE_AGENT, CLAIM, POLICY_CLAUSE_PATTERN, belowCapVerdictMatches, preparePolicyAgent, waitForPolicyResult, sessionEvents } from "../support/standalone-course.mjs";

export const story = {
  title: "06 · 重启之后，回到原任务继续",
  job: "Resume the same independent local expense-review Session after a real service restart",
  stakes: "Restarting the local service must preserve an acknowledged task without losing its conversation or duplicating a submission.",
  handoff: "The same Session URL retains the original claim and accepts an explicit follow-up after restart.",
  promise: "Run an expense check, restart the owned local service and continue the original Session.",
  effect: "The recorded real process restart preserves the browser session, committed request and policy result; a new question continues the same history.",
  aha: "服务已重启，任务与结果仍在，可以接着问。",
  next_step: "完成主线；按需要继续学习 Memory、Skill、MCP 与持续工作。",
  loyalty: "Task identity and committed history outlive a single process incarnation.",
  satisfaction: "A USD170 follow-up is evaluated in the original Session without replaying the USD210 claim.",
  advocacy: "The viewer can use a durable task link instead of reconstructing the run from logs.",
};
let session;
export async function prepare({ page }) {
  await configureLiveModel(page);
  await preparePolicyAgent(page, COURSE_AGENT, { published: true });
  session = await createManagedSession(page, { agent: COURSE_AGENT, title: "Hotel expense review — local continuity" }, MANAGED_HEADERS);
}
export async function run({ page, goto, intro, say, beat, type, checkpoint, runtimeCheckpoint, restartAllInOne, aha, expect }) {
  await goto(`/w/default/sessions/${session.id}`);
  await intro("本机服务重启后，不必重新提交已经完成的任务。", "检查真实重启，再从同一个 Session 继续提问。");
  await say("真实重启本地服务，使用模型继续教学任务。", 5000);
  const input = page.getByRole("textbox", { name: "Message to agent", exact: true });
  await type(input, CLAIM, { delay: 38 });
  await runtimeCheckpoint("the first task commits a real policy-grounded result", async () => {
    await input.press("Enter"); await waitForPolicyResult(page, session.id, expect);
  }, { requireStreaming: true });
  const before = await sessionEvents(page, session.id);
  await say("现在重启本次录制拥有的本地服务，保留原来的数据。", 4400);
  await checkpoint("a new process preserves the original Session and browser authorization", async () => {
    const receipt = await restartAllInOne();
    expect(receipt.before_pid).not.toBe(receipt.after_pid);
    await goto(`/w/default/sessions/${session.id}`);
    const after = await sessionEvents(page, session.id);
    expect(after.filter(event => event.type === "user.message").map(event => event.id)).toEqual(before.filter(event => event.type === "user.message").map(event => event.id));
    await expect(responseBody(page.locator('[data-role="assistant"]').last())).toContainText(POLICY_CLAUSE_PATTERN);
  });
  await beat("原问题和结论仍在。新增问题沿用这次任务，不会重复提交。", page.locator('[data-role="assistant"]').last(), 4700);
  await type(input, "What if the hotel cost is USD 170 for one night?", { delay: 38 });
  await runtimeCheckpoint("an explicit follow-up continues the same durable task", async () => {
    await input.press("Enter");
    // DT-CONTINUED-MATH: reuse the same durable final-reply/read witness as
    // the first trial. A partial stream saying "within" or the previous USD30
    // pasted into 170-180 must not qualify a completed USD170 follow-up.
    await waitForPolicyResult(page, session.id, expect, belowCapVerdictMatches);
    await expect.poll(async () => belowCapVerdictMatches(await responseBody(page.locator('[data-role="assistant"]').last()).innerText()), { timeout: 30_000 }).toBe(true);
  }, { requireStreaming: true });
  await aha(story.aha, 3800);
}
