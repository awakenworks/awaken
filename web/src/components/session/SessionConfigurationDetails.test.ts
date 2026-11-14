import { createElement } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { describe, expect, it, vi } from "vitest";
import type { Session } from "../../lib/api/types";
import SessionConfigurationDetails from "./SessionConfigurationDetails";
import SessionIntegrations from "./SessionIntegrations";

vi.mock("react-router", () => ({ Link: ({ children }: { children: import("react").ReactNode }) => createElement("a", null, children) }));
const session = { agent: {
  id: "reviewer", type: "agent", version: 3, model: { id: "selected-model" }, name: "Reviewer", description: null,
  system: "Read the original release checklist. Do not deploy.",
  tools: [{ type: "agent_toolset_20260401", default_config: { enabled: false, permission_policy: { type: "always_ask" } } }],
  skills: [{ type: "custom", skill_id: "release-procedure", version: "2" }],
  mcp_servers: [{ type: "url", name: "Release source", url: "https://source.example/mcp" }],
  multiagent: null,
} } as Session;

describe("Session configuration inspection", () => {
  it("shows selected instructions, tool permissions, Skills and delegation without reading a current draft", () => {
    // DT-CONFIG: Session contains explicit values -> each has a named readable
    // section; absent instructions -> explicit absence. The component accepts
    // only the Session projection, so a current Agent draft cannot replace it.
    // This verifies presentation, not Native-only fields absent from this wire.
    const html = renderToStaticMarkup(createElement(SessionConfigurationDetails, { session }));
    for (const text of ["Reported Session configuration", "System instructions", "Read the original release checklist", "always_ask", "release-procedure", "Release source", "Orchestration"]) expect(html).toContain(text);
    expect(renderToStaticMarkup(createElement(SessionConfigurationDetails, { session: { ...session, agent: { ...session.agent, system: null } } }))).toContain("No system instructions reported.");
  });

  it("does not turn an MCP desired configuration into successful-connection evidence", () => {
    // DT-MCP: configured server with no activation/call observation -> configured
    // label and Activity guidance, never connected/active. Session MCP is the
    // root's desired set even while realization is requested or has failed.
    const html = renderToStaticMarkup(createElement(SessionIntegrations, { session, workspaceId: "workspace" }));
    expect(html).toContain("Release source");
    expect(html).toContain("configured");
    expect(html).toContain("Inspect Activity");
    expect(html).not.toContain("connected successfully");
    expect(html).not.toContain(">active<");
  });
});
