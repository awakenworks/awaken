import { closeAgentDrawers, openAgentDesignAssistant, openAgentReview, openAgentRunDialog } from "../../e2e/agent-editor-journey.ts";
import { configureLiveModel } from "../support/models.mjs";
import { BACKEND, requireJson } from "../support/control-plane.mjs";
import { approveUntilDraft, approveUntilRevision, clarifiesMissingAgentDate, agentAuthoringTrialDefects } from "../support/agent-authoring.mjs";
import { responseBody } from "../support/ui-locators.mjs";

export const CREATE_REQUEST = "Create an Agent that drafts customer emails from pasted call notes. Nothing is sent or saved.";
export const REFINE_REQUEST = "Ask for missing delivery dates. Otherwise, reply with only the email, under 80 words. No tools.";
export const TEST_TASK = "Maya wants a 20-seat trial. Setup is $600. Draft a follow-up email.";
export const DATE_REPLY = "Setup is 2 November. Write to Maya and leave out email addresses and signatures.";

export const story = {
  title: "Describe, refine and test your own Agent",
  next_step: "Create an Agent for a task you repeat.",
  job: "Create a reusable customer follow-up Agent through conversation",
  stakes: "Repeated follow-up emails need the customer's actual scope, price and date without sending an unreviewed message.",
  handoff: "A tested Agent publication can be reused for later call notes; the person still decides whether to send each email.",
  promise: "Describe a recurring task, refine its rules and test a draft before publishing.",
  effect: "The real authoring Agent creates and updates one draft; the operator reviews the change and runs a separate real-model test.",
  aha: "Your own follow-up Agent, tested before it is published.",
  loyalty: "The same creation conversation remains available while you review, test and refine the draft.",
  satisfaction: "The test email retains the supplied seats, setup price and agreed date within the requested word limit.",
  advocacy: "A teammate can inspect the tested instructions and exact publication rather than relying on a prompt screenshot.",
};

export async function prepare({ page }) { await configureLiveModel(page); }

