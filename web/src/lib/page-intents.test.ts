import { describe, expect, it } from "vitest";
import { NAV } from "./navigation/paths";
import { TOP_LEVEL_PAGE_INTENTS, pageIntentForPath } from "./page-intents";

describe("page intent coverage", () => {
  it("gives every visible navigation page a user-facing purpose", () => {
    // DT-P1: canonical navigation path -> one intent with only localized display
    // fields. No language-specific sibling can become a second copy authority.
    expect(Object.keys(TOP_LEVEL_PAGE_INTENTS).sort()).toEqual(NAV.map((item) => item.key).sort());
    for (const item of NAV) {
      const intent = pageIntentForPath(item.path.replace(":ws", "team"));
      expect(intent?.title).toBeTruthy();
      expect(intent?.description).toBeTruthy();
      expect(intent?.outcome).toBeTruthy();
      expect(Object.keys(intent!).sort()).toEqual(["description", "outcome", "title"]);
    }
  });

  it("covers every dedicated nested page", () => {
    // DT-P2: every dedicated dynamic route, including new vs existing Agent ->
    // the matching intent with the same single-catalog field contract as P1.
    for (const path of [
      "/w/team/agents/new",
      "/w/team/agents/support",
      "/w/team/sessions/sesn_1",
      "/w/team/memory/dreams/dream_1",
      "/w/team/assistant",
      "/w/team/credentials",
      "/w/team/dashboard",
      "/w/team/audit-log",
      "/w/team/datasets",
      "/w/team/eval-runs",
    ]) {
      const intent = pageIntentForPath(path);
      expect(intent, path).toBeDefined();
      expect(Object.keys(intent!).sort()).toEqual(["description", "outcome", "title"]);
    }
  });
});
