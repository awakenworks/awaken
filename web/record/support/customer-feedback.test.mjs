import assert from "node:assert/strict";
import { test } from "node:test";

test("scheduled feedback needs grounded counts and a proposed action", async () => {
  // DT-FEEDBACK: C1 total18, C2 top12/sign-in, C3 actionable result, C4 no
  // fabricated fix. R1 C1..C4 within120 words accepts; each missing fact,
  // invented completion or excessive length refuses. Capture additionally
  // checks the actual native read, exact Deployment and Run/Session binding.
  const { weeklyFeedbackMatches } = await import("./customer-feedback.mjs");
  const valid = "Feedback: 18 mentions. Top priority: Login redirect loop, 12 mentions, blocks sign-in. Next action: investigate the sign-in logs.";
  assert.equal(weeklyFeedbackMatches(valid), true);
  for (const text of [valid.replace("18", "17"), valid.replace("12", "11"),
    valid.replace("Login redirect loop", "Unknown"), valid.replaceAll("sign-in", "unknown"),
    valid.replace("Next action", "Unknown"), valid + " We fixed the issue.",
    valid + " extra".repeat(120)]) assert.equal(weeklyFeedbackMatches(text), false, text);
});
