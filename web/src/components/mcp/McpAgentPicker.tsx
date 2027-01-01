// @formal surface requirement=control.agent_profiles.immutable_profile
// @formal reason: Chooses which Agents a Workspace MCP server is offered to; the authored binding remains
// @formal reason: the config plane's, and this surface never reaches Session execution. Classification
// @formal reason: only, not formal evidence.
import { assertRequestWorkspace } from "../../lib/agent-session-preparation";
import { text as uiText, useTranslationUpdates } from "../../i18n";
import ApiProblemNotice from "../app/ApiProblemNotice";
import { useEffect, useLayoutEffect, useRef, useState } from "react";
import { useMutation, useQuery } from "@tanstack/react-query";
import { Button, Card } from "@awaken/ui/core";
import { api, ws } from "../../lib/api/client";
import type { AgentConfig, ManagedToolsetCap } from "../../lib/api/types";
import type { McpConfigurationView, McpPreparedBinding } from "../../lib/api/mcp-types";
import { mcpAgentBinding } from "../../lib/api/mcp-types";
import { mcpDefaultConfig, reconcileMcpToolsets } from "../../lib/agent-toolsets";
import { useApp } from "../../lib/app-state";
import McpCredentialSelect from "./McpCredentialSelect";

export default function McpAgentPicker({ config, toolsets, initialKey, onPatch, onVault }: {
  config: AgentConfig; toolsets?: ManagedToolsetCap[]; initialKey?: string;
  onPatch: (patch: Partial<AgentConfig>) => void; onVault: (id: string) => void;
}) {
  useTranslationUpdates();
  const app = useApp();
  const latest = useRef(config);
  useLayoutEffect(() => {
    latest.current = config;
  });
  const active = useRef(true);
  useEffect(() => { active.current = true; return () => { active.current = false; }; }, []);
  const catalog = useQuery({ queryKey: ["mcp-configuration", app.workspaceId], queryFn: () => api.get<McpConfigurationView>(ws("/v1/config/mcp-servers")) });
  const [key, setKey] = useState(initialKey ?? ""); const seeded = useRef(false);
  const [credential, setCredential] = useState(""); const [pin, setPin] = useState(false);
  const row = catalog.data?.servers.find((s) => s.key === key);
  const apply = useMutation({ mutationFn: async ({ target, credentialId, fixed }: { target: string; credentialId: string; fixed: boolean }) => {
    const scope = ws("/v1/");
    const prepared = await api.post<McpPreparedBinding>(ws(`/v1/config/mcp-servers/${encodeURIComponent(target)}/prepare`), { expected_revision: catalog.data!.revision, credential_id: credentialId || null });
    if (!active.current) return;
    assertRequestWorkspace(scope);
    const current = latest.current;
    if ((current.mcp_servers ?? []).some((s) => s.name === prepared.binding.name)) throw new Error(uiText("This server name already exists. Edit its existing binding."));
    const binding = { ...mcpAgentBinding(prepared.binding), credential: fixed ? prepared.binding.credential ?? undefined : undefined };
    const servers = [...(current.mcp_servers ?? []), binding];
    onPatch({
      id: current.id || `mcp-${binding.name}-${crypto.randomUUID().slice(0, 8)}`,
      name: current.name || `${binding.name} Agent`,
      mcp_servers: servers,
      tools: reconcileMcpToolsets(current.tools, servers, mcpDefaultConfig(toolsets)),
    });
    if (!fixed && prepared.credential) onVault(prepared.credential.vault_id);
  } });
  useEffect(() => {
    if (!initialKey || seeded.current || !catalog.data) return;
    const row = catalog.data.servers.find((s) => s.key === initialKey);
    if (!row) return;
    seeded.current = true;
    const credentialId = row.default_matches_target ? row.default_credential?.vault_credential_id ?? "" : "";
    setCredential(credentialId);
    apply.mutate({ target: initialKey, credentialId, fixed: false });
  }, [initialKey, catalog.data]);
  return <Card className="ui-stack">
    <strong>{uiText("Add a configured MCP server")}</strong>
    <select className="ui-input" aria-label={uiText("Configured MCP server")} value={key} disabled={apply.isPending} onChange={(e) => {
      setKey(e.target.value); setPin(false); const next = catalog.data?.servers.find((s) => s.key === e.target.value);
      setCredential(next?.default_matches_target ? next.default_credential?.vault_credential_id ?? "" : "");
      apply.reset();
    }}><option value="">{uiText("Choose a server…")}</option>
      {catalog.data?.servers.map((s) => <option key={s.key} value={s.key}>{s.definition.name} · {s.origin}</option>)}
    </select>
    {row && <>
      <McpCredentialSelect disabled={apply.isPending} url={row.definition.transport.type === "url" ? row.definition.transport.url : undefined} value={credential} onChange={(c) => setCredential(c?.id ?? "")} />
      <label><input type="checkbox" disabled={apply.isPending || !credential} checked={pin} onChange={(e) => setPin(e.target.checked)} /> {uiText("Pin this shared account to the Agent for all future Sessions")}</label>
      <span className="mut">{uiText("By default the selected Vault is added only to the first run. Later Sessions choose their own identity.")}</span>
      <Button disabled={apply.isPending} onClick={() => apply.mutate({ target: key, credentialId: credential, fixed: pin })}>{uiText("Add to draft")}</Button>
    </>}
    {(apply.error || catalog.error) instanceof Error && <ApiProblemNotice error={apply.error || catalog.error} actions={<Button onClick={() => { void catalog.refetch(); apply.reset(); }}>{uiText("Reload configuration")}</Button>} />}
  </Card>;
}
