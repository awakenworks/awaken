// @formal surface requirement=control.agent_profiles.immutable_profile
// @formal reason: The Agent builder edits the authored profile projection; browser behavior remains a
// @formal reason: product boundary.
import { text as uiText, useTranslationUpdates } from "../../i18n";
import { Info, TriangleAlert } from "@awaken/ui/icons";
import { Button, Card, CheckPicker, InlineNotice, revealAndFocus, SegmentedControl as Segmented } from "@awaken/ui/core";

import type {
  AgentConfig,
  AgentToolsetCap,
  ContextPolicy,
  CredentialSource,
  InputBinding,
  ManagedToolsetCap,
  PluginCap,
  ResourceInputDefaultMounts,
  RuntimeCap,
  ExecutableModelOption,
} from "../../lib/api/types";
import { Activity, useEffect, useRef, useState, type ReactNode, type RefObject } from "react";
import { configurationFieldTarget } from "./agent-field-focus";
import {
  controlledModificationMemberNames,
  effectiveAgentToolPermission,
  selectedAgentToolIds,
  withAgentToolPermission,
  withSelectedAgentTools,
} from "../../lib/agent-toolsets";
import type { JsonSchema } from "../ui";
import { TextAreaField, TextField } from "../ui";
import { ADVANCED_TABS, type ConfigurationSection, type EditorLocation } from "./agent-editor-navigation";
import ContextDrawer from "../ui/ContextDrawer";
import { AgentConfigurationSummary } from "./AgentEditorChrome";
import AgentIntegrationsEditor from "./AgentIntegrationsEditor";
import AgentAdvancedToolsEditor from "./AgentAdvancedToolsEditor";
import AgentModelSelectionEditor from "./AgentModelSelectionEditor";
import AgentModelRuntimeControls from "./AgentModelRuntimeControls";
import { toolPresentationControls } from "../../lib/agent-runtime-capabilities";
import { executionRuntimeId, isAcpModelSelection } from "../../lib/agent-model-selection";
import { runtimeToolCompatibility, type ToolRealization } from "../../lib/runtime-tool-compatibility";
import AgentBehaviorSettings, { PRODUCTIZED_PLUGINS } from "./AgentBehaviorSettings";
import AgentRawEditor from "./AgentRawEditor";
import AgentCompactionEditor from "./AgentCompactionEditor";
import AgentSettingSearch from "./AgentSettingSearch";
import AutoPermissionPostureNotice from "../permissions/AutoPermissionPostureNotice";
import { starterAgentId } from "../../lib/agent-starters";
import { pluginConfigurationPatch, pluginEnablementPatch } from "../../lib/agent-plugin-config";
import ResourcesTab from "./ResourcesTab";
import type { AttachAgentResourceFile } from "./useAgentResourceDraft";
import ToolOverridesEditor from "./ToolOverridesEditor";
import { webSearchProviderOptions } from "./WebSearchBehaviorEditor";
import { useConfigCapabilities } from "../../lib/useConfigCapabilities";
import AgentInlineAssist, { agentCoOptimizeAssistProps } from "./AgentInlineAssist";

