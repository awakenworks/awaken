// @formal surface requirement=credential.lifecycle.credential_lifecycle
// @formal reason: Groups Vault credentials by the MCP servers that reference them, for the credential
// @formal reason: page. Read-only projection over the Vault owner; no material is displayed or held.
// @formal reason: Classification only, not formal evidence.
import { text as uiText, useTranslationUpdates } from "../../i18n";
import ApiProblemNotice from "../app/ApiProblemNotice";
import { useQuery } from "@tanstack/react-query";
import { Button, Card } from "@awaken/ui/core";
import { api, ws } from "../../lib/api/client";
import type { McpConfigurationView, McpCredentialChoice } from "../../lib/api/mcp-types";
import { useApp } from "../../lib/app-state";

export default function VaultMcpGroups({ onOpenVault }: { onOpenVault: (id: string) => void }) {
  useTranslationUpdates();
  const app = useApp();
  const inventory = useQuery({ queryKey: ["mcp-credential-inventory", app.workspaceId], queryFn: () => api.get<{ data: McpCredentialChoice[] }>(ws("/v1/config/mcp-servers/credential-inventory")) });
  const catalog = useQuery({ queryKey: ["mcp-configuration", app.workspaceId], queryFn: () => api.get<McpConfigurationView>(ws("/v1/config/mcp-servers")) });
  const groups = new Map<string, McpCredentialChoice[]>();
  for (const choice of inventory.data?.data ?? []) groups.set(choice.target_fingerprint, [...(groups.get(choice.target_fingerprint) ?? []), choice]);
  return <div className="ui-stack mcp-config">
    <p className="hint">{uiText("Active MCP accounts grouped by their exact target. This view includes custom endpoints outside the catalog. Other credential types remain available in the Vault view.")}</p>
    {inventory.error instanceof Error && <ApiProblemNotice error={inventory.error} actions={<Button onClick={() => void inventory.refetch()}>{uiText("Retry accounts")}</Button>} />}
    {[...groups].map(([fingerprint, choices]) => {
      const server = catalog.data?.servers.find((row) => row.target_fingerprint === fingerprint);
      return <Card key={fingerprint} className="ui-stack">
        <strong>{server?.definition.name ?? choices[0].mcp_server_url}</strong><code>{choices[0].mcp_server_url}</code>
        {choices.map((choice) => <div className="row" key={choice.id}>
          <span>{choice.display_name} · {choice.auth_type} · {choice.vault_name}</span>
          <Button variant="ghost" onClick={() => onOpenVault(choice.vault_id)}>{uiText("Open Vault")}</Button>
        </div>)}
      </Card>;
    })}
    {inventory.isSuccess && !groups.size && <p>{uiText("No active MCP credentials.")}</p>}
  </div>;
}
