import { openAgentConfiguration } from "../../e2e/agent-editor-journey.ts";
import { configureLiveModel } from "../support/models.mjs";
import { BACKEND, requireJson } from "../support/control-plane.mjs";
import { COURSE_AGENT, POLICY_NAME, POLICY_PATH, preparePolicyAgent } from "../support/standalone-course.mjs";

export const story = {
  title: "04 · 看清 Agent 能用什么、受什么限制",
  job: "Inspect the model, tools and policy file of a local expense Agent",
  stakes: "Users need to know whether an Agent can only read policy or can also execute a financial action.",
  handoff: "The operator can locate and adjust each actual model, tool and resource setting through the existing editor.",
  promise: "Start with a focused editor, then open only the details needed to understand its execution boundary.",
  effect: "The model source, read-only policy binding, selected read tool and disabled delegation are inspected from one stored configuration.",
  aha: "只读政策、只做审核；权限和配置都能检查。",
  next_step: "下一集：把发布的 Agent 接入自己的后端。",
  loyalty: "Advanced controls are available without making the first editing screen a configuration wall.",
  satisfaction: "The displayed policy filename and mount agree with the original resource owner.",
  advocacy: "An operator can explain what this Agent is allowed to do before sharing it.",
};
export async function prepare({ page }) { await configureLiveModel(page); await preparePolicyAgent(page, COURSE_AGENT, { published: true }); }
export async function run({ page, goto, intro, say, beat, click, checkpoint, aha, expect }) {
  await goto(`/w/default/agents/${COURSE_AGENT}`);
  await intro("费用审核 Agent 到底能访问什么？", "从任务出发，按需查看模型、工具和资源。");
  await say("教学政策，检查真实保存的配置与模型访问；不执行报销或付款。", 5000);
  await beat("主页面先展示任务和试跑；细节集中在右侧设置入口。", page.locator(".agent-context-panel"), 4500);
  await openAgentConfiguration(page, "model", undefined, click);
  await beat("模型与访问来源一起选择；供应商凭据不进入提示词。", page.getByRole("combobox", { name: "Model", exact: true }), 4500);
  await openAgentConfiguration(page, "tools", undefined, click);
  await beat("这个案例只启用 read；没有报销提交或付款工具。", page.locator(".agent-tool-catalog"), 4700);
  await openAgentConfiguration(page, "knowledge", undefined, click);
  await beat("查看已绑定的政策文件、挂载位置和只读权限。", page.getByRole("button", { name: POLICY_NAME, exact: true }), 4500);
  await checkpoint("the UI reflects the original read-only resource binding", async () => {
    await expect(page.getByLabel("Mount path", { exact: true })).toHaveValue(POLICY_PATH);
    await expect(page.getByLabel("Access", { exact: true })).toHaveValue("read_only");
    const binding = await requireJson(await page.request.get(`${BACKEND}/v1/config/agents/${COURSE_AGENT}/resources`), "authoritative file bindings");
    expect(binding.inputs).toHaveLength(1);
    expect(binding.inputs[0].access).toBe("read_only");
  });
  await openAgentConfiguration(page, "orchestration", undefined, click);
  await beat("需要时调整子 Agent；本案例关闭委派，保持范围明确。", page.getByRole("switch", { name: "Built-in auxiliary Agent", exact: true }), 4500);
  await aha(story.aha, 3800);
}
