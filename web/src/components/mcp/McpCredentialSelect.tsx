// @formal surface requirement=credential.lifecycle.credential_lifecycle
// @formal reason: Selects an existing Vault credential reference for an MCP server. It shows names and
// @formal reason: status only; credential material never enters this surface. Classification only, not
// @formal reason: formal evidence.
import { text as uiText, useTranslationUpdates } from "../../i18n";
import ApiProblemNotice from "../app/ApiProblemNotice";
import { Button } from "@awaken/ui/core";
import { useId, useState } from "react";
import { useQuery } from "@tanstack/react-query";
import Drawer from "../ui/Drawer";
import VaultsSurface from "../../surfaces/vaults";
import { api, ws } from "../../lib/api/client";
import type { McpCredentialChoice } from "../../lib/api/mcp-types";
import { useApp } from "../../lib/app-state";

export default function McpCredentialSelect({ url, value, sourceKey, disabled = false, onChange }: {
  disabled?: boolean; url?: string; value: string; sourceKey?: string; onChange: (choice: McpCredentialChoice | null) => void;
}) {
  useTranslationUpdates();
  const app = useApp(); const selectionId = useId();
  const [manageCredentials, setManageCredentials] = useState(false);
  const choices = useQuery({
    queryKey: ["mcp-credential-choices", app.workspaceId, url],
    queryFn: () => api.get<{ data: McpCredentialChoice[] }>(ws(`/v1/config/mcp-servers/credentials?url=${encodeURIComponent(url!)}`)),
    enabled: Boolean(url), retry: false,
  });
  const selected = value || (sourceKey ? choices.data?.data.find((c) => `${c.source.id}@${c.source.revision}` === sourceKey)?.id ?? "unavailable" : "");
  const account = choices.data?.data.find((choice) => choice.id === selected);
  return <div className="ui-stack">
    <label className="ui-field"><span>{uiText("Credential account")}</span>
      <select className="ui-input" aria-label={uiText("Credential account")} aria-describedby={selectionId} value={selected} disabled={disabled || !url || choices.isPending || choices.isError}
        onChange={(e) => onChange(choices.data?.data.find((c) => c.id === e.target.value) ?? null)}>
        <option value="">{uiText("No credential selected")}</option>
        {selected && !choices.data?.data.some((c) => c.id === selected) && <option value={selected}>{uiText("Selected credential unavailable")}</option>}
        {choices.data?.data.map((c) => <option key={c.id} value={c.id}>{c.display_name} · {c.vault_name} · {c.auth_type}</option>)}
      </select>
    </label>
    <span id={selectionId} role="status" className="mut">{(url && choices.isPending ? uiText("Loading matching accounts…") : (choices.isError ? uiText("Accounts could not be loaded. Use Retry accounts.") : (account ? uiText("Selected account: {value0}. Vault: {value1}.", { values: { value0: account.display_name, value1: account.vault_name } }) : (selected ? uiText("Selected credential unavailable.") : uiText("No credential selected.")))))}</span>
    {choices.error instanceof Error && <ApiProblemNotice error={choices.error} actions={<Button onClick={() => void choices.refetch()}>{uiText("Retry accounts")}</Button>} />}
    {url && choices.isSuccess && !choices.data.data.length && <span role="status">{uiText("No matching accounts. Add a credential for this exact MCP URL, or test anonymously.")}</span>}
    <span className="mut">{uiText("Matching credentials are not proof of a successful connection.")}{" "}
      <Button variant="ghost" disabled={disabled} onClick={() => setManageCredentials(true)}>{uiText("Manage credentials")}</Button>
    </span>
    {manageCredentials && <Drawer title={uiText("Manage credentials")} onClose={() => { setManageCredentials(false); void choices.refetch(); }}><VaultsSurface /></Drawer>}
  </div>;
}
