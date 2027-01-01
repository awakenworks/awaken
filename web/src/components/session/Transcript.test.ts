import { createElement } from "react";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { resourceManifestKey } from "../../lib/session-resources";
import { renderToStaticMarkup } from "react-dom/server";
import { EMPTY_LIVE_PREVIEW, projectManagedSessionRuntime } from "@awaken/managed-session-projection";
import { describe, expect, it, vi } from "vitest";
import type { SessionEvent } from "../../lib/api/types";
import { projectSessionLogPresentation, type SessionLog } from "../../lib/useSessionLog";
import {
  ADMIN_TOOL_LABELS,
  humanizedToolName,
  operatorMessageText,
  projectAdminPipelineStages,
  receivePreparedMessage,
  toolRegionLabel,
  TranscriptView,
  userFacingRunError,
} from "./Transcript";
import { wrapConsoleContextMessage } from "../../lib/assistant-events";
import { pairToolResults } from "../../lib/session-log";

vi.mock("../../lib/app-state", () => ({ useApp: () => ({ locale: "en" }) }));
vi.mock("@awaken/ui/ai", async (original) => ({
  ...await original<typeof import("@awaken/ui/ai")>(),
  // Node has no DOMPurify window. This test owns clipboard affordances only;
  // browser/Markdown sanitization retains its independent shared-UI tests.
  ChatMarkdown: ({ body }: { body: string }) => createElement("span", null, body),
}));

describe("one Run-admission owner", () => {
  it("allows canonical Send with selected lazy inputs and still obeys a denied admission", () => {
    // DT-LAZY: C1 selected inputs may not be realized yet; C2 the canonical
    // Session/Event join allows/denies Send. R1 C1+allow -> enabled; R2 deny ->
    // disabled. Input presentation must not create a second admission policy:
    // the real Run boundary performs preparation before model execution.
    const runtime = projectManagedSessionRuntime([{ id: "idle", type: "session.status_idle", stop_reason: { type: "end_turn" }, stop_details: null }] as SessionEvent[]);
    const presentation = projectSessionLogPresentation({ runtime, sessionStatus: "idle", projectionHealthy: true, initialPreparation: false, sendPending: false });
    const sessionLog: SessionLog = { log: [], preview: EMPTY_LIVE_PREVIEW, runtime, results: new Map(), freshCount: 0, applyPending: vi.fn(), send: vi.fn(), refetch: vi.fn(), sendError: null, loadError: null, projectionError: null, presentation };
    // L1 ordinary Session -> agent label; L2 design Session -> Assistant label.
    // Both purposes retain identical input/admission and perform zero sends.
    for (const allowed of [true, false]) for (const composerLabel of [undefined, "Message to Assistant"]) {
      const log = { ...sessionLog, presentation: { ...presentation, admission: { ...presentation.admission, canSendMessage: allowed } } };
      const client = new QueryClient(), base = "/v1/workspaces/team/sessions/s";
      client.setQueryData(resourceManifestKey(base), { etag: '"selection"', revision: 1, desired_revision: 1, applied_revision: 0, phase: "applying", resources: [], inputs: [], skills: [{ kind: "skill", skill_id: "customer-writing", version: 3, bundle_sha256: "original-frozen-bundle" }], mutations: { files: true, replace_manifest: true } });
      const html = renderToStaticMarkup(createElement(QueryClientProvider, { client }, createElement(TranscriptView, { sessionLog: log, inputBase: base, composerLabel, initialMessage: "Inspect my selected input." })));
      client.clear();
      expect(html).toContain(`aria-label="${composerLabel ?? "Message to agent"}"`);
      // DT-INSPECT: a frozen Skill is a read-only resource fact. Consolidating
      // the old Inputs view must retain its version/hash without another draft
      // owner, upload action, or command. It stays behind one closed disclosure.
      expect(html).toContain("customer-writing");
      expect(html).toContain("original-frozen-bundle");
      const send = html.match(/<button\b[^>]*aria-label="Send"[^>]*>/)?.[0];
      expect(send).toBeDefined();
      expect(send!.includes("disabled")).toBe(!allowed);
      expect(log.send).not.toHaveBeenCalled();
    }
  });
});

