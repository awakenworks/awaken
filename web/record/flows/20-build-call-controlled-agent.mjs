import { configureLiveModel } from "../support/models.mjs";
import { BACKEND, requireOk } from "../support/control-plane.mjs";
import { mintCourseKey } from "../support/standalone-course.mjs";
import { run as createAndTry } from "./15-policy-agent-from-conversation.mjs";
import { run as refineAndPublish } from "./16-refine-test-publish.mjs";
import { run as integrateBackend } from "./18-backend-sdk-and-revocation.mjs";

export const story = {
  title: "把住宿费审核，接入你的应用",
  job: "Build a reusable expense reviewer and call its tested publication from an application",
  stakes: "A useful application Agent must read the actual company policy and keep its tested rules when a backend calls it.",
  handoff: "The developer receives a published Agent and an actual backend-created Session; a person still reviews the expense exception.",
  promise: "Describe the reviewer, supply its policy, refine the result and call the tested version through the official SDK.",
  effect: "One real authored draft reads an on-camera policy upload, is refined and retested, then the exact publication produces a policy-grounded SDK result.",
  aha: "经过验证的 Agent，已经能被你的应用调用。",
  next_step: "带上自己的政策试一次，或打开独立入门教程跟做。",
  loyalty: "The same reusable Agent connects natural-language authoring, explicit publication and inspectable application work.",
  satisfaction: "Both the draft trial and backend call cite STAY-180 and the USD30 exception without submitting a reimbursement.",
  advocacy: "Another developer can inspect the real input, tested revision and exact Session instead of reconstructing a prompt demo.",
};

let serviceKey;
export async function prepare({ page }) {
  await configureLiveModel(page);
  serviceKey = await mintCourseKey(page);
}

export async function run(api) {
  const { page, goto, intro, say, beat, click, checkpoint, aha, expect } = api;
  await goto("/w/default/agents/new");
  await intro("把公司的差旅政策，变成应用里可重复调用的审核 Agent。", "一句话创建 Agent，试跑后接入应用；真实模型，样例政策。");
  // Same original product journeys and assertions as the tutorials. Only
  // narration is scoped to the flagship; no hidden draft, result or publication
  // replaces any recorded operation. A child cannot add another cover/Aha.
  const journey = {
    ...api, intro: async () => {}, aha: async () => {}, say: async () => {},
    beat: async (text, locator, hold) => {
      if (text === "浏览器里看到的就是后端创建的同一个任务和实际结论。") return;
      const caption = text === "供应商 Key 用于模型；应用 Key 只保存在你的后端。"
        ? "按已发布版本调用；代码可直接用于后端。" : text;
      return beat(caption, locator, Math.min(hold ?? 3200, 3400));
    },
  };
  try {
    const draft = await createAndTry(journey);
    const publication = await refineAndPublish({ ...journey, agentId: draft.agentId, reuseExistingTrial: true });
    const assistant = page.locator(".topbar").getByRole("button", { name: "Console Assistant", exact: true });
    if (await assistant.getAttribute("aria-expanded") === "true") await click(assistant);
    await say("调用刚发布的版本；应用 Key 已私密配置。", 3200);
    const integration = await integrateBackend({
      ...journey, agentId: draft.agentId, publicationVersion: publication.version,
      serviceKey, includeRevocation: false, requireStreaming: false,
    });
    await checkpoint("the same authored Agent becomes the exact tested SDK publication", async () => {
      expect(integration.agentId).toBe(draft.agentId);
      expect(integration.version).toBe(publication.version);
      expect(integration.sessionId).toMatch(/^sesn_/);
    });
    await beat("结论、政策依据和调用历史，都保留在这次任务中。", page.locator('[data-role="assistant"]').last(), 4500);
    await aha(story.aha, 3800);
  } finally {
    // The demo owns this one private backend credential. Revoke through the
    // original IAM owner on either outcome; never leave a recording key active.
    if (serviceKey?.api_token?.id) {
      await requireOk(await page.request.delete(`${BACKEND}/v1/config/iam/tokens/${encodeURIComponent(serviceKey.api_token.id)}`), "private flagship key cleanup");
      serviceKey.token = "";
    }
  }
}
