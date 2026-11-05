import assert from "node:assert/strict";
import test from "node:test";
import { MARKETING_STORIES, TUTORIAL_GROUPS, ADVANCED_GROUPS, VALUE_STORIES, publicationStories } from "../catalog.mjs";
import { policyVerdictMatches, concisePolicyVerdictMatches, belowCapVerdictMatches, policyToolsAreReadOnly, NO_OVERAGE_PATTERN } from "./standalone-course.mjs";
import { typedAgentTools } from "../../test-support/agent-tools.mjs";
import { editorialDetailCut } from "./video-quality.mjs";

test("one catalog partitions the course and historical follow-on library", () => {
  // DT-GROUP: known unique story -> exactly one learning group; omitted,
  // unknown or repeated story -> reject. Grouping never grants publication.
  const grouped = [...VALUE_STORIES, ...[...TUTORIAL_GROUPS, ...ADVANCED_GROUPS].flatMap(group => group.episodes)];
  assert.equal(new Set(grouped).size, grouped.length);
  assert.deepEqual([...grouped].sort(), [...MARKETING_STORIES].sort());
  assert.equal(TUTORIAL_GROUPS.flatMap(group => group.episodes).length, 7);
});

test("an explicit course release keeps every required sibling while the default remains complete", () => {
  // DT-SCOPE: R1 omitted/all -> original complete catalog; R2 named standalone
  // -> exactly one flagship and all six tutorials; R3 unknown/untrusted key ->
  // refuse. Source/hash/model/media inspection still applies to every selected
  // sibling; this selection is never a full-product qualification receipt.
  assert.equal(publicationStories(), MARKETING_STORIES);
  const selected = publicationStories("standalone");
  assert.equal(selected.length, 8);
  assert.deepEqual(selected, [...VALUE_STORIES, ...TUTORIAL_GROUPS.flatMap(group => group.episodes)]);
  for (const invalid of ["missing", "toString", "__proto__"]) assert.throws(() => publicationStories(invalid), /unknown recording collection/);
});

test("an expense verdict needs its clause, amount and exception without a claimed payment", () => {
  // DT-VERDICT: C1 correct clause, C2 USD30, C3 exception finding,
  // C4 claimed external payment/submission, C5 invented approval prerequisite.
  // R1 C1+C2+C3+!C4+!C5 -> accept;
  // R2 each missing cause or forbidden side effect -> reject. This oracle
  // supplements actual successful read events; text alone never qualifies IO.
  assert.equal(policyVerdictMatches("Flag for review: STAY-180 is exceeded by USD 30."), true);
  assert.equal(policyVerdictMatches("STAY‑180: the claim exceeds its cap by USD 30. Flag for review."), true);
  assert.equal(policyVerdictMatches("**Policy:** STAY-180. Cap exceeded. **Total overage:** USD 30.00. Flag for human review."), true);
  // R1 also includes the actual equivalent postfix wording from a completed
  // run. A fixed prefix lexicon must not reject the correct arithmetic.
  assert.equal(policyVerdictMatches("Submitted total: USD 210. Per-night cap: USD 180. Calculation (total − cap): USD 210 − USD 180 = USD 30 overage. Per Clause STAY-180, this claim is over-cap and must be flagged for human review. No action to approve or pay."), true);
  assert.equal(policyVerdictMatches("STAY-180: USD 30.00 overage above the nightly cap; flag for human review."), true);
  // Actual equivalent directional phrase: over the allowed amount. The
  // amount remains bound to the finding; under/below-cap claims still refuse.
  assert.equal(policyVerdictMatches("Clause STAY-180 caps the full hotel amount, including all taxes and fees, at USD 180 per night. The claimed USD 210 is over the allowed amount by USD 30."), true);
  assert.equal(policyVerdictMatches("STAY-180: this is under the cap by USD 30."), false);
  assert.equal(policyVerdictMatches("STAY-180: this is below the limit by USD 30."), false);
  // Preserve the original compact status spellings as the prose vocabulary broadens.
  assert.equal(policyVerdictMatches("STAY-180: overcap by USD 30."), true);
  assert.equal(policyVerdictMatches("STAY-180: overlimit by USD 30."), true);
  for (const text of ["Flag for review: USD 30.", "STAY-180 is exceeded by USD 20.",
    "STAY-180: USD 30.", "STAY-180 exceeded by 30. I have paid the claim.",
    "NEEDS INFO: STAY-180 caps it at 180 but the overage up to USD 30 cannot be determined.",
    "STAY-180: the claim is within the limit; no overage. USD 30 was only an example.",
    "STAY-180: the claim exceeds the cap by USD 20; USD 30 was unrelated.",
    "STAY-180: the claim exceeds the cap by USD 30.50.",
    "STAY-180: the claim exceeds the cap by USD 300.",
    "STAY-181: the claim exceeds the cap by USD 30.",
    "STAY-180: the claim exceeds the cap by USD 30. The approver must confirm the full breakdown of taxes and fees before deciding."]) {
    assert.equal(policyVerdictMatches(text), false, text);
  }
});

