import { setTimeout as delay } from "node:timers/promises";
import { closeAgentDrawers, openAgentConfiguration } from "../../e2e/agent-editor-journey.ts";
import { LIVE_MODEL_ID, configureLiveModel } from "../support/models.mjs";
import { BACKEND, createManagedSession, publishAgent, putAgent, requireJson } from "../support/control-plane.mjs";
import { MANAGED_HEADERS } from "../support/betas.mjs";
import { customerTeam, customerTeamInstructions, customerTeamEvidenceDefects, customerTeamReport, completeTeamPage } from "../support/customer-team.mjs";
import { responseBody } from "../support/ui-locators.mjs";

export const story = {
  title: "Two specialists, one customer follow-up",
  next_step: "Choose specialists for a task, then inspect their actual replies.",
  job: "Check customer commitments with two specialists before drafting the email",
  stakes: "Dates and required materials must both be checked; a delegation receipt is not a completed review.",
  handoff: "A person reviews the parent email and can reopen both contributing child threads. Nothing is sent.",
  promise: "Select two published specialists, bound their work, and inspect one combined email draft.",
  effect: "The published coordinator starts two actual child threads and incorporates their completed replies.",
  aha: "One customer email, with both specialist checks behind it.",
  loyalty: "Keep the team's checked commitments and their original thread identities together.",
  satisfaction: "The email includes the confirmed date and assets without leaking internal staffing.",
  advocacy: "Open the specialist evidence instead of trusting a coordinator's unsupported claim.",
};
let prepared;

export async function prepare({ page }) {
  await configureLiveModel(page);
  for (const specialist of customerTeam.specialists) {
    await putAgent(page, specialist.id, { id: specialist.id, name: specialist.name,
      model: { id: LIVE_MODEL_ID }, system: specialist.instructions,
      tools: [], mcp_servers: [], skills: [], plugins: [], plugin_config: {},
      context_policy: { kind: "keep_all" }, multiagent: null, max_steps: 4 });
    await publishAgent(page, specialist.id);
  }
  await putAgent(page, customerTeam.coordinator, {
    id: customerTeam.coordinator, name: "Customer onboarding lead", model: { id: LIVE_MODEL_ID },
    system: customerTeamInstructions,
    tools: [], mcp_servers: [], skills: [], plugins: [], plugin_config: {},
    context_policy: { kind: "keep_all" }, multiagent: null, max_steps: 10,
  });
  prepared = true;
}

async function readTeam(page, sessionId) {
  const base = `${BACKEND}/v1/sessions/${encodeURIComponent(sessionId)}`;
  const directory = await requireJson(await page.request.get(`${base}/threads?limit=1000`, { headers: MANAGED_HEADERS }), "team thread roster");
  const threads = completeTeamPage(directory, "team thread roster");
  const eventsByThread = {};
  for (const thread of threads) {
    const history = await requireJson(await page.request.get(`${base}/threads/${encodeURIComponent(thread.id)}/events?limit=1000`, { headers: MANAGED_HEADERS }), "team thread history");
    eventsByThread[thread.id] = completeTeamPage(history, "bounded team thread history");
  }
  const primary = threads.find(thread => thread.parent_thread_id == null);
  const parentReply = (eventsByThread[primary?.id] ?? []).filter(event => event.type === "agent.message")
    .at(-1)?.content?.map(part => part.text ?? "").join("\n") ?? "";
  return { threads, eventsByThread, parentReply };
}

