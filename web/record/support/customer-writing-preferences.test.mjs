import assert from "node:assert/strict";
import { test } from "node:test";
import { durablePolicy, hasWritingPreferenceFacts } from "./customer-writing-preferences.mjs";

test("Memory preference evidence accepts both actual facts independently of formatting", () => {
  // DT-PREF: C1 British English; C2 one clear next action; C3 neither negated.
  // R1 prose, observed real bullet format, or reversed fact order -> accept;
  // R2 missing/contradicted fact or empty content -> refuse. The native path,
  // successful tool receipt, archive persistence and fresh recall remain
  // independent live gates; matching prose cannot substitute for any of them.
  for (const text of [durablePolicy,
    "Team writing preference for customer follow-ups:\n- Use British English.\n- End each follow-up with one clear next action.\n",
    "End with one clear next action. Use British English."])
    assert.equal(hasWritingPreferenceFacts(text), true, text);
  for (const text of ["", "Use British English.", "End with one clear next action.",
    durablePolicy + " Use American English.", "Do not use British English. End with one clear next action.",
    "Use British English, without next action.", "Use British English. Do not end with one clear next action."])
    assert.equal(hasWritingPreferenceFacts(text), false, text);
});
