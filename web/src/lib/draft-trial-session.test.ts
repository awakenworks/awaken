import { expect, test } from "vitest";
import { selectDraftPreviewAttempt } from "./draft-preview";
import { isDraftTrialSession } from "../surfaces/sessions";

test("the Sessions draft filter matches exactly the editor's trial-run Agents", () => {
  // A trial run's temporary Agent id comes from the same preview attempt the
  // run dialog uses; published Agents (even ones named "preview") never match.
  const attempt = selectDraftPreviewAttempt(undefined, "signature", () => "abc");
  expect(isDraftTrialSession({ agent: { id: attempt.nextPreviewId } })).toBe(true);
  expect(isDraftTrialSession({ agent: { id: "reviewer" } })).toBe(false);
  expect(isDraftTrialSession({ agent: { id: "my-preview-agent" } })).toBe(false);
});
