// @formal surface requirement=runtime.plugin_activation.capability_bound
// @formal reason: Integration authoring selects plugins, skills, and MCP capabilities; runtime admission
// @formal reason: is proved elsewhere.
import { text as uiText, useTranslationUpdates, RichText as UiText } from "../../i18n";
import McpCredentialSelect from "../mcp/McpCredentialSelect";
import { ExternalLink, Info, Plus, X } from "@awaken/ui/icons";
import { Button, Card, InlineNotice, Switch } from "@awaken/ui/core";
// Managed-Agent integration fields that were previously reachable only through the
// API: direct MCP servers, Skill references, metadata, and multi-agent topology.
// Common shapes get compact controls; the full Agent JSON view remains the lossless
// editor for less common SDK union variants.

import { useQuery } from "@tanstack/react-query";
import { useMemo } from "react";
import { Link } from "react-router";
import type { AgentConfig, AgentMcpServer, AgentToolsetConfig, CredentialSource, ManagedToolsetCap } from "../../lib/api/types";
import { skillsQuery } from "../../lib/api/client";
import {
  isMcpToolset,
  mcpDefaultConfig,
  mcpIntegrationStatus,
  reconcileMcpToolsets,
  removeMcpIntegration,
  renameMcpIntegrationReferences,
} from "../../lib/agent-toolsets";
import { useApp } from "../../lib/app-state";
import { skillReferenceId, skillReferenceVersion, updateSkillReference } from "../../lib/agent-skill-reference";
import { TextAreaField, TextField } from "../ui";
import AgentCollaborationEditor from "./AgentCollaborationEditor";

type JsonObject = Record<string, unknown>;

function objectOf(value: unknown): JsonObject {
  return value && typeof value === "object" && !Array.isArray(value) ? value as JsonObject : {};
}

function credentialValue(value: unknown): string {
  const credential = objectOf(value);
  return typeof credential.id === "string" && typeof credential.revision === "number"
    ? `${credential.id}@${credential.revision}`
    : "";
}


