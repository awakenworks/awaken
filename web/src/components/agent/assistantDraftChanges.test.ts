import { describe, expect, it } from "vitest";
import { BLANK_AGENT_CONFIG } from "./AgentEditorChrome";
import { assistantDraftChoice, assistantDraftReviewChanges, chooseAssistantDraftValue, mergeAssistantDraft } from "./assistantDraftChanges";
import type { AgentConfig } from "../../lib/api/types";

describe("Assistant Draft reconciliation", () => {
  // Decision table: A1 hinted + no manual overlap -> merge only hinted fields;
  // A2 hinted + same/prefix manual overlap -> preserve local value + conflict;
  // A3 full snapshot + manual edits -> preserve edits, merge other fields;
  // A4 deleted field -> remove only that field; A5 untrusted prototype path ->
  // ignore without global mutation; A6 plugin proposal -> preserve manual list.
  const current = { ...BLANK_AGENT_CONFIG, id: "reviewer", system: "human", name: "Original", generation: 1 };
  const saved = { ...current, system: "assistant", name: "New name", generation: 2 };

  it("merges disjoint changes and keeps exact manual conflicts", () => {
    const result = mergeAssistantDraft(current, saved, ["system", "name"], new Set(["system"]));
    expect(result.config).toMatchObject({ system: "human", name: "New name", generation: 2 });
    expect(result.conflicts).toEqual(["system"]);
    expect(result.applied).toEqual(["name"]);
    expect(current.name).toBe("Original");
  });

  it("protects manual edits even when an older tool omits path hints", () => {
    expect(mergeAssistantDraft(current, saved, [], new Set(["system"])).config)
      .toMatchObject({ system: "human", name: "New name" });
  });

  it("does not present unchanged hinted fields as Assistant changes", () => {
    // A7 a tool hint is not a domain write receipt. An unchanged/nonexistent
    // field -> no applied path and therefore no false change highlight.
    const result = mergeAssistantDraft(current, saved, ["system", "plugin_config.state_machine"], new Set());
    expect(result.applied).toEqual(["system"]);
    expect(result.config.plugin_config).toEqual(current.plugin_config);
  });

  it("compares parent/child paths and protects plugin roster side effects", () => {
    const first = { ...current, plugins: ["compact"], plugin_config: { compact: { window: 100 } } };
    const second = { ...saved, plugins: ["compact", "memory"], plugin_config: { compact: { window: 200 } } };
    const result = mergeAssistantDraft(first, second, ["plugin_config.compact.window"], new Set(["plugin_config.compact", "plugins"]));
    expect(result.config.plugin_config).toEqual(first.plugin_config);
    expect(result.config.plugins).toEqual(["compact"]);
    expect(result.conflicts).toEqual(["plugin_config.compact.window", "plugins"]);
  });

  it("handles deletion and rejects prototype writes without altering input", () => {
    const first = { ...current, description: "Remove this" };
    const second = { ...saved, description: undefined };
    const result = mergeAssistantDraft(first, second, ["description", "__proto__.polluted", "constructor.prototype.polluted"], new Set());
    expect(result.config).not.toHaveProperty("description");
    expect(first.description).toBe("Remove this");
    expect({}).not.toHaveProperty("polluted");
    expect(result.applied).toEqual(["description"]);
  });
});