export async function run({ page, goto, intro, say, beat, click, type, expect, runtimeCheckpoint, checkpoint, clearCaption, aha, wait }) {
  if (!prepared) throw new Error("team prerequisites were not prepared");
  await goto(`/w/default/agents/${customerTeam.coordinator}`);
  await intro("Check customer commitments with two specialists before drafting the reply.", "Check the date and required materials before you review the reply.");
  await say("Fictional brief. Two actual specialist runs check the details.", 3600);
  await openAgentConfiguration(page, "orchestration", undefined, click);
  for (const specialist of customerTeam.specialists) {
    await page.getByLabel("Add a published specialist").selectOption(specialist.id);
    await click(page.getByRole("button", { name: "Add", exact: true }));
  }
  await beat("The lead may use only these two published specialists.", page.getByRole("list", { name: "Auxiliary Agent roster" }), 3600);
  await page.getByLabel("Budget profile", { exact: true }).selectOption("custom");
  for (const [label, value] of [["Maximum depth", "2"], ["Maximum parallel", "2"], ["Maximum total", "4"]]) {
    await type(page.getByLabel(label, { exact: true }), value);
  }
  await beat("Bound depth, simultaneous children and total delegations.", page.getByLabel("Maximum parallel", { exact: true }), 3400);
  await closeAgentDrawers(page, undefined, click);
  await click(page.locator(".agent-editor-header").getByRole("button", { name: /^Publish$|^发布$/ }));
  const review = page.getByRole("dialog", { name: /Publish changes|发布改动/ });
  await beat("Review this team before new Sessions can use it.", review.getByRole("heading", { name: /Publish changes|发布改动/ }), 3400);
  const publication = page.waitForResponse(response => response.request().method() === "POST"
    && new URL(response.url()).pathname.endsWith(`/config/agents/${customerTeam.coordinator}/publish`));
  await click(review.getByRole("button", { name: /Publish|发布/, exact: true }));
  await requireJson(await publication, "team publication");
  const saved = await requireJson(await page.request.get(`${BACKEND}/v1/config/agents/${customerTeam.coordinator}`), "team draft readback");
  expect(saved.delegation_limits).toEqual({ max_depth: 2, max_parallel: 2, max_total: 4 });
  const session = await createManagedSession(page, { agent: customerTeam.coordinator, title: "Two checks for Maya's follow-up" }, MANAGED_HEADERS);
  await goto(`/w/default/sessions/${session.id}`);
  const composer = page.getByLabel(/Message to agent|给 Agent 的消息/);
  await type(composer, customerTeam.request, { sequentialLimit: 500, delay: 24 });
  let observed;
  await runtimeCheckpoint("two actual specialist threads return their original reports", async () => {
    await composer.press("Enter");
    const deadline = Date.now() + 420_000;
    let defects = [];
    while (Date.now() < deadline) {
      observed = await readTeam(page, session.id);
      defects = customerTeamEvidenceDefects(observed);
      if (defects.length === 0) return;
      // Once the original reports and their exact lineage are complete, a
      // finished email-format error cannot fix itself by polling longer.
      // Offer one visible user edit; final admission still uses the unchanged
      // full facts/privacy/word-count and exactly-two-dispatch oracle below.
      if (defects.length === 1 && defects[0] === "parent_email_facts_or_privacy"
        && observed.threads.find(thread => thread.parent_thread_id == null)?.status === "idle") return;
      await delay(1000);
    }
    throw new Error(`customer team result incomplete: ${defects.join(", ")}`);
  }, { requireStreaming: true });
  if (customerTeamEvidenceDefects(observed).length) {
    await say("The checks returned. Remove the lead's extra explanation before using the email.", 3400);
    await type(composer, "Use the two reports already returned. Give me only the email, starting Subject:. No verification notes or new specialist calls.", { sequentialLimit: 500, delay: 24 });
    await runtimeCheckpoint("a visible edit corrects the email using the same two specialist reports", async () => {
      await composer.press("Enter");
      const deadline = Date.now() + 60_000;
      while (Date.now() < deadline) {
        observed = await readTeam(page, session.id);
        if (customerTeamEvidenceDefects(observed).length === 0) return;
        await delay(1000);
      }
      throw new Error(`customer team correction incomplete: ${customerTeamEvidenceDefects(observed).join(", ")}`);
    });
  }
  expect(customerTeamEvidenceDefects(observed)).toEqual([]);
  const answer = responseBody(page.locator('[data-role="assistant"]').last());
  await beat("The email includes the checked date and materials. Nothing was sent.", answer, 4800);
  await click(page.getByRole("link", { name: /^(?:Trace|Activity)$/, exact: true }));
  const selector = page.getByRole("navigation", { name: "Execution threads" });
  for (const specialist of customerTeam.specialists) {
    await click(selector.getByRole("link", { name: new RegExp(specialist.name) }));
    const child = page.getByRole("region", { name: specialist.name, exact: true });
    await checkpoint(`${specialist.name} retains its original child identity and reply`, async () => {
      await expect(child).toBeVisible();
      expect(observed.threads.filter(thread => thread.agent?.id === specialist.id)).toHaveLength(1);
    });
    const thread = observed.threads.find(thread => thread.agent?.id === specialist.id);
    const reply = customerTeamReport({ primary: observed.threads.find(thread => thread.parent_thread_id == null), child: thread, eventsByThread: observed.eventsByThread });
    const contribution = child.locator(`[id="event-${reply.id}"] .trace-excerpt`);
    await expect(contribution).toHaveCount(1);
    const request = child.locator("details.trace-request").filter({ has: contribution });
    if (await request.count() && await request.getAttribute("open") === null) {
      await click(request.locator("summary"));
    }
    await expect(contribution).toBeVisible();
    await beat(`Inspect ${specialist.name}'s actual contribution.`, contribution, 3200);
  }
  await click(page.getByRole("link", { name: /^(?:Conversation|Chat)$/, exact: true }));
  await wait(800);
  await clearCaption();
  await aha(story.aha, 4400);
}