describe("response reuse", () => {
  it.each([
    ["", "prior", "next", { draft: "next" }],
    ["prior", "prior", "next", { draft: "next" }],
    ["  My exact text\n", "prior", "next", { draft: "  My exact text\n", prepared: "next" }],
    ["Human input", "prior", undefined, { draft: "Human input" }],
  ] as const)("receives visible prepared text without replacing human input (%s)", (draft, previous, incoming, expected) => {
    // DT-COMPOSER: empty/untouched seed -> next visible draft; human-edited
    // input -> retained byte-for-byte plus optional prepared text for explicit
    // adoption. Absent new text -> no invented suggestion. Zero transport IO.
    expect(receivePreparedMessage(draft, previous, incoming)).toEqual(expected);
  });
  it("keeps internal Assistant context out of ordinary chat without changing committed text", () => {
    // DT-COPY: contextual Assistant + complete leading generated line -> exact
    // operator text; ordinary Session/incomplete/non-leading marker -> preserve
    // bytes. Remove one line only, including after the editor target changes;
    // the original committed log/Trace is never rewritten.
    const original = "[Console context: workspace=one; current Agent draft=old.]\n  My request\n";
    expect(operatorMessageText(original, true)).toBe("  My request\n");
    expect(operatorMessageText(original, false)).toBe(original);
    for (const text of ["[Console context: incomplete", "My text\n[Console context: example]\n", "[Another context: example]\nMy text"]) {
      expect(operatorMessageText(text, true)).toBe(text);
    }
    expect(operatorMessageText("[Console context: generated]\n[Console context: operator example]\n", true)).toBe("[Console context: operator example]\n");

    const wrapped = wrapConsoleContextMessage(
      "Create a release triage Agent",
      "Call admin_get_platform_capabilities then admin_draft_agent.",
    );
    expect(operatorMessageText(wrapped, true)).toBe("Create a release triage Agent");
    expect(operatorMessageText(`[Console context: workspace=one]\n${wrapped}`, true)).toBe("Create a release triage Agent");
    expect(operatorMessageText(wrapped, false)).toBe(wrapped);
    expect(operatorMessageText("Keep <console-context>unterminated text", true)).toBe("Keep <console-context>unterminated text");
  });
  it("offers one clipboard action for an Agent response and no user or empty response action", () => {
    // DT-REUSE: committed assistant content -> shared CopyButton over exactly
    // the same textOf projection as Markdown; user/empty -> no action. Static
    // rendering proves the surface/escaping, not an actual browser clipboard
    // write. No share store, grant, export writer or conversation mutation.
    const log = [
      { id: "user", type: "user.message", content: [{ type: "text", text: "Do not copy this request" }] },
      { id: "answer", type: "agent.message", content: [{ type: "text", text: "Reviewed <literal> result" }] },
      { id: "empty", type: "agent.message", content: [] },
    ] as SessionEvent[];
    const runtime = projectManagedSessionRuntime(log);
    const sessionLog: SessionLog = { log, preview: EMPTY_LIVE_PREVIEW, runtime, results: new Map(), freshCount: 0,
      applyPending: vi.fn(), send: vi.fn(), refetch: vi.fn(), sendError: null, loadError: null, projectionError: null,
      presentation: projectSessionLogPresentation({ runtime, sessionStatus: "idle", projectionHealthy: true, initialPreparation: false, sendPending: false }) };
    const html = renderToStaticMarkup(createElement(TranscriptView, { sessionLog, composer: false }));
    expect(html.match(/aria-label="Copy response"/g)).toHaveLength(1);
    expect(html).toContain("Reviewed &lt;literal&gt; result");
    expect(sessionLog.send).not.toHaveBeenCalled();
  });
  it("renders a volatile response without copying or persisting it, then shows its one committed replacement", () => {
    // DT-LIVE: C1 matching transient text + running presentation -> one busy
    // response, no Copy response; C2 matching committed message + cleared
    // preview -> one durable response and its Copy action. Neither render
    // writes a message or uses the preview to authorize a command.
    const log = [{ id: "running", type: "session.status_running", processed_at: "t1" }] as SessionEvent[];
    const runtime = projectManagedSessionRuntime(log);
    const sessionLog: SessionLog = { log, preview: { eventId: "response", text: "First partial", thinking: false },
      runtime, results: new Map(), freshCount: 0, applyPending: vi.fn(), send: vi.fn(), refetch: vi.fn(),
      sendError: null, loadError: null, projectionError: null,
      presentation: projectSessionLogPresentation({ runtime, sessionStatus: "running", projectionHealthy: true, initialPreparation: false, sendPending: false }) };
    const partial = renderToStaticMarkup(createElement(TranscriptView, { sessionLog, composer: false }));
    expect(partial).toContain('class="transcript-live-preview"');
    expect(partial).toContain('data-event-id="response"');
    expect(partial).toContain("First partial");
    expect(partial).not.toContain('aria-label="Copy response"');
    expect(log).toHaveLength(1);
    const committed = { ...sessionLog, preview: EMPTY_LIVE_PREVIEW,
      log: [...log, { id: "response", type: "agent.message", content: [{ type: "text", text: "Final answer" }] } as SessionEvent] };
    const final = renderToStaticMarkup(createElement(TranscriptView, { sessionLog: committed, composer: false }));
    expect(final).not.toContain('class="transcript-live-preview"');
    expect(final.match(/Final answer/g)).toHaveLength(1);
    expect(final.match(/aria-label="Copy response"/g)).toHaveLength(1);
    expect(sessionLog.send).not.toHaveBeenCalled();
  });
  it("renders live thinking indicator and committed agent.thinking details", () => {
    const log = [{ id: "running", type: "session.status_running", processed_at: "t1" }] as SessionEvent[];
    const runtime = projectManagedSessionRuntime(log);
    const thinkingLog: SessionLog = {
      log,
      preview: { eventId: "think_1", text: "", thinking: true },
      runtime,
      results: new Map(),
      freshCount: 0,
      applyPending: vi.fn(),
      send: vi.fn(),
      refetch: vi.fn(),
      sendError: null,
      loadError: null,
      projectionError: null,
      presentation: projectSessionLogPresentation({ runtime, sessionStatus: "running", projectionHealthy: true, initialPreparation: false, sendPending: false }),
    };
    const liveHtml = renderToStaticMarkup(createElement(TranscriptView, { sessionLog: thinkingLog, composer: false }));
    expect(liveHtml).toContain("agent-thinking");

    const committedLog: SessionLog = {
      ...thinkingLog,
      preview: EMPTY_LIVE_PREVIEW,
      log: [
        ...log,
        { id: "think_1", type: "agent.thinking", content: [{ type: "text", text: "Checking step 1" }] } as unknown as SessionEvent,
      ],
    };
    const committedHtml = renderToStaticMarkup(createElement(TranscriptView, { sessionLog: committedLog, composer: false }));
    expect(committedHtml).toContain("transcript-thinking");
    expect(committedHtml).toContain("Checking step 1");
  });
});

