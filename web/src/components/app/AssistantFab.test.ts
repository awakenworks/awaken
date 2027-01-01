import { createElement, type ReactNode } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { MemoryRouter } from "react-router";
import { describe, expect, it, vi } from "vitest";
import type { Session } from "../../lib/api/types";
import type { AssistantDeploymentProposal } from "../../lib/assistant-events";
import DeploymentPreviewCard from "../deployment/DeploymentPreviewCard";
import AssistantFab, { assistantSessionsToSummaries, routeContext } from "./AssistantFab";

vi.mock("../../lib/app-state", () => ({
  useApp: () => ({ locale: "en", workspaceId: "default" }),
}));

vi.mock("../../lib/useConfigCapabilities", () => ({
  useConfigCapabilities: () => ({
    data: { surfaces: { managed_runtime: true } },
  }),
}));

vi.mock("../../lib/navigation/paths", async (importOriginal) => ({
  ...(await importOriginal<typeof import("../../lib/navigation/paths")>()),
  hasSurface: () => true,
}));

vi.mock("@awaken/ui/ai", async (importOriginal) => {
  const actual = await importOriginal<typeof import("@awaken/ui/ai")>();
  return {
    ...actual,
    // Base UI portals require a DOM document in Node SSR; project CopilotDock
    // props directly so Focus Mode, header actions, and preserved classes are verified.
    CopilotDock: ({
      open,
      allowFocusMode,
      keepMounted,
      activeContextLabel,
      title,
      headerActions,
      classes,
      labels,
      children,
    }: {
      open: boolean;
      allowFocusMode?: boolean;
      keepMounted?: boolean;
      activeContextLabel?: string;
      title: ReactNode;
      headerActions?: ReactNode;
      classes?: { panel?: string; header?: string; body?: string; closeButton?: string };
      labels?: { enterFocusModeLabel?: string; closeLabel?: string };
      children: ReactNode;
    }) =>
      createElement(
        "section",
        {
          className: classes?.panel,
          "data-copilot-dock": "true",
          "data-open": String(open),
          "data-allow-focus-mode": String(Boolean(allowFocusMode)),
          "data-keep-mounted": String(Boolean(keepMounted)),
          "data-active-context": activeContextLabel,
        },
        createElement(
          "header",
          { className: classes?.header },
          title,
          headerActions,
          allowFocusMode
            ? createElement("button", { type: "button", "aria-label": labels?.enterFocusModeLabel ?? "Focus mode" })
            : null,
        ),
        createElement("div", { className: classes?.body }, children),
      ),
  };
});

describe("AssistantFab", () => {
  it("emits the same decoded scope identity as the editor router", () => {
    // DT-EVENT-IDENTITY: R1 ordinary ids -> unchanged; R2 encoded Workspace and
    // Agent segments -> the same decoded useParams identity; R3 reserved new id
    // (including encoded spelling) -> no saved Agent target; R4 malformed escape
    // -> no shell crash or invented replacement scope.
    expect(routeContext("/w/default/agents/reviewer")).toEqual({ wsId: "default", targetAgentId: "reviewer" });
    expect(routeContext("/w/team%20space/agents/agent%2Fchild")).toEqual({ wsId: "team space", targetAgentId: "agent/child" });
    expect(routeContext("/w/team/agents/%6Eew")).toEqual({ wsId: "team", targetAgentId: undefined });
    expect(routeContext("/w/bad%escape/agents/reviewer")).toEqual({ wsId: "bad%escape", targetAgentId: "reviewer" });
  });

  it("projects only active __admin_assistant sessions sorted newest-first into conversation summaries", () => {
    const sessions = [
      { id: "s-other", agent: { id: "release-bot" }, title: "Other agent", updated_at: "2026-12-22T10:00:00Z" },
      { id: "s-old", agent: { id: "__admin_assistant" }, title: "Older chat", updated_at: "2026-12-20T10:00:00Z" },
      { id: "s-archived", agent: { id: "__admin_assistant" }, title: "Archived", archived_at: "2026-12-21T00:00:00Z", updated_at: "2026-12-22T11:00:00Z" },
      { id: "s-new", agent: { id: "__admin_assistant" }, title: "  ", created_at: "2026-12-22T09:00:00Z" },
    ] as unknown as Session[];
    expect(assistantSessionsToSummaries(sessions)).toEqual([
      { id: "s-new", title: "s-new", updatedAt: "2026-12-22T09:00:00Z", isLocalDraft: false },
      { id: "s-old", title: "Older chat", updatedAt: "2026-12-20T10:00:00Z", isLocalDraft: false },
    ]);
  });

  it("renders CopilotDock with Focus Mode, New conversation, Recent conversations, and preserved panel/trigger classes", () => {
    const prevStorage = globalThis.localStorage;
    Object.defineProperty(globalThis, "localStorage", {
      configurable: true,
      value: {
        getItem: (key: string) => (key === "awaken.console.assistantOpen" ? "1" : null),
        setItem: vi.fn(),
      },
    });
    const client = new QueryClient();
    try {
      const html = renderToStaticMarkup(
        createElement(
          QueryClientProvider,
          { client },
          createElement(
            MemoryRouter,
            { initialEntries: ["/w/default/agents/reviewer"] },
            createElement(AssistantFab),
          ),
        ),
      );
      expect(html).toContain('data-copilot-dock="true"');
      expect(html).toContain('data-allow-focus-mode="true"');
      expect(html).toContain('data-keep-mounted="true"');
      expect(html).toContain('data-active-context="reviewer"');
      expect(html).toContain('class="assistant-fab-panel"');
      expect(html).toContain('class="assistant-fab-body"');
      expect(html).toContain('aria-label="Recent conversations"');
      expect(html).toContain('aria-label="New conversation"');
      expect(html).toContain('aria-label="Focus mode"');
      expect(html).toContain("chrome-btn assistant-fab");
    } finally {
      client.clear();
      Object.defineProperty(globalThis, "localStorage", { configurable: true, value: prevStorage });
    }
  });
});

describe("DeploymentPreviewCard InlineObjectCard", () => {
  it("renders in editing state with editable name, expression, timezone, message, and Confirm and create", () => {
    const client = new QueryClient();
    const proposal: AssistantDeploymentProposal = {
      admitted: true,
      name: "weekday-report",
      agent: "release-bot",
      environmentId: "env_default",
      expression: "0 9 * * 1-5",
      timezone: "Asia/Shanghai",
      message: "Summarize open release blockers.",
      nextRuns: [{ utcMs: 1700000000000, utc: "2026-12-18T01:00:00Z", local: "2026-12-18T09:00:00+08:00" }],
      warnings: [],
    };
    const html = renderToStaticMarkup(
      createElement(
        QueryClientProvider,
        { client },
        createElement(
          MemoryRouter,
          null,
          createElement(DeploymentPreviewCard, {
            wsId: "default",
            sid: "sess_1",
            callId: "call_1",
            proposal,
          }),
        ),
      ),
    );
    client.clear();
    expect(html).toContain("ui-inline-object-card");
    expect(html).toContain('data-status="editing"');
    expect(html).toContain('value="weekday-report"');
    expect(html).toContain('value="0 9 * * 1-5"');
    expect(html).toContain('value="Asia/Shanghai"');
    expect(html).toContain("Summarize open release blockers.");
    expect(html).toContain("Confirm and create");
    expect(html).toContain("Open in form");
  });
});
