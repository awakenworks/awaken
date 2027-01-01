import { createElement } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { MemoryRouter } from "react-router";
import { describe, expect, it, vi } from "vitest";
import { AgentsI18nProvider } from "../../i18n";
import ConsoleReturnBar, { resolveReturnOrigin } from "./ConsoleReturnBar";

vi.mock("../../lib/app-state", () => ({ useApp: () => ({ workspaceId: "team space" }) }));

describe("ConsoleReturnBar", () => {
  it("resolves only safe, workspace-scoped return origins", () => {
    expect(resolveReturnOrigin("overview", "team space", "/w/team%20space/models")).toEqual({
      href: "/w/team%20space/overview",
      label: "Overview",
    });
    expect(resolveReturnOrigin("session:ses_123", "default", "/w/default/agents/reviewer")).toEqual({
      href: "/w/default/sessions/ses_123",
      label: "Session",
    });
    expect(resolveReturnOrigin("agent:pr-bot", "default", "/w/default/models")).toEqual({
      href: "/w/default/agents/pr-bot",
      label: "Agent",
    });
    // Quickstart on Session detail is owned by QuickstartIntegrateNotice.
    expect(resolveReturnOrigin("quickstart", "default", "/w/default/sessions/ses_1")).toBeNull();
    // Rejects arbitrary URLs, traversal, and unknown origins.
    expect(resolveReturnOrigin("https://evil.example", "default", "/w/default/models")).toBeNull();
    expect(resolveReturnOrigin("session:../escape", "default", "/w/default/models")).toBeNull();
    expect(resolveReturnOrigin("agent:a/b", "default", "/w/default/models")).toBeNull();
    expect(resolveReturnOrigin("unknown", "default", "/w/default/models")).toBeNull();
  });

  it("renders a return link when ?from= carries a valid origin and stays silent otherwise", () => {
    const withOrigin = renderToStaticMarkup(
      createElement(AgentsI18nProvider, {
        initialLocale: "en",
        children: createElement(MemoryRouter, {
          initialEntries: ["/w/team%20space/models?from=overview"],
          children: createElement(ConsoleReturnBar),
        }),
      }),
    );
    expect(withOrigin).toContain('href="/w/team%20space/overview"');
    expect(withOrigin).toContain("Return to Overview");

    const withoutOrigin = renderToStaticMarkup(
      createElement(AgentsI18nProvider, {
        initialLocale: "en",
        children: createElement(MemoryRouter, {
          initialEntries: ["/w/team%20space/models"],
          children: createElement(ConsoleReturnBar),
        }),
      }),
    );
    expect(withoutOrigin).toBe("");
  });
});
