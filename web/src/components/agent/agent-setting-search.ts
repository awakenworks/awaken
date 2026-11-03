// @formal surface requirement=product.admin_console.console_workflows
// @formal reason: This index projects field names and discovery labels, never values or defaults.
import type { AgentConfig, PluginCap } from "../../lib/api/types";
import { labelledConfigurationPaths, labelForPath } from "../../lib/config-diff";

export interface AgentSettingTarget { path: string; label: string }

/** Presentation-only index of the same draft and advertised plugin Schemas.
 * Do not index authored values, apply defaults, or classify semantic validity. */
export function agentSettingTargets(config: AgentConfig, plugins: readonly PluginCap[]): AgentSettingTarget[] {
  const targets = new Map(labelledConfigurationPaths().map((path) => [path, labelForPath(path)]));
  const object = (value: unknown): value is Record<string, unknown> => Boolean(value) && typeof value === "object" && !Array.isArray(value);
  const fields = (value: unknown, prefix = "", depth = 0) => {
    if (!object(value) || depth > 12) return;
    for (const [key, child] of Object.entries(value)) {
      const path = prefix ? `${prefix}.${key}` : key;
      if (!targets.has(path)) targets.set(path, labelForPath(path));
      fields(child, path, depth + 1);
    }
  };
  const schemaFields = (schema: unknown, prefix: string, depth = 0) => {
    if (!object(schema) || depth > 12) return;
    if (object(schema.properties)) for (const [key, child] of Object.entries(schema.properties)) {
      const path = `${prefix}.${key}`;
      targets.set(path, object(child) && typeof child.title === "string" ? child.title : key);
      schemaFields(child, path, depth + 1);
    }
    for (const branch of ["oneOf", "anyOf", "allOf"]) if (Array.isArray(schema[branch])) {
      for (const child of schema[branch]) schemaFields(child, prefix, depth + 1);
    }
  };
  fields(config);
  for (const plugin of plugins) {
    const path = `plugin_config.${plugin.id}`;
    targets.set(path, plugin.id);
    schemaFields(plugin.config_schema, path);
  }
  return Array.from(targets, ([path, label]) => ({ path, label }));
}

export function filterAgentSettingTargets(items: readonly AgentSettingTarget[], query: string): readonly AgentSettingTarget[] {
  const needle = query.trim().toLowerCase();
  return items.filter((item) => `${item.path} ${item.label}`.toLowerCase().includes(needle)).slice(0, 16);
}
