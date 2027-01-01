// @formal surface requirement=control.agent_profiles.immutable_profile
// @formal reason: The existing editor chrome owns pure draft-request and model-readiness derivation for
// @formal reason: the Agent authoring surface; browser behavior remains a product boundary.
import { text as uiText, useTranslationUpdates } from "../../i18n";
import { ArrowRight, CornerDownRight } from "@awaken/ui/icons";
import { Button, InlineNotice } from "@awaken/ui/core";
import type { AgentConfig, Capabilities, ExecutableModelOption, RuntimeCap, ValidationIssue } from "../../lib/api/types";
import { effectiveAgentToolPermission, selectedAgentToolIds } from "../../lib/agent-toolsets";
import { diffConfig, labelForPath } from "../../lib/config-diff";
import { CONSERVATIVE_DELEGATION_LIMITS } from "../../lib/agent-collaboration";

import { acpWorkingDirectoryIssue } from "../../lib/agent-runtime-capabilities";
import { runtimeStatus } from "../../lib/readiness";
import { webSearchProviderOptions } from "./WebSearchBehaviorEditor";
import { modelMatchesExecutable } from "../../lib/agent-model-selection";

export const BLANK_AGENT_CONFIG: AgentConfig = {
  id: "",
  name: "",
  model: { mode: "auto" },
  system: "You are a helpful coding agent.",
  metadata: {},
  tools: [],
  mcp_servers: [],
  skills: [],
  multiagent: { type: "coordinator", agents: [{ type: "self" }] },
  delegation_limits: CONSERVATIVE_DELEGATION_LIMITS,
  max_steps: null,
  plugins: [],
  plugin_config: {},
  context_policy: { kind: "keep_all" },
};

export function buildAgentDraftBody(
  config: AgentConfig,
  id: string,
  permissionPreset: "controlled_modifications" | null,
): AgentConfig & { permission_preset?: "controlled_modifications" } {
  return {
    ...config,
    id,
    ...(permissionPreset ? { permission_preset: permissionPreset } : {}),
  };
}

export function agentNeedsToolBridge(
  config: AgentConfig,
  providerServerTools: readonly string[] = [],
  selectedTools?: readonly string[],
): boolean {
  const providerServer = new Set(providerServerTools);
  const bridgeOwnedTools = selectedTools
    ? selectedTools.some((tool) => !providerServer.has(tool))
      || config.tools.some((tool) => typeof tool === "object" && tool.type !== "agent_toolset_20260401")
    : config.tools.some((tool) => typeof tool !== "string" || !providerServer.has(tool));
  return bridgeOwnedTools
    || config.skills.length > 0
    || config.mcp_servers.length > 0
    || Object.hasOwn(config.plugin_config, "memory");
}

export function agentModelIsRunnable(
  model: AgentConfig["model"],
  readyModels: readonly string[],
  runtimes: readonly RuntimeCap[],
  requiresToolBridge = false,
  options?: readonly ExecutableModelOption[],
): boolean {
  const backend = typeof model === "object" && "backend_ref" in model ? model.backend_ref : undefined;
  if (typeof model === "object" && backend?.startsWith("acp:") && "configuration" in model
    && acpWorkingDirectoryIssue(model.configuration?.working_directory ?? "") !== null) return false;
  const bridgeReady = (backendRef: string) => !requiresToolBridge || backendRef === "genai"
    || runtimes.some((runtime) => runtime.id === backendRef && runtimeStatus(runtime) === "ready" && runtime.features?.awaken_tool_bridge === "supported");
  // Public endpoint names are resolved only by Control. The executable DTO
  // exposes internal endpoint ids; retain this intent for canonical validation
  // instead of rejecting a correct input or guessing its endpoint from a label.
  if (typeof model === "object" && "mode" in model && model.mode === "target" && model.target.endpoint_name) {
    const knownCoordinates = { ...model, target: { ...model.target, endpoint_name: undefined } };
    return (options ? options.some((option) => option.readiness === "ready" && modelMatchesExecutable(knownCoordinates, option))
      : readyModels.includes(model.target.model_id)) && bridgeReady(model.backend_ref);
  }
  if (options && (typeof model === "string" || "id" in model || model.mode === "target")) {
    const matches = options.filter((option) => option.readiness === "ready" && modelMatchesExecutable(model, option));
    if (matches.length !== 1) return false;
    return bridgeReady(matches[0].backend_ref);
  }
  if (typeof model === "string") return readyModels.includes(model);
  if ("id" in model) return readyModels.includes(model.id);
  if (model.mode === "backend_default" || model.mode === "backend_exact") {
    if (acpWorkingDirectoryIssue(model.configuration?.working_directory ?? "") !== null) {
      return false;
    }
    return runtimes.some((runtime) => runtime.id === model.backend_ref
      && runtimeStatus(runtime) === "ready"
      && (!requiresToolBridge || runtime.features?.awaken_tool_bridge === "supported"));
  }
  return readyModels.length > 0;
}

