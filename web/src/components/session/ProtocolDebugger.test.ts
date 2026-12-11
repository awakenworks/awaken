import { describe, expect, it } from "vitest";
import { buildAgUiToolDecisionMessage } from "./ProtocolDebugger";

describe("buildAgUiToolDecisionMessage", () => {
  it("encodes approve without an error field so AG-UI maps it to PermissionDecision::Allow", () => {
    const msg = buildAgUiToolDecisionMessage("call_123", "approve", "tool-1");
    expect(msg).toEqual({
      id: "tool-1",
      role: "tool",
      toolCallId: "call_123",
      content: "approved",
    });
    expect("error" in msg).toBe(false);
  });

  it("encodes deny with an error reason so AG-UI maps it to PermissionDecision::Deny", () => {
    const msg = buildAgUiToolDecisionMessage("call_456", "deny", "tool-2");
    expect(msg).toEqual({
      id: "tool-2",
      role: "tool",
      toolCallId: "call_456",
      content: "denied",
      error: "Denied by operator",
    });
  });
});
