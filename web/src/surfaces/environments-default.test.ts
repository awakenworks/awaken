import { createElement } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { describe, expect, it, vi } from "vitest";
import { ApiClientError } from "../lib/api/client";
import type { Environment } from "../lib/api/types";
import EnvironmentsSurface from "./environments";

const fixture = vi.hoisted(() => ({
  envs: [] as Environment[],
  defaultId: "env_default",
  setDefaultError: null as Error | null,
}));

vi.mock("@tanstack/react-query", async (importOriginal) => ({
  ...(await importOriginal<typeof import("@tanstack/react-query")>()),
  useQueryClient: () => ({ invalidateQueries: vi.fn() }),
  useQuery: (opts: { queryKey: unknown[] }) => {
    const key = opts.queryKey[0];
    if (key === "environments") return { data: { data: fixture.envs }, error: null, isLoading: false, refetch: vi.fn() };
    if (key === "env-sandbox-policy") return { data: { provisioning: "eager" }, error: null, isLoading: false };
    return { data: undefined, error: null, isLoading: false };
  },
  useMutation: (() => {
    let call = 0;
    return () => {
      call += 1;
      // First useMutation in EnvironmentsWorkspace is setDefault; second is archive.
      const isSetDefault = call % 2 === 1;
      return {
        mutate: vi.fn(),
        reset: vi.fn(),
        isPending: false,
        isError: isSetDefault && Boolean(fixture.setDefaultError),
        error: isSetDefault ? fixture.setDefaultError : null,
        variables: undefined,
      };
    };
  })(),
}));

vi.mock("../lib/session-environments", () => ({
  useDefaultEnvironment: () => ({ data: { environment_id: fixture.defaultId }, error: null, isPending: false }),
}));

vi.mock("../lib/app-state", () => ({
  useApp: () => ({ workspaceId: "ws_test", locale: "en" }),
}));

vi.mock("../components/ui/Confirm", () => ({
  useConfirm: () => vi.fn(),
}));

vi.mock("../components/ui/Toast", () => ({
  useToast: () => ({ ok: vi.fn(), err: vi.fn() }),
}));

vi.mock("../components/app/PageNextStep", () => ({
  default: () => null,
}));

const cloudEnv = (id: string, name: string, archived_at?: string): Environment => ({
  id,
  type: "environment",
  name,
  archived_at,
  config: { type: "cloud", networking: { type: "unrestricted" } },
  metadata: {},
  created_at: "2026-01-01T00:00:00Z",
  updated_at: "2026-01-01T00:00:00Z",
});

describe("EnvironmentsSurface configurable default UX", () => {
  it("protects the active configured default from archive while allowing switching and archiving non-default rows", () => {
    fixture.envs = [cloudEnv("env_default", "Default"), cloudEnv("env_team", "Team Cloud")];
    fixture.defaultId = "env_team";
    fixture.setDefaultError = null;

    const html = renderToStaticMarkup(createElement(EnvironmentsSurface));
    const rows = html.match(/<tr\b[^>]*>[\s\S]*?<\/tr>/g) ?? [];
    const defaultRow = rows.find((row) => row.includes("env_default")) ?? "";
    const teamRow = rows.find((row) => row.includes("env_team")) ?? "";

    expect(teamRow).toContain(">Default<");
    expect(teamRow).not.toContain("Set as default");
    expect(teamRow).not.toContain(">Archive<");
    expect(teamRow).toContain(">Edit<");

    expect(defaultRow).toContain("Set as default");
    expect(defaultRow).toContain(">Edit<");
    expect(defaultRow).toContain(">Archive<");
  });

  it.each([
    [409, "conflict", "Cannot set an archived environment as default"],
    [404, "not_found", "Environment not found"],
    [503, "unavailable", "Coordinator unreachable"],
  ])("surfaces ApiProblemNotice when PUT /v1/awaken/environments/default fails with %s", (status, code, detail) => {
    fixture.envs = [cloudEnv("env_default", "Default")];
    fixture.defaultId = "env_default";
    fixture.setDefaultError = new ApiClientError(status, code, detail);

    const html = renderToStaticMarkup(createElement(EnvironmentsSurface));
    expect(html).toContain(detail);
  });
});
