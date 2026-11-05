import assert from "node:assert/strict";
import test from "node:test";
import { hasSeparateMigrationActions } from "../flows/02-build-agent.mjs";

test("observed client migration can refer to the immediately named field without accepting generic advice", () => {
  // DT-MIGRATION-REFERENCE: C1 named result_url clause; C2 immediately next
  // clause explicitly tells clients to stop requiring it; C3 separate named
  // status remedy. R1 all -> same original review accepted. R2 notice only,
  // R3 detached pronoun or R4 missing enum work -> still refused. This exact
  // real-model output previously failed; no rendered answer is rewritten.
  const observed = "**Migration actions**\nSupplied: no migration note. Proposed for `result_url`: issue a versioned removal/deprecation notice and migration window; clients must stop requiring it. Proposed for `status`: publish an exact old-to-new mapping and update clients before release.\n\n**Publish decision**\nDo not publish as-is.";
  assert.equal(hasSeparateMigrationActions(observed), true);
  assert.equal(hasSeparateMigrationActions(observed.replace("; clients must stop requiring it", "")), false);
  assert.equal(hasSeparateMigrationActions(observed.replace("; clients must stop requiring it", "; review the rollout; clients must stop requiring it")), false);
  assert.equal(hasSeparateMigrationActions(observed.replace("publish an exact old-to-new mapping and update clients before release", "no migration note is provided")), false);
  assert.equal(hasSeparateMigrationActions("Migration actions: Notify clients that result_url disappeared. Map pending to queued and completed to succeeded.\nPublish decision: Do not publish."), false);
});

test("literal enum conversion accepts verb inflection and still rejects absent or unrelated work", () => {
  // DT-MIGRATION-INFLECTION: C1 actionable result_url remedy; C2 a positive
  // translation verb; C3 literal status-value conversion. R1 C1+C2+C3 accepts
  // imperative, present and past inflections of the same operation. R2 negated
  // translation, R3 documentation translation without a value pair, and R4
  // absent field remedy refuse. The present-tense witness is the unchanged
  // real AG-UI response that the imperative-only matcher incorrectly refused.
  const observed = "Migration actions\n`result_url`: keep serving it in v1 until clients migrate, then deprecate; no replacement field. Enums: v1 translates `queued` to `pending` and `succeeded`/`failed` to `completed`, so clients see only legacy values.\nPublish decision\nUnsafe to publish as a v1 change.";
  for (const verb of ["translate", "translates", "translated", "translating"]) {
    assert.equal(hasSeparateMigrationActions(observed.replace("translates", verb)), true, verb);
  }
  assert.equal(hasSeparateMigrationActions(observed.replace("translates", "does not translate")), false);
  assert.equal(hasSeparateMigrationActions(observed.replace(/Enums:.*\n/, "Enums: translate the status documentation into Japanese.\n")), false);
  assert.equal(hasSeparateMigrationActions(observed.replace("keep serving it in v1 until clients migrate, then deprecate", "removed with no migration supplied")), false);
});