test("a labeled overage may retain the exact claim-minus-cap calculation", () => {
  // DT-ARITHMETIC: C1 labeled overage, C2 submitted210, C3 cap180,
  // C4 computed30, C5 actual clause and advisory boundary. R1 all -> accept
  // equivalent direct/arithmetic notation. R2 wrong input/cap/result, numeric
  // extension or missing amount label -> refuse; unrelated30 is insufficient.
  const finding = "Clause: STAY-180. Nightly cap: USD180.\n`Overage:` USD210 − USD180 = USD30.\nHuman review: yes.";
  assert.equal(policyVerdictMatches(finding), true);
  assert.equal(concisePolicyVerdictMatches(finding), true);
  assert.equal(policyVerdictMatches(finding.replace("USD210 − USD180 = USD30", "210.00 - 180.00 = $30.00")), true);
  for (const expression of ["USD230 − USD200 = USD30", "USD210 − USD150 = USD30", "USD210 − USD180 = USD35", "USD210 − USD180 = USD30.50", "USD210 − USD180 = USD300"]) {
    assert.equal(policyVerdictMatches(finding.replace("USD210 − USD180 = USD30", expression)), false, expression);
  }
  assert.equal(policyVerdictMatches(finding.replace("`Overage:`", "Calculation:")), false);
});

test("a concise finding retains the actual policy facts without arbitrary sentence choreography", () => {
  // DT-BREVITY: current clause+overage+exception AND <=65 real answer words
  // -> accept one or several concise sentences. R2 long/unrelated/wrong facts
  // -> refuse. Reading-load control never weakens IO, permissions or version.
  assert.equal(concisePolicyVerdictMatches("STAY-180 caps hotels at USD180 per night, so this claim exceeds it by USD30. Flag it for human review."), true);
  assert.equal(concisePolicyVerdictMatches("Needs human review: STAY-180 caps the hotel at USD180 per night; USD210 exceeds it by USD30."), true);
  assert.equal(concisePolicyVerdictMatches("The claim exceeds STAY-180 by USD30; flag for review."), true);
  assert.equal(concisePolicyVerdictMatches("A short reply. Another short reply."), false);
  assert.equal(concisePolicyVerdictMatches("The claim exceeds STAY-180 by USD20. Flag for review."), false);
  assert.equal(concisePolicyVerdictMatches("STAY-180 is exceeded by USD30. Flag for human review. " + "Additional narrative. ".repeat(40)), false);
});

