import assert from "node:assert/strict";
import { test } from "node:test";
import { customerTeam, customerTeamInstructions, customerTeamEvidenceDefects, customerTeamReport, completeTeamPage } from "./customer-team.mjs";
import { customerCall } from "./customer-follow-up.mjs";

function evidence() {
  const children = customerTeam.specialists.map((agent, index) => ({ id: `child-${index}`, parent_thread_id: "primary", session_id: "session", status: "idle", agent }));
  return { threads: [{ id: "primary", parent_thread_id: null, session_id: "session" }, ...children],
    eventsByThread: { "child-0": [
      { type: "agent.thread_message_received", from_session_thread_id: "primary", content: [{ text: customerCall.confirmedBrief }] },
      { id: "report-date", type: "agent.thread_message_sent", to_session_thread_id: "primary", content: [{ text: "Maya's two-page guide is due 2 November." }] }],
      "child-1": [
        { type: "agent.thread_message_received", from_session_thread_id: "primary", content: [{ text: customerCall.confirmedBrief }] },
        { id: "report-materials", type: "agent.thread_message_sent", to_session_thread_id: "primary", content: [{ text: "Logo and screenshots are due 28 October." }] }],
      primary: [
        ...customerTeam.specialists.map(agent => ({ type: "agent.tool_use", name: "send_message", input: { agent_id: agent.id, message: customerCall.confirmedBrief } })),
        { id: "report-date", type: "agent.thread_message_received", from_session_thread_id: "child-0", content: [{ text: "Maya's two-page guide is due 2 November." }] },
        { id: "report-materials", type: "agent.thread_message_received", from_session_thread_id: "child-1", content: [{ text: "Logo and screenshots are due 28 October." }] },
        { type: "agent.message", content: [{ text: customerCall.draftSample }] },
      ] },
    parentReply: customerCall.draftSample };
}

test("team evidence requires exact child lineage, actual replies and a grounded private-safe parent deliverable", () => {
  // C1 correct primary + two configured children; C2 both durable child
  // replies; C3 both exact child reports received by the parent BEFORE its
  // grounded email; C4 same Session and settled child. R1 all -> accept. Missing child,
  // foreign parent, send-only receipt or fabricated/private-leaking summary
  // must reject independently; no settings page alone is runtime evidence.
  assert.deepEqual(customerTeamEvidenceDefects(evidence()), []);
  const missing = evidence(); missing.threads.pop();
  assert.ok(customerTeamEvidenceDefects(missing).includes("expected_two_children"));
  const foreign = evidence(); foreign.threads[1].parent_thread_id = "another-session";
  assert.ok(customerTeamEvidenceDefects(foreign).includes("child_identity:customer-date-checker"));
  const receiptOnly = evidence(); receiptOnly.eventsByThread["child-1"] = [{ type: "agent.tool_result", content: [{ text: "accepted" }] }];
  assert.ok(customerTeamEvidenceDefects(receiptOnly).includes("child_reply:customer-materials-checker"));
  for (const parentReply of ["Done", customerCall.draftSample + " Alex is on leave."]) {
    assert.ok(customerTeamEvidenceDefects({ ...evidence(), parentReply }).includes("parent_email_facts_or_privacy"));
  }
  // Independent negative rows: a plausible email plus completed child text is
  // insufficient if the coordinator never received it, received another child's
  // report, or answered before the last report. Counts alone cannot qualify it.
  const noReport = evidence(); noReport.eventsByThread.primary.splice(3, 1);
  assert.ok(customerTeamEvidenceDefects(noReport).includes("parent_received_report:customer-materials-checker"));
  const wrongReport = evidence(); wrongReport.eventsByThread.primary[3].from_session_thread_id = "foreign-child";
  assert.ok(customerTeamEvidenceDefects(wrongReport).includes("parent_received_report:customer-materials-checker"));
  const early = evidence(); early.eventsByThread.primary.unshift(early.eventsByThread.primary.pop());
  assert.ok(customerTeamEvidenceDefects(early).includes("parent_reply_after_report:customer-materials-checker"));
  const running = evidence(); running.threads[1].status = "running";
  assert.ok(customerTeamEvidenceDefects(running).includes("child_not_settled:customer-date-checker"));
  const foreignSession = evidence(); foreignSession.threads[1].session_id = "foreign";
  assert.ok(customerTeamEvidenceDefects(foreignSession).includes("child_identity:customer-date-checker"));
  const extraRoot = evidence(); extraRoot.threads.push({ id: "foreign-root", parent_thread_id: null });
  assert.deepEqual(customerTeamEvidenceDefects(extraRoot), ["expected_one_primary"]);
  const unmatched = evidence(); unmatched.eventsByThread.primary.pop();
  assert.ok(customerTeamEvidenceDefects(unmatched).includes("parent_reply_source"));
  const staleInput = evidence(); staleInput.eventsByThread["child-0"][0].content[0].text = customerCall.confirmedBrief.replace("2 November", "5 November");
  assert.ok(customerTeamEvidenceDefects(staleInput).includes("child_input:customer-date-checker"));
  const missingInput = evidence(); missingInput.eventsByThread["child-1"].shift();
  assert.ok(customerTeamEvidenceDefects(missingInput).includes("child_input:customer-materials-checker"));
});

