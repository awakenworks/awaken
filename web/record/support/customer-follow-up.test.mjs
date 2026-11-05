import assert from "node:assert/strict";
import { test } from "node:test";

test("customer follow-up clarifies a conflicting date before drafting", async () => {
  // DT-CLARIFY: C1 both supplied dates; C2 one question seeking the person's
  // decision; C3 no premature email, sent claim or confirmed commitment.
  // R1 C1+C2+C3 and <=90 words accepts. R2 each missing fact, premature
  // draft/commitment or overlong answer refuses. Live capture still owns proof.
  const { customerClarificationMatches } = await import("./customer-follow-up.mjs");
  const valid = "Maya requested 29 October, but the team can offer 2 November. Should I propose 2 November?";
  assert.equal(customerClarificationMatches(valid), true);
  for (const text of [
    valid.replace("29 October", "an earlier date"), valid.replaceAll("2 November", "later"),
    valid.replace("?", "."), valid + " Subject: Follow-up", valid + " We sent it.",
    valid + " The date is confirmed.", valid + " extra".repeat(90),
  ]) assert.equal(customerClarificationMatches(text), false, text);
});

test("customer email needs a fresh reply, agreed facts and privacy", async () => {
  // DT-DRAFT: C1 new Agent event; C2 chosen date, scope, assets and due date;
  // C3 private staffing excluded, original rejected date excluded, unsent
  // draft boundary present. R1 all -> accept. R2 stale/missing identity,
  // wrong role, every omitted/changed fact, leaked internal note, sent claim
  // or overlong prose -> refuse. Equivalent date order remains valid.
  const { customerDraftMatches } = await import("./customer-follow-up.mjs");
  const previous = new Set(["clarification"]);
  const text = "Subject: Customer onboarding guide\nHi Maya, We agreed on a two-page onboarding guide. We can offer the first draft on 2 November. Please send the logo and screenshots by 28 October.\nDraft only. Not sent.";
  const event = { id: "email", type: "agent.message", content: [{ text }] };
  assert.equal(customerDraftMatches(event, previous), true);
  assert.equal(customerDraftMatches({ ...event, content: [{ text: text.replace("2 November", "November 2").replace("28 October", "October 28") }] }, previous), true);
  for (const invalid of [
    { ...event, id: "clarification" }, { ...event, id: undefined }, { ...event, type: "user.message" },
    ...["Subject:", "Maya", "two-page", "onboarding guide", "2 November", "28 October", "logo", "screenshots", "Draft only. Not sent."].map(part => ({ ...event, content: [{ text: text.replaceAll(part, "missing") }] })),
    ...[" Alex is on leave.", " We sent the email.", " The date is 29 October.", " extra".repeat(100)].map(part => ({ ...event, content: [{ text: text + part }] })),
  ]) assert.equal(customerDraftMatches(invalid, previous), false, JSON.stringify(invalid));
});


test("the controlled restart sample is a useful unsent customer email", async () => {
  // R1 source facts and draft-only boundary -> reusable controlled sample;
  // each wrong date, leaked internal note or sent claim is already refused
  // by the decision table above. Live restart owns the actual approval/write.
  const { customerCall, customerEmailTextMatches } = await import("./customer-follow-up.mjs");
  assert.equal(customerEmailTextMatches(customerCall.draftSample), true);
});