export function agentPublicationReadiness(
  config: AgentConfig,
  readyModels: readonly string[],
  capabilities?: Capabilities,
  options?: readonly ExecutableModelOption[],
): { modelIsRunnable: boolean; providerApprovalConflict: boolean } {
  const agentToolset = capabilities?.toolsets?.find(
    (toolset) => toolset.type === "agent_toolset_20260401",
  );
  const selectedToolIds = selectedAgentToolIds(config.tools, agentToolset?.members ?? []);
  const providerServerTools = ["web_search", "web_fetch"].filter((toolId) => {
    const plugin = capabilities?.plugins.find((candidate) => candidate.id === toolId);
    const providerId = (config.plugin_config[toolId] as { provider_id?: string } | undefined)
      ?.provider_id;
    return webSearchProviderOptions(plugin?.config_schema)
      .some((provider) => provider.id === providerId && provider.realization === "provider_server");
  });
  return {
    modelIsRunnable: agentModelIsRunnable(
      config.model,
      readyModels,
      capabilities?.runtimes ?? [],
      agentNeedsToolBridge(config, providerServerTools, selectedToolIds),
      options,
    ),
    providerApprovalConflict: providerServerTools.some((toolId) =>
      selectedToolIds.includes(toolId)
        && effectiveAgentToolPermission(
          config.tools,
          toolId,
          agentToolset?.default_config.permission_policy,
        ).type === "always_ask"),
  };
}

export function AgentConfigurationSummary({ config, resourceCount, onOpen }: {
  config: AgentConfig;
  resourceCount: number;
  onOpen: (path: string) => void;
}) {
  useTranslationUpdates();
  // This is a projection of the existing draft/default and diff owner, never
  // another configuration schema. Only field labels are exposed, not values
  // that could contain private metadata or credential references.
  const core = new Set(["id", "name", "description", "model", "system", "generation", "published", "type", "disabled_at", "archived_at"]);
  const paths = [...new Set(diffConfig(BLANK_AGENT_CONFIG, config)
    .map((change) => change.path.split(".")[0]).filter((path) => !core.has(path)))];
  if (resourceCount > 0) paths.push("resources");
  if (paths.length === 0) return null;
  return <details className="agent-configuration-summary">
    <summary>{uiText("Additional configuration")}</summary>
    <p className="hint">{uiText("Custom settings are retained in this draft. Review their permissions, execution and recovery effects before running. The selected Runtime determines availability.")}</p>
    <div className="row" style={{ flexWrap: "wrap" }}>
      {paths.map((path) => <Button key={path} variant="ghost" onClick={() => onOpen(path)}>{labelForPath(path)} <ArrowRight /></Button>)}
    </div>
  </details>;
}

export function AgentCreatedSessionNotice({ href }: { href: string }) {
  useTranslationUpdates();
  return <InlineNotice tone="info">
    <p>{uiText("Session created from the reviewed draft. Your newer edits are still unsaved.")}</p>
    <a className="ui-button" href={href} target="_blank" rel="noreferrer">{uiText("Open created Session")}</a>
  </InlineNotice>;
}

export function AgentValidationIssues({
  issues,
  onOpen,
}: {
  issues: ValidationIssue[];
  onOpen: (path: string) => void;
}) {
  useTranslationUpdates();
  if (issues.length === 0) return null;
  return (
    <InlineNotice tone="warning" className="issue-banner">
      {issues.map((issue, index) => (
        <div className="row" key={`${issue.path}-${index}`} style={{ justifyContent: "space-between" }}>
          <span><strong>{labelForPath(issue.path) || uiText("Config")}</strong>{" — "}{issue.message}</span>
          <Button variant="ghost" onClick={() => onOpen(issue.path)}>{uiText("Open field")} <ArrowRight /></Button>
        </div>
      ))}
    </InlineNotice>
  );
}

export function AttachedAgentContext({ parentId, onBack }: { parentId: string; onBack: () => void }) {
  useTranslationUpdates();
  if (!parentId) return null;
  return (
    <InlineNotice
      tone="info"
      className="attached-agent-context"
      icon={<CornerDownRight />}
      actions={
        <>
          <Button variant="ghost" style={{ marginInlineStart: "auto" }} onClick={onBack}>
            {uiText("Back to primary Agent")}
          </Button>
        </>
      }
    >
      <span>
        <strong>{uiText("Specialist for {value0}", { values: { value0: parentId } })}</strong><br />
        {uiText("Publish this reusable Agent first, then review its addition to the original Agent's roster.")}
      </span>
    </InlineNotice>
  );
}
