// V — "Author an agent in plain English." Start inside the Agent workbench,
// describe an agent, and watch it draft a FULL config — auto-picked tools plus a
// tool-description override — through the configured live Provider. The draft is a real unpublished agent, so
// Open-in-editor lands on the editor to review and Publish. The whole authoring loop,
// closed in the console.
import { openAgentConfiguration } from "../../e2e/agent-editor-journey.ts";
import { configureLiveModel } from "../support/models.mjs";
import { BACKEND, requireOk } from "../support/control-plane.mjs";
import { approveUntilDraft } from "../support/agent-authoring.mjs";

const AGENT_ID = `pr-reviewer-${Date.now()}`;
const ASK =
  `Draft an agent id '${AGENT_ID}' that reviews pull requests. Give it the read and grep ` +
  "tools, and rename grep to 'search_code' for the model with a helpful description.";

export async function prepare({ page }) {
  await configureLiveModel(page);
}

export async function run({ page, goto, runtimeCheckpoint, expect, click, type, wait }) {
  await goto("/w/default/agents/new");

  const composer = page.getByPlaceholder(/Ask a question or describe what you want to accomplish|提问，或描述你想完成的事情/);
  await expect(composer).toBeVisible();
  await type(composer, ASK, { delay: 10 });
  await composer.press("Enter");

  // Wait for the assistant to draft (its tool calls persist a real unpublished agent,
  // which surfaces as an Open-in-editor chip below the chat).
  const openBtn = page.getByRole("button", { name: /Open in editor|在编辑器打开/ });
  await approveUntilDraft(page, openBtn, click, wait);
  await runtimeCheckpoint("the assistant persists a draft that can be opened in the editor", async () => {
    await expect(openBtn.first()).toBeVisible();
    const response = await page.request.get(`${BACKEND}/v1/config/agents/${AGENT_ID}`);
    await requireOk(response, "AI-authored Agent readback");
    const config = await response.json();
    expect(config.tools).toEqual(expect.arrayContaining(["read", "grep"]));
    expect(config.tool_overrides).toEqual(expect.arrayContaining([expect.objectContaining({ target: "grep", alias: "search_code" })]));
  });
  await click(openBtn.first());
  await expect(page.getByRole("region", { name: /Agent draft review|Agent 草稿审阅/ })).toBeVisible();

  // Show the auto-selected tools + the tool-description override the assistant authored.
  await openAgentConfiguration(page, "tools", undefined, click);

  // Publish: the human reviews the diff and ships it.
  await click(page.getByRole("button", { name: /Review & publish|审阅并发布/, exact: true }));
  await click(page.getByRole("dialog", { name: /Publish changes|发布改动/ }).getByRole("button", { name: /Publish/ }));
}