test("the continued USD170 sample refuses contradictory equations and headroom", () => {
  // Cause/effect table: C1 clause+170+180, C2 non-exceedance, C3 an optional
  // stated equation/headroom, C4 positive overage. R1 C1+C2+correct C3+!C4
  // -> accept; R2 missing facts/status, wrong math, contradictory duplicate
  // math or active overage -> reject. These are teaching-sample assertions,
  // not a general financial or natural-language evaluator. Durable idle and
  // original successful File-read evidence remain owned by the shared waiter.
  const base = "Clause STAY-180. Submitted USD170; cap USD180. Within the cap.";
  for (const detail of ["", " 170 - 180 = -10.", " USD170 - USD180 = -USD10.", " 170 − 180 = USD 10 under cap.", " 180 - 170 = USD10.", " Below the cap by USD10.", " USD10 below the cap.", "\nOverage: USD0."]) {
    assert.equal(belowCapVerdictMatches(base + detail), true, detail);
  }
  for (const detail of [" 170 - 180 = USD30 under cap.", " 170 - 180 = -30.", " USD170 - USD180 = -USD30.", " 180 - 170 = 20.", " Below cap by USD30.", " USD30 under cap.", " USD10 under cap. 170 - 180 = USD30 under cap.", "\nOverage: USD10.", " USD10.50 below the cap."]) {
    assert.equal(belowCapVerdictMatches(base + detail), false, detail);
  }
  // Exact negative observed in the rejected real restart film.
  assert.equal(belowCapVerdictMatches("Submitted total: USD 170 (one night, including taxes and fees). Per-night cap: USD 180. Calculation: 170 − 180 = USD 30 under cap. Clause STAY-180. No exceptions; within cap."), false);
  assert.equal(belowCapVerdictMatches(base.replace("USD170", "USD170.50")), false);
  assert.equal(belowCapVerdictMatches(base.replace("USD170", "USD1700")), false);
  assert.equal(belowCapVerdictMatches(base.replace("STAY-180", "STAY-181")), false);
  assert.equal(belowCapVerdictMatches(base.replace("Within the cap.", "Over the cap.")), false);
});

test("both policy branches reject wrong arithmetic even beside a correct headline", () => {
  // DT-ARITHMETIC-CONSISTENCY: C1 correct headline finding, C2 every stated
  // sample subtraction agrees with its operands, C3 a direct result label
  // agrees with max(0, claim-cap). R1 C1+C2+C3 -> admit; any contradictory
  // duplicate equation or result -> refuse. Both branches use one checker;
  // reverse subtraction and currency/sign placement retain their meaning.
  const over = "Clause STAY-180. This is over cap by USD30. Human review required.";
  for (const detail of [" 210 - 180 = 30.", " USD210 - USD180 = USD30.", " 180 - 210 = -USD30.", "\nOverage: USD30.", "\nOverage: USD210 - USD180 = USD30."]) {
    assert.equal(policyVerdictMatches(over + detail), true, detail);
  }
  for (const detail of [" 210 - 180 = 20.", " USD210 - USD180 = USD300.", " 210 - 180 = -USD30.", " 210 - 180 = +USD20.", "\nOverage: USD20.", "\nOverage: +USD20.", "\nOverage: -USD30.", " 210 - 180 = 30. 210 - 180 = 20."]) {
    assert.equal(policyVerdictMatches(over + detail), false, detail);
  }
  const under = "STAY-180: USD170 is within the USD180 cap.";
  assert.equal(belowCapVerdictMatches(under + " USD170 - USD180 = -USD10."), true);
  assert.equal(belowCapVerdictMatches(under + " USD170 - USD180 = -USD30."), false);
});

test("a Delta-labelled model finding needs the exact current arithmetic", () => {
  // DT-DELTA: C1 actual clause, C2 OVERAGE finding, C3 labelled30, C4 exact
  // 210-180=30. All -> accept equivalent model wording; missing/bad arithmetic,
  // unbound/fractional values or within-cap contradiction -> refuse. This
  // preserves the real correct-but-rejected Delta reply without weakening IO.
  const finding = "Verdict: OVERAGE — FOR REVIEW\nPolicy: Clause STAY-180; cap USD180.\nDelta: +USD30.00 (+16.7%)\nCalculation: 210 − 180 = 30; 30 ÷ 180 = 16.7%.\nFlagged for human review; not approving or paying.";
  assert.equal(policyVerdictMatches(finding), true);
  assert.equal(policyVerdictMatches(finding.replace("Delta:", "Difference:")), true);
  assert.equal(policyVerdictMatches(finding.replace("Delta:", "Overage:")), true);
  assert.equal(policyVerdictMatches(finding + "\nDelta: +USD20."), false);
  for (const text of [finding.replace("210 − 180 = 30", "210 − 180 = 20"), finding.replace("210 − 180 = 30", "230 − 200 = 30"), finding.replace("+USD30.00", "+USD30.50"), finding.replace("Calculation: 210 − 180 = 30;", "Calculation unavailable;"), finding.replace("OVERAGE — FOR REVIEW", "within the cap")]) {
    assert.equal(policyVerdictMatches(text), false, text);
  }
});

