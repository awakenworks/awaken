import { describe, expect, it } from "vitest";
import { ApiClientError } from "../lib/api/client";
import { readFileSync } from "node:fs";
import {
  buildDeferredSandboxPolicy,
  buildEnvironmentConfig,
  buildEnvironmentUpdateConfig,
  canArchiveEnvironment,
  canMutateEnvironment,
  environmentCommandNeedsRead,
  isolationLabel,
  networkingLabel,
  normalizeEnvironmentName,
  resolveEnvironmentProvisioning,
} from "./environments";

const environmentSource = readFileSync(new URL("./environments.tsx", import.meta.url), "utf8");

describe("Environment product language", () => {
  it("uses the canonical Awaken Agents name", () => {
    expect(environmentSource).toContain("Awaken Agents deployment");
    expect(environmentSource).not.toMatch(/Awaken platform|Harness Runtime Platform/i);
  });
});

describe("buildEnvironmentConfig", () => {
  it("emits only the official cloud union fields", () => {
    expect(buildEnvironmentConfig("cloud", "limited", "api.example.com, *.example.org")).toEqual({
      type: "cloud",
      networking: {
        type: "limited",
        allowed_hosts: ["api.example.com", "*.example.org"],
        allow_mcp_servers: true,
        allow_package_managers: true,
      },
    });
  });

  it("omits empty package requirements on create and clears them explicitly on update", () => {
    expect(buildEnvironmentConfig("cloud", "unrestricted", "")).not.toHaveProperty("packages");
    expect(buildEnvironmentUpdateConfig("cloud", "unrestricted", "")).toMatchObject({ packages: null });
  });

  it("keeps non-empty package requirements", () => {
    expect(buildEnvironmentConfig("cloud", "unrestricted", "", { apt: "", cargo: "", gem: "", go: "", npm: "", pip: "httpx==0.28" }))
      .toMatchObject({ packages: { pip: ["httpx==0.28"] } });
  });

  it("emits the exact self-hosted variant without private runtime or sandbox fields", () => {
    expect(buildEnvironmentConfig("self_hosted", "limited", "ignored.example")).toEqual({
      type: "self_hosted",
    });
  });
});

describe("buildDeferredSandboxPolicy", () => {
  // UI decision table:
  // U1 cloud/eager and U3 self-hosted/eager -> Environment only, no policy.
  // U2 cloud/on_tool_use -> fail closed before writing a policy.
  // U4 self-hosted/on_tool_use -> exact active v1 policy before one atomic Environment create.
  it.each([
    ["cloud", "eager"],
    ["self_hosted", "eager"],
  ] as const)("does not create a policy for %s / %s", (placement, provisioning) => {
    expect(buildDeferredSandboxPolicy("env_1", placement, provisioning)).toBeNull();
  });

  it("fails closed if deferred creation is requested for cloud placement", () => {
    expect(() => buildDeferredSandboxPolicy("env_1", "cloud", "on_tool_use")).toThrow(
      /requires a self-hosted native Awaken Environment/,
    );
  });

  it("creates the exact native deferred policy for a self-hosted Environment", () => {
    expect(buildDeferredSandboxPolicy("env_1", "self_hosted", "on_tool_use")).toEqual({
      id: "environment-env_1-sandbox",
      config: {},
      provisioning: "on_tool_use",
      disabled: false,
    });
  });
});

describe("isolationLabel", () => {
  it("shows official environment networking", () => {
    expect(isolationLabel({ type: "cloud", networking: { type: "unrestricted" } })).toBe("unrestricted");
  });

  it("presents networking values as readable UI copy", () => {
    expect(networkingLabel({ type: "cloud", networking: { type: "limited" } })).toBe("Allowlist");
    expect(networkingLabel({ type: "self_hosted" }, "zh")).toBe("由 Provider 决定");
  });
});


describe("unkeyed Environment recovery", () => {
  it("offers a fresh read for unknown or committed results and never replays the write", () => {
    // U1 explicit precommit rejection -> editable; U2 missing response/outage
    // -> frozen intent + read; U3 commit receipt (even legacy 409) -> read.
    for (const status of [400, 401, 403, 404, 409, 422]) expect(environmentCommandNeedsRead(new ApiClientError(status, "rejected", "detail"))).toBe(false);
    for (const error of [new Error("network lost"), new ApiClientError(503, "unavailable", "detail")]) expect(environmentCommandNeedsRead(error)).toBe(true);
    const committed = new ApiClientError(409, "conflict", "detail");
    committed.environmentCommit = { id: "env_original" };
    expect(environmentCommandNeedsRead(committed)).toBe(true);
  });
});

describe("Environment-to-Sandbox UI state guards", () => {
  it("resets deferred Sandbox provisioning when switching placement back to cloud", () => {
    expect(resolveEnvironmentProvisioning("self_hosted", "on_tool_use")).toBe("on_tool_use");
    expect(resolveEnvironmentProvisioning("self_hosted", "eager")).toBe("eager");
    expect(resolveEnvironmentProvisioning("cloud", "on_tool_use")).toBe("eager");
    expect(resolveEnvironmentProvisioning("cloud", "eager")).toBe("eager");
  });

  it("normalizes blank and whitespace-only names to a safe fallback", () => {
    expect(normalizeEnvironmentName("")).toBe("environment");
    expect(normalizeEnvironmentName("   \t  ")).toBe("environment");
    expect(normalizeEnvironmentName("  prod-sandbox  ")).toBe("prod-sandbox");
    expect(normalizeEnvironmentName("   ", "existing")).toBe("existing");
  });

  it("allows editing the default Environment while blocking archive of the active default and archived Environments", () => {
    expect(canMutateEnvironment({ id: "env_default", archived_at: null })).toBe(true);
    expect(canMutateEnvironment({ id: "env_1", archived_at: "2026-12-09T00:00:00Z" })).toBe(false);
    expect(canMutateEnvironment({ id: "env_1", archived_at: null })).toBe(true);
    expect(canArchiveEnvironment({ id: "env_default", archived_at: null }, "env_default")).toBe(false);
    expect(canArchiveEnvironment({ id: "env_default", archived_at: null }, "env_1")).toBe(true);
    expect(canArchiveEnvironment({ id: "env_1", archived_at: null }, "env_1")).toBe(false);
    expect(canArchiveEnvironment({ id: "env_1", archived_at: "2026-12-09T00:00:00Z" }, "env_default")).toBe(false);
  });

  it("wires placement reset, configurable default controls, error refresh, and SandboxTiming visibility", () => {
    expect(environmentSource).toContain("handlePlacementChange");
    expect(environmentSource).toContain("DEFAULT_ENVIRONMENT_ID");
    expect(environmentSource).toContain("Set as default");
    expect(environmentSource).toContain("setDefault.error && <ApiProblemNotice");
    expect(environmentSource).toContain("<SandboxTiming id={environment.id} />");
  });
});
