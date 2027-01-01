import { describe, expect, it } from "vitest";
import {
  protocolForHash,
  isTrackBHash,
  resolveDefaultProtocolEnvironment,
  PROTOCOL_HELP,
  protocolDocsUrl,
  managedCredentialLabel,
  connectionEndpoint,
  normalizeConnectionBaseUrl,
  connectionSteps,
  serviceKeyOwner,
} from "./protocols";
import type { Environment } from "../lib/api/types";
import { PROTOCOLS, PROTOCOL_EXTENSIONS } from "../lib/protocol-guide";
import { textForLocale } from "../i18n";

describe("built-in protocol guide", () => {
  // DT-ISSUER: Cloud identity or a verified suite projection owns issuance,
  // even with stale local Access=true; otherwise explicit local IAM owns it.
  // Explicit no-login needs no key. Missing/disabled evidence grants no issuer.
  // The renderer separately gates pending/failed discovery before this projection.
  it.each([
    [true, "self-managed", false, "workspace"],
    [false, "no-login", false, "no-login"],
    [false, "self-managed", false, "unavailable"],
    [false, undefined, false, "unavailable"],
    [true, "self-managed", true, "cloud"],
    [true, "awaken-cloud", false, "cloud"],
  ] as const)("projects the credential owner from %s/%s/%s", (access, identity, hosted, expected) => {
    expect(serviceKeyOwner(access, identity, hosted)).toBe(expected);
  });
  // P1 every protocol retains its three steps; P2 Chinese changes copy only;
  // P3 missing access management preserves distinct no-login and authenticated
  // remediation. No locale introduces credentials or changes callable endpoints.
  it("localizes the canonical connection steps without a second protocol guide", () => {
    for (const protocol of PROTOCOLS) {
      const en = connectionSteps(protocol, "en", true, "self-managed");
      const zh = connectionSteps(protocol, "zh", true, "self-managed");
      expect(en).toEqual(PROTOCOL_HELP[protocol.id].steps);
      expect(zh).toHaveLength(en.length);
      expect(zh.every(step => /[\u3400-\u9fff]/.test(step))).toBe(true);
    }
    expect(connectionSteps(PROTOCOLS[0], "zh", false, "no-login")[0]).toContain("不要求 API Key");
    expect(connectionSteps(PROTOCOLS[0], "zh", false, "self-managed")[0]).toContain("未开放");
  });

  it("covers every production adapter with a unique callable endpoint", () => {
    expect(PROTOCOLS.map((protocol) => protocol.id)).toEqual([
      "managed", "ai-sdk", "ag-ui", "a2a", "mcp", "llm-gateway",
    ]);
    expect(new Set(PROTOCOLS.map((protocol) => protocol.endpoint)).size).toBe(PROTOCOLS.length);
    expect(new Set(PROTOCOLS.map((protocol) => protocol.docs)).size).toBe(PROTOCOLS.length);
    expect(PROTOCOLS.every((protocol) => protocol.useWhen.length > 20
      && textForLocale("zh", protocol.useWhen) !== protocol.useWhen)).toBe(true);
  });

  it("links every protocol to its localized Awaken Agents documentation", () => {
    expect(protocolDocsUrl("en", "managed-agents"))
      .toBe("https://awakenworks.com/docs/agents/protocols/managed-agents/");
    expect(protocolDocsUrl("zh", "managed-agents"))
      .toBe("https://awakenworks.com/zh/docs/agents/protocols/managed-agents/");
    expect(PROTOCOL_EXTENSIONS.map((extension) => extension.docs)).toEqual(["acp", "live-inbox", "rust-embedded-agent"]);
    for (const extension of PROTOCOL_EXTENSIONS) {
      expect(protocolDocsUrl("en", extension.docs))
        .toBe(`https://awakenworks.com/docs/agents/protocols/${extension.docs}/`);
      expect(extension.useWhen.length).toBeGreaterThan(20);
      expect(extension.guidance.length).toBeGreaterThan(20);
    }
  });

  it("builds client-visible connection addresses without hard-coded hosts", () => {
    expect(normalizeConnectionBaseUrl("https://agents.example.com///"))
      .toBe("https://agents.example.com");
    expect(connectionEndpoint("https://agents.example.com/", "/v1/sessions"))
      .toBe("https://agents.example.com/v1/sessions");
    expect(connectionEndpoint("https://agents.example.com", "Agent model runtime"))
      .toBe("Agent model runtime");
  });

  it("does not send no-login users to unavailable service-key management", () => {
    expect(managedCredentialLabel(false, "no-login", "en")).toBe("No key required in local no-login mode");
    expect(managedCredentialLabel(false, "no-login", "zh")).toBe("本地 no-login 模式无需 Key");
    expect(managedCredentialLabel(true, "self-managed", "en")).toBe("Workspace service API key");
    expect(managedCredentialLabel(false, "self-managed", "en")).toBe("Service API keys unavailable in this deployment");
  });

  it.each(["en", "zh", "ja", "ar"] as const)("keeps Hosted key ownership distinct from local IAM in %s", (locale) => {
    // DT-KEYGUIDE G1 exact suite hub -> Cloud-owned credential instructions,
    // even if local Access discovery is stale/true. G2 no hub -> unchanged
    // local no-login/self-managed cases above. G3 application protocols retain
    // their short-token owner and never request a Developer Key or restart.
    const steps = connectionSteps(PROTOCOLS[0], locale, false, "cloud", true);
    expect(steps).toHaveLength(3);
    expect(managedCredentialLabel(true, "self-managed", locale, true))
      .toBe(textForLocale(locale, "Cloud Developer Key"));
    // G4 Cloud-managed identity without a directory projection (local Cloud
    // composition or failed hub read) -> same credential owner, no restart hint.
    expect(managedCredentialLabel(false, "awaken-cloud", locale))
      .toBe(textForLocale(locale, "Cloud Developer Key"));
    expect(connectionSteps(PROTOCOLS[0], locale, false, "awaken-cloud")).toEqual(steps);
    expect(steps[0]).toBe(textForLocale(locale, "Ask your organization administrator for a Cloud Developer Key bound to this Agents Workspace with Awaken API access."));
    expect(connectionSteps(PROTOCOLS[1], locale, false, "cloud", true))
      .toEqual(PROTOCOL_HELP["ai-sdk"].steps.map((step) => textForLocale(locale, step)));
  });

  it("marks MCP as dedicated-token gated", () => {
    expect(PROTOCOLS.find((protocol) => protocol.id === "mcp")?.token).toBe("dedicated");
  });

  it.each(["en", "zh", "ja", "ar"] as const)("uses deployment-owned MCP export guidance in %s", (locale) => {
    // DT-MCP M1 standalone -> typed deployment config, never retired ambient
    // environment discovery. M2 Hosted/Cloud identity -> administrator-owned
    // export and dedicated bearer, no local restart or Developer Key reuse.
    // M3 both -> explicit optional inbound export; external MCP connections
    // retain their existing catalog/Vault owner and a correctly named link.
    const mcp = PROTOCOLS.find((protocol) => protocol.id === "mcp")!;
    const local = connectionSteps(mcp, locale, true, "self-managed");
    expect(local[0]).toContain("mcp_bearer_token");
    expect(local.join(" ")).not.toContain("AWAKEN_MCP_BEARER_TOKEN");
    const hosted = connectionSteps(mcp, locale, false, "awaken-cloud");
    expect(hosted[0]).toBe(textForLocale(locale, "Ask the deployment administrator whether Awaken's MCP export is enabled and request its dedicated token. A Cloud Developer Key is not a substitute."));
    expect(hosted.slice(1)).toEqual(local.slice(1));
    expect(textForLocale(locale, PROTOCOL_HELP.mcp.credential)).toBeTruthy();
  });

  it("separates service and application credentials", () => {
    expect(PROTOCOLS.filter((protocol) => protocol.token === "application").map((protocol) => protocol.id))
      .toEqual(["ai-sdk", "ag-ui"]);
    expect(PROTOCOLS.filter((protocol) => protocol.token === "service").map((protocol) => protocol.id))
      .toEqual(["managed", "a2a", "llm-gateway"]);
  });

  it("keeps connection guidance with every protocol", () => {
    expect(Object.keys(PROTOCOL_HELP)).toEqual(PROTOCOLS.map((protocol) => protocol.id));
    for (const protocol of PROTOCOLS) {
      const help = PROTOCOL_HELP[protocol.id];
      expect(help.steps).toHaveLength(3);
      expect(help.credential.length).toBeGreaterThan(0);
    }
    expect(PROTOCOL_HELP.managed.steps.join(" ")).toContain("one-time secret");
    expect(PROTOCOL_HELP.managed.steps.join(" ")).toContain("Never expose this key");
  });

  it("selects one method while preserving old A2A and advanced entry points", () => {
    // DT-METHOD: known hash -> that sole method; old A2A bookmark -> same
    // canonical A2A guide. Unknown/advanced hash -> stable default guide;
    // advanced disclosure is owned by the renderer, never another route.
    for (const protocol of PROTOCOLS) expect(protocolForHash(`#protocol-${protocol.id}`)).toBe(protocol);
    expect(protocolForHash("#a2a-federation").id).toBe("a2a");
    expect(protocolForHash("#unknown").id).toBe("managed");
    expect(isTrackBHash("#protocol-rust-embedded")).toBe(true);
    expect(isTrackBHash("#protocol-managed")).toBe(false);
    expect(isTrackBHash("#protocol-acp")).toBe(false);
    expect(isTrackBHash("")).toBe(false);
  });

  it("auto-resolves the default or sole active Environment without overwriting explicit URL coordinates", () => {
    const mkEnv = (id: string, archived = false): Environment => ({
      id,
      type: "environment",
      name: id,
      config: { type: "self_hosted" },
      metadata: {},
      created_at: "2026-11-03T00:00:00Z",
      updated_at: "2026-11-03T00:00:00Z",
      ...(archived ? { archived_at: "2026-11-04T00:00:00Z" } : {}),
    });
    const activeDefault = mkEnv("env_default");
    const activeCustom = mkEnv("env_prod");
    const archivedDefault = mkEnv("env_default", true);

    // Explicit URL coordinate is never overwritten, even if unknown.
    expect(resolveDefaultProtocolEnvironment("env_explicit", [activeDefault], "env_default")).toBeUndefined();
    expect(resolveDefaultProtocolEnvironment("missing_env", [activeDefault], "env_default")).toBeUndefined();
    // Workspace default wins when multiple active environments exist.
    expect(resolveDefaultProtocolEnvironment("", [activeCustom, activeDefault], "env_default")).toBe("env_default");
    // Archived default is skipped; sole remaining active environment is picked.
    expect(resolveDefaultProtocolEnvironment("", [archivedDefault, activeCustom], "env_default")).toBe("env_prod");
    // Sole active environment is picked even when its ID differs from defaultEnvironmentId.
    expect(resolveDefaultProtocolEnvironment("", [activeCustom], "env_default")).toBe("env_prod");
    // Multiple active environments with no matching default leave selection explicit to the user.
    expect(resolveDefaultProtocolEnvironment("", [activeCustom, mkEnv("env_stage")], "env_default")).toBeUndefined();
    // Empty or all-archived environments yield undefined.
    expect(resolveDefaultProtocolEnvironment("", [], "env_default")).toBeUndefined();
    expect(resolveDefaultProtocolEnvironment("", [archivedDefault], "env_default")).toBeUndefined();
  });

  it.each(["zh", "ja", "ar"] as const)("localizes dual-track and Track B controls in %s", (locale) => {
    for (const key of [
      "Track A · Connect to Awaken Server",
      "Track B · In-Process (No Server)",
      "In-process Rust crate",
      "Zero server",
      "View raw Markdown",
      "Copy Rust embedded guide",
      "Preview Rust embedded guide",
    ]) {
      expect(textForLocale(locale, key)).not.toBe(key);
    }
  });
});
