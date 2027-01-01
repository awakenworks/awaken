// @formal surface requirement=runtime.permission.authority_never_widens
// @formal reason: Advanced tool authoring projects typed ToolSet permission intent and related policy
// @formal reason: hints; only the Runtime gate can grant execution authority.
import { text as uiText, useTranslationUpdates } from "../../i18n";
import { Plus, X } from "@awaken/ui/icons";
import { Button, Card, Switch } from "@awaken/ui/core";
// Complete Agent tool authoring beyond the ordinary catalog checklist: dynamic
// catalog patterns, client-executed tools, typed toolset policy, and bounded
// recovery behavior. All values remain part of the same reviewed draft.

import { useEffect, useState } from "react";
import type { AgentConfig, AgentManagedToolset, AgentToolsetConfig, CustomClientTool } from "../../lib/api/types";
import { isAgentToolset, isMcpToolset } from "../../lib/agent-toolsets";
import { TextAreaField, TextField } from "../ui";

type RecoveryPolicy = { mode: "never_replay" | "replay_safe" | "idempotent" | "durable_request"; max_attempts: number };
type SchemaDraft = { text: string; serialized: string; invalid: boolean };

function isCustom(tool: AgentConfig["tools"][number]): tool is CustomClientTool {
  return typeof tool === "object" && tool.type === "custom";
}

function ClientToolSchemaEditor({
  value,
  draft,
  onDraftChange,
  onChange,
}: {
  value: Record<string, unknown>;
  draft?: SchemaDraft;
  onDraftChange: (draft: SchemaDraft) => void;
  onChange: (value: Record<string, unknown>) => void;
}) {
  useTranslationUpdates();
  const serialized = JSON.stringify(value);
  const text = draft && (draft.invalid || draft.serialized === serialized)
    ? draft.text : JSON.stringify(value, null, 2);
  return (
    <>
      <TextAreaField
        label={uiText("Input JSON Schema")}
        mono rows={4}
        error={draft?.invalid ? uiText("Use a valid JSON object schema before saving.") : undefined}
        value={text}
        onChange={(event) => {
          const next = event.target.value;
          try {
            const schema = JSON.parse(next) as Record<string, unknown>;
            if (!schema || Array.isArray(schema) || schema.type !== "object") {
              throw new Error("object schema required");
            }
            onDraftChange({ text: next, serialized: JSON.stringify(schema), invalid: false });
            onChange(schema);
          } catch {
            onDraftChange({ text: next, serialized, invalid: true });
          }
        }}
      />
    </>
  );
}

