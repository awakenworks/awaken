import { describe, expect, it } from "vitest";
import type { SessionEvent } from "../../lib/api/types";
import { buildToolGroupViews, groupTranscriptLog } from "./transcript-tool-groups";

const toolUse = (id: string, name: string): SessionEvent => ({
  id,
  type: "agent.tool_use",
  name,
  input: { path: `${name}.ts` },
} as unknown as SessionEvent);

const toolResult = (id: string, toolUseId: string, text: string, isError = false): SessionEvent => ({
  id,
  type: "agent.tool_result",
  tool_use_id: toolUseId,
  content: [{ type: "text", text }],
  is_error: isError,
} as unknown as SessionEvent);

describe("groupTranscriptLog", () => {
  it("collapses consecutive completed non-error tool calls even with interleaved tool_result frames", () => {
    const t1 = toolUse("t1", "read");
    const r1 = toolResult("r1", "t1", "ok1");
    const t2 = toolUse("t2", "grep");
    const r2 = toolResult("r2", "t2", "ok2");
    const t3 = toolUse("t3", "list_skills");
    const r3 = toolResult("r3", "t3", "ok3");
    const msg = { id: "m1", type: "agent.message", content: [{ type: "text", text: "Done." }] } as SessionEvent;
    const results = new Map<string, SessionEvent>([
      ["t1", r1],
      ["t2", r2],
      ["t3", r3],
    ]);

    const grouped = groupTranscriptLog([t1, r1, t2, r2, t3, r3, msg], results, new Set());
    expect(grouped).toHaveLength(2);
    expect(grouped[0]).toMatchObject({ kind: "tool_group", id: "tool-group:t1" });
    if (grouped[0]?.kind === "tool_group") {
      expect(grouped[0].events.map((e) => e.id)).toEqual(["t1", "t2", "t3"]);
      const view = buildToolGroupViews(grouped[0].events, results, "done");
      expect(view.previewNames).toBe("read, grep, list_skills");
      expect(view.calls).toHaveLength(3);
    }
    expect(grouped[1]).toEqual({ kind: "event", event: msg });
  });

  it("keeps single, pending-approval, running, and errored tool calls standalone", () => {
    const t1 = toolUse("t1", "read");
    const r1 = toolResult("r1", "t1", "ok1");
    const t2 = toolUse("t2", "bash");
    const r2Err = toolResult("r2", "t2", "blocked", true);
    const t3 = toolUse("t3", "write");
    const t4 = toolUse("t4", "read");
    const results = new Map<string, SessionEvent>([
      ["t1", r1],
      ["t2", r2Err],
    ]);

    const grouped = groupTranscriptLog([t1, r1, t2, r2Err, t3, t4], results, new Set(["t3"]));
    expect(grouped.map((entry) => entry.kind)).toEqual(["event", "event", "event", "event"]);
    expect(grouped.map((entry) => (entry.kind === "event" ? entry.event.id : ""))).toEqual(["t1", "t2", "t3", "t4"]);
  });
});