export async function run({ page, goto, intro, say, beat, type, click, expect, wait, checkpoint, runtimeCheckpoint, aha, clearCaption }) {
  await goto("/w/default/agents/new");
  await intro("Create a follow-up Agent, then test it before your team uses it.", "Describe the job. Try it before publishing.");
  await say("Fictional call notes. Real model and authoring.", 3000);
  await click(page.getByRole("button", { name: "Create with Assistant", exact: true }));
  const assistant = page.locator(".assistant-fab-panel");
  const composer = assistant.getByRole("textbox", { name: "Message to Assistant", exact: true });
  await expect(composer).toBeVisible();
  const open = assistant.getByRole("button", { name: /Open in editor|在编辑器打开/ });
  await type(composer, CREATE_REQUEST, { sequentialLimit: 240, delay: 34 });
  await runtimeCheckpoint("a natural request creates an operator-approved Agent draft", async () => {
    await composer.press("Enter");
    await approveUntilDraft(page, open, click, wait);
  });
  await click(open.first());
  await expect(page.locator(".agent-workspace")).toBeVisible();
  // The editor route comes from this Session's returned Draft chip. Never pick
  // the newest Agent from a directory or invent a model-chosen API identifier.
  const match = new URL(page.url()).pathname.match(/\/agents\/([^/]+)$/);
  if (!match || match[1] === "new") throw new Error("Draft chip did not open its exact Agent");
  const id = decodeURIComponent(match[1]);
  const path = `${BACKEND}/v1/config/agents/${encodeURIComponent(id)}`;
  const read = () => page.request.get(path).then(response => requireJson(response, "AI-authored draft"));
  const initial = await read();
  expect(initial.id).toBe(id);
  expect(initial.published).toBeFalsy();
  await beat("Review the draft created from your request.", page.getByRole("textbox", { name: /System instructions|系统指令/ }), 4200);
  await openAgentDesignAssistant(page);
  const refinement = page.locator(".assistant-fab-panel").getByRole("textbox", { name: "Message to Assistant", exact: true });
  await expect(page.locator(".assistant-fab-panel")).toContainText(CREATE_REQUEST);
  await type(refinement, REFINE_REQUEST, { sequentialLimit: 240, delay: 34 });
  let refined;
  await runtimeCheckpoint("the follow-up changes the same unpublished owner draft", async () => {
    await refinement.press("Enter");
    refined = await approveUntilRevision(page, read, initial.generation, click, wait);
  });
  await checkpoint("the new draft retains identity and includes both requested rules", async () => {
    expect(refined.id).toBe(id);
    expect(refined.published).toBeFalsy();
    expect(refined.system).toMatch(/80/);
    expect(refined.system).toMatch(/date|日期/i);
    expect(refined.system).not.toBe(initial.system);
    expect(refined.tools ?? []).toEqual([]);
  });
  await openAgentReview(page, undefined, click);
  await beat("The conversation updates this draft. Test tasks stay separate.", page.getByRole("textbox", { name: /System instructions|系统指令/ }), 4200);
  await openAgentRunDialog(page, undefined, click);
  const panel = page.locator('.agent-preview-conversation:not([hidden])');
  const task = panel.getByLabel(/^Message to agent$|^给 Agent 的消息$/);
  const replies = panel.locator('[data-role="assistant"]');
  const answer = responseBody(replies.last());
  const startPreview = async (restart = false) => {
    // DT-SNAPSHOT: each explicit Preview receives the exact current authored
    // instructions/model. An older editor cache cannot qualify publication.
    const request = page.waitForRequest(request => request.method() === "POST"
      && /\/config\/agent-previews\/preview-/.test(new URL(request.url()).pathname));
    await click(page.getByRole("button", { name: restart ? /^New preview$|^新建预览$/ : /^Start preview$|^开始预览$/ }));
    const preview = (await request).postDataJSON().config;
    expect(preview.id).toBe(id);
    expect(preview.system).toBe(refined.system);
    expect(preview.model).toEqual(refined.model);
    await expect(task).toBeEnabled();
  };
  const trial = async () => {
    // DT-DATE: absent delivery date -> question, no email; the explicit date
    // reply in the same Preview -> fresh factual draft. Both trial revisions
    // receive these identical two messages; no response text is rewritten.
    await type(task, TEST_TASK, { sequentialLimit: 240, delay: 34 });
    await runtimeCheckpoint("the real trial returns its first response for inspection", async () => {
      await task.press("Enter");
      await expect(replies).toHaveCount(1, { timeout: 300_000 });
      await expect(panel.getByRole("log")).toHaveAttribute("aria-busy", "false", { timeout: 300_000 });
    });
    const clarification = await answer.innerText();
    // A completed response is not a successful task. Preserve an incorrect
    // first draft on screen and return it to the bounded design correction.
    // Only the final question-and-reply verdict may admit publication.
    if (!clarifiesMissingAgentDate(clarification)) return { clarification };
    await beat("It asks for the missing date instead of inventing one.", answer, 4200);
    await type(task, DATE_REPLY, { sequentialLimit: 240, delay: 34 });
    await runtimeCheckpoint("the real date reply returns a fresh draft for inspection", async () => {
      await task.press("Enter");
      await expect(replies).toHaveCount(2, { timeout: 300_000 });
      await expect(panel.getByRole("log")).toHaveAttribute("aria-busy", "false", { timeout: 300_000 });
    }, { requireStreaming: true });
    return { clarification, reply: await answer.innerText() };
  };
  await startPreview();
  let result = await trial();
  let defects = agentAuthoringTrialDefects(result);
  // DT-REPAIR: R1 premature email, missing facts, excess words OR tools -> one visible design
  // correction, same Agent and authoring Session, stale old test, explicit new
  // Preview with identical inputs; R2 neither -> retain the qualified trial;
  // R3 the corrected result still fails -> refuse publication, never loop or
  // edit model output. The word limit remains 80 for every admitted take.
  if (defects.length || (refined.tools ?? []).length > 0) {
    const missingQuestion = defects.includes("missing_date_question");
    await beat(missingQuestion ? "It drafted too soon. Fix the rule before publishing." : "Fix the test reply before publishing.", answer, 4200);
    await closeAgentDrawers(page, undefined, click);
    await type(refinement, missingQuestion
      ? "Ask for the setup date before writing. Never draft until it is provided. Keep the email under 80 words. No tools."
      : "Keep the customer's facts and confirmed date. Return only an email under 80 words. No tools.", { sequentialLimit: 240, delay: 34 });
    const generation = refined.generation;
    await runtimeCheckpoint("natural feedback corrects the same draft after the real trial", async () => {
      await refinement.press("Enter");
      refined = await approveUntilRevision(page, read, generation, click, wait);
      expect(refined.id).toBe(id);
      expect(refined.tools ?? []).toEqual([]);
    });
    await openAgentRunDialog(page, undefined, click);
    await expect(page.getByText("The draft changed after this preview started. Start a new preview to test the latest edits.", { exact: true })).toBeVisible();
    await startPreview(true);
    result = await trial();
    defects = agentAuthoringTrialDefects(result);
  }
  await checkpoint("the final trial clarifies the date and retains every fact within 80 words", async () => {
    expect(defects).toEqual([]);
    expect(refined.tools ?? []).toEqual([]);
  });
  await beat("Check the seats, setup price and date before sending.", answer, 6200);
  const publish = page.waitForResponse(response => response.request().method() === "POST"
    && new URL(response.url()).pathname.endsWith(`/agents/${encodeURIComponent(id)}/publish`));
  await closeAgentDrawers(page, undefined, click);
  await click(page.locator(".agent-editor-header").getByRole("button", { name: /^Publish$|^发布$/ }));
  await click(page.getByRole("dialog", { name: /Publish changes|发布改动/ }).getByRole("button", { name: /^Publish$|^发布$/ }));
  await checkpoint("explicit publication freezes the tested draft generation", async () => {
    const receipt = await requireJson(await publish, "AI-authored publication");
    expect(receipt.source_revision).toBe(refined.generation);
    expect((await read()).published).toBeTruthy();
  });
  await clearCaption();
  await aha(story.aha, 4200);
  await wait(400);
  await clearCaption();
}
