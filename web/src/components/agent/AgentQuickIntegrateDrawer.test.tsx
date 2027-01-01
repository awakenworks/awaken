import { describe, expect, it } from "vitest";
import { quickIntegrateFullGuidePath } from "./AgentQuickIntegrateDrawer";

describe("quickIntegrateFullGuidePath", () => {
  it("omits environment query param when environmentId is omitted or blank instead of leaking env_default", () => {
    const omitted = quickIntegrateFullGuidePath("ws_demo", "ai-sdk", {
      agentId: "agent_1",
      agentVersion: 2,
    });
    expect(omitted).toContain("agent=agent_1");
    expect(omitted).toContain("version=2");
    expect(omitted).not.toContain("environment=");
    expect(omitted).not.toContain("env_default");

    const blank = quickIntegrateFullGuidePath("ws_demo", "ag-ui", {
      agentId: "agent_1",
      environmentId: "   ",
    });
    expect(blank).not.toContain("environment=");
    expect(blank).not.toContain("env_default");
  });

  it("preserves explicit environmentId and excludes unsaved 'new' agent placeholder", () => {
    const explicit = quickIntegrateFullGuidePath("ws_demo", "managed", {
      agentId: "agent_1",
      agentVersion: 3,
      environmentId: " env_staging ",
    });
    expect(explicit).toContain("agent=agent_1");
    expect(explicit).toContain("version=3");
    expect(explicit).toContain("environment=env_staging");

    const unsaved = quickIntegrateFullGuidePath("ws_demo", "ai-sdk", {
      agentId: "new",
      environmentId: "env_prod",
    });
    expect(unsaved).not.toContain("agent=");
    expect(unsaved).toContain("environment=env_prod");
  });
});
