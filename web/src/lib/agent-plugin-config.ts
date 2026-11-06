// @formal surface requirement=control.agent_profiles.immutable_profile
// @formal reason: Pure browser authoring patches retain inactive settings; compilation and execution
// @formal reason: remain server-owned and these UI transforms are not formal execution evidence.
import type { AgentConfig } from "./api/types";

type PluginDraft = Pick<AgentConfig, "plugins" | "plugin_config">;

/** One authoring transform for selection; inactive sections remain lossless.
 * Publication alone determines which sections become executable. */
export function pluginEnablementPatch(config: PluginDraft, ids: string | readonly string[], enabled: boolean): Pick<AgentConfig, "plugins"> {
  const selected = new Set(config.plugins);
  for (const id of typeof ids === "string" ? [ids] : ids) {
    if (enabled) selected.add(id); else selected.delete(id);
  }
  return { plugins: [...selected] };
}

export function pluginConfigurationPatch(config: PluginDraft, id: string, value: unknown): Pick<AgentConfig, "plugin_config"> {
  return { plugin_config: { ...config.plugin_config, [id]: value } };
}

/** Explicit local clear. It neither disables a plugin nor saves/publishes. */
export function clearPluginConfigurationPatch(config: PluginDraft, id: string): Pick<AgentConfig, "plugin_config"> {
  const { [id]: _removed, ...retained } = config.plugin_config;
  return { plugin_config: retained };
}