describe("userFacingRunError", () => {
  it("turns package capability failures into an actionable Environment message", () => {
    expect(userFacingRunError(
      "sandbox error: package requirements requested but backend cannot provision packages",
      "zh",
    )).toContain("编辑 Environment 移除 Package");
  });

  it("keeps an unconfirmed durable result on its original history and worker inspection path", () => {
    // A stalled receipt does not prove failure. Inspect the existing request
    // before any resend; the UI cannot prescribe a fresh duplicate operation.
    expect(userFacingRunError(
      "runtime execution failed: durable run did not settle; dispatch pool never drove it to completion",
      "en",
    )).toContain("before resending the original request");
  });
});

describe("toolRegionLabel", () => {
  it("gives every tool card a stable localized accessible name", () => {
    expect(toolRegionLabel("read", "en")).toBe("Tool read");
    expect(toolRegionLabel("read", "zh")).toBe("工具 read");
  });
});

describe("ToolCallGroup rendering in TranscriptView", () => {
  it("collapses consecutive completed tool calls into ToolCallGroup while keeping failed calls standalone", () => {
    const t1 = { id: "t1", type: "agent.tool_use", name: "read", input: { path: "a.ts" } } as unknown as SessionEvent;
    const r1 = { id: "r1", type: "agent.tool_result", tool_use_id: "t1", content: [{ type: "text", text: "ok-a" }], is_error: false } as unknown as SessionEvent;
    const t2 = { id: "t2", type: "agent.tool_use", name: "grep", input: { q: "foo" } } as unknown as SessionEvent;
    const r2 = { id: "r2", type: "agent.tool_result", tool_use_id: "t2", content: [{ type: "text", text: "ok-b" }], is_error: false } as unknown as SessionEvent;
    const t3 = { id: "t3", type: "agent.tool_use", name: "bash", input: { cmd: "rm -rf" } } as unknown as SessionEvent;
    const r3 = { id: "r3", type: "agent.tool_result", tool_use_id: "t3", content: [{ type: "text", text: "blocked" }], is_error: true } as unknown as SessionEvent;
    const log = [t1, r1, t2, r2, t3, r3];
    const results = new Map<string, SessionEvent>([["t1", r1], ["t2", r2], ["t3", r3]]);
    const runtime = projectManagedSessionRuntime(log);
    const sessionLog: SessionLog = {
      log,
      preview: EMPTY_LIVE_PREVIEW,
      runtime,
      results,
      freshCount: 0,
      applyPending: vi.fn(),
      send: vi.fn(),
      refetch: vi.fn(),
      sendError: null,
      loadError: null,
      projectionError: null,
      presentation: projectSessionLogPresentation({ runtime, sessionStatus: "idle", projectionHealthy: true, initialPreparation: false, sendPending: false }),
    };

    const html = renderToStaticMarkup(createElement(TranscriptView, { sessionLog, composer: false }));
    expect(html).toContain('class="ui-chat-tool-group"');
    expect(html).toContain("2 tool calls · read, grep");
    expect(html).toContain('aria-expanded="false"');
    // Failed bash call stays standalone and visible outside the collapsed group.
    expect(html).toContain('data-tool="bash"');
  });
});

