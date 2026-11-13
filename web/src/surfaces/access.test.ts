import { describe, expect, it } from "vitest";
import { mintedServiceKey, serviceKeyCreationUnconfirmed, serviceKeyRoleGuidance } from "./access";
import { ApiClientError } from "../lib/api/client";

describe("service API key onboarding", () => {
  it.each([400, 401, 403, 404, 409, 422])("keeps a definite HTTP %s refusal repairable", (status) => {
    // DT-LOCAL-KEY F1 recognized refusal -> editable input, no claimed key.
    expect(serviceKeyCreationUnconfirmed(new ApiClientError(status, "refused", "refused"))).toBe(false);
  });
  it.each([new TypeError("transport"), new DOMException("deadline", "TimeoutError"),
    new ApiClientError(500, "unknown", "unknown"), new ApiClientError(503, "unknown", "unknown")])(
    "never treats $name as proof that issuance did not commit", (cause) => {
      // F2 transport/deadline/5xx -> unknown; only an explicit new intent after
      // a directory read may issue again. Error display owns no key rollback.
      expect(serviceKeyCreationUnconfirmed(cause)).toBe(true);
    });
  it("extracts only the one-time secret and never serializes the response", () => {
    expect(mintedServiceKey({
      token: "sk-awaken-once", // awaken-allow(secret): -- inert one-time-key fixture
      api_token: { id: "token-1" },
    })).toEqual({
      id: "token-1",
      secret: "sk-awaken-once", // awaken-allow(secret): -- inert expected fixture
    });
    expect(() => mintedServiceKey({ api_token: { id: "token-1" } }))
      .toThrow("did not return a one-time service API key");
  });

  it("makes the SDK run boundary explicit for every selectable role", () => {
    // C/E table: read-only -> no Session creation; Workspace admin -> SDK
    // creation; admin -> full authority at the minted Workspace binding, not
    // an automatic organization/cross-Workspace grant. Existing principal
    // bindings remain PDP-owned; this is a presentation guard, not a policy.
    expect(serviceKeyRoleGuidance("workspace_restricted_developer", "en")).toContain("cannot create Sessions");
    expect(serviceKeyRoleGuidance("workspace_admin", "en")).toContain("SDK quickstart");
    expect(serviceKeyRoleGuidance("admin", "en")).toContain("in this Workspace");
    expect(serviceKeyRoleGuidance("admin", "en")).toContain("does not grant cross-Workspace or organization-level access");
    expect(serviceKeyRoleGuidance("admin", "zh")).toContain("本身不会授予跨工作区或组织级权限");
    expect(serviceKeyRoleGuidance("workspace_admin", "zh")).toContain("SDK 快速开始");
  });

  it.each(["secret", "cleartext", "value"])("rejects the unowned %s secret alias", (field) => {
    // DT-LOCAL-KEY W1 IAM's token + exact api_token.id -> usable one-time
    // receipt (above); W2 legacy guesses -> reject, never select another
    // credential field. The published IAM wire and management_tokens test
    // own the shape; Cloud's different `secret` receipt is not copied here.
    expect(() => mintedServiceKey({ api_token: { id: "token-1" }, [field]: "inert-fixture" }))
      .toThrow("one-time service API key");
  });

  it("rejects an issuance without its exact revocation identity", () => {
    // W3 secret without id -> unknown issuance, no guessed directory match.
    expect(() => mintedServiceKey({ token: "inert-fixture" })) // awaken-allow(secret): malformed inert receipt
      .toThrow("one-time service API key");
  });
});
