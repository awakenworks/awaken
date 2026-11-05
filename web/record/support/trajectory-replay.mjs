import { installTrajectoryReplay, normalizedText } from "./trajectory.mjs";
import { responseBody } from "./ui-locators.mjs";

/** Recording-tool proof, not another product workflow or a live-model claim. */
export async function replayConversation(page, bundle, apiContract, api) {
  const replay = await installTrajectoryReplay(page, bundle, apiContract, api.CONSOLE ?? process.env.CONSOLE_URL);
  const { goto, intro, say, type, expect, runtimeCheckpoint, checkpoint, beat, aha } = api;
  await goto("/w/default/sessions/" + encodeURIComponent(replay.id));
  await intro("在当前界面重放同一次客户培训讨论。", "原始消息和流式事件来自已保存的真实运行。");
  await say("历史轨迹回放：不重新调用模型，不执行外部业务操作。", 5000);
  const input = page.getByRole("textbox", { name: "Message to agent", exact: true });
  await type(input, replay.question, { delay: 38 });
  await expect(page.getByRole("button", { name: "Send", exact: true })).toBeEnabled();
  await runtimeCheckpoint("the current SessionLog paints original recorded stream frames", async () => {
    await input.press("Enter");
    await expect.poll(async () => normalizedText(await responseBody(page.locator('[data-role="assistant"]').last()).innerText()), { timeout: 150_000 }).toBe(normalizedText(replay.expected));
  }, { requireStreaming: true });
  await checkpoint("recorded content is identical and all API traffic stays in the replay adapter", async () => replay.assertSafe());
  await beat("原始回答保持一致，当前界面重新呈现。", page.locator('[data-role="assistant"]').last(), 5000);
  await aha("同一轨迹，在当前界面重新呈现。", 3800);
  replay.assertSafe();
}

export const replayStory = Object.freeze({
  title: "用当前界面回放历史培训讨论",
  job: "Replay one recorded workshop conversation through the current real Session UI",
  stakes: "A visual change should reuse the same historical facts without another model call or external effect.",
  handoff: "The reviewer can compare identical original content rendered through the current event projection.",
  promise: "Type the recorded question and show the original stream in a visibly labelled historical replay.",
  effect: "A recording-only transport serves sealed original protocol observations; unmatched writes cannot reach a backend.",
  aha: "同一轨迹，在当前界面重新呈现。",
  next_step: "界面可复用轨迹，业务变化仍需真实验收。",
  loyalty: "SessionLog and its normal event renderer own both live and historical-content presentation.",
  satisfaction: "The exact recorded answer is visible while no model or external business operation executes.",
  advocacy: "The source run and current UI revisions remain separate and inspectable in the replay report.",
});
