import { createElement } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { describe, expect, it } from "vitest";
import { AgentsI18nProvider } from "../../i18n";
import { buildAgUiToolDecisionMessage, ProtocolEventInspector } from "./ProtocolDebugger";

describe("ProtocolEventInspector", () => {
  it("renders request events with undefined payload (e.g. GET_STREAM) without crashing", () => {
    const html = renderToStaticMarkup(
      createElement(AgentsI18nProvider, {
        initialLocale: "en",
        children: createElement(ProtocolEventInspector, {
          events: [
            {
              id: 1,
              protocol: "ai-sdk",
              direction: "request",
              type: "GET_STREAM",
              payload: undefined,
            },
          ],
          onClear: () => {},
        }),
      }),
    );
    expect(html).toContain("GET_STREAM");
  });
});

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
