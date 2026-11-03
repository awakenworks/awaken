// @formal surface requirement=control.agent_profiles.immutable_profile
// @formal reason: This single adapter patches existing plugin settings and reports local input validity.
import type { AgentConfig, CredentialSource, PluginCap } from "../../lib/api/types";
import { text as uiText } from "../../i18n";
import { isAcpModelSelection } from "../../lib/agent-model-selection";
import { clearPluginConfigurationPatch, pluginConfigurationPatch, pluginEnablementPatch } from "../../lib/agent-plugin-config";
import type { JsonSchema } from "../ui";
import BehaviorCard from "./BehaviorCard";

export const PRODUCTIZED_PLUGINS = new Set(["compact", "memory", "web_search", "web_fetch", "state_machine", "background_task"]);

export default function AgentBehaviorSettings({ plugin, config, credentials, changed, onPatch, onValidityChange }: {
  plugin: PluginCap; config: AgentConfig; credentials: CredentialSource[]; changed: boolean;
  onPatch: (patch: Partial<AgentConfig>) => void; onValidityChange?: (valid: boolean) => void;
}) {
  const acp = isAcpModelSelection(config.model);
  return <BehaviorCard id={plugin.id} schema={plugin.config_schema as JsonSchema | undefined}
    enabled={config.plugins.includes(plugin.id)} config={Object.hasOwn(config.plugin_config, plugin.id) ? config.plugin_config[plugin.id] : {}}
    credentials={credentials} changed={changed} onValidityChange={onValidityChange}
    availability={(plugin.id === "background_task" || plugin.id === "state_machine") && acp ? {
      supported: false, detail: plugin.id === "state_machine"
        ? uiText("State machines require Native Awaken because the external ACP Harness owns the model/tool loop.")
        : uiText("Background tool execution needs Native Awaken because it retains a prepared tool executor inside the runtime process."),
    } : undefined}
    hasConfiguredValue={Object.hasOwn(config.plugin_config, plugin.id)}
    onToggle={(enabled) => onPatch(pluginEnablementPatch(config, plugin.id, enabled))}
    onConfig={(value) => onPatch(pluginConfigurationPatch(config, plugin.id, value))}
    onClearConfig={() => onPatch(clearPluginConfigurationPatch(config, plugin.id))} />;
}
