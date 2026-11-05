import assert from "node:assert/strict";
import test from "node:test";
import { approveUntilDraft, approveUntilRevision, agentAuthoringTrialDefects } from "./agent-authoring.mjs";

test("authoring waits for the requested owner result and never treats approval as persistence", async () => {
  // Decision table: A1 existing generation + no approval -> wait, not success;
  // A2 visible approval -> one explicit interaction, still require owner change;
  // A3 changed generation + settled authoring UI -> return exact draft; A4
  // initial Draft chip -> return without approval; A5 generation changes while
  // still streaming -> wait; A6 idle empty composer has disabled Send but its
  // log is not busy -> return, without inserting text. Only authoring approvals can be clicked; a test's
  // independent Allow button must never be targeted. Read errors propagate.
  let reads = 0;
  let approvals = 0;
  const page = { locator: (selector) => {
    assert.equal(selector, ".assistant-fab-panel");
    return { getByRole: (role, options) => {
      if (role === "log") return { getAttribute: async (name) => {
        assert.equal(name, "aria-busy"); return String(reads < 4);
      } };
      assert.ok(options.name.source.includes("Allow"), "disabled empty Send is not a readiness witness");
      return { last: () => ({ isVisible: async () => reads === 2 }) };
    } };
  }, getByRole: () => { throw new Error("unscoped approval could release a preview action"); } };
  const revised = { id: "same-agent", generation: 8 };
  const read = async () => ++reads < 3 ? { id: "same-agent", generation: 7 } : revised;
  assert.equal(await approveUntilRevision(page, read, 7, async () => { approvals++; }, async () => {}), revised);
  assert.equal(reads, 4);
  assert.equal(approvals, 1);
  assert.equal(await approveUntilDraft(page, { first: () => ({ isVisible: async () => true }) },
    async () => { throw new Error("unrequested approval"); }, async () => {}), 0);
  await assert.rejects(approveUntilRevision(page, async () => { throw new Error("owner read failed"); },
    7, async () => {}, async () => {}), /owner read failed/);
});

test("Agent authoring admits only clarification followed by a complete bounded email", () => {
  // Causes: C1 date question instead of a premature email; C2 subsequent reply
  // preserves customer, seats, price and date; C3 <=80 words. Decision table:
  // R1 all -> publishable; R2 the actual failed take drafted before asking ->
  // correction required; R3 any missing fact or excess words -> correction;
  // R4 one visible correction still leaves any defect -> refuse publication.
  // The live story retests identical inputs against the new owner generation;
  // these synthetic inputs test the oracle, not the model's capabilities.
  const clarification = "What date should I use for setup?";
  const reply = "Subject: Trial setup\nHi Maya, Your 20-seat trial setup costs $600. We can set it up on 2 November.";
  assert.deepEqual(agentAuthoringTrialDefects({ clarification, reply }), []);
  assert.deepEqual(agentAuthoringTrialDefects({ clarification, reply: reply.replace("2 November", "November 2") }), []);
  const premature = "Subject: Your 20-seat trial\nHi Maya, Setup is $600. We'll get everything configured once you're ready to proceed.";
  assert.ok(agentAuthoringTrialDefects({ clarification: premature }).includes("missing_date_question"));
  for (const question of ["Please provide more information.", "When is setup", clarification + " Subject: Trial setup"]) {
    assert.ok(agentAuthoringTrialDefects({ clarification: question, reply }).includes("missing_date_question"));
  }
  for (const fact of ["Maya", "20", "600", "2 November"]) {
    assert.ok(agentAuthoringTrialDefects({ clarification, reply: reply.replace(fact, "missing") }).includes("customer_facts"), fact);
  }
  assert.ok(agentAuthoringTrialDefects({ clarification, reply: reply + " extra".repeat(80) }).includes("word_limit"));
});
