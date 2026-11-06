import { describe, expect, it } from "vitest";
import { environmentNeedsPackages, sessionEnvironmentAvailable } from "./session-environments";
import type { Environment } from "./api/types";

const environment = (id: string, archived_at?: string): Environment => ({
  id, type: "environment", name: id, archived_at, config: { type: "self_hosted" }, metadata: {}, created_at: "now", updated_at: "now",
});
describe("one Environment selection rule", () => {
  it("retains built-in availability without choosing the first custom record", () => {
    // E1 built-in id -> stable known default even before directory read; E2
    // selected active exact id -> available; E3 missing/archived exact id ->
    // unavailable, never a different automatic Environment selection.
    expect(sessionEnvironmentAvailable("env_local", undefined)).toBe(true);
    expect(sessionEnvironmentAvailable("chosen", [environment("other"), environment("chosen")])).toBe(true);
    expect(sessionEnvironmentAvailable("chosen", [environment("other")])).toBe(false);
    expect(sessionEnvironmentAvailable("chosen", [environment("chosen", "now")])).toBe(false);
  });
  it("flags real package requirements, not the package union discriminator", () => {
    // E4 absent/empty packages or discriminator only -> no package warning;
    // E5 populated package list -> same owner-required provisioning warning.
    expect(environmentNeedsPackages(undefined)).toBe(false);
    expect(environmentNeedsPackages({ ...environment("env"), config: { type: "self_hosted", packages: { type: "packages", pip: [] } } })).toBe(false);
    expect(environmentNeedsPackages({ ...environment("env"), config: { type: "self_hosted", packages: { type: "packages", pip: ["pytest"] } } })).toBe(true);
  });
});
