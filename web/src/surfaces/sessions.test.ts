import { createElement } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { MemoryRouter, Route, Routes } from "react-router";
import { describe, expect, it, vi } from "vitest";
import { AgentsI18nProvider } from "../i18n";
import type { Session } from "../lib/api/types";
import SessionsSurface from "./sessions";

const facts = vi.hoisted(() => ({ sessions: [] as Session[] }));

vi.mock("../lib/app-state", () => ({
  useApp: () => ({ workspaceId: "default", workspaceName: "Default", locale: "en" }),
}));

vi.mock("../components/ui", async (importOriginal) => ({
  ...(await importOriginal<typeof import("../components/ui")>()),
  useConfirm: () => async () => false,
  useToast: () => ({ ok: vi.fn(), err: vi.fn(), info: vi.fn(), push: vi.fn() }),
}));

vi.mock("../lib/api/client", async (importOriginal) => ({
  ...(await importOriginal<typeof import("../lib/api/client")>()),
  api: {
    get: () => Promise.resolve({ data: facts.sessions }),
    post: () => Promise.resolve({}),
  },
}));

function makeSession(index: number, overrides: Partial<Session> = {}): Session {
  return {
    id: `sess_${String(index).padStart(2, "0")}`,
    title: `Task ${index}`,
    status: "idle",
    agent: { id: index % 2 === 0 ? "reviewer" : "planner", name: index % 2 === 0 ? "Reviewer" : "Planner" },
    archived_at: null,
    ...overrides,
  } as unknown as Session;
}

function renderSessions(query = "") {
  const client = new QueryClient();
  client.setQueryData(["sessions", "default"], { data: facts.sessions });
  const html = renderToStaticMarkup(
    createElement(
      QueryClientProvider,
      { client },
      createElement(AgentsI18nProvider, {
        initialLocale: "en",
        children: createElement(
          MemoryRouter,
          { initialEntries: [`/w/default/sessions${query}`] },
          createElement(
            Routes,
            null,
            createElement(Route, { path: "/w/:ws/sessions", element: createElement(SessionsSurface) }),
          ),
        ),
      }),
    ),
  );
  client.clear();
  return html;
}

describe("SessionsSurface UX ergonomics", () => {
  it("hydrates status, agent, and search filters from URL query params and shows Reset", () => {
    facts.sessions = [
      makeSession(1, { status: "running", title: "Live triage" }),
      makeSession(2, { status: "idle", title: "Done review" }),
      makeSession(3, { status: "idle", title: "Archived item", archived_at: "2026-12-20T00:00:00Z" }),
    ];

    const runningHtml = renderSessions("?status=running");
    expect(runningHtml).toContain("Live triage");
    expect(runningHtml).not.toContain("Done review");
    expect(runningHtml).toContain("Reset");
    // Uses canonical CoreUiTone (info) instead of deprecated --agent modifier class.
    expect(runningHtml).toContain("ui-status-pill--info");
    expect(runningHtml).not.toContain("ui-status-pill--agent");
    expect(runningHtml).toContain('href="/w/default/sessions/sess_01?from=sessions"');

    const agentHtml = renderSessions("?agent=reviewer&q=Done");
    expect(agentHtml).toContain("Done review");
    expect(agentHtml).not.toContain("Live triage");
  });

  it("paginates long session lists (>20 rows) cleanly", () => {
    facts.sessions = Array.from({ length: 25 }, (_, index) => makeSession(index + 1));
    const html = renderSessions();
    expect(html).toContain("Task 1");
    expect(html).toContain("Task 20");
    expect(html).not.toContain("Task 21");
    expect(html).toContain("1–20 of 25");
  });
});