describe("humanized admin tools, ToolCallGroup, and live GlassBoxPipelineRail", () => {
  it("maps all 8 admin_* tools to human-readable labels while leaving ordinary tools raw", () => {
    expect(Object.keys(ADMIN_TOOL_LABELS)).toHaveLength(8);
    expect(humanizedToolName("admin_get_platform_capabilities", "en")).toBe("Read workspace capabilities");
    expect(humanizedToolName("admin_draft_agent", "en")).toBe("Draft Agent configuration");
    expect(humanizedToolName("admin_patch_agent", "en")).toBe("Update Agent draft");
    expect(humanizedToolName("admin_validate_agent", "en")).toBe("Validate draft");
    expect(humanizedToolName("admin_draft_environment", "en")).toBe("Draft Environment");
    expect(humanizedToolName("admin_draft_skill", "en")).toBe("Prepare Skill proposal");
    expect(humanizedToolName("admin_preview_deployment", "en")).toBe("Preview Deployment schedule");
    expect(humanizedToolName("admin_explain_console", "en")).toBe("Look up Console guide");
    expect(humanizedToolName("bash", "en")).toBe("bash");
  });

  it("collapses consecutive completed admin_* tool calls into ToolCallGroup, preserves data-tool, and renders inline artifacts", () => {
    const log = [
      { id: "u1", type: "user.message", content: [{ type: "text", text: "Draft a reviewer" }] },
      { id: "s1", type: "span.model_request_start" },
      { id: "t1", type: "agent.tool_use", name: "admin_get_platform_capabilities", input: {} },
      { id: "r1", type: "agent.tool_result", tool_use_id: "t1", is_error: false, content: [{ type: "text", text: "{}" }] },
      { id: "e1", type: "span.model_request_end" },
      { id: "s2", type: "span.model_request_start" },
      { id: "t2", type: "agent.tool_use", name: "admin_draft_agent", input: { id: "reviewer" } },
      { id: "r2", type: "agent.tool_result", tool_use_id: "t2", is_error: false, content: [{ type: "text", text: "{}" }] },
      { id: "t3", type: "agent.tool_use", name: "admin_validate_agent", input: { id: "reviewer" } },
      { id: "r3", type: "agent.tool_result", tool_use_id: "t3", is_error: false, content: [{ type: "text", text: "{}" }] },
      { id: "m1", type: "agent.message", content: [{ type: "text", text: "Draft ready." }] },
    ] as unknown as SessionEvent[];
    const results = pairToolResults(log);
    const runtime = projectManagedSessionRuntime(log);
    const sessionLog: SessionLog = {
      log,
      preview: EMPTY_LIVE_PREVIEW,
      runtime,
      results,
      freshCount: 0,
      applyPending: vi.fn(),
      send: vi.fn(),
      refetch: vi.fn(),
      sendError: null,
      loadError: null,
      projectionError: null,
      presentation: projectSessionLogPresentation({ runtime, sessionStatus: "idle", projectionHealthy: true, initialPreparation: false, sendPending: false }),
    };
    const html = renderToStaticMarkup(createElement(TranscriptView, {
      sessionLog,
      composer: false,
      renderToolArtifact: (tool) => (tool.id === "t2" ? createElement("div", { "data-testid": "inline-draft" }, "Inline Draft Card") : null),
    }));
    expect(html).toContain("ui-chat-tool-group");
    expect(html).toContain('data-tool="admin_get_platform_capabilities"');
    expect(html).toContain('data-tool="admin_draft_agent"');
    expect(html).toContain('data-tool="admin_validate_agent"');
    expect(html).toContain("Completed 3 Assistant steps");
    expect(html).toContain("Inline Draft Card");
    // Idle session renders no live pipeline rail.
    expect(html).not.toContain("ui-gb-rail");
  });

  it("never groups pending-approval tools and renders live GlassBoxPipelineRail during active admin runs", () => {
    const log = [
      { id: "u1", type: "user.message", content: [{ type: "text", text: "Draft a reviewer" }] },
      { id: "run1", type: "session.status_running" },
      { id: "t1", type: "agent.tool_use", name: "admin_get_platform_capabilities", input: {} },
      { id: "r1", type: "agent.tool_result", tool_use_id: "t1", is_error: false, content: [{ type: "text", text: "{}" }] },
      { id: "t2", type: "agent.tool_use", name: "admin_draft_agent", input: { id: "reviewer" } },
    ] as unknown as SessionEvent[];
    const results = pairToolResults(log);
    const stages = projectAdminPipelineStages(log, results, true, "en");
    expect(stages.map((s) => [s.id, s.state])).toEqual([
      ["capabilities", "done"],
      ["draft", "running"],
      ["validate", "pending"],
    ]);
    expect(projectAdminPipelineStages(log, results, false, "en")).toEqual([]);

    const runtime = projectManagedSessionRuntime(log);
    const basePresentation = projectSessionLogPresentation({ runtime, sessionStatus: "running", projectionHealthy: true, initialPreparation: false, sendPending: false });
    const pendingPresentation = {
      ...basePresentation,
      active: true,
      pendingToolIds: new Set(["t2"]),
    };
    const sessionLog: SessionLog = {
      log,
      preview: EMPTY_LIVE_PREVIEW,
      runtime,
      results,
      freshCount: 0,
      applyPending: vi.fn(),
      send: vi.fn(),
      refetch: vi.fn(),
      sendError: null,
      loadError: null,
      projectionError: null,
      presentation: pendingPresentation,
    };
    const html = renderToStaticMarkup(createElement(TranscriptView, { sessionLog, composer: false }));
    expect(html).toContain("ui-gb-rail");
    expect(html).toContain("Capabilities");
    expect(html).toContain("Draft");
    expect(html).toContain("Validate");
    // t2 is awaiting approval, so it must NOT be grouped into ToolCallGroup.
    expect(html).not.toContain("ui-chat-tool-group");
    expect(html).toContain("Draft Agent configuration");
    expect(html).toContain("awaiting approval");
  });
});
