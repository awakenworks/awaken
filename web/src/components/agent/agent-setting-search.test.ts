import { describe, expect, it } from "vitest";
import { BLANK_AGENT_CONFIG } from "./AgentEditorChrome";
import { agentSettingTargets, filterAgentSettingTargets } from "./agent-setting-search";
import { editorDestinationForPath } from "./agent-editor-navigation";

describe("same-draft configuration search", () => {
  it("indexes fields and discovery labels without indexing authored values or materializing defaults", () => {
    // DT-SETTING-INDEX: C1 current field exists; C2 optional advertised field is
    // absent; C3 oneOf branch fields; C4 authored values/defaults contain text.
    // R1 C1-C3 -> discoverable path; R2 C4 -> never searchable as values;
    // R3 projection -> unchanged draft/Schema and canonical repair destination.
    const config = structuredClone(BLANK_AGENT_CONFIG);
    config.plugin_config = { memory: { instructions: "private authored value" }, missing_extension: { custom_field: true } };
    const plugins = [{ id: "memory", config_sections: ["memory"], config_schema: { type: "object", properties: {
      max_entries: { type: "integer", title: "Recall entry limit", default: 8 },
    }, oneOf: [{ properties: { selector_instructions: { type: "string", default: "do not index this default" } } }] } }];
    const before = JSON.stringify({ config, plugins });
    const targets = agentSettingTargets(config, plugins);
    expect(new Set(targets.map((target) => target.path)).size).toBe(targets.length);
    for (const query of ["private authored value", "do not index this default"]) expect(filterAgentSettingTargets(targets, query)).toEqual([]);
    expect(filterAgentSettingTargets(targets, "recall entry LIMIT")).toEqual([{ path: "plugin_config.memory.max_entries", label: "Recall entry limit" }]);
    expect(filterAgentSettingTargets(targets, "selector_instructions")).toHaveLength(1);
    expect(editorDestinationForPath("plugin_config.memory.max_entries", ["memory"])).toEqual({ section: "knowledge" });
    expect(editorDestinationForPath("plugin_config.missing_extension.custom_field", ["memory"])).toEqual({ section: "instructions", utility: "source" });
    expect(JSON.stringify({ config, plugins })).toBe(before);
  });

  it("filters localized labels and caps only presentation results", () => {
    // DT-SETTING-QUERY: blank/case/whitespace/localized/no match -> deterministic
    // result set; large catalogs ->16 visible entries, original index intact.
    const items = Array.from({ length: 30 }, (_, n) => ({ path: `field_${n}`, label: n === 20 ? "记忆设置" : `Field ${n}` }));
    expect(filterAgentSettingTargets(items, "   ")).toHaveLength(16);
    expect(filterAgentSettingTargets(items, " field_20 ")).toEqual([items[20]]);
    expect(filterAgentSettingTargets(items, "记忆")).toEqual([items[20]]);
    expect(filterAgentSettingTargets(items, "no match")).toEqual([]);
    expect(items).toHaveLength(30);
  });
});
