import { expect, test } from "vitest";
import type { DreamPolicy, DreamPolicyConfig } from "../../lib/api/types";
import { acknowledgeDreamPolicy, receiveDreamPolicy } from "./DreamPolicyPanel";

const config: DreamPolicyConfig = {
  enabled: false,
  interval_seconds: 86_400,
  min_new_sessions: 5,
  max_sessions: 100,
  model: { id: "claude-sonnet-5", speed: "standard" },
  instructions: "server",
};
const policy = (instructions: string, max_sessions = 100, next_due_at: string | null = null): DreamPolicy => ({
  ...config, instructions, max_sessions,
  type: "dream_policy", memory_store_id: "store-a", next_due_at,
  last_completed_cutoff_at: null,
});

test("Dream editor preserves unsaved input and flags only a changed server configuration", () => {
  // C1 first/read-other-store -> E1 seed exact config, no cross-store draft.
  // C2 pristine + changed server -> E2 adopt; C3 dirty + same config (including
  // changed schedule metadata) -> E3 retain local text without false conflict.
  // C4 dirty + changed server -> E4 retain local text, flag conflict and block
  // normal Save until the operator chooses. No read path issues a PUT.
  const first = receiveDreamPolicy(null, "store-a", policy("server"));
  expect(first).toMatchObject({ storeId: "store-a", conflict: false, draft: { instructions: "server" } });
  const changed = receiveDreamPolicy(first, "store-a", policy("new server"));
  expect(changed.draft.instructions).toBe("new server");
  const dirty = { ...first, draft: { ...first.draft, instructions: "local unsaved" } };
  expect(receiveDreamPolicy(dirty, "store-a", policy("server", 100, "2026-10-01T00:00:00Z"))).toBe(dirty);
  const conflict = receiveDreamPolicy(dirty, "store-a", policy("remote", 25));
  expect(conflict).toMatchObject({ conflict: true, baseline: { instructions: "remote", max_sessions: 25 }, draft: { instructions: "local unsaved", max_sessions: 100 } });
  expect(receiveDreamPolicy(dirty, "store-b", { ...policy("other"), memory_store_id: "store-b" }))
    .toMatchObject({ storeId: "store-b", conflict: false, draft: { instructions: "other" } });
});

test("Dream save ACK adopts only the frozen submitted draft, never later edits", () => {
  // C5 submitted snapshot + ACK with no later edit -> E5 read back normalized
  // response. C6 later local edit + same ACK -> E6 preserve that edit while
  // advancing the server baseline; C7 wrong-store late ACK -> E7 ignore locally.
  // An error has no ACK transition and the existing mutation error path owns it.
  const first = receiveDreamPolicy(null, "store-a", policy("server"));
  const submitted = { ...first.draft, instructions: "submitted" };
  const saving = { ...first, draft: submitted };
  expect(acknowledgeDreamPolicy(saving, "store-a", submitted, policy("ack")))
    .toMatchObject({ conflict: false, baseline: { instructions: "ack" }, draft: { instructions: "ack" } });
  const editedAgain = { ...saving, draft: { ...submitted, instructions: "typed while saving" } };
  expect(acknowledgeDreamPolicy(editedAgain, "store-a", submitted, policy("ack")))
    .toMatchObject({ conflict: false, baseline: { instructions: "ack" }, draft: { instructions: "typed while saving" } });
  expect(acknowledgeDreamPolicy(editedAgain, "store-b", submitted, policy("late"))).toBe(editedAgain);
});
