/** Approval wait shared by the existing authoring proof and public story.
 * The visible console owns approval, persistence and draft identity. */
async function approveUntil(page, ready, interact, wait, failure) {
  const deadline = Date.now() + 90_000;
  let approvals = 0;
  while (Date.now() < deadline) {
    const result = await ready();
    if (result) return { result, approvals };
    const allow = page.locator(".assistant-fab-panel").getByRole("button", { name: /^Allow$|^允许$/ }).last();
    if (await allow.isVisible().catch(() => false)) {
      await interact(allow);
      approvals += 1;
      await wait(700);
      continue;
    }
    await wait(300);
  }
  throw new Error(failure);
}

export async function approveUntilDraft(page, openBtn, interact, wait) {
  return (await approveUntil(page, async () => await openBtn.first().isVisible().catch(() => false) && await authoringReady(page), interact, wait,
    "Assistant did not produce an operator-approved draft within 90 seconds")).approvals;
}

/** Wait for a changed owner generation, never for a prior chip to reappear. */
export async function approveUntilRevision(page, read, generation, interact, wait) {
  return (await approveUntil(page, async () => {
    const current = await read();
    return current.generation > generation && await authoringReady(page) ? current : undefined;
  }, interact, wait, "Assistant did not update the same Agent draft within 90 seconds")).result;
}

async function authoringReady(page) {
  // An empty composer intentionally disables Send even after the Session has
  // settled. Read the transcript's existing accessible activity projection;
  // neither emptiness nor a prior Draft chip is a Run-completion witness.
  return await page.locator(".assistant-fab-panel").getByRole("log")
    .getAttribute("aria-busy").catch(() => null) === "false";
}

/** Semantic admission for the author's actual question/reply Preview. */
export function clarifiesMissingAgentDate(text) {
  return /date|when/i.test(text) && /\?/.test(text) && !/Subject\s*:|Dear\s+Maya/i.test(text);
}

export function agentAuthoringTrialDefects({ clarification, reply }) {
  const defects = [];
  if (!clarifiesMissingAgentDate(clarification)) defects.push("missing_date_question");
  if (!reply || !/Maya/.test(reply) || !/20/.test(reply) || !/600/.test(reply)
    || !/2 November|November 2|Nov(?:ember)?\.? 2|2 Nov/.test(reply)) defects.push("customer_facts");
  if ((reply ?? "").trim().split(/\s+/).length > 80) defects.push("word_limit");
  return defects;
}
