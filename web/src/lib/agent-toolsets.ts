// @formal surface requirement=runtime.permission.authority_never_widens
// @formal reason: The typed Agent Toolset helper projects capability-owned authoring metadata; Runtime
// @formal reason: policy enforcement remains server-owned.
import type {
  AgentConfig,
  AgentManagedToolset,
  AgentMcpServer,
  AgentMcpToolset,
  AgentTool,
  AgentToolDefaultConfig,
  AgentToolPermissionPolicy,
  AgentToolsetConfig,
  AgentToolsetMemberCap,
  ManagedToolsetCap,
  McpToolsetCap,
} from "./api/types";
import { mcpToolNamespace } from "./mcp-tool-id";
import { text as uiText } from "../i18n";

/** A wire entry can contain an entire ToolSet, not one tool. Collection,
 * proposal and editor summaries therefore share this policy projection. */
export function agentToolPolicyLabel(tools: readonly AgentTool[]): string {
  if (tools.length === 0) return uiText("Runtime defaults");
  if (tools.every(tool => isAgentToolset(tool) && tool.default_config?.enabled === false
    && (tool.configs ?? []).every(config => config.enabled !== true))) return uiText("Not used");
  return uiText("Tool policy configured");
}

export type ToolPermission = AgentToolPermissionPolicy["type"];

export interface McpToolsetPolicySummary {
  enabled: boolean;
  permission: ToolPermission;
  namedOverrides: number;
}

interface McpToolsetPolicyInput {
  type: string;
  mcp_server_name?: string;
  default_config?: {
    enabled?: boolean | null;
    permission_policy?: { type?: string | null } | null;
  } | null;
  configs?: readonly unknown[] | null;
}

export function isAgentToolset(tool: AgentTool): tool is AgentManagedToolset {
  return typeof tool === "object"
    && tool !== null
    && tool.type === "agent_toolset_20260401";
}

export function isMcpToolset(tool: AgentTool): tool is AgentMcpToolset {
  return typeof tool === "object"
    && tool !== null
    && tool.type === "mcp_toolset"
    && typeof tool.mcp_server_name === "string";
}

/** Read the effective policy shown beside an MCP connection. Older stored
 * Agents may not contain a typed ToolSet yet, so the read projection keeps the
 * same fail-closed fallback as new authoring. */
export function mcpToolsetPolicySummary(
  tools: readonly (McpToolsetPolicyInput | string)[],
  serverName: string,
): McpToolsetPolicySummary {
  const toolset = tools.find((candidate): candidate is McpToolsetPolicyInput =>
    typeof candidate === "object"
    && candidate !== null
    && candidate.type === "mcp_toolset"
    && candidate.mcp_server_name === serverName);
  const requestedPermission = toolset?.default_config?.permission_policy?.type;
  return {
    enabled: toolset?.default_config?.enabled !== false,
    permission: requestedPermission === "always_allow" || requestedPermission === "auto"
      ? requestedPermission
      : "always_ask",
    namedOverrides: toolset?.configs?.length ?? 0,
  };
}

export function mcpDefaultConfig(
  capabilities: readonly ManagedToolsetCap[] | undefined,
): AgentToolDefaultConfig {
  const advertised = capabilities
    ?.find((capability): capability is McpToolsetCap => capability.type === "mcp_toolset")
    ?.default_config;
  return advertised
    ? { enabled: advertised.enabled, permission_policy: { ...advertised.permission_policy } }
    : { enabled: true, permission_policy: { type: "always_ask" } };
}

export function reconcileMcpToolsets(
  tools: readonly AgentTool[],
  servers: readonly AgentMcpServer[],
  defaultConfig: AgentToolDefaultConfig,
): AgentTool[] {
  const ordinary = tools.filter((tool) => !isMcpToolset(tool));
  const existing = new Map(
    tools.filter(isMcpToolset).map((toolset) => [toolset.mcp_server_name, toolset]),
  );
  const policies = servers.map((server): AgentMcpToolset => existing.get(server.name) ?? {
    type: "mcp_toolset",
    mcp_server_name: server.name,
    configs: [],
    default_config: defaultConfig,
  });
  return [...ordinary, ...policies];
}

export function renameMcpToolset(
  tools: readonly AgentTool[],
  previous: string,
  next: string,
): AgentTool[] {
  return tools.map((tool) => isMcpToolset(tool) && tool.mcp_server_name === previous
    ? { ...tool, mcp_server_name: next }
    : tool);
}