export default function AgentIntegrationsEditor({
  config,
  toolsetCapabilities,
  onChange,
  section = "all",
}: {
  config: AgentConfig;
  credentials: CredentialSource[];
  toolsetCapabilities?: ManagedToolsetCap[];
  onChange: (patch: Partial<AgentConfig>) => void;
  section?: "bindings" | "topology" | "all";
}) {
  useTranslationUpdates();
  const app = useApp();
  const servers = config.mcp_servers ?? [];
  const skills = config.skills ?? [];
  const metadata = config.metadata ?? {};
  const defaultMcpPolicy = useMemo(() => mcpDefaultConfig(toolsetCapabilities), [toolsetCapabilities]);
  const skillCatalog = useQuery(skillsQuery());
  const syncServers = (nextServers: AgentMcpServer[], tools = config.tools, extra: Partial<AgentConfig> = {}) => {
    const { permission: _legacyPermission, ...pluginConfig } = config.plugin_config;
    onChange({
      ...extra,
      mcp_servers: nextServers,
      tools: reconcileMcpToolsets(tools, nextServers, defaultMcpPolicy),
      plugin_config: pluginConfig,
    });
  };
  const setServer = (index: number, patch: JsonObject) => {
    const previousName = servers[index]?.name ?? "";
    const nextServers = servers.map((server, i) => i === index ? { ...server, ...patch } as AgentMcpServer : server);
    const nextName = nextServers[index]?.name ?? previousName;
    const references = previousName === nextName ? {} : renameMcpIntegrationReferences(config, previousName, nextName);
    syncServers(nextServers, references.tools ?? config.tools, references);
  };
  const replaceServer = (index: number, replacement: AgentMcpServer) =>
    syncServers(servers.map((server, i) => i === index ? replacement : server));
  const setSkill = (index: number, id: string) =>
    onChange({ skills: skills.map((skill, i) => i === index ? updateSkillReference(skill, { id, version: "latest" }) : skill) });
  const mcpStatus = mcpIntegrationStatus(config);

  return (
    <div className="agent-integration-stack">
      {(section === "bindings" || section === "all") && (
      <>
      <Card className="agent-config-card" data-config-path="mcp_servers">
        <h2>{uiText("MCP integrations")}</h2>
        <p className="hint">
          {uiText("Each server and its ToolSet policy are one integration. Connection, default permission, named overrides, and Prompt Skills stay together here.")}
        </p>
        <InlineNotice tone="info" icon={<Info />}>
          <span>{uiText("Only MCP runtime credentials are listed here; model keys and worker credentials are excluded. You can also choose a categorized Vault when starting a Session.")}{" "}
            <Link to={`/w/${app.workspaceId}/vaults`}>{uiText("Manage Runtime Secrets")} <ExternalLink /></Link>{" · "}
            <a
              href={`https://awakenworks.com${app.locale === "zh" ? "/zh" : ""}/docs/agents/protocols/mcp/`}
              target="_blank"
              rel="noreferrer"
            >
              {uiText("MCP connection and ToolSet guide")} <ExternalLink />
            </a>
          </span>
        </InlineNotice>
        {servers.map((server, index) => {
          const sandboxStdio = server.type === "sandbox_stdio";
          const toolset = config.tools.filter(isMcpToolset).find((tool) => tool.mcp_server_name === server.name);
          const defaults = toolset?.default_config ?? defaultMcpPolicy;
          const configs = toolset?.configs ?? [];
          const updateToolset = (patch: { default_config?: typeof defaults; configs?: AgentToolsetConfig[] }) => syncServers(servers,
            reconcileMcpToolsets(config.tools, servers, defaultMcpPolicy).map((tool) =>
              isMcpToolset(tool) && tool.mcp_server_name === server.name ? { ...tool, ...patch } : tool));
          return (
            <div className="agent-config-card mcp-integration-card" key={index} data-config-path={`mcp_servers.${index}`}>
            <div className="row" style={{ justifyContent: "space-between" }}>
              <strong>{uiText("MCP integration {value0}", { values: { value0: index + 1 } })}</strong>
              <span className="badge ok">{uiText("ToolSet policy attached")}</span>
            </div>
            <div className="agent-integration-row">
              <label className="ui-field">
                <span>{uiText("Transport")}</span>
                <select
                  data-config-path={`mcp_servers.${index}.type`}
                  aria-label={uiText("Transport")}
                  className="ui-input mono"
                  value={sandboxStdio ? "sandbox_stdio" : "url"}
                  onChange={(event) => replaceServer(index, event.target.value === "sandbox_stdio"
                    ? {
                        type: "sandbox_stdio",
                        name: server.name,
                        command: "",
                        args: [],
                        prompts_as_skills: server.prompts_as_skills === true,
                      }
                    : {
                        type: "url",
                        name: server.name,
                        url: "",
                        prompts_as_skills: server.prompts_as_skills === true,
                      })}
                >
                  <option value="url">HTTP</option>
                  <option value="sandbox_stdio">{uiText("Sandbox stdio")}</option>
                </select>
              </label>
              <TextField
                data-config-path={`mcp_servers.${index}.name`}
                label={uiText("Server name")}
                mono
                value={server.name}
                onChange={(event) => setServer(index, { name: event.target.value })}
              />
              {(sandboxStdio ? (
                <>
                  <TextField
                    data-config-path={`mcp_servers.${index}.command`}
                    label={uiText("Sandbox command")}
                    mono
                    placeholder={uiText("playwright-mcp")}
                    value={server.command}
                    onChange={(event) => setServer(index, { command: event.target.value })}
                  />
                  <TextAreaField
                    data-config-path={`mcp_servers.${index}.args`}
                    label={uiText("Arguments (one per line)")}
                    mono
                    rows={3}
                    value={(server.args ?? []).join("\n")}
                    onChange={(event) => setServer(index, {
                      args: event.target.value.split("\n").filter((arg) => arg.length > 0),
                    })}
                  />
                </>
              ) : (
                <TextField
                  data-config-path={`mcp_servers.${index}.url`}
                  label="URL"
                  mono
                  placeholder="https://mcp.example.com"
                  value={server.url}
                  onChange={(event) => setServer(index, { type: "url", url: event.target.value })}
                />
              ))}
              {!sandboxStdio && <div className="stack">
                <strong>{uiText("Shared account pinned to Agent · optional")}</strong>
                <McpCredentialSelect url={server.url} value="" sourceKey={credentialValue(server.credential)}
                  onChange={(choice) => setServer(index, { credential: choice?.source })} />
                <span className="mut">{uiText("An unpinned server can use Session Vaults. A pinned account takes precedence for every Session.")}</span>
              </div>}
              <label className="ui-field" style={{ alignSelf: "center" }}>
                <span>{uiText("Prompts as skills")}</span>
                <input
                  type="checkbox"
                  checked={server.prompts_as_skills === true}
                  onChange={(event) => setServer(index, { prompts_as_skills: event.target.checked })}
                />
              </label>
              <Button aria-label={uiText("Remove {value0} integration", { values: { value0: server.name || "MCP" } })} variant="ghost" onClick={() => onChange(removeMcpIntegration(config, server.name))}><X /></Button>
            </div>
            <div className="mcp-policy-row">
              <label className="ui-field">
                <span>{uiText("Default permission")}</span>
                <select aria-label={uiText("Default permission")} className="ui-input" value={defaults?.permission_policy?.type ?? "always_ask"} onChange={(event) => updateToolset({
                  default_config: { ...defaults, permission_policy: { type: event.target.value as "always_allow" | "always_ask" | "auto" } },
                })}>
                  <option value="always_ask">{uiText("Ask before use")}</option>
                  <option value="auto">{uiText("Auto")}</option>
                  <option value="always_allow">{uiText("Allow without asking")}</option>
                </select>
              </label>
              <label className="ui-field compact-switch">
                <span>{uiText("Available by default")}</span>
                <Switch checked={defaults?.enabled !== false} onChange={(event) => updateToolset({ default_config: { ...defaults, enabled: event.target.checked } })} />
              </label>
              <span className="mut">{uiText("New tools discovered from this server inherit this policy.")}</span>
            </div>
            {configs.map((entry, configIndex) => (
              <div className="agent-integration-row mcp-tool-override" key={`${entry.name}-${configIndex}`}>
                <TextField label={uiText("Named tool override")} mono value={entry.name} onChange={(event) => updateToolset({ configs: configs.map((item, current) => current === configIndex ? { ...item, name: event.target.value } : item) })} />
                <label className="ui-field"><span>{uiText("Tool permission")}</span><select aria-label={uiText("Tool permission")} className="ui-input" value={entry.permission_policy?.type ?? defaults?.permission_policy?.type ?? "always_ask"} onChange={(event) => updateToolset({ configs: configs.map((item, current) => current === configIndex ? { ...item, permission_policy: { type: event.target.value as "always_allow" | "always_ask" | "auto" } } : item) })}><option value="always_ask">{uiText("Ask")}</option><option value="auto">{uiText("Auto")}</option><option value="always_allow">{uiText("Allow")}</option></select></label>
                <label className="ui-field compact-switch"><span>{uiText("Available")}</span><Switch checked={entry.enabled !== false} onChange={(event) => updateToolset({ configs: configs.map((item, current) => current === configIndex ? { ...item, enabled: event.target.checked } : item) })} /></label>
                <Button aria-label={uiText("Remove named override")} variant="ghost" onClick={() => updateToolset({ configs: configs.filter((_, current) => current !== configIndex) })}><X /></Button>
              </div>
            ))}
            <Button variant="ghost" onClick={() => updateToolset({ configs: [...configs, { name: "", enabled: true, permission_policy: { type: defaults?.permission_policy?.type ?? "always_ask" } }] })}><Plus /> {uiText("Named tool override")}</Button>
            </div>
          );
        })}
        <Button onClick={() => syncServers([...servers, { type: "url", name: "", url: "", prompts_as_skills: false }])}>
          <Plus /> {uiText("MCP integration")}
        </Button>
        {mcpStatus.requiresPolicyReview && <div className="ui-field">
          <p className="hint">{uiText("MCP policies need review. Applying the displayed policies changes only this draft; review the diff before saving.")}</p>
          <Button disabled={!mcpStatus.canApplyPolicies} onClick={() => syncServers(servers)}>{uiText("Apply displayed MCP policies")}</Button>
          {!mcpStatus.canApplyPolicies && <p className="hint">{uiText("Resolve duplicate policies, server names and incomplete targets before applying MCP policies.")}</p>}
        </div>}
        {!mcpStatus.valid && <div className="err" role="alert">{uiText("Complete every server name and connection target, and keep server names unique. Awaken maintains one ToolSet policy for each valid server.")}</div>}
      </Card>
      <Card className="agent-config-card" data-config-path="skills">
        <h2>{uiText("Skill bindings")}</h2>
        <p className="hint">
          {uiText("Bind durable managed Skills so the operator can state only the goal. MCP Prompt Skills stay remote and instruction-only; enable Prompts as skills on the owning MCP server instead of creating fake local files.")}
        </p>
        {skills.map((skill, index) => {
          const selectedId = skillReferenceId(skill);
          const catalog = skillCatalog.data?.data ?? [];
          return (
          <div className="agent-integration-row" key={index}>
            <label className="ui-field">
              <span>{uiText("Skill")}</span>
              <select
                aria-label={uiText("Skill")}
                className="ui-input"
                value={selectedId}
                onChange={(event) => setSkill(index, event.target.value)}
              >
                <option value="">{uiText("Choose a published Skill…")}</option>
                {selectedId && !catalog.some((candidate) => candidate.id === selectedId) && <option value={selectedId}>{selectedId}</option>}
                {catalog.map((candidate) => (
                  <option key={candidate.id} value={candidate.id}><UiText message="{value0} · v{value1}" values={{ value0: candidate.display_title ?? candidate.name ?? candidate.display_name ?? candidate.id, value1: candidate.latest_version ?? "—" }} /></option>
                ))}
              </select>
            </label>
            <TextField label={uiText("Version")} data-config-path={`skills.${index}.version`} value={skillReferenceVersion(skill) || "latest"}
              onChange={event => onChange({ skills: skills.map((binding, current) => current === index ? updateSkillReference(binding, { version: event.target.value }) : binding) })} />
            <Button variant="ghost" aria-label={uiText("Remove Skill {value0}", { values: { value0: index + 1 } })} onClick={() => onChange({ skills: skills.filter((_, i) => i !== index) })}><X /></Button>
          </div>
          );
        })}
        {skillCatalog.error instanceof Error && <div className="err">{uiText("Skills could not load. Existing bindings are unchanged.")}</div>}
        <Button onClick={() => onChange({ skills: [...skills, updateSkillReference(undefined, { id: "" })] })}><UiText message="{value0} Skill" values={{ value0: <Plus /> }} /></Button>
      </Card>
      </>
      )}

      {(section === "topology" || section === "all") && (
      <>
      <AgentCollaborationEditor config={config} onChange={onChange} />
      <Card className="agent-config-card" data-config-path="metadata">
        <h2>{uiText("Metadata")}</h2>
        <p className="hint">
          {uiText("Attach searchable labels and ownership information. Runtime behavior belongs in the typed controls above, not in metadata.")}
        </p>
        {Object.entries(metadata).map(([key, value], index) => (
          <div className="agent-integration-row" key={`${key}-${index}`}>
            <TextField
              label={uiText("Metadata key")}
              mono
              value={key}
              onChange={(event) => {
                const next = { ...metadata };
                delete next[key];
                next[event.target.value] = value;
                onChange({ metadata: next });
              }}
            />
            <TextField label={uiText("Value")} value={value} onChange={(event) => onChange({ metadata: { ...metadata, [key]: event.target.value } })} />
            <Button variant="ghost" aria-label={uiText("Remove metadata {value0}", { values: { value0: key } })} onClick={() => {
              const next = { ...metadata };
              delete next[key];
              onChange({ metadata: next });
            }}><X /></Button>
          </div>
        ))}
        <Button onClick={() => onChange({ metadata: { ...metadata, [`key_${Object.keys(metadata).length + 1}`]: "" } })}>
          <Plus /> {uiText("metadata")}
        </Button>
      </Card>
      </>
      )}
    </div>
  );
}