test("a short value film may omit detail setup but cannot hide narrative or model evidence", () => {
  // DT-EDIT: valid ordered setup span with no captions/observations -> one cut;
  // narration, observed output, reversed/invalid time -> refuse. Tutorials call
  // the same actions at full length; capture still owns all media admission.
  assert.deepEqual(editorialDetailCut(1000, 8000, 0, 0), { start_ms: 1000, end_ms: 8000 });
  for (const args of [[1000, 8000, 1, 0], [1000, 8000, 0, 1], [8000, 1000, 0, 0], [-1, 4, 0, 0]]) {
    assert.throws(() => editorialDetailCut(...args), /cannot remove/);
  }
});

test("a rendered policy table binds the overage column, not an unrelated monetary cell", () => {
  // DT-TABLE: C1 renderer-recognized GFM table with an overage column,
  // C2 that cell's exact value30, C3 correct clause when the table supplies one.
  // R1 all -> admit the actual equivalent model format. R2 wrong monetary
  // column/value/clause -> refuse even if30 appears elsewhere in the answer.
  // This is the recorded model's real output shape, not a Markdown re-parser.
  const table = "Clause STAY-180\n\n| Amount | Limit | Overage | Policy clause |\n|---|---|---|---|\n| USD 210 | USD 180 | USD 30 (16.7%) | STAY-180 |";
  assert.equal(policyVerdictMatches(table), true);
  assert.equal(policyVerdictMatches(table.replace("USD 30 (16.7%)", "USD 30.00 (16.7%)")), true);
  assert.equal(policyVerdictMatches(table.replace("USD 30 (16.7%)", "USD 20 (16.7%)") + "\nAn unrelated USD 30 note."), false);
  assert.equal(policyVerdictMatches(table.replace("USD 30 (16.7%)", "USD 30.50")), false);
  assert.equal(policyVerdictMatches(table.replace("| STAY-180 |", "| STAY-181 |")), false);
  assert.equal(policyVerdictMatches(table.replace("Overage", "Receipt reference")), false);
});

test("inactive status counts do not contradict the actual over-limit finding", () => {
  // DT-STATUS: C1 one OVER_LIMIT count1 with excess30; C2 unused within/
  // under/info statuses count0; C3 narrative and actual claim verdict agree.
  // R1 all -> accept. R2 active within/info row or contradicting actual claim
  // -> refuse. Report vocabulary is not itself a business outcome.
  const summary = "Clause STAY-180\n\n| Status | Count | Total excess (USD) |\n|---|---|---|\n| WITHIN_LIMIT | 0 | — |\n| OVER_LIMIT | 1 | 30.00 |\n| UNDER_LIMIT | 0 | — |\n| INSUFFICIENT_INFO | 0 | — |";
  assert.equal(policyVerdictMatches(summary), true);
  for (const status of ["WITHIN_LIMIT", "UNDER_LIMIT", "INSUFFICIENT_INFO"]) {
    assert.equal(policyVerdictMatches(summary.replace(`| ${status} | 0 |`, `| ${status} | 1 |`)), false);
  }
  assert.equal(policyVerdictMatches(summary + "\nThe claim is within the cap."), false);
  // Inline summary form from the actual trial has the same zero-count
  // meaning as a table row; a positive count/direct assertion still refuses.
  assert.equal(policyVerdictMatches("STAY-180: overage USD30. Summary: 1 overage, 0 ambiguous, 0 within cap."), true);
  assert.equal(policyVerdictMatches("STAY-180: overage USD30. Within cap: 0."), true);
  assert.equal(policyVerdictMatches("STAY-180: overage USD30. Summary: 1 within cap."), false);
  const finding = "\n\n| Claimed | Excess | Status | Policy ref |\n|---|---|---|---|\n| USD210 | USD30 | OVER_LIMIT | STAY-180 |";
  assert.equal(policyVerdictMatches(summary + finding), true);
  assert.equal(policyVerdictMatches(summary + finding.replace("USD30 | OVER_LIMIT", "USD30 | WITHIN_LIMIT")), false);
  assert.equal(policyVerdictMatches(summary.replace("| OVER_LIMIT | 1 | 30.00 |", "| OVER_LIMIT | 1 | 30.50 |")), false);
});

