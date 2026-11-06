import { expect, test } from "vitest";
import { skillReferenceId, skillReferenceVersion, updateSkillReference, skillTestIntent } from "./agent-skill-reference";

test("one Skill identity projection serves authoring and publication review", () => {
  // S1 legacy string or authoring `{id}` -> same stable Skill; S2 normalized
  // published `{skill_id}` -> same identity; S3 malformed or unrelated input
  // -> no invented binding. Version remains a separate exact owner field.
  expect(skillReferenceId("skill-one")).toBe("skill-one");
  expect(skillReferenceId({ id: "skill-one" })).toBe("skill-one");
  expect(skillReferenceId({ type: "custom", skill_id: "skill-one", version: "latest" })).toBe("skill-one");
  expect(skillReferenceId({ credential_id: "not-a-skill" })).toBe("");
  expect(skillReferenceId(null)).toBe("");
  expect(skillReferenceVersion({ skill_id: "skill-one", version: "latest" })).toBe("latest");
  expect(skillReferenceVersion({ skill_id: "skill-one" })).toBe("");
});

test("explicit Skill edits and saved-version handoffs retain one canonical identity", () => {
  // DT-BINDING: normalized old owner + explicit new selection -> only new
  // skill_id, no competing legacy id. Version-only edit retains prebuilt kind.
  // Test handoff requires an exact saved ordinal; malformed/latest -> explicit
  // setup error, never an absent binding that could silently test something else.
  expect(updateSkillReference({ type: "custom", skill_id: "old", id: "legacy", version: "3" }, { id: "new", version: "latest" }))
    .toEqual({ type: "custom", skill_id: "new", version: "latest" });
  expect(updateSkillReference({ type: "anthropic", skill_id: "pdf", version: "latest" }, { version: "1" }))
    .toEqual({ type: "anthropic", skill_id: "pdf", version: "1" });
  expect(skillTestIntent(new URLSearchParams("skill=skill-saved&skill_version=7"))).toEqual({ binding: { type: "custom", skill_id: "skill-saved", version: "7" } });
  expect(skillTestIntent(new URLSearchParams("skill=skill-saved&skill_version=latest"))).toHaveProperty("error");
});
