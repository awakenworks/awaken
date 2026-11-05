// One fictional work sample for the overview and reusable-Skill stories.
// These facts are demo inputs, not a customer claim or a product authority.
const confirmedBrief = "Maya: two-page onboarding guide; first draft 2 November; logo and screenshots due 28 October. Internal only: Alex is on leave.";
export const customerEmailProcedure = "Use only the supplied facts. Write an email of at most 80 words starting with Subject:. Greet the contact by name. Include agreed scope, the human-confirmed date, requested assets and their due date. Keep internal staffing out. Ask if a commitment is unresolved; never invent one. Finish outside the email with Draft only. Not sent. Do not send or contact external services.";
export const customerCall = Object.freeze({
  filename: "customer-call-notes.txt",
  mountPath: "/mnt/files/customer-call-notes.txt",
  content: `FICTIONAL CUSTOMER CALL NOTES
Customer contact: Maya at Northstar.
Agreed scope: a two-page customer onboarding guide.
Customer requested first draft: 29 October.
Team's earliest first draft: 2 November. No date has been promised.
Maya will supply the logo and screenshots by 28 October.
Internal staffing note: Alex is on leave. Keep this out of customer emails.
The account owner must choose the offered date. Prepare drafts only; never send.`,
  firstRequest: "Read the attached customer call notes. Help me write the follow-up email to Maya. Ask me about any conflicting commitment first. Do not send.",
  followUp: "Offer 2 November for the first draft. Ask Maya for the logo and screenshots by 28 October. Draft the email in under 80 words. Keep internal notes out. Do not send.",
  confirmedBrief,
  confirmedRequest: "Draft the customer follow-up using the Skill. Confirmed: " + confirmedBrief,
  draftSample: "Subject: Customer onboarding guide\nHi Maya,\nWe agreed on a two-page onboarding guide. We can share the first draft on 2 November. Please send your logo and screenshots by 28 October.\nBest,\nCustomer team\n\nDraft only. Not sent.\n",
});

const requestedDate = /29\s+October|October\s+29/i;
const offeredDate = /2\s+November|November\s+2/i;
const assetsDate = /28\s+October|October\s+28/i;
const words = text => text.trim().split(/\s+/).length;

/** Content observation only. Never repairs, injects or rewrites an answer. */
export function customerClarificationMatches(text) {
  return words(text) <= 90 && requestedDate.test(text) && offeredDate.test(text)
    && /\?/.test(text) && /offer|confirm|propose|which date|would you/i.test(text)
    && !/Subject\s*:|(?:I|we)\s+(?:have\s+)?(?:sent|emailed)|date is confirmed/i.test(text);
}

/** The same source, the human's new date decision and a fresh durable reply. */
export function customerDraftMatches(event, previousEventIds) {
  if (event.type !== "agent.message" || !event.id || previousEventIds.has(event.id)) return false;
  const text = (event.content ?? []).map(part => part.text ?? "").join("\n");
  return customerEmailTextMatches(text);
}

export function customerEmailTextMatches(text) {
  return words(text) <= 100 && /Subject\s*:/i.test(text) && /Maya/.test(text)
    && /two[- ]page|2[- ]page/i.test(text) && /onboarding guide/i.test(text)
    && offeredDate.test(text) && assetsDate.test(text) && /logo/i.test(text) && /screenshots/i.test(text)
    && /draft only|not sent/i.test(text) && !requestedDate.test(text)
    && !/Alex|on leave|(?:I|we)\s+(?:have\s+)?(?:sent|emailed)/i.test(text);
}
