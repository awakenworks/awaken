import { describe, expect, it } from "vitest";
import { exactSkillVersion, skillNeedsSandbox, skillRuntimeFromTar } from "../lib/skill-bundle";

import { skillTarFixture as tar } from "../../test-support/skill-fixtures";

describe("Skill Sandbox requirement", () => {
  it("retains exact opaque ordinals without latest aliases or numeric rounding", () => {
    // DT-SKILL-VERSION: positive decimal u64 wire strings -> verbatim; safe
    // numeric ordinals -> exact string; aliases, unsafe numbers, zero, overflow
    // and malformed coordinates -> explicit refusal before content loading.
    for (const version of ["1", "18446744073709551615"]) expect(exactSkillVersion(version)).toBe(version);
    expect(exactSkillVersion(7)).toBe("7");
    for (const invalid of [undefined, null, 0, -1, 1.2, 9007199254740992, "latest", "0", "01", "18446744073709551616", "1/../2"]) expect(() => exactSkillVersion(invalid)).toThrow("exact Skill version");
  });
  it("keeps a single instruction-only SKILL.md in the Brain", () => {
    expect(skillNeedsSandbox(["SKILL.md"], "---\nenvironment: instruction-only\n---\nThink.")).toBe(false);
  });

  it("requires a Sandbox for an explicit filesystem declaration or supporting files", () => {
    expect(skillNeedsSandbox(["SKILL.md"], "---\nenvironment: filesystem\n---\nRead files.")).toBe(true);
    expect(skillNeedsSandbox(["SKILL.md", "scripts/check.sh"], "Think.")).toBe(true);
  });

  it("derives runtime needs from the official beta content archive", () => {
    expect(skillRuntimeFromTar(tar([["review/SKILL.md", "---\nenvironment: instruction-only\n---\nThink."]]))).toBe(false);
    expect(skillRuntimeFromTar(tar([
      ["review/SKILL.md", "---\nenvironment: instruction-only\n---\nCheck."],
      ["review/scripts/check.sh", "#!/bin/sh\nexit 0\n", 0o755],
    ]))).toBe(true);
    expect(() => skillRuntimeFromTar(new Uint8Array(512))).toThrow(/no SKILL\.md/);
  });
});
