import { createElement } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { describe, expect, it, vi } from "vitest";
import type { SessionEvent } from "../../lib/api/types";
import { proposedFileWrite, ToolCard } from "./Transcript";
import type { CurrentRunRequest, ToolApprovalReview } from "../../lib/session-execution-evidence";

vi.mock("../../lib/app-state", () => ({ useApp: () => ({ locale: "en" }) }));

const path = "/mnt/session/outputs/review.md";
const content = "# Review\nInspect the change before approval.\n<img src=x onerror=alert(1)>";

function tool(name: string, input: unknown): SessionEvent {
  return { id: "tool-1", type: "agent.tool_use", name, input, evaluated_permission: "ask" } as SessionEvent;
}

function markup(ev: SessionEvent, review?: ToolApprovalReview | null, current = true): string {
  const currentRequest: CurrentRunRequest | undefined = current ? {
    thread_id:"session",run_id:"run",thread_version:17,awaiting_cursor:"9001",call_id:"call",correlation_id:"request",tool_id:"write",reason:ev.type === "agent.custom_tool_use" ? "ExternalEvent" : "ToolPermission",deadline_ms:null,
    source_message_id:"original-message",review:review ?? null,
  } : undefined;
  return renderToStaticMarkup(createElement(ToolCard, {
    ev, pendingConfirm: true, resolutionEnabled: true, currentRequest, onConfirm: vi.fn(),
  }));
}

describe("pending file-write review", () => {
  it("keeps an unconfirmed decision distinct from a known result and current pending state", () => {
    // U1 result A exists and A is no longer pending; U2 its POST receipt is
    // still unknown -> original disabled decision frame stays visible. A tool
    // result is not the mutation receipt and cannot reopen either action.
    const html = renderToStaticMarkup(createElement(ToolCard, {
      ev:tool("bash",{}), result:{id:"result-A",type:"agent.tool_result",tool_use_id:"tool-1",content:[{type:"text",text:"Known result for A"}],is_error:false} as SessionEvent,
      pendingConfirm:false, resolutionEnabled:false, unconfirmedDecision:"deny", onConfirm:vi.fn(),
    }));
    expect(html).toContain("Decision receipt unconfirmed");
    expect(html).toContain("Original Deny decision receipt for bash is unconfirmed.");
    expect(html).toContain("Known result for A");
    expect(html).not.toContain("awaiting approval");
    expect(html).toContain('<fieldset disabled=""');
  });
  it("keeps a current client result distinct from granting tool permission", () => {
    // C1 exact current ClientExecution/ExternalEvent + safe proposal -> original
    // custom-result success/failure controls; C2 no current proof -> both
    // disabled. The caller still posts user.custom_tool_result, not Confirm.
    const ev = { ...tool("browser_capture", {}), type:"agent.custom_tool_use" } as SessionEvent;
    const html = markup(ev,{kind:"arguments",arguments_json:'{"target":"public-page"}'});
    expect(html).toContain("Submit result for");
    expect(html).toContain("Submit failure");
    expect(html).not.toContain("Approve");
    expect(html).not.toContain('<fieldset disabled=""');
    expect(markup(ev,null,false)).toContain('<fieldset disabled=""');
  });
  it("shows the captured public path and complete text without borrowing private history input", () => {
    // W1 positive current occurrence + captured public write -> exact file
    // review and original controls. No raw history disclosure substitutes for
    // that read. Agent-authored HTML stays literal text.
    const ev = tool("write", { file_path: path, content });
    expect(proposedFileWrite(ev)).toEqual({ path, content });
    const html = markup(ev, {kind:"arguments",arguments_json:JSON.stringify({file_path:path,content})});
    expect(html).toContain("Proposed file");
    expect(html).toContain(path);
    expect(html).toContain("Approve writing");
    expect(html.split(path).length - 1).toBe(3);
    expect(html).toContain("File content");
    expect(html).toContain("&lt;img src=x onerror=alert(1)&gt;");
    expect(html).not.toContain("<img");
    expect(html).toContain("Allow");
    expect(html).toContain("Deny");
  });

  it("shows captured public arguments for another current tool", () => {
    // W2 a current non-write -> no invented file preview; actual public input
    // remains reviewable and the original command controls are retained.
    const ev = tool("bash", { command: "git status" });
    expect(proposedFileWrite(ev)).toBeNull();
    const html = markup(ev, {kind:"arguments",arguments_json:'{"command":"git status"}'});
    expect(html).not.toContain("Proposed file");
    expect(html).toContain("git status");
    expect(html).toContain("Allow");
  });

  it("does not guess a preview when the write input is incomplete", () => {
    // W3 captured input lacks string content/path -> no invented file preview;
    // the public JSON remains inspectable through the same review component.
    const ev = tool("write", { file_path: path, content: { parts: [] } });
    expect(proposedFileWrite(ev)).toBeNull();
    const html = markup(ev, {kind:"arguments",arguments_json:JSON.stringify({file_path:path,content:{parts:[]}})});
    expect(html).not.toContain("Proposed file");
    expect(html).toContain(path);
    expect(html).toContain("Deny");
  });

  it("withholds approval for missing review and both responses for unknown current identity", () => {
    // W4 current occurrence but no captured review -> explicit Deny survives,
    // Approve disabled, private transcript input hidden; W5 no current proof ->
    // fieldset disables BOTH. This is no browser permission grant or redactor.
    const ev = tool("bash",{token:"private-history-sentinel"}); // awaken-allow(secret): test-only privacy sentinel, not a credential
    const incomplete = markup(ev,null);
    expect(incomplete).not.toContain("private-history-sentinel");
    expect(incomplete).toContain("details are unavailable");
    expect(incomplete).not.toContain('<fieldset disabled=""');
    expect(incomplete).toMatch(/<button[^>]*disabled=""/);
    expect(markup(ev,null,false)).toContain('<fieldset disabled=""');
    const captured = markup(ev,{kind:"arguments",arguments_json:'{"token":"[redacted]"}'});
    expect(captured).toContain("[redacted]"); expect(captured).not.toContain("private-history-sentinel");
  });
});