function renameMcpToolId(toolId: string, previous: string, next: string): string {
  const prefix = mcpToolNamespace(previous);
  const renamed = mcpToolNamespace(next);
  if (prefix === null || renamed === null || !toolId.startsWith(prefix)) return toolId;
  return `${renamed}${toolId.slice(prefix.length)}`;
}

export function renameMcpIntegrationReferences(
  config: AgentConfig,
  previous: string,
  next: string,
): Partial<AgentConfig> {
  return {
    tools: renameMcpToolset(config.tools, previous, next),
    tool_overrides: (config.tool_overrides ?? []).map((override) => ({
      ...override,
      target: renameMcpToolId(override.target, previous, next),
    })),
    recovery_policies: Object.fromEntries(Object.entries(config.recovery_policies ?? {}).map(
      ([toolId, policy]) => [renameMcpToolId(toolId, previous, next), policy],
    )),
    tool_exposure: config.tool_exposure ? {
      ...config.tool_exposure,
      rules: config.tool_exposure.rules?.map((rule) => ({
        ...rule,
        selector: { ...rule.selector, value: renameMcpToolId(rule.selector.value, previous, next) },
      })),
    } : undefined,
  };
}

export function removeMcpIntegration(
  config: AgentConfig,
  serverName: string,
): Partial<AgentConfig> {
  // A name with no encodable identity owns no namespace, so it must drop
  // nothing rather than match every id through an empty prefix.
  const prefix = mcpToolNamespace(serverName);
  const inNamespace = (toolId: string) => prefix !== null && toolId.startsWith(prefix);
  const recovery = Object.fromEntries(
    Object.entries(config.recovery_policies ?? {}).filter(([toolId]) => !inNamespace(toolId)),
  );
  return {
    mcp_servers: config.mcp_servers.filter((server) => server.name !== serverName),
    tools: config.tools.filter((tool) => !isMcpToolset(tool) || tool.mcp_server_name !== serverName),
    tool_overrides: (config.tool_overrides ?? []).filter((override) => !inNamespace(override.target)),
    recovery_policies: recovery,
    tool_exposure: config.tool_exposure ? {
      ...config.tool_exposure,
      rules: config.tool_exposure.rules?.filter((rule) => !inNamespace(rule.selector.value)),
    } : undefined,
  };
}

/** Read-only form status. Repair reuses the existing explicit ToolSet patch;
 * opening a view must not migrate a configuration rejected by the owner. */
export function mcpIntegrationStatus(config: AgentConfig) {
  const names = config.mcp_servers.map((server) => server.name.trim());
  const namesValid = names.every((name) => name.length > 0) && new Set(names).size === names.length;
  const targetsValid = !config.mcp_servers.some((server) => server.type === "sandbox_stdio"
    ? server.command.trim().length === 0
    : server.url.trim().length === 0);
  const policyNames = config.tools.filter(isMcpToolset).map((toolset) => toolset.mcp_server_name);
  const policyNameSet = new Set(policyNames);
  const uniquePolicies = policyNameSet.size === policyNames.length;
  const paired = policyNames.length === names.length && uniquePolicies
    && names.every((name) => policyNameSet.has(name));
  const legacyPermission = Object.hasOwn(config.plugin_config ?? {}, "permission");
  return {
    valid: namesValid && targetsValid && paired && !legacyPermission,
    requiresPolicyReview: !paired || legacyPermission,
    canApplyPolicies: namesValid && targetsValid && uniquePolicies,
  };
}

export function mcpIntegrationsValid(config: AgentConfig): boolean {
  return mcpIntegrationStatus(config).valid;
}

/** Capability-owned names used by both controlled authoring and its UI description. */
export function controlledModificationMemberNames(
  members: readonly AgentToolsetMemberCap[],
): string[] {
  return members
    .filter((member) => member.controlled_modification)
    .map((member) => member.name);
}

function effectivePermission(
  toolset: AgentManagedToolset | undefined,
  config: AgentToolsetConfig | undefined,
  advertisedToolsetDefault: AgentToolPermissionPolicy,
): AgentToolPermissionPolicy {
  return config?.permission_policy
    ?? toolset?.default_config?.permission_policy
    ?? advertisedToolsetDefault;
}

export function effectiveAgentToolPermission(
  tools: readonly AgentTool[],
  member: string,
  advertisedDefault: AgentToolPermissionPolicy = { type: "always_ask" },
): AgentToolPermissionPolicy {
  const toolset = tools.find(isAgentToolset);
  const config = toolset?.configs?.find((entry) => entry.name === member);
  return effectivePermission(toolset, config, advertisedDefault);
}

