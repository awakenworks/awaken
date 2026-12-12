import { createElement } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { describe, expect, it, vi } from "vitest";
import { ApiClientError } from "../../lib/api/client";
import type { Environment } from "../../lib/api/types";
import SessionEnvironmentPicker from "./SessionEnvironmentPicker";

const fixture = vi.hoisted(() => ({
  defaultEnv: { data: { environment_id: "env_default" } as { environment_id: string } | undefined, error: null as Error | null, isPending: false },
}));

vi.mock("../../lib/session-environments", async (importOriginal) => ({
  ...(await importOriginal<typeof import("../../lib/session-environments")>()),
  useDefaultEnvironment: () => fixture.defaultEnv,
}));

const env = (id: string, name: string, archived_at?: string): Environment => ({
  id,
  type: "environment",
  name,
  archived_at,
  config: { type: "cloud", networking: { type: "unrestricted" } },
  metadata: {},
  created_at: "2026-01-01T00:00:00Z",
  updated_at: "2026-01-01T00:00:00Z",
});

describe("SessionEnvironmentPicker dynamic default environment", () => {
  it("labels the active configured default rather than hardcoding env_default", () => {
    fixture.defaultEnv = { data: { environment_id: "env_team" }, error: null, isPending: false };
    const html = renderToStaticMarkup(
      createElement(SessionEnvironmentPicker, {
        value: "env_team",
        onChange: vi.fn(),
        environments: [env("env_default", "Default"), env("env_team", "Team Cloud")],
      }),
    );
    expect(html).toContain(">Team Cloud (Default)</option>");
    expect(html).toContain(">Default</option>");
    expect(html).not.toContain(">Default (Default)</option>");
    expect(html).not.toContain("Selected Environment unavailable");
  });

  it("falls back cleanly to env_default when the default-environment query fails or is loading", () => {
    fixture.defaultEnv = {
      data: undefined,
      error: new ApiClientError(503, "unavailable", "Coordinator temporarily unreachable"),
      isPending: false,
    };
    const html = renderToStaticMarkup(
      createElement(SessionEnvironmentPicker, {
        value: "env_default",
        onChange: vi.fn(),
        environments: undefined,
      }),
    );
    expect(html).toContain('value="env_default"');
    expect(html).not.toContain("Selected Environment unavailable");
  });

  it("warns without silently rewriting when the selected Environment is archived or missing", () => {
    fixture.defaultEnv = { data: { environment_id: "env_team" }, error: null, isPending: false };
    const html = renderToStaticMarkup(
      createElement(SessionEnvironmentPicker, {
        value: "env_retired",
        onChange: vi.fn(),
        environments: [env("env_team", "Team Cloud"), env("env_retired", "Retired", "2026-01-02T00:00:00Z")],
        error: new ApiClientError(409, "conflict", "archived"),
        onRetry: vi.fn(),
      }),
    );
    expect(html).toContain("Selected Environment unavailable");
    expect(html).toContain("Choose an available Environment before starting a new Session.");
    expect(html).toContain("Retry");
  });
});