describe("MCP tool review", () => {
  it("uses the explicit MCP server for equal unencoded tool names", () => {
    // M0 the current Managed wire names the server separately from the tool.
    // Equal names on two servers -> distinct visible/audible provenance, with
    // the original permission controls and exact raw tool name unchanged.
    for (const server of ["crm", "docs"]) {
      const ev = { ...tool("search", {}), type: "agent.mcp_tool_use", mcp_server_name: server } as SessionEvent;
      const html = markup(ev);
      expect(html).toContain(`MCP · ${server}`);
      expect(html).toContain(`Tool search · ${server}`);
      expect(html).toContain('data-tool="search"');
      expect(html).toContain("Allow");
      expect(html).toContain("Deny");
    }
  });
  it("names the human-readable action and server while preserving the exact encoded id", () => {
    // M1: canonical MCP id + pending approval -> readable action/server in
    // the visible card and approval, exact id in data-tool/title for audit;
    // the approval callback and permission semantics are unchanged.
    const ev = { ...tool("mcp__controlled-2dsource__read_source", {}), type: "agent.mcp_tool_use" } as SessionEvent;
    const html = markup(ev);
    expect(html).toContain("MCP · controlled-source");
    expect(html).toContain("Approve");
    expect(html).toContain("read_source");
    expect(html).toContain('data-tool="mcp__controlled-2dsource__read_source"');
    expect(html).toContain('title="mcp__controlled-2dsource__read_source"');
    expect(html).toContain("Allow");
    expect(html).toContain("Deny");
  });

  it("never decodes an invalid MCP-like id into a misleading action", () => {
    // M2: malformed namespace -> original raw name is the only displayed
    // identity, preserving the safest review path for unexpected wire data.
    const ev = { ...tool("mcp__github__a__b", {}), type: "agent.mcp_tool_use" } as SessionEvent;
    const html = markup(ev);
    expect(html).not.toContain("MCP · github");
    expect(html).toContain("mcp__github__a__b");
  });
});