export default function AgentAdvancedToolsEditor({
  config,
  onPatch,
  onValidityChange,
}: {
  config: AgentConfig;
  onPatch: (patch: Partial<AgentConfig>) => void;
  onValidityChange: (valid: boolean) => void;
}) {
  useTranslationUpdates();
  const staticTools = config.tools.filter((tool): tool is string => typeof tool === "string");
  const customTools = config.tools.filter(isCustom);
  const toolsets = config.tools.filter(isAgentToolset);
  const mcpToolsets = config.tools.filter(isMcpToolset);
  const otherTools = config.tools.filter((tool) => typeof tool !== "string" && !isCustom(tool) && !isAgentToolset(tool) && !isMcpToolset(tool));
  // The existing tool-list editor owns both buffers and their validity. There
  // is no separate invalid-index registry that can outlive a removed row.
  const [schemaDrafts, setSchemaDrafts] = useState<Map<number, SchemaDraft>>(new Map());
  const schemasValid = [...schemaDrafts.values()].every((draft) => !draft.invalid);
  useEffect(() => onValidityChange(schemasValid), [schemasValid, onValidityChange]);

  const replaceAdvanced = (custom: CustomClientTool[], sets: AgentManagedToolset[]) => {
    const { permission: _legacyPermission, ...pluginConfig } = config.plugin_config;
    onPatch({
      tools: [...otherTools, ...mcpToolsets, ...sets, ...custom, ...staticTools],
      ...((mcpToolsets.length > 0 || sets.length > 0) ? { plugin_config: pluginConfig } : {}),
    });
  };
  const setCustom = (index: number, patch: Partial<CustomClientTool>) => replaceAdvanced(
    customTools.map((tool, current) => current === index ? { ...tool, ...patch } : tool),
    toolsets,
  );
  const setToolset = (index: number, patch: Partial<AgentManagedToolset>) => replaceAdvanced(
    customTools,
    toolsets.map((toolset, current) => current === index ? { ...toolset, ...patch } : toolset),
  );
  const recovery = (config.recovery_policies ?? {}) as Record<string, RecoveryPolicy>;
  const replaceRecoveryKey = (previous: string, next: string) => {
    const value = recovery[previous];
    const updated = { ...recovery };
    delete updated[previous];
    updated[next] = value;
    onPatch({ recovery_policies: updated });
  };

  return (
    <Card style={{ marginTop: 14 }}>
      <h2 className="section-title">{uiText("Advanced tool sources and recovery")}</h2>
      <p className="hint">{uiText("Use the catalog above for ordinary tools. These controls cover dynamic catalog families, tools executed by an application client, typed toolset policy, and crash recovery.")}</p>

      <TextAreaField
        data-config-path="tool_patterns"
        label={uiText("Tool id patterns (one per line)")}
        hint={uiText("Patterns add matching catalog tools at publication; an unmatched pattern grants nothing.")}
        mono rows={3}
        value={(config.tool_patterns ?? []).join("\n")}
        onChange={(event) => onPatch({ tool_patterns: event.target.value.split("\n").map((value) => value.trim()).filter(Boolean) })}
      />

      <div className="ui-field">
        <label>{uiText("Custom tools · client executed")}</label>
        <span className="mut">{uiText("The model may request these tools, but the Session waits for the trusted application client to return the result.")}</span>
        {customTools.map((tool, index) => (
          <div className="agent-config-card" key={index} style={{ padding: 12, marginTop: 8 }}>
            <div className="row" style={{ alignItems: "flex-end" }}>
              <TextField label={uiText("Tool name")} mono value={tool.name} onChange={(event) => setCustom(index, { name: event.target.value })} />
              <TextField label={uiText("Description shown to the model")} style={{ flex: 1 }} value={tool.description} onChange={(event) => setCustom(index, { description: event.target.value })} />
              <Button variant="ghost" aria-label={uiText("Remove client tool {value0}", { values: { value0: index + 1 } })} onClick={() => {
                setSchemaDrafts((current) => new Map(
                  [...current]
                    .filter(([draftIndex]) => draftIndex !== index)
                    .map(([draftIndex, draft]) => [draftIndex > index ? draftIndex - 1 : draftIndex, draft]),
                ));
                replaceAdvanced(customTools.filter((_, current) => current !== index), toolsets);
              }}><X /></Button>
            </div>
            <ClientToolSchemaEditor
              value={tool.input_schema}
              draft={schemaDrafts.get(index)}
              onDraftChange={(draft) => {
                setSchemaDrafts((current) => new Map(current).set(index, draft));
                // An incomplete text edit is still an unsaved human edit. The
                // canonical patch increments the same review fence without
                // placing invalid text in AgentConfig or a server request.
                if (draft.invalid) onPatch({ tools: config.tools });
              }}
              onChange={(schema) => setCustom(index, { input_schema: schema })}
            />
          </div>
        ))}
        <Button onClick={() => replaceAdvanced([
          ...customTools,
          { type: "custom", name: "", description: "", input_schema: { type: "object", properties: {} } },
        ], toolsets)}><Plus /> {uiText("Custom tool")}</Button>
      </div>

      <div className="ui-field">
        <label>{uiText("Built-in Agent ToolSet")}</label>
        <span className="mut">{uiText("Set the default for Awaken's built-in Agent tools, then override named tools only where needed. MCP policies live with their server under MCP integrations.")}</span>
        {toolsets.map((toolset, index) => {
          const defaults = toolset.default_config ?? { enabled: true, permission_policy: { type: "always_allow" as const } };
          const configs = toolset.configs ?? [];
          const setConfig = (configIndex: number, patch: Partial<AgentToolsetConfig>) => setToolset(index, {
            configs: configs.map((entry, current) => current === configIndex ? { ...entry, ...patch } : entry),
          });
          return (
            <div className="agent-config-card" key={index} style={{ padding: 12, marginTop: 8 }}>
              <div className="row" style={{ alignItems: "flex-end" }}>
                <label className="ui-field">
                  <span>{uiText("Default permission")}</span>
                  <select className="ui-input" value={defaults.permission_policy?.type ?? "always_allow"} onChange={(event) => setToolset(index, { default_config: { ...defaults, permission_policy: { type: event.target.value as "always_allow" | "always_ask" | "auto" } } })}>
                    <option value="always_allow">{uiText("Always allow")}</option>
                    <option value="auto">{uiText("Auto evaluate")}</option>
                    <option value="always_ask">{uiText("Ask before use")}</option>
                  </select>
                </label>
                <label className="ui-field">
                  <span>{uiText("Enabled by default")}</span>
                  <Switch checked={defaults.enabled !== false} onChange={(event) => setToolset(index, { default_config: { ...defaults, enabled: event.target.checked } })} />
                </label>
                <Button variant="ghost" aria-label={uiText("Remove toolset {value0}", { values: { value0: index + 1 } })} onClick={() => replaceAdvanced(customTools, toolsets.filter((_, current) => current !== index))}><X /></Button>
              </div>
              {configs.map((entry, configIndex) => (
                <div className="row" style={{ alignItems: "flex-end" }} key={configIndex}>
                  <TextField label={uiText("Tool override")} mono value={entry.name} onChange={(event) => setConfig(configIndex, { name: event.target.value })} />
                  <label className="ui-field"><span>{uiText("Permission")}</span><select className="ui-input" value={entry.permission_policy?.type ?? "always_allow"} onChange={(event) => setConfig(configIndex, { permission_policy: { type: event.target.value as "always_allow" | "always_ask" | "auto" } })}><option value="always_allow">{uiText("Always allow")}</option><option value="auto">{uiText("Auto evaluate")}</option><option value="always_ask">{uiText("Ask before use")}</option></select></label>
                  <label className="ui-field"><span>{uiText("Enabled")}</span><Switch checked={entry.enabled !== false} onChange={(event) => setConfig(configIndex, { enabled: event.target.checked })} /></label>
                  <Button variant="ghost" aria-label={uiText("Remove tool override {value0}", { values: { value0: configIndex + 1 } })} onClick={() => setToolset(index, { configs: configs.filter((_, current) => current !== configIndex) })}><X /></Button>
                </div>
              ))}
              <Button onClick={() => setToolset(index, { configs: [...configs, { name: "", enabled: true, permission_policy: { type: "always_allow" } }] })}><Plus /> {uiText("named override")}</Button>
            </div>
          );
        })}
        {toolsets.length === 0 && <Button onClick={() => replaceAdvanced(customTools, [...toolsets, {
          type: "agent_toolset_20260401", configs: [],
          default_config: { enabled: true, permission_policy: { type: "always_allow" } },
        }])}><Plus /> {uiText("Configure built-in ToolSet")}</Button>}
      </div>

      <div className="ui-field" data-config-path="recovery_policies">
        <label>{uiText("Crash recovery by tool")}</label>
        <span className="mut">{uiText("Recovery never grants a tool. Safer replay modes are accepted only when the executable tool advertises the matching guarantee.")}</span>
        {Object.entries(recovery).map(([toolId, policy], index) => (
          <div className="row" style={{ alignItems: "flex-end" }} key={`${toolId}-${index}`}>
            <TextField label={uiText("Canonical tool id")} mono value={toolId} onChange={(event) => replaceRecoveryKey(toolId, event.target.value)} />
            <label className="ui-field"><span>{uiText("Recovery mode")}</span><select className="ui-input" value={policy.mode} onChange={(event) => onPatch({ recovery_policies: { ...recovery, [toolId]: { ...policy, mode: event.target.value as RecoveryPolicy["mode"] } } })}><option value="never_replay">{uiText("Never replay")}</option><option value="replay_safe">{uiText("Replay safe")}</option><option value="idempotent">{uiText("Idempotent")}</option><option value="durable_request">{uiText("Durable request")}</option></select></label>
            <TextField label={uiText("Maximum attempts")} type="number" min={1} value={policy.max_attempts} onChange={(event) => onPatch({ recovery_policies: { ...recovery, [toolId]: { ...policy, max_attempts: Math.max(1, Number(event.target.value) || 1) } } })} />
            <Button variant="ghost" aria-label={uiText("Remove recovery policy {value0}", { values: { value0: toolId } })} onClick={() => { const next = { ...recovery }; delete next[toolId]; onPatch({ recovery_policies: next }); }}><X /></Button>
          </div>
        ))}
        <Button onClick={() => onPatch({ recovery_policies: { ...recovery, [`tool_${Object.keys(recovery).length + 1}`]: { mode: "never_replay", max_attempts: 3 } } })}><Plus /> {uiText("recovery policy")}</Button>
      </div>
    </Card>
  );
}