test("child sent and parent received projections must identify the same completed report", () => {
  // Cause/effect decision table: R1 canonical Sent(to primary)+Received(from
  // child) share nonempty fact id and exact payload -> accept, no duplicate
  // agent.message required. R2 agent.message/tool receipt alone; R3 missing or
  // foreign fact id; R4 wrong destination; R5 matching facts but changed payload
  // -> reject. Full lineage, completion and ordering constraints are above.
  const original = evidence();
  assert.equal(customerTeamReport({ primary: original.threads[0], child: original.threads[1], eventsByThread: original.eventsByThread }).id, "report-date");
  for (const [label, mutate, defect] of [
    ["R2 ordinary child message", x => { x.eventsByThread["child-0"][1].type = "agent.message"; }, "child_reply:customer-date-checker"],
    ["R3 foreign received id", x => { x.eventsByThread.primary[2].id = "another-report"; }, "parent_received_report:customer-date-checker"],
    ["R3 absent sent id", x => { delete x.eventsByThread["child-0"][1].id; }, "child_reply:customer-date-checker"],
    ["R4 wrong destination", x => { x.eventsByThread["child-0"][1].to_session_thread_id = "foreign-primary"; }, "child_reply:customer-date-checker"],
    ["R5 changed payload", x => { x.eventsByThread.primary[2].content[0].text += " Not verified."; }, "parent_received_report:customer-date-checker"],
  ]) {
    const candidate = evidence(); mutate(candidate);
    assert.ok(customerTeamEvidenceDefects(candidate).includes(defect), label);
  }
});

test("the bounded sample rejects follow-up polling and keeps the final reply directly usable", () => {
  // Causes: C1 configured one-shot dispatch count/target; C2 final reply has
  // grounded facts but adds commentary, private facts or excess words. Rules:
  // R1 exactly one initial send per specialist + only bounded customer draft
  // -> accept; R2 extra/missing/duplicate/existing-thread sends -> reject;
  // R3 prefixed/suffixed commentary, >=80 words or private leakage -> reject.
  // This constraint belongs to this demonstration, not to the product's
  // general follow-up feature. Never edit provider output to make it pass.
  for (const mutate of [
    x => x.eventsByThread.primary.push({ type: "agent.tool_use", name: "send_message", input: { session_thread_id: "child-0", message: "Any update?" } }),
    x => x.eventsByThread.primary.shift(),
    x => { x.eventsByThread.primary[1].input.agent_id = customerTeam.specialists[0].id; },
    x => { x.eventsByThread.primary[0].input.session_thread_id = "child-0"; },
  ]) {
    const candidate = evidence(); mutate(candidate);
    assert.ok(customerTeamEvidenceDefects(candidate).includes("specialist_dispatches"));
  }
  for (const reply of ["Both specialists checked.\n" + customerCall.draftSample,
    customerCall.draftSample + "Word count: 45", customerCall.draftSample + "Alex was excluded.",
    customerCall.draftSample.replace("Best,", "Details ".repeat(80) + "Best,")]) {
    const candidate = evidence(); candidate.parentReply = reply; candidate.eventsByThread.primary.at(-1).content[0].text = reply;
    assert.ok(customerTeamEvidenceDefects(candidate).includes("parent_email_facts_or_privacy"));
  }
});

test("task facts come from the supplied brief rather than answer hints in role prompts", () => {
  // Input-provenance rule: reusable roles may name tools and responsibilities,
  // but not this sample's customer/date/private facts. Correct output without
  // the actual original child input is rejected by the independent cases above.
  for (const prompt of [customerTeamInstructions, ...customerTeam.specialists.map(agent => agent.instructions)]) {
    assert.doesNotMatch(prompt, /\bMaya\b|\bAlex\b|November|October/);
  }
});

test("one visible parent edit must retain both original reports and the full delivery oracle", () => {
  // R1 both exact reports but prefixed verification commentary -> reject the
  // deliverable; R2 a later user edit yields only the grounded email -> accept
  // using the SAME child facts/identities; R3 editing restarts a specialist ->
  // reject, even if the new parent prose looks correct. No output is rewritten
  // in the recording; these are explicitly synthetic causal oracle inputs.
  const original = evidence();
  original.parentReply = "Both specialist reports have returned.\n" + customerCall.draftSample;
  original.eventsByThread.primary.at(-1).content[0].text = original.parentReply;
  assert.deepEqual(customerTeamEvidenceDefects(original), ["parent_email_facts_or_privacy"]);
  original.eventsByThread.primary.push(
    { type: "user.message", content: [{ text: "Use the existing reports. Only the email." }] },
    { type: "agent.message", content: [{ text: customerCall.draftSample }] },
  );
  original.parentReply = customerCall.draftSample;
  assert.deepEqual(customerTeamEvidenceDefects(original), []);
  original.eventsByThread.primary.push({ type: "agent.tool_use", name: "send_message", input: { agent_id: customerTeam.specialists[0].id } });
  assert.ok(customerTeamEvidenceDefects(original).includes("specialist_dispatches"));
  assert.match(customerTeamInstructions, /reuse the same returned reports/);
});

test("a bounded evidence read refuses a partial or malformed cursor page", () => {
  // P1 terminal page -> all observed rows; P2 continuation or absent terminal
  // marker/data -> reject, never certify a result from only the first page.
  assert.deepEqual(completeTeamPage({ data: ["row"], next_page: null }, "history"), ["row"]);
  for (const page of [{ data: [], next_page: "more" }, { data: [] }, { next_page: null }]) {
    assert.throws(() => completeTeamPage(page, "history"), /incomplete/);
  }
});
