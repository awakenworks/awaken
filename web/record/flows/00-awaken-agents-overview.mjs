import { responseBody } from "../support/ui-locators.mjs";
// Call notes become an email after the person resolves a conflicting commitment.
import { setTimeout as delay } from "node:timers/promises";
import { uploadConversationFile } from "../../e2e/journeys/session-file.mjs";
import { typedAgentTools } from "../../test-support/agent-tools.mjs";
import { LIVE_MODEL_ID, configureLiveModel } from "../support/models.mjs";
import { MANAGED_HEADERS } from "../support/betas.mjs";
import { customerCall, customerEmailProcedure, customerClarificationMatches, customerDraftMatches, customerEmailTextMatches } from "../support/customer-follow-up.mjs";
import { BACKEND, createManagedSession, publishAgent, putAgent, requireOk } from "../support/control-plane.mjs";

const AGENT = "customer-follow-up-assistant";
const EVIDENCE_PATH = customerCall.mountPath;
const TOOL_PATH = `/mnt/session/uploads${EVIDENCE_PATH}`;
const FIRST_REQUEST = customerCall.firstRequest;
const FOLLOW_UP = customerCall.followUp;
export const story = {
  title: "From call notes to a customer follow-up",
  next_step: "Bring your own call notes. Review the email before sending.",
  job: "Draft a customer follow-up without promising the wrong date",
  stakes: "The requested date conflicts with team availability; an email must not invent a commitment or disclose internal staffing.",
  handoff: "The person chooses the offered date; the conversation keeps the notes, clarification and email draft. Nothing is sent.",
  promise: "Give Awaken the call notes, resolve one open decision and receive a short follow-up email.",
  effect: "The Agent reads the notes, asks about conflicting dates and drafts the email after the user's answer.",
  aha: "A follow-up email you can use, with the date you chose.",
  loyalty: "Continue the customer conversation without reassembling notes and decisions.",
  satisfaction: "The email contains agreed scope, offered date and the customer's next action. Internal notes stay out.",
  advocacy: "Compare the draft with the original notes before sending it yourself.",
};
let prepared;
export async function prepare({ page }) {
  await configureLiveModel(page);
  await putAgent(page, AGENT, {
    id: AGENT, name: "Customer follow-up assistant",
    description: "Drafts customer follow-ups from call notes without inventing commitments.",
    model: { id: LIVE_MODEL_ID },
    system: [
      `First call read exactly once on ${TOOL_PATH}; use only that file as evidence.`,
      "On the first request, identify the requested date and the team's earliest date, then ask one short question about which date to offer. Use at most 60 words. Do not draft the email until the person chooses the date.",
      `After the person answers, follow this writing procedure: ${customerEmailProcedure}`,
    ].join("\n"),
    tools: typedAgentTools(["read"]), tool_overrides: [], mcp_servers: [], skills: [],
    max_steps: 6, plugins: ["compact", "state_machine"],
    plugin_config: { compact: {}, state_machine: { machines: [] } },
    context_policy: { kind: "keep_last", keep_last: 24 },
  });
  await publishAgent(page, AGENT);
  const session = await createManagedSession(page, { agent: AGENT, title: "Follow up with Maya" }, MANAGED_HEADERS);
  prepared = { session };
}
async function waitForCustomerReply(page, session, previousEventIds = null) {
  const deadline = Date.now() + 420_000;
  while (Date.now() < deadline) {
    const response = await page.request.get(`${BACKEND}/v1/sessions/${session.id}/events`, { headers: MANAGED_HEADERS });
    await requireOk(response, "customer follow-up result readback");
    const events = (await response.json()).data;
    const fresh = events.filter(event => !previousEventIds?.has(event.id));
    const error = fresh.find(event => event.type === "session.error");
    if (error) throw new Error(`customer follow-up failed: ${JSON.stringify(error)}`);
    const read = events.some(event => event.type === "agent.tool_use" && event.name === "read");
    const reply = fresh.some(event => previousEventIds
      ? customerDraftMatches(event, previousEventIds)
      : event.type === "agent.message" && customerClarificationMatches((event.content ?? []).map(part => part.text ?? "").join("\n")));
    if (read && reply) return;
    if (fresh.some(event => event.type === "agent.message")) {
      const current = await page.request.get(`${BACKEND}/v1/sessions/${session.id}`, { headers: MANAGED_HEADERS });
      await requireOk(current, "customer follow-up terminal readback");
      if ((await current.json()).status === "idle") throw new Error("The completed reply omits customer facts, skips clarification or invents a commitment.");
    }
    await delay(1_000);
  }
  throw new Error("customer follow-up did not complete within 420000ms");
}
export async function run({ page, goto, intro, click, beat, say, clearCaption, checkpoint, runtimeCheckpoint, aha, expect, type, wait }) {
  if (!prepared) await prepare({ page });
  const { session } = prepared;
  await goto(`/w/default/sessions/${session.id}`);
  await intro("Draft a customer follow-up from call notes, using the date you confirm.", "You confirm the date. The Agent prepares the draft.");
  await say("Fictional call notes. Real model and file access.", 3000);
  const file = await uploadConversationFile({
    page, expect, click, name: customerCall.filename, content: customerCall.content,
    onPreview: async selectedContent => {
      await checkpoint("the viewer inspects the actual uploaded call notes before the first request", async () => {
        await expect(selectedContent).toContainText("29 October");
        await expect(selectedContent).toContainText("2 November");
        await expect(selectedContent).toContainText(/FICTIONAL/);
      });
      await beat("The customer wants an earlier date than the team can offer.", selectedContent, 4200);
    },
  });
  const composer = page.getByLabel(/Message to agent|给 Agent 的消息/);
  await expect(composer).toBeEnabled({ timeout: 60_000 });
  await checkpoint("the first conversation starts without a prepared answer", async () => {
    await expect(page.locator('[data-role="assistant"]')).toHaveCount(0);
  });
  await type(composer, FIRST_REQUEST, { sequentialLimit: 240, delay: 34 });
  await runtimeCheckpoint("the uploaded notes produce a real clarification", async () => {
    await composer.press("Enter");
    await waitForCustomerReply(page, session);
  });
  await checkpoint("the Session receives the exact call notes as a read-only input", async () => {
    const response = await page.request.get(`${BACKEND}/v1/sessions/${session.id}/resources`, { headers: MANAGED_HEADERS });
    await requireOk(response, "Session customer-note provenance readback");
    expect((await response.json()).data).toEqual(expect.arrayContaining([
      expect.objectContaining({ file_id: file.id, mount_path: EVIDENCE_PATH }),
    ]));
  });
  const readCard = page.getByRole("region", { name: /Tool read|工具 read/, exact: true }).first();
  await expect(readCard).toBeVisible({ timeout: 15_000 });
  const report = page.locator('[data-role="assistant"]').last();
  await checkpoint("the Agent asks about the conflicting date instead of promising it", async () => {
    expect(customerClarificationMatches(await report.innerText())).toBe(true);
  });
  await beat("It asks you to choose the date before making a promise.", report, 3600);
  await expect(composer).toBeEnabled({ timeout: 60_000 });
  const beforeFollowUp = await page.request.get(`${BACKEND}/v1/sessions/${session.id}/events`, { headers: MANAGED_HEADERS });
  await requireOk(beforeFollowUp, "customer follow-up original event identities");
  const previousEventIds = new Set((await beforeFollowUp.json()).data.map((event) => event.id));
  const priorAssistantMessages = await page.locator('[data-role="assistant"]').count();
  await type(composer, FOLLOW_UP, { sequentialLimit: 240, delay: 34 });
  await beat("Offer 2 November. Keep the internal notes private.", composer, 2800);
  await runtimeCheckpoint("the date decision produces a fresh email draft in the same conversation", async () => {
    await composer.press("Enter");
    await waitForCustomerReply(page, session, previousEventIds);
  }, { requireStreaming: true });
  const followUp = responseBody(page.locator('[data-role="assistant"]').last());
  await checkpoint("the complete customer email is readable and remains a draft", async () => {
    await expect.poll(() => page.locator('[data-role="assistant"]').count()).toBeGreaterThan(priorAssistantMessages);
    await followUp.scrollIntoViewIfNeeded({ timeout: 10_000 });
    await expect(followUp).toBeInViewport({ ratio: 0.99 });
    expect(customerEmailTextMatches(await followUp.innerText())).toBe(true);
  });
  await beat("Review the agreed scope, offered date and customer's next action.", followUp, 6200);
  await beat("The email is a draft. You decide when to send.", followUp, 3000);
  await goto(`/w/default/sessions/${session.id}`);
  await checkpoint("the finished email survives navigation without a stale Stop action", async () => {
    await expect(page.locator('[data-role="user"]').first()).toContainText(FIRST_REQUEST, { timeout: 15_000 });
    await expect(page.getByText(FOLLOW_UP, { exact: true })).toBeVisible();
    await expect(page.locator('[data-role="assistant"]').last()).toContainText(/Draft only|Not sent/i);
    await expect.poll(async () => {
      const response = await page.request.get(`${BACKEND}/v1/sessions/${session.id}`, { headers: MANAGED_HEADERS });
      await requireOk(response, "customer follow-up terminal Session readback");
      return (await response.json()).status;
    }, { timeout: 15_000 }).toBe("idle");
    await expect(page.getByRole("button", { name: /Stop run|Recover run/ })).toHaveCount(0);
  });
  await beat("Notes, your decision and the email stay in this conversation.", page.locator('[data-role="assistant"]').last(), 3600);
  await clearCaption();
  await aha(story.aha, 4200);
  await wait(400);
  await clearCaption();
}