export default function AgentConfigurationEditor({
  location,
  focusDestination,
  config,
  isNew,
  readyModels,
  allModels,
  modelOptions = [],
  modelStatus = "ready",
  runtimes,
  tools,
  toolsets,
  agentToolset,
  plugins,
  credentials,
  resources,
  resourceInputDefaults,
  resourcesError,
  changed,
  onLocationChange,
  onOpenPath,
  catalog,
  onRawChange,
  onRawValidityChange,
  onPluginValidityChange,
  onPatch,
  onApplyControlledModifications,
  onManageModels,
  onRefreshRuntimes,
  runtimeUpdatedAt,
  onResourcesChange,
  onResourceFileUploaded,
  onRetryResources,
  onValidityChange,
  mainTop,
  mainBottom,
  panel,
  drawers,
  review,
}: {
  location: EditorLocation;
  focusDestination: RefObject<HTMLElement | null>;
  config: AgentConfig;
  isNew: boolean;
  readyModels: string[];
  allModels: string[];
  modelOptions?: ExecutableModelOption[];
  modelStatus?: "loading" | "error" | "ready";
  runtimes: RuntimeCap[];
  tools: Array<{ id: string; description: string }>;
  toolsets: ManagedToolsetCap[];
  agentToolset?: AgentToolsetCap;
  plugins: PluginCap[];
  credentials: CredentialSource[];
  resources: InputBinding[];
  resourceInputDefaults?: ResourceInputDefaultMounts;
  resourcesError?: Error;
  changed: (path: string) => boolean;
  onLocationChange: (location: EditorLocation) => void;
  onOpenPath: (path: string) => void;
  catalog?: ReactNode;
  onRawChange: (config: AgentConfig) => void;
  onRawValidityChange: (valid: boolean) => void;
  onPluginValidityChange: (id: string, valid: boolean) => void;
  onPatch: (patch: Partial<AgentConfig>) => void;
  onApplyControlledModifications: () => void;
  onManageModels: () => void;
  onRefreshRuntimes?: () => void;
  runtimeUpdatedAt?: number;
  onResourcesChange: (inputs: InputBinding[]) => void;
  onResourceFileUploaded: AttachAgentResourceFile;
  onRetryResources: () => void;
  onValidityChange: (valid: boolean, path?: string) => void;
  /** Main-column content before the instructions (starter picker, notices). */
  mainTop?: ReactNode;
  /** Main-column content after the instructions (the trial-run task). */
  mainBottom?: ReactNode;
  /** The "This Agent uses" context panel. */
  panel?: ReactNode;
  /** Caller-owned drawers (run Environment, runtime secrets). */
  drawers?: ReactNode;
  /** Publish comparison shown under Advanced. */
  review?: ReactNode;
}) {
  useTranslationUpdates();
  const configCapabilities = useConfigCapabilities();
  const root = useRef<HTMLDivElement>(null);
  const section = location.section;
  const utility = location.utility;
  // Run after the shared search modal has removed its inert boundary and
  // retained Activity/Drawer content has committed; use the same explicit
  // reveal intent without a timer or a second focus owner.
  useEffect(() => {
    if (!location.focus || !root.current) return;
    const target = configurationFieldTarget(root.current, utility === "source" ? "source" : location.focus.path);
    if (target) { focusDestination.current = target; revealAndFocus(target); return; }
    // An unrepresented field stays inspectable in the same retained Source
    // buffer; never silently focus a different configuration topic.
    if (utility !== "source") onLocationChange({ ...location, utility: "source" });
  }, [location, utility, onLocationChange, focusDestination]);
  const agentToolsetMembers = agentToolset?.members ?? [];
  const [toolsValid, setToolsValid] = useState(true);
  const selectedToolIds = selectedAgentToolIds(config.tools, agentToolsetMembers);
  const acp = isAcpModelSelection(config.model);
  const selectedRuntime = runtimes.find((runtime) => runtime.id === executionRuntimeId(config.model));
  const realizationFor = (toolId: string): ToolRealization => {
    if (toolId !== "web_search" && toolId !== "web_fetch") return "host_executed";
    const plugin = plugins.find((candidate) => candidate.id === toolId);
    const providerId = (config.plugin_config[toolId] as { provider_id?: string } | undefined)?.provider_id;
    return webSearchProviderOptions(plugin?.config_schema as JsonSchema | undefined)
      .find((provider) => provider.id === providerId)?.realization ?? "host_executed";
  };
  const compatibilityFor = (toolId: string) => runtimeToolCompatibility(
    config.model,
    selectedRuntime,
    realizationFor(toolId),
  );
  const incompatibleTools = selectedToolIds.filter((toolId) => {
    const compatibility = compatibilityFor(toolId);
    return compatibility.support === "unavailable"
      || (compatibility.owner === "awaken_bridge" && compatibility.support !== "supported");
  });
  const providerApprovalConflicts = selectedToolIds.filter((toolId) =>
    realizationFor(toolId) === "provider_server"
      && effectiveAgentToolPermission(
        config.tools,
        toolId,
        agentToolset?.default_config.permission_policy,
      ).type === "always_ask");
  useEffect(() => {
    const path = !toolsValid || incompatibleTools.length || providerApprovalConflicts.length ? "tools" : undefined;
    onValidityChange(!path, path);
  }, [incompatibleTools.length, onValidityChange, providerApprovalConflicts.length, toolsValid]);
  const runtimeFeatures = selectedRuntime?.features;
  const backgroundConfig = (config.plugin_config.background_task as { tools?: string[] } | undefined) ?? {};
  const backgroundTools = backgroundConfig.tools ?? [];
  const toolPolicyOverrides = [
    ...(config.tool_overrides ?? []),
    ...backgroundTools
      .filter((tool) => !(config.tool_overrides ?? []).some((entry) => entry.target === tool))
      .map((target) => ({ target })),
  ];
  const controlledPresetAvailable = agentToolsetMembers.some(
    (member) => member.controlled_modification,
  );
  const controlledMemberNames = controlledModificationMemberNames(agentToolsetMembers);
  const controlledMemberDescription = controlledMemberNames.length > 0
    ? controlledMemberNames.join(", ")
    : uiText("advertised controlled-modification tools");
  const behavior = (id: string) => plugins.find((plugin) => plugin.id === id);
  const renderBehavior = (id: string) => {
    const plugin = behavior(id);
    if (!plugin) return null;
    return (
      <div data-config-path={`plugin_config.${plugin.id}`}><AgentBehaviorSettings plugin={plugin} config={config} credentials={credentials}
        changed={changed(`plugin_config.${plugin.id}`)} onPatch={onPatch}
        onValidityChange={(valid) => onPluginValidityChange(plugin.id, valid)} /></div>
    );
  };

  const drawer = (key: ConfigurationSection) => !utility && section === key;
  const closeDrawer = () => onLocationChange({ section: "instructions" });
  const advancedOpen = Boolean(utility) || section === "orchestration";
  const advancedTab = utility ?? "orchestration";
  const advancedRef = useRef<HTMLDetailsElement>(null);
  // A deep link, search result or review request that opens Advanced brings it
  // into view; field focus (above) still wins when a specific field is named.
  useEffect(() => {
    if (advancedOpen && !location.focus) advancedRef.current?.scrollIntoView?.({ block: "start" });
  }, [advancedOpen, advancedTab, location.focus]);
  return (
    <div className="agent-editor agent-workspace" ref={root}>
      <div className="agent-workspace__main">
      {mainTop}
      <div className="row" style={{ flexWrap: "wrap" }}>
        <AgentSettingSearch config={config} plugins={plugins} onOpen={onOpenPath} restoreFocusTo={focusDestination} />
      </div>
          <Card>
            <AgentInlineAssist
              kind="agent_co_optimize"
              {...agentCoOptimizeAssistProps({ config, isNew, selectedToolIds, onPatch, onManageModels })}
            />
            <div className={changed("system") ? "agent-change-highlight" : undefined}>
              <TextAreaField
                data-config-path="system"
                label={uiText("System instructions")}
                hint={uiText("The Agent's durable role and behavior. Resource-specific guidance belongs under Memory & resources.")}
                mono
                rows={9}
                value={config.system ?? ""}
                onChange={(event) => onPatch({ system: event.target.value })}
              />
            </div>
            <div className="row">
              <div className={changed("name") ? "agent-change-highlight" : undefined} style={{ flex: 1 }}>
                <TextField data-config-path="name" label={uiText("Name")} value={config.name ?? ""} placeholder={uiText("Coding Assistant")}
                  onChange={(event) => onPatch({ name: event.target.value })}
                  onBlur={() => { if (isNew && config.name?.trim() && !config.id.trim()) onPatch({ id: starterAgentId(config.id) }); }} />
              </div>
              <div className={changed("id") ? "agent-change-highlight" : undefined} style={{ flex: 1, minWidth: 0 }}>
                <TextField data-config-path="id" label={uiText("Agent ID")} mono value={config.id} disabled={!isNew}
                  placeholder={uiText("coding-agent")} onChange={(event) => onPatch({ id: event.target.value })} />
              </div>
            </div>
            <TextField
              data-config-path="description"
              label={uiText("Description")}
              hint={uiText("Shown to orchestrators for delegation. It is not part of the system prompt.")}
              value={config.description ?? ""}
              onChange={(event) => onPatch({ description: event.target.value })}
            />
          </Card>

      {mainBottom}
      <details ref={advancedRef} className="agent-advanced" open={advancedOpen} onToggle={(event) => {
        const open = event.currentTarget.open;
        if (open !== advancedOpen) onLocationChange(open ? { section: "orchestration" } : { section: "instructions" });
      }}>
        <summary>{uiText("Advanced")}</summary>
        <p className="mut">{uiText("Orchestration and sub-Agents, plugin configuration, raw configuration and the publish comparison.")}</p>
        <AgentConfigurationSummary config={config} resourceCount={resources.length} onOpen={onOpenPath} />
        <div role="group" aria-label={uiText("Advanced settings")} className="row agent-advanced__tabs">
          {ADVANCED_TABS.map((tab) => <Button key={tab.key} variant={advancedTab === tab.key ? "secondary" : "ghost"} aria-pressed={advancedTab === tab.key}
            onClick={() => onLocationChange(tab.key === "orchestration" ? { section: "orchestration" } : { section, utility: tab.key })}>{uiText(tab.label)}</Button>)}
        </div>
        <Activity mode={advancedOpen && advancedTab === "orchestration" ? "visible" : "hidden"}>
        {renderBehavior("state_machine")}
        <AgentIntegrationsEditor section="topology" config={config} credentials={credentials} onChange={onPatch} />
        </Activity>
        <Activity mode={utility === "extensions" ? "visible" : "hidden"}>
        <Card><h2 className="section-title">{uiText("Runtime extensions")}</h2>
          <p className="hint">{uiText("Common capabilities are configured in their task sections.")}</p>
          {plugins.filter((plugin) => !PRODUCTIZED_PLUGINS.has(plugin.id)).length
            ? plugins.filter((plugin) => !PRODUCTIZED_PLUGINS.has(plugin.id)).map((plugin) => <div key={plugin.id}>{renderBehavior(plugin.id)}</div>)
            : <InlineNotice tone="info">{uiText("No additional runtime plugins are advertised by this host.")}</InlineNotice>}
        </Card>
        </Activity>
        <Activity mode={utility === "source" ? "visible" : "hidden"}>
        <Card data-config-path="source"><h2 className="section-title">{uiText("Raw configuration")}</h2>
          <AgentRawEditor value={config} onChange={onRawChange} onValidityChange={onRawValidityChange} />
        </Card>
        </Activity>
        <Activity mode={utility === "review" ? "visible" : "hidden"}>
          {review}
        </Activity>
      </details>
      </div>
      {panel}
      <ContextDrawer restoreFocusTo={location.focus ? focusDestination : undefined} open={drawer("model")} title={uiText("Model settings")} onClose={closeDrawer}>
        <Card data-config-path="model">
          <div className={changed("model") ? "agent-change-highlight" : undefined}>
            <AgentModelSelectionEditor
              model={config.model}
              readyModels={readyModels}
              allModels={allModels}
              modelOptions={modelOptions}
              modelStatus={modelStatus}
              runtimes={runtimes}
              onChange={(model) => onPatch({ model })}
            onManage={onManageModels}
            onRefreshRuntimes={onRefreshRuntimes}
            runtimeUpdatedAt={runtimeUpdatedAt}
            />
          </div>
          <AgentModelRuntimeControls
            modelOptions={modelOptions}
            config={config}
            acp={isAcpModelSelection(config.model)}
            onPatch={onPatch}
          />
          <div className="row" style={{ alignItems: "flex-start" }}>
            <details>
              <summary>{uiText("Advanced step limit")}</summary>
              <TextField
                data-config-path="max_steps"
                label={uiText("Awaken step limit · optional")}
                hint={uiText("Leave blank for no additional step limit. Budgets and interruptions still apply.")}
                placeholder={uiText("No additional limit")}
                mono
                type="number"
                min={1}
                style={{ width: 150 }}
                value={config.max_steps ?? ""}
                onChange={(event) => onPatch({ max_steps: event.target.value === "" ? null : Math.max(1, Math.trunc(Number(event.target.value)) || 1) })}
              />
            </details>
            <div className="ui-field" style={{ flex: 1 }} data-config-path="context_policy">
              <label>{uiText("Context window policy")}</label>
              <Segmented
                options={[
                  { value: "keep_all", label: uiText("Keep all") },
                  { value: "keep_last", label: uiText("Keep last N") },
                ]}
                value={config.context_policy.kind}
                onChange={(kind) => onPatch({
                  context_policy: (
                    kind === "keep_all"
                      ? { kind: "keep_all" }
                      : { kind: "keep_last", keep_last: 20 }
                  ) as ContextPolicy,
                })}
              />
            </div>
            {config.context_policy.kind === "keep_last" && (
              <TextField
                data-config-path="context_policy.keep_last"
                label={uiText("Messages kept")}
                mono
                type="number"
                min={0}
                style={{ width: 150 }}
                value={config.context_policy.keep_last}
                onChange={(event) => onPatch({
                  context_policy: {
                    kind: "keep_last",
                    keep_last: Math.max(0, Number(event.target.value) || 0),
                  },
                })}
              />
            )}
          </div>
          <details style={{ marginTop: 14 }} data-config-path="compaction"><summary>{uiText("Context compaction strategy")}</summary>
            <AgentCompactionEditor value={config.compaction} onChange={(compaction) => onPatch({ compaction })} />
          </details>
          {behavior("compact") && (
            <div className="ui-field" style={{ marginTop: 14 }}>
              <label>{uiText("Context management")}</label>
              {renderBehavior("compact")}
            </div>
          )}
        </Card>
      </ContextDrawer>
      <ContextDrawer restoreFocusTo={location.focus ? focusDestination : undefined} open={drawer("tools")} title={uiText("Tools & permissions")} onClose={closeDrawer}>
        <Card data-config-path="tools">
          <div className="ui-field">
            <label>{uiText("Executable tools")}</label>
            <span className="mut">{uiText("Choose the tools this Agent may call. Tools supplied by connected MCP servers also appear here after discovery.")}</span>
            {config.tools.length === 0 ? <InlineNotice tone="info" actions={<Button variant="secondary" disabled={!agentToolset} onClick={() => {
              if (agentToolset) onPatch({ tools: withSelectedAgentTools(config.tools, [], agentToolset.members, agentToolset.default_config.permission_policy) });
            }}>{uiText("Disable all tools")}</Button>}>
              {uiText("Runtime defaults are active. Choose tools here to replace the inherited selection, or disable all tools explicitly.")}
            </InlineNotice> : null}
            <CheckPicker
              options={[
                ...tools.map((tool) => {
                  const compatibility = compatibilityFor(tool.id);
                  const owner = compatibility.owner === "model_provider"
                    ? uiText("Model provider executes")
                    : compatibility.owner === "awaken_bridge"
                      ? uiText("Awaken via ACP bridge")
                      : uiText("Native Awaken executes");
                  const support = compatibility.support === "supported"
                    ? uiText("ready")
                    : compatibility.support === "conditional"
                      ? uiText("needs verification")
                      : uiText("unavailable");
                  return {
                    ...tool,
                    // Selection stays with CheckPicker. Native details retain
                    // the full owner description without moving pointer targets
                    // merely because a different checkbox is hovered/focused.
                    description: <><span>{owner} · {support}</span>{tool.description ? <details>
                      <summary>{uiText("Technical details")}</summary>
                      <p>{tool.description}</p>
                    </details> : null}</>,
                    disabled: compatibility.support !== "supported" && !selectedToolIds.includes(tool.id),
                  };
                }),
                ...selectedToolIds
                  .filter((id) => !tools.some((tool) => tool.id === id))
                  .map((id) => ({ id })),
              ]}
              selected={selectedToolIds}
              className="agent-tool-catalog"
              onChange={(value) => {
                if (!agentToolset) return;
                onPatch({
                  tools: withSelectedAgentTools(
                    config.tools,
                    value,
                    agentToolset.members,
                    agentToolset.default_config.permission_policy,
                  ),
                });
              }}
              empty={uiText("No tools advertised.")}
            />
            {incompatibleTools.length > 0 && (
              <InlineNotice
                tone="neutral"
                icon={<TriangleAlert />}
                actions={onRefreshRuntimes
                  ? <Button variant="ghost" onClick={onRefreshRuntimes}>{uiText("Refresh status")}</Button>
                  : null}
                role="alert"
              >
                <span>{uiText("Publishing is blocked until these tools have a verified execution path: {value0}. Refresh Runtime status, repair the ACP bridge, switch Runtime, or remove them.", { values: { value0: incompatibleTools.join(", ") } })}</span>
              </InlineNotice>
            )}
            {providerApprovalConflicts.map((toolId) => {
              const plugin = plugins.find((candidate) => candidate.id === toolId);
              const hosted = webSearchProviderOptions(plugin?.config_schema as JsonSchema | undefined)
                .find((provider) => provider.realization === "host_executed");
              return (
                <InlineNotice
                  tone="neutral"
                  icon={<TriangleAlert />}
                  actions={
                    <>
                      {hosted && <Button variant="ghost" onClick={() => onPatch({
                        plugin_config: { ...config.plugin_config, [toolId]: { provider_id: hosted.id, options: {}, fallbacks: [] } },
                      })}>{uiText("Keep HITL")}</Button>}
                      <Button variant="ghost" onClick={() => onPatch({
                        tools: withAgentToolPermission(config.tools, toolId, { type: "always_allow" }),
                      })}>{uiText("Allow provider execution")}</Button>
                    </>
                  }
                  role="alert"
                  key={toolId}
                >
                  <span>{uiText("{value0} runs inside the model provider, so Awaken cannot pause each call. Choose Awaken-hosted execution to keep approval, or explicitly allow provider execution.", { values: { value0: toolId } })}</span>
                </InlineNotice>
              );
            })}
            {selectedToolIds.length > 0 && (() => {
              const autoMode = configCapabilities.data?.permission?.auto_mode;
              const autoUnavailable = autoMode === "unavailable";
              const hasAutoTool = selectedToolIds.some((toolId) => effectiveAgentToolPermission(config.tools, toolId, agentToolset?.default_config.permission_policy).type === "auto");
              return <>
                <div className="simple-tool-permissions" role="list" aria-label={uiText("Selected tool permissions")}>
                {selectedToolIds.map((toolId) => {
                  const permission = effectiveAgentToolPermission(config.tools, toolId, agentToolset?.default_config.permission_policy).type;
                  const providerExecuted = realizationFor(toolId) === "provider_server";
                  return <label className="simple-tool-permission-row" role="listitem" key={toolId}>
                    <span className="mono">{toolId}</span>
                    <select className="ui-input" aria-label={uiText("{value0} permission", { values: { value0: toolId } })} value={permission} onChange={(event) => onPatch({ tools: withAgentToolPermission(config.tools, toolId, { type: event.target.value as "always_allow" | "always_ask" | "auto" }) })}>
                      <option value="always_ask" disabled={providerExecuted}>{uiText("Ask before use")}</option>
                      <option value="auto" disabled={providerExecuted || autoUnavailable}>{autoMode === "model_backed" ? uiText("Auto (classifier)") : uiText("Auto")}</option>
                      <option value="always_allow">{uiText("Always allow")}</option>
                    </select>
                  </label>;
                })}
                </div>
                <AutoPermissionPostureNotice capability={configCapabilities.data?.permission} hasAutoTool={hasAutoTool} />
              </>;
            })()}
          </div>
          <div className="ui-field">
            <label>{uiText("Permission preset")}</label>
            <span className="mut">{uiText("Controlled modifications are projected by the server from its typed {value0} authority when you save.", { values: { value0: controlledMemberDescription } })}</span>
            <div>
              <Button
                variant="ghost"
                disabled={!controlledPresetAvailable}
                onClick={onApplyControlledModifications}
              >
                {uiText("Apply controlled modifications")}
              </Button>
            </div>
          </div>
          <details className="advanced-tool-settings" data-config-path="tool_overrides">
            <summary>{uiText("Advanced tool presentation and background policies")}</summary>
            <div className="ui-field">
            <label>{uiText("Tool behavior policies")}</label>
            <span className="mut">{uiText("Use one canonical tool id to configure presentation and background eligibility. State-machine rules use the same ids and patterns under Collaboration & execution.")}</span>
            <ToolOverridesEditor
              tools={selectedToolIds}
              value={toolPolicyOverrides}
              onChange={(value) => onPatch({ tool_overrides: value })}
              backgroundTools={backgroundTools}
              backgroundUnavailable={acp}
              {...toolPresentationControls(acp, runtimeFeatures)}
              onBackgroundToolsChange={(next) => {
                onPatch({
                  ...pluginEnablementPatch(config, "background_task", next.length > 0),
                  ...pluginConfigurationPatch(config, "background_task", { ...backgroundConfig, tools: next }),
                });
              }}
            />
            {acp && (
              <InlineNotice tone="info" icon={<Info />} style={{ marginTop: 8 }}>
                <span>{uiText("The selected ACP Harness cannot start new background tool executions. Existing selections remain visible so you can remove them before publishing.")}</span>
              </InlineNotice>
            )}
            </div>
          </details>
          {(behavior("web_search") || behavior("web_fetch")) && (
            <div className="ui-field">
              <label>{uiText("Web capability")}</label>
              {renderBehavior("web_search")}
              {renderBehavior("web_fetch")}
            </div>
          )}
          <details className="advanced-tool-settings">
            <summary>{uiText("Advanced ToolSet and recovery configuration")}</summary>
            <AgentAdvancedToolsEditor config={config} onPatch={onPatch} onValidityChange={setToolsValid} />
          </details>
        </Card>
      </ContextDrawer>
      <ContextDrawer restoreFocusTo={location.focus ? focusDestination : undefined} open={drawer("integrations")} title={uiText("Skills & MCP")} onClose={closeDrawer}>
        {catalog}
        <AgentIntegrationsEditor
          section="bindings"
          config={config}
          credentials={credentials}
          toolsetCapabilities={toolsets}
          onChange={onPatch}
        />
      </ContextDrawer>
      <ContextDrawer restoreFocusTo={location.focus ? focusDestination : undefined} open={drawer("knowledge")} title={uiText("Memory & files")} onClose={closeDrawer}>
        <div data-config-path="resources">
          {(resourcesError ? (
            <InlineNotice
              tone="warning"
              icon={<TriangleAlert />}
              actions={
                <>
                  <Button variant="ghost" onClick={onRetryResources}>{uiText("Retry")}</Button>
                </>
              }
            >
              <span>{resourcesError.message}</span>
            </InlineNotice>
          ) : (
            <Card>
              <ResourcesTab
                inputs={resources}
                defaultMounts={resourceInputDefaults}
                onChange={onResourcesChange}
                onFileUploaded={onResourceFileUploaded}
              />
            </Card>
          ))}
          {behavior("memory") && (
            <div className="ui-field">
              <label>{uiText("Memory behavior")}</label>
              {renderBehavior("memory")}
            </div>
          )}
        </div>
      </ContextDrawer>
      {drawers}
    </div>
  );
}