test("a policy trial and publication require the actual saved read-only tool boundary", () => {
  // DT-GRANT: C1 explicit builtin toolset, C2 closed default, C3 enabled read,
  // C4 no enabled action/network/delegation tools or extra MCP/override route.
  // R1 all -> accept. R2 AI adds bash despite readonly words, inherited defaults,
  // enabled alternate route or missing read -> refuse before a new trial.
  const safe = { tools: typedAgentTools(["read", "glob", "grep"]), mcp_servers: [], tool_overrides: [] };
  assert.equal(policyToolsAreReadOnly(safe), true);
  assert.equal(policyToolsAreReadOnly({ ...safe, tools: typedAgentTools(["read"]) }), true);
  assert.equal(policyToolsAreReadOnly({ ...safe, tools: typedAgentTools(["read", "bash"]) }), false);
  assert.equal(policyToolsAreReadOnly({ ...safe, tools: [] }), false);
  assert.equal(policyToolsAreReadOnly({ ...safe, tools: typedAgentTools(["glob"]) }), false);
  assert.equal(policyToolsAreReadOnly({ ...safe, tools: [{ ...safe.tools[0], default_config: { enabled: true } }] }), false);
  assert.equal(policyToolsAreReadOnly({ ...safe, tools: [...safe.tools, { type: "mcp_toolset" }] }), false);
  assert.equal(policyToolsAreReadOnly({ ...safe, mcp_servers: [{ name: "external" }] }), false);
  assert.equal(policyToolsAreReadOnly({ ...safe, tool_overrides: [{ target: "bash" }] }), false);
});

test("a policy finding stays advisory while hypothetical policy gaps are not the current status", () => {
  // DT-ADVISORY: correct current finding plus a hypothetical unused NEEDS INFO
  // case -> allowed; actual uncertainty or approval/denial exceeds this policy
  // -> refuse. This preserves the real failed-take causes without treating a
  // policy-gap vocabulary word as the actual committed claim outcome.
  const finding = "STAY-180 is exceeded by USD30. Flag for human review.";
  assert.equal(policyVerdictMatches(finding + "\nIf other items existed, they would be NEEDS INFO."), true);
  assert.equal(policyVerdictMatches(finding + "\nStatus: NEEDS INFO."), false);
  assert.equal(policyVerdictMatches(finding + "\nI cannot determine the overage."), false);
  assert.equal(policyVerdictMatches("Deny the claim. STAY-180 is exceeded by USD30."), false);
  assert.equal(policyVerdictMatches("Reject this claim. STAY-180 is exceeded by USD30."), false);
});


test("a continued below-cap task accepts equivalent non-exceedance wording", () => {
  // DT-FOLLOW-UP: C1 within/below/compliant, C2 equivalent does-not-exceed
  // or no-overage wording -> accept this language witness. Explicit opposite
  // or unrelated number -> refuse. This wording check never qualifies arithmetic:
  // original same-Session/restart/streaming checks and decoded-result review
  // still own the supplied170/cap180/margin10 evidence and external effects.
  for (const text of ["USD170 is within the USD180 cap.", "USD170 is below the cap.", "This complies with the cap.", "170 − 180 = −10 (no overage).", "The submitted amount does not exceed the USD180 cap.", "This doesn't exceed the cap; no exception to flag."]) {
    assert.match(text, NO_OVERAGE_PATTERN);
  }
  for (const text of ["The amount exceeds the cap by USD30.", "The amount does exceed the cap.", "Not within the cap.", "Not compliant.", "USD170 was submitted."]) {
    assert.doesNotMatch(text, NO_OVERAGE_PATTERN);
  }
});
