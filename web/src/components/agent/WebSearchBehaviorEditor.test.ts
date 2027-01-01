import { describe, expect, it } from "vitest";
import { defaultWebSearchConfig, webSearchProviderOptions } from "./WebSearchBehaviorEditor";

describe("WebSearch capability projection", () => {
  /** Cause/effect table: free, optional-credential, paid, adaptive-auto, and
   * provider-server schema branches project distinct realizations and credential
   * requirements; defaultWebSearchConfig always picks a non-secret host_executed
   * branch (never auto_adaptive without fallbacks); missing branches invent nothing. */
  it("derives provider, optional credential, and auto_adaptive decisions from schema only", () => {
    const schema = {
      oneOf: [
        { title: "Auto", "x-awaken-realization": "auto_adaptive", properties: { provider_id: { const: "auto" }, options: { type: "object" } }, required: ["provider_id", "fallbacks"] },
        { title: "Free", "x-awaken-realization": "host_executed", properties: { provider_id: { const: "free" }, options: { type: "object" } }, required: ["provider_id"] },
        { title: "SearXNG", "x-awaken-realization": "host_executed", properties: { provider_id: { const: "searxng" }, credential: { type: "object" }, options: { type: "object" } }, required: ["provider_id"] },
        { title: "Paid", "x-awaken-realization": "host_executed", properties: { provider_id: { const: "paid" }, credential: { type: "object" }, options: { type: "object" } }, required: ["provider_id", "credential"] },
        { title: "Hosted", "x-awaken-realization": "provider_server", properties: { provider_id: { const: "hosted" }, options: { type: "object" } }, required: ["provider_id"] },
      ],
    };
    const options = webSearchProviderOptions(schema);
    expect(options).toEqual([
      { id: "auto", label: "Auto", requiresCredential: false, optionalCredential: false, optionsSchema: { type: "object" }, realization: "auto_adaptive" },
      { id: "free", label: "Free", requiresCredential: false, optionalCredential: false, optionsSchema: { type: "object" }, realization: "host_executed" },
      { id: "searxng", label: "SearXNG", requiresCredential: false, optionalCredential: true, optionsSchema: { type: "object" }, realization: "host_executed" },
      { id: "paid", label: "Paid", requiresCredential: true, optionalCredential: false, optionsSchema: { type: "object" }, realization: "host_executed" },
      { id: "hosted", label: "Hosted", requiresCredential: false, optionalCredential: false, optionsSchema: { type: "object" }, realization: "provider_server" },
    ]);
    // Even if auto appears first in a custom schema, defaultWebSearchConfig skips it
    // and selects a zero-prerequisite host_executed provider.
    expect(defaultWebSearchConfig(schema)).toEqual({ provider_id: "free", options: {} });
    // Fallback candidates only admit host_executed providers (never auto_adaptive or provider_server).
    expect(options.filter((provider) => provider.realization === "host_executed").map((p) => p.id))
      .toEqual(["free", "searxng", "paid"]);
    expect(webSearchProviderOptions({})).toEqual([]);
  });
});
