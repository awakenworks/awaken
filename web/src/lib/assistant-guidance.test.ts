import { describe, expect, it } from "vitest";
import { assistantContextForLocation } from "./assistant-guidance";

describe("assistantContextForLocation", () => {
  it("routes every primary Console question to a curated help topic", () => {
    expect(assistantContextForLocation("/w/default/files").topic).toBe("files-artifacts");
    expect(assistantContextForLocation("/w/default/vaults").topic).toBe("runtime-secrets");
    expect(assistantContextForLocation("/w/default/protocols").topic).toBe("api-access");
    expect(assistantContextForLocation("/w/default/webhooks").topic).toBe("webhooks");
  });

  it("keeps exact dynamic route and query context", () => {
    expect(assistantContextForLocation("/w/default/agents/lead", "?stage=advanced&section=orchestration"))
      .toMatchObject({
        label: "Agent",
        topic: "agent",
        path: "/w/default/agents/lead?stage=advanced&section=orchestration",
      });
  });

  it("provides localized labels and starter questions for every surface", () => {
    // A1 same exact location + new locale -> same topic/path and suggestion
    // count, translated display copy only; no parallel bilingual help inventory.
    const english = assistantContextForLocation("/w/default/protocols");
    const context = assistantContextForLocation("/w/default/protocols", "", "zh");
    expect(context.label).toBe("开发集成");
    expect(context.topic).toBe(english.topic);
    expect(context.path).toBe(english.path);
    expect(context.suggestions).toHaveLength(english.suggestions.length);
    expect(context.suggestions.every((suggestion) => /[\u3400-\u9fff]/.test(suggestion))).toBe(true);
  });

  it("localizes an unknown page label without changing its exact route context", () => {
    // Unknown route + admitted Arabic locale -> one localized Console fallback;
    // the path stays exact and no invented navigation or help topic is added.
    expect(assistantContextForLocation("/w/default/unknown", "?view=detail", "ar"))
      .toMatchObject({ label: "وحدة التحكم", topic: "overview", path: "/w/default/unknown?view=detail" });
  });
});