describe("post-save Assistant draft choices", () => {
  const before: AgentConfig = { ...BLANK_AGENT_CONFIG, id: "reviewer", name: "My name", system: "My instructions",
    description: "Keep this", generation: 1, model: { mode: "auto" }, tools: ["read"],
    plugins: ["compact"], plugin_config: { compact: { window: 100 } } };
  const saved: AgentConfig = { ...before, generation: 5, name: "Assistant name", system: "Assistant instructions",
    model: { id: "another-model" }, tools: ["read", "write"], plugins: ["memory"], plugin_config: { memory: { enabled: true } } };

  it("reviews atomic fields once and keeps plugin membership with its configuration", () => {
    // DT-CHOICE B1 nested model/array changes -> complete atomic fields, never
    // partial union fragments; B2 plugin roster+config -> one coupled choice;
    // B3 identity/revision differences -> no editable review row. This is a
    // local presentation projection; the original save/validate owns validity.
    const rows = assistantDraftReviewChanges(before, saved, saved);
    expect(rows.map(row => row.path)).toEqual(["model", "name", "plugin_config", "system", "tools"]);
    expect(rows.find(row => row.path === "plugin_config")?.after).toEqual({ plugins: ["memory"], plugin_config: saved.plugin_config });
    const model = chooseAssistantDraftValue(saved, before, saved, "model", "before");
    expect(model.model).toEqual({ mode: "auto" });
    expect(chooseAssistantDraftValue(model, before, saved, "model", "saved").model).toEqual(saved.model);
    const plugins = chooseAssistantDraftValue(saved, before, saved, "plugin_config", "before");
    expect(plugins.plugins).toEqual(before.plugins); expect(plugins.plugin_config).toEqual(before.plugin_config);
    expect(chooseAssistantDraftValue(saved, before, saved, "tools", "before").tools).toEqual(["read"]);
  });

  it("chooses exact values and deletions without rewinding the observed CAS revision", () => {
    // B4 earlier values may have an older generation; choosing them must keep
    // the current saved generation. B5 removed optional field -> exact deletion,
    // reversible through the same merger; no mutation of either source snapshot.
    const deleted = { ...saved, description: undefined };
    const current = { ...deleted, description: "A later local edit" };
    const removed = chooseAssistantDraftValue(current, before, deleted, "description", "saved");
    expect(removed).not.toHaveProperty("description"); expect(removed.generation).toBe(5);
    expect(chooseAssistantDraftValue(removed, before, deleted, "description", "before"))
      .toMatchObject({ description: "Keep this", generation: 5 });
    expect(current.description).toBe("A later local edit"); expect(before.generation).toBe(1);
    expect(chooseAssistantDraftValue(current, before, saved, "id", "before")).toBe(current);
    expect(chooseAssistantDraftValue(current, before, saved, "__proto__", "saved")).toBe(current);
  });

  it("retains later manual changes in the one review without duplicate field rows", () => {
    // B6 manual edit after Assistant observation -> current-value classification;
    // unrelated local fields stay visible once in the same renderer. A choice
    // for one field preserves all other local edits and never performs a write.
    const current = { ...saved, name: "My newer name", description: "My later description" };
    const rows = assistantDraftReviewChanges(before, saved, current);
    expect(rows.filter(row => row.path === "name")).toHaveLength(1);
    expect(rows.find(row => row.path === "description")?.origin).toBe("local");
    expect(assistantDraftChoice(current, before, saved, "name")).toBe("local");
    const chosen = chooseAssistantDraftValue(current, before, saved, "name", "saved");
    expect(chosen.description).toBe("My later description");
    expect(assistantDraftChoice(chosen, before, saved, "name")).toBe("saved");
  });

  it("keeps a human choice across another saved Assistant revision", () => {
    // B7 explicit choice becomes an ordinary manual path. A second completed
    // Assistant write preserves that path, merges disjoint changes, advances
    // generation, and presents the new comparison rather than an old candidate.
    const chosen = chooseAssistantDraftValue(saved, before, saved, "system", "before");
    const second = { ...saved, generation: 6, system: "Second Assistant instructions", name: "Second name" };
    const merged = mergeAssistantDraft(chosen, second, ["system", "name"], new Set(["system"]));
    expect(merged.config).toMatchObject({ system: before.system, name: "Second name", generation: 6 });
    expect(merged.conflicts).toEqual(["system"]);
    expect(chooseAssistantDraftValue(merged.config, chosen, second, "system", "saved"))
      .toMatchObject({ system: "Second Assistant instructions", generation: 6 });
  });

  it("does not attribute an untouched manual field to a name-only operation", () => {
    // B8 local system differs from server, but this operation names only name.
    // Its completed read may even be a newer concurrent server generation.
    // Only the named atomic group is related; system remains local, visible,
    // and cannot receive a saved-value choice from this operation's controls.
    const local = { ...before, system: "Human unsaved system" };
    const observed = { ...before, generation: 9, name: "Concurrent saved name" };
    const current = mergeAssistantDraft(local, observed, ["name"], new Set(["system"])).config;
    const rows = assistantDraftReviewChanges(local, observed, current, ["name"]);
    expect(rows.find(row => row.path === "name")).toMatchObject({ origin: "related", after: "Concurrent saved name" });
    expect(rows.find(row => row.path === "system")?.origin).toBe("local");
    expect(chooseAssistantDraftValue(current, local, observed, "system", "saved", ["name"])).toBe(current);
    expect(rows.map(row => row.origin)).not.toContain("assistant");
    expect(current.generation).toBe(9);
  });

  it("marks missing path evidence as a saved-snapshot comparison", () => {
    // B9 no field hints -> comparison is still useful, but individual changes'
    // provenance is unknown. It must never be presented as an exact tool diff.
    const rows = assistantDraftReviewChanges(before, saved, saved, []);
    expect(rows.length).toBeGreaterThan(0);
    expect(rows.every(row => row.origin === "snapshot")).toBe(true);
  });
});
