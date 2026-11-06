import { describe, expect, it } from "vitest";
import { clearPluginConfigurationPatch, pluginConfigurationPatch, pluginEnablementPatch } from "./agent-plugin-config";

describe("one plugin authoring transform", () => {
  const config = {
    plugins: ["memory", "background_task"],
    plugin_config: {
      memory: { instructions: "Keep this exact text.\n", selector_instructions: "Select relevant facts" },
      background_task: { tools: ["Read"], notifications: { rules: ["retained setting"] } },
      other: { opaque: [false, null, 3] },
    },
  };

  it("retains complete settings through disable, re-enable and bulk Starter selection", () => {
    // DT-PLUGIN-EDIT E1 disable -> only selection changes; E2 re-enable ->
    // original complete settings and ordering survive; E3 bulk template selection
    // -> unique ids, no mutation or hidden-field loss. Source publication, not
    // the browser, decides which settings become executable.
    const before = structuredClone(config);
    const disabled = { ...config, ...pluginEnablementPatch(config, "memory", false) };
    expect(disabled.plugins).toEqual(["background_task"]);
    expect(disabled.plugin_config).toBe(config.plugin_config);
    const enabled = { ...disabled, ...pluginEnablementPatch(disabled, "memory", true) };
    expect(enabled.plugin_config).toEqual(before.plugin_config);
    const bulk = pluginEnablementPatch(enabled, ["memory", "extra", "extra"], true);
    expect(bulk.plugins).toEqual(["background_task", "memory", "extra"]);
    expect(config).toEqual(before);
  });

  it("changes one section or explicitly clears it without changing other settings or enablement", () => {
    // E4 edit/reset -> only the exact section changes; E5 explicit clear removes
    // the authored override rather than writing a second default. Unrelated
    // sections, selected plugins, and original input objects remain unchanged.
    const changed = { ...config, ...pluginConfigurationPatch(config, "memory", { instructions: "New instruction" }) };
    expect(changed.plugin_config.background_task).toBe(config.plugin_config.background_task);
    const cleared = { ...changed, ...clearPluginConfigurationPatch(changed, "memory") };
    expect(cleared.plugins).toBe(config.plugins);
    expect(cleared.plugin_config).toEqual({ background_task: config.plugin_config.background_task, other: config.plugin_config.other });
    expect(config.plugin_config.memory.instructions).toBe("Keep this exact text.\n");
  });

  it("keeps notification and other policies when the final background tool is removed", () => {
    // E6 no selected background tools -> disable execution and record [] in
    // the same section; the independent notification policy remains available
    // for a later explicit enable, rather than being silently deleted.
    const next = { ...config, ...pluginEnablementPatch(config, "background_task", false),
      ...pluginConfigurationPatch(config, "background_task", { ...config.plugin_config.background_task, tools: [] }) };
    expect(next.plugins).toEqual(["memory"]);
    expect(next.plugin_config.background_task).toEqual({ tools: [], notifications: config.plugin_config.background_task.notifications });
  });
});
