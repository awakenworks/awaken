import { createElement } from "react";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { resourceManifestKey } from "../../lib/session-resources";
import { renderToStaticMarkup } from "react-dom/server";
import { EMPTY_LIVE_PREVIEW, projectManagedSessionRuntime } from "@awaken/managed-session-projection";
import { describe, expect, it, vi } from "vitest";
import type { SessionEvent } from "../../lib/api/types";
import { projectSessionLogPresentation, type SessionLog } from "../../lib/useSessionLog";
import { operatorMessageText, receivePreparedMessage, toolRegionLabel, TranscriptView, userFacingRunError } from "./Transcript";

vi.mock("../../lib/app-state", () => ({ useApp: () => ({ locale: "en" }) }));
vi.mock("@awaken/ui", async (original) => ({
  ...await original<typeof import("@awaken/ui")>(),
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
