import { configureLiveModel, LIVE_MODEL_ID } from "../support/models.mjs";
import { BACKEND, requireJson } from "../support/control-plane.mjs";

export const story = {
  title: "01 · 独立运行，连接自己的模型",
  job: "Connect a BYOK model in an independent local installation",
  stakes: "A new local user needs a usable model and a concrete next step without a Cloud account.",
  handoff: "A verified model source is available for the next Agent draft; the provider key remains private.",
  promise: "Find the model setup, verify the saved BYOK access and continue to Agent creation.",
  effect: "The current model-access form verifies the stored credential and discovers an executable DeepSeek offering.",
  aha: "本地模型已接通，可以开始创建 Agent。",
  next_step: "下一集：用一句话创建费用审核 Agent。",
  loyalty: "A saved provider credential is reused instead of being pasted into every task.",
  satisfaction: "The chosen model has a ready execution source and no Cloud dependency.",
  advocacy: "The viewer can distinguish a provider credential from an application service key.",
};
export async function prepare({ page }) { await configureLiveModel(page); }
export async function run({ page, goto, intro, say, beat, click, checkpoint, aha, expect }) {
  await goto("/w/default/models");
  await intro("在本机连接模型，不必先开通 Cloud。", "配置一次模型访问，后续创作直接使用。");
  await say("教学样例；模型发现与连接检查实际调用供应商。", 4800);
  await say("起点：本机已初始化并完成浏览器授权；启动命令见配套教程。", 4600);
  await click(page.getByRole("button", { name: "Add model access", exact: true }).first());
  const form = page.getByRole("dialog", { name: "Configure model access", exact: true });
  await form.getByRole("combobox", { name: "Provider", exact: true }).selectOption("deepseek");
  await click(form.getByRole("button", { name: "New API key", exact: true }));
  const secret = form.getByLabel("API key (write-only)", { exact: true });
  await expect(secret).toHaveValue("");
  await beat("初次接入在这里填写供应商 Key；已有凭据可直接复用。", secret, 4300);
  await click(form.getByRole("button", { name: "Use existing", exact: true }));
  // Switching to New clears selection deliberately. This isolated installation
  // has exactly one provider credential: explicitly choose it, never submit a
  // disabled form or guess among multiple customer accounts.
  const credential = form.getByRole("combobox", { name: "Existing credential", exact: true });
  const accounts = credential.locator('option[value]:not([value=""])');
  await expect(accounts).toHaveCount(1);
  await credential.selectOption(await accounts.getAttribute("value"));
  await beat("BYOK 使用供应商的 Key；它不是 Awaken 应用 API Key。", form, 4700);
  await say("供应商 Key 已在录制外安全填写；这里复用保存的凭据。", 4500);
  await click(form.getByRole("button", { name: "Verify & import models", exact: true }));
  await expect(form.getByRole("button", { name: "View models", exact: true })).toBeVisible({ timeout: 90_000 });
  await click(form.getByRole("button", { name: "View models", exact: true }));
  await checkpoint("the BYOK model has a ready local execution source", async () => {
    const models = await requireJson(await page.request.get(`${BACKEND}/v1/config/executable-models`), "actual executable offerings");
    expect(models.some(model => model.model_id === LIVE_MODEL_ID && model.provider_id === "deepseek" && model.readiness === "ready")).toBe(true);
    const caps = await requireJson(await page.request.get(`${BACKEND}/v1/config/capabilities`), "independent installation mode");
    expect(caps.identity.mode).toBe("self-managed");
    expect(caps.models.cloud_models_enabled).toBe(false);
  });
  await beat("看到真实模型及访问来源后，再开始创建 Agent。", page.getByRole("button", { name: LIVE_MODEL_ID, exact: true }), 4200);
  await goto("/w/default/agents/new");
  await expect(page.getByRole("button", { name: "Create with Assistant", exact: true })).toBeVisible();
  await aha(story.aha, 3500);
}