export function withAgentToolPermission(
  tools: readonly AgentTool[],
  member: string,
  permission: AgentToolPermissionPolicy,
): AgentTool[] {
  let found = false;
  const updated = tools.map((tool) => {
    if (!isAgentToolset(tool)) return tool;
    found = true;
    const configs = tool.configs ?? [];
    const existing = configs.findIndex((entry) => entry.name === member);
    if (existing < 0) {
      return { ...tool, configs: [...configs, { name: member, enabled: true, permission_policy: permission }] };
    }
    return {
      ...tool,
      configs: configs.map((entry, index) => index === existing
        ? { ...entry, permission_policy: permission }
        : entry),
    };
  });
  return found ? updated : [...updated, {
    type: "agent_toolset_20260401",
    default_config: { enabled: false, permission_policy: { type: "always_ask" } },
    configs: [{ name: member, enabled: true, permission_policy: permission }],
  }];
}

/** Project the mixed wire union into the ids consumed by the existing picker. */
export function selectedAgentToolIds(
  tools: readonly AgentTool[],
  members: readonly AgentToolsetMemberCap[],
): string[] {
  const memberNames = members.map((member) => member.name);
  const memberSet = new Set(memberNames);
  const selected = new Set<string>();
  const extraExact: string[] = [];
  const seenExtra = new Set<string>();
  for (const tool of tools) {
    if (typeof tool === "string") {
      if (memberSet.has(tool)) selected.add(tool);
      else if (!seenExtra.has(tool)) {
        seenExtra.add(tool);
        extraExact.push(tool);
      }
    } else if (isAgentToolset(tool)) {
      const defaultEnabled = tool.default_config?.enabled ?? true;
      const overrides = tool.configs?.length
        ? new Map(tool.configs.map((cfg) => [cfg.name, cfg.enabled]))
        : undefined;
      for (const member of memberNames) {
        const enabled = overrides?.get(member) ?? defaultEnabled;
        if (enabled) selected.add(member);
      }
    }
  }
  const out: string[] = [];
  for (const member of memberNames) {
    if (selected.has(member)) out.push(member);
  }
  for (const id of extraExact) out.push(id);
  return out;
}

function canonicalAgentToolset(
  previous: AgentManagedToolset | undefined,
  selected: Set<string>,
  members: readonly AgentToolsetMemberCap[],
  advertisedDefaultPermission: AgentToolPermissionPolicy,
): AgentManagedToolset {
  const previousByName = new Map(
    (previous?.configs ?? []).map((config) => [config.name, config]),
  );
  const memberNames = new Set(members.map((member) => member.name));
  const configs = members.flatMap((member): AgentToolsetConfig[] => {
    const name = member.name;
    const existing = previousByName.get(name);
    const permission = effectivePermission(
      previous,
      existing,
      advertisedDefaultPermission,
    );
    const enabled = selected.has(name);
    const hasExecutionConfiguration = existing !== undefined
      && Object.keys(existing).some((key) => ![
        "name",
        "type",
        "enabled",
        "permission_policy",
      ].includes(key));
    if (!enabled && permission.type === "always_allow" && !hasExecutionConfiguration) return [];
    return [{
      ...existing,
      name,
      enabled,
      permission_policy: permission,
    }];
  });
  const runtimeOnly = (previous?.configs ?? []).filter(
    (config) => !memberNames.has(config.name),
  );
  return {
    type: "agent_toolset_20260401",
    default_config: { enabled: false, permission_policy: advertisedDefaultPermission },
    configs: [...configs, ...runtimeOnly],
  };
}

/** Replace an explicit picker selection, including empty, through the one typed ToolSet. */
export function withSelectedAgentTools(
  tools: readonly AgentTool[],
  selectedIds: readonly string[],
  members: readonly AgentToolsetMemberCap[],
  advertisedDefaultPermission: AgentToolPermissionPolicy,
): AgentTool[] {
  const memberSet = new Set(members.map((member) => member.name));
  const selected = new Set<string>();
  const exact: string[] = [];
  const seenExact = new Set<string>();
  for (const id of selectedIds) {
    if (memberSet.has(id)) selected.add(id);
    else if (!seenExact.has(id)) {
      seenExact.add(id);
      exact.push(id);
    }
  }
  const previous = tools.find(isAgentToolset);
  const nonAgentObjects = tools.filter(
    (tool): tool is Exclude<AgentTool, string | AgentManagedToolset> =>
      typeof tool !== "string" && !isAgentToolset(tool),
  );
  return [
    canonicalAgentToolset(previous, selected, members, advertisedDefaultPermission),
    ...exact,
    ...nonAgentObjects,
  ];
}
