// @formal surface requirement=credential.plaintext_boundary.exact_holder
// @formal reason: Vault secret entry and mutations cross the browser plaintext boundary; masking is not
// @formal reason: custody proof.
import { text as uiText, useTranslationUpdates } from "../i18n";
import ApiProblemNotice from "../components/app/ApiProblemNotice";
import { Info, Plus } from "@awaken/ui/icons";
import { Button, Card, InlineNotice } from "@awaken/ui/core";
// Workspace · Runtime secrets: tool/integration credentials only. Inference
// credentials have one separate authority in the model supply domain.
// MCP OAuth (auto-refreshed), static bearer, and env-var secrets,
// self-managed on the managed wire and injected at egress (the sandbox never sees
// them). Consumed via `vault_ids` at session create, matched to MCP servers by url.
// Real list endpoints: GET /v1/vaults and GET /v1/vaults/:id/credentials.

import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { useState } from "react";
import VaultMcpGroups from "../components/mcp/VaultMcpGroups";
import { useConfirm } from "../components/ui/Confirm";
import { useToast } from "../components/ui/Toast";
import { Modal, Pill, SecretField, TechnicalId, TextField } from "../components/ui";
import { api, ws } from "../lib/api/client";
import type { Page, Vault, VaultCredential } from "../lib/api/types";
import { useApp } from "../lib/app-state";
import { entityDisplayName, identifierLabel } from "../lib/presentation";
import { PageNextStep } from "../components/app/PageIntentHeader";

type RuntimeCredentialType = "environment_variable" | "static_bearer" | "mcp_oauth";

export const RUNTIME_CREDENTIAL_TYPES: ReadonlyArray<{ type: RuntimeCredentialType; label: string; labelZh: string; consumer: string; consumerZh: string }> = [
  { type: "environment_variable", get label() { return uiText("Environment variable"); }, labelZh: "环境变量", get consumer() { return uiText("Packages and command-line tools"); }, consumerZh: "供 Package 和命令行工具使用" },
  { type: "static_bearer", get label() { return uiText("MCP bearer token"); }, labelZh: "MCP Bearer Token", get consumer() { return uiText("One matching HTTP MCP server"); }, consumerZh: "供一个匹配的 HTTP MCP Server 使用" },
  { type: "mcp_oauth", get label() { return uiText("MCP OAuth"); }, labelZh: "MCP OAuth", get consumer() { return uiText("One MCP server with optional renewal"); }, consumerZh: "供一个 MCP Server 使用，可自动续期" },
];


function invalidateVaultMcpQueries(qc: ReturnType<typeof useQueryClient>) {
  void qc.invalidateQueries({ queryKey: ["mcp-credential-inventory"] });
  void qc.invalidateQueries({ queryKey: ["mcp-credential-choices"] });
}

function CredentialRow({ vaultId, cred, credentialPath }: { vaultId: string; cred: VaultCredential; credentialPath: string }) {
  useTranslationUpdates();
  const qc = useQueryClient();
  const confirm = useConfirm();
  const toast = useToast();
  const validate = useMutation({
    mutationFn: () =>
      api.post<{ status?: string }>(ws(`/v1/vaults/${vaultId}/credentials/${cred.id}/mcp_oauth_validate`)),
  });
  const remove = useMutation({
    mutationFn: () => api.del(ws(`/v1/vaults/${vaultId}/credentials/${cred.id}`)),
    onSuccess: () => {
      toast.ok(uiText("Credential removed."));
      void qc.invalidateQueries({ queryKey: ["vault-credentials", credentialPath] });
      invalidateVaultMcpQueries(qc);
    },
    onError: (e) => toast.err(e instanceof Error ? e : "error"),
  });
  const confirmRemove = async () => {
    const ok = await confirm({
      title: uiText("Remove this credential?"),
      body: uiText("“{value0}” will be permanently removed from this vault.", {
        values: { value0: entityDisplayName(cred.display_name, identifierLabel(cred.id)) },
      }),
      danger: true,
      confirmLabel: uiText("Remove"),
    });
    if (ok) remove.mutate();
  };
  const kind = cred.auth?.type ?? "?";
  const typeInfo = RUNTIME_CREDENTIAL_TYPES.find((option) => option.type === kind);
  const target = cred.auth?.mcp_server_url ?? cred.auth?.secret_name ?? "—";
  return (
    <tr>
      <td>
        <Pill tone="neutral">{(typeInfo ? typeInfo.label : kind)}</Pill>
      </td>
      <td><strong>{entityDisplayName(cred.display_name, identifierLabel(target))}</strong>{cred.display_name && <div className="mono mut">{target}</div>}<TechnicalId value={cred.id} /></td>
      <td className="responsive-table-actions" style={{ textAlign: "end" }}>
        <span className="row" style={{ justifyContent: "flex-end" }}>
          {kind === "mcp_oauth" ? (
            <>
              {validate.error ? <ApiProblemNotice error={validate.error} /> : null}
              {validate.data && (
                <Pill tone={validate.data.status === "valid" ? "ok" : "warn"}>
                  {validate.data.status ?? "checked"}
                </Pill>
              )}
              <Button variant="ghost" style={{ height: 22 }} disabled={validate.isPending} onClick={() => validate.mutate()}>
                {uiText("Validate")}
              </Button>
            </>
          ) : null}
          <Button variant="ghost" style={{ height: 22 }} disabled={remove.isPending} onClick={() => void confirmRemove()}>
            {uiText("Remove")}
          </Button>
        </span>
      </td>
    </tr>
  );
}

function VaultCard({ id, name }: { id: string; name?: string }) {
  useTranslationUpdates();
  const qc = useQueryClient();
  const credentialPath = ws(`/v1/vaults/${encodeURIComponent(id)}/credentials`);
  const confirm = useConfirm();
  const toast = useToast();
  const creds = useQuery({
    queryKey: ["vault-credentials", credentialPath],
    queryFn: () => api.get<Page<VaultCredential>>(credentialPath),
  });
  const [adding, setAdding] = useState(false);
  const [renaming, setRenaming] = useState(false);
  const [vaultName, setVaultName] = useState(name ?? "Runtime · integrations");
  const allowedTypes = RUNTIME_CREDENTIAL_TYPES;
  const [type, setType] = useState<RuntimeCredentialType>(allowedTypes[0]?.type ?? "environment_variable");
  const [displayName, setDisplayName] = useState("");
  const [target, setTarget] = useState("");
  const [secret, setSecret] = useState("");
  const [allowedHosts, setAllowedHosts] = useState("");
  const [refreshEnabled, setRefreshEnabled] = useState(false);
  const [clientId, setClientId] = useState("");
  const [refreshToken, setRefreshToken] = useState("");
  const [tokenEndpoint, setTokenEndpoint] = useState("");
  const [expiresAt, setExpiresAt] = useState("");
  const create = useMutation({
    mutationFn: (payload: unknown) => api.post(ws(`/v1/vaults/${id}/credentials`), payload),
    onSuccess: () => {
      setAdding(false);
      setSecret("");
      setRefreshToken("");
      void qc.invalidateQueries({ queryKey: ["vault-credentials", credentialPath] });
      invalidateVaultMcpQueries(qc);
    },
  });
  const rename = useMutation({
    mutationFn: () => api.post(ws(`/v1/vaults/${id}`), { display_name: vaultName.trim() }),
    onSuccess: () => {
      setRenaming(false);
      void qc.invalidateQueries({ queryKey: ["vaults"] });
      invalidateVaultMcpQueries(qc);
    },
  });
  const del = useMutation({
    mutationFn: () => api.del(ws(`/v1/vaults/${id}`)),
    onSuccess: () => {
      toast.ok(uiText("Vault deleted."));
      void qc.invalidateQueries({ queryKey: ["vaults"] });
      invalidateVaultMcpQueries(qc);
    },
    onError: (e) => toast.err(e instanceof Error ? e : "error"),
  });
  const confirmDelete = async () => {
    const ok = await confirm({
      title: uiText("Delete this vault?"),
      body: uiText("“{value0}” and its credentials will be permanently removed.", { values: { value0: entityDisplayName(name, identifierLabel(id)) } }),
      danger: true,
      confirmLabel: uiText("Delete"),
    });
    if (ok) del.mutate();
  };
  const rows = creds.data?.data ?? [];
  return (
    <Card style={{ padding: 0 }}>
      <div className="row" style={{ padding: "12px 16px" }}>
        {(renaming ? <span className="row"><input className="ui-input" aria-label={uiText("Vault name")} value={vaultName} onChange={(event) => setVaultName(event.target.value)} /><Button disabled={rename.isPending || !vaultName.trim()} onClick={() => rename.mutate()}>{uiText("Save")}</Button></span> : <div><strong>{entityDisplayName(name, uiText("Unnamed vault"))}</strong><TechnicalId value={id} /></div>)}
        <span style={{ flex: 1 }} />
        {!renaming && <Button variant="ghost" onClick={() => setRenaming(true)}>{uiText("Rename")}</Button>}
        <Button variant="ghost" onClick={() => { setSecret(""); setRefreshToken(""); setRefreshEnabled(false); setAdding(true); }}>
          <Plus /> {uiText("Add credential")}
        </Button>
        <Button variant="danger" disabled={del.isPending} onClick={confirmDelete}>
          {uiText("Delete")}
        </Button>
      </div>
      {rows.length > 0 && (
        <table className="ui-data-grid__table">
          <tbody>
            {rows.map((c) => (
              <CredentialRow key={c.id} vaultId={id} cred={c} credentialPath={credentialPath} />
            ))}
          </tbody>
        </table>
      )}
      {!creds.error && rows.length === 0 && (
        <div className="mut" style={{ padding: "0 16px 12px", fontSize: 12 }}>
          {(creds.isLoading ? "…" : uiText("No credentials yet."))}
        </div>
      )}
      {creds.error ? <ApiProblemNotice intent="read" error={creds.error} actions={<Button onClick={() => void creds.refetch()}>{uiText("Try again")}</Button>} /> : null}
      {rename.error ? <ApiProblemNotice error={rename.error} /> : null}
      {adding && (
        <Modal title={uiText("Add runtime credential")} onClose={() => { if (!create.isPending) { setAdding(false); setSecret(""); setRefreshToken(""); } }} width="min(760px, 94vw)">
            <p className="hint">{uiText("Choose the credential authentication type. The Vault name does not restrict credential types.")}</p>
            <div className="row" style={{ alignItems: "stretch" }}>
              {allowedTypes.map((option) => (
                <Button
                  key={option.type}
                  variant={type === option.type ? "primary" : "ghost"}
                  onClick={() => {
                    setType(option.type);
                    setTarget("");
                    setSecret("");
                    setRefreshToken("");
                    setRefreshEnabled(false);
                  }}
                >
                  <span style={{ display: "flex", flexDirection: "column", alignItems: "flex-start" }}><strong>{option.label}</strong><small>{option.consumer}</small></span>
                </Button>
              ))}
            </div>
            <TextField label={uiText("Credential name")} value={displayName} onChange={(event) => setDisplayName(event.target.value)} placeholder={(type === "environment_variable" ? uiText("GitHub · build token") : uiText("Docs MCP · production"))} />
            <TextField
              label={(type === "environment_variable" ? uiText("Environment variable") : uiText("MCP server URL"))}
              mono
              value={target}
              onChange={(event) => setTarget(event.target.value)}
              placeholder={(type === "environment_variable" ? uiText("GITHUB_TOKEN") : "https://mcp.example.com/mcp")}
            />
            <SecretField key={type} label={(type === "mcp_oauth" ? uiText("Access token (write-only)") : uiText("Secret (write-only)"))} hasStored={false} onChange={(intent) => setSecret(intent.value ?? "")} />
            {type === "environment_variable" && <TextField label={uiText("Allowed hosts")} mono value={allowedHosts} onChange={(event) => setAllowedHosts(event.target.value)} placeholder={uiText("api.github.com, github.com")} />}
            {type === "mcp_oauth" && <details open={refreshEnabled}><summary><label className="row" onClick={(event) => event.stopPropagation()}><input type="checkbox" checked={refreshEnabled} onChange={(event) => { setRefreshEnabled(event.target.checked); setRefreshToken(""); }} />{uiText("Refresh this token automatically")}</label></summary>{refreshEnabled && <div className="stack" style={{ marginTop: 10 }}><div className="grid-2"><TextField label={uiText("Client id")} mono value={clientId} onChange={(event) => setClientId(event.target.value)} /><SecretField label={uiText("Refresh token")} hasStored={false} onChange={(intent) => setRefreshToken(intent.value ?? "")} /></div><TextField label={uiText("Token endpoint")} mono value={tokenEndpoint} onChange={(event) => setTokenEndpoint(event.target.value)} placeholder="https://provider.example.com/oauth/token" /></div>}</details>}
            {type === "mcp_oauth" && <TextField label={uiText("Expires at · optional")} mono value={expiresAt} onChange={(event) => setExpiresAt(event.target.value)} placeholder={uiText("2026-12-31T00:00:00Z")} />}
            <InlineNotice tone="info" icon={<Info />}><span>{uiText("Runtime secrets stores integration and execution credentials. Add model provider keys under Models.")}</span></InlineNotice>
            {create.error instanceof Error && <ApiProblemNotice error={create.error} />}
            <div className="row" style={{ justifyContent: "flex-end" }}>
              <Button
                variant="primary"
                disabled={create.isPending || !target.trim() || !secret || (type === "mcp_oauth" && refreshEnabled && (!clientId.trim() || !refreshToken || !tokenEndpoint.trim()))}
                onClick={() => {
                  if (type === "environment_variable") {
                    const hosts = allowedHosts.split(",").map((host) => host.trim()).filter(Boolean);
                    create.mutate({ display_name: displayName || undefined, auth: { type, secret_name: target, secret_value: secret, networking: hosts.length ? { type: "limited", allowed_hosts: hosts } : { type: "unrestricted" } } });
                  } else if (type === "static_bearer") {
                    create.mutate({ display_name: displayName || undefined, auth: { type, mcp_server_url: target, token: secret } });
                  } else {
                    create.mutate({ display_name: displayName || undefined, auth: { type, mcp_server_url: target, access_token: secret, expires_at: expiresAt || undefined, ...(refreshEnabled ? { refresh: { client_id: clientId, refresh_token: refreshToken, token_endpoint: tokenEndpoint, token_endpoint_auth: { type: "none" } } } : {}) } });
                  }
                }}
              >
                {(create.isPending ? uiText("Saving…") : uiText("Save"))}
              </Button>
            </div>
        </Modal>
      )}
    </Card>
  );
}

export default function VaultsSurface() {
  return <VaultsWorkspace key={ws("/v1/vaults")} />;
}

function VaultsWorkspace() {
  useTranslationUpdates();
  const app = useApp();
  const workspace = app.workspaceId;
  const qc = useQueryClient();
  const [vaultName, setVaultName] = useState("runtime");
  const [grouping, setGrouping] = useState<"vault" | "service">("vault");
  const [focusedVault, setFocusedVault] = useState<string>();
  const vaults = useQuery({
    queryKey: ["vaults", workspace],
    queryFn: () => api.get<Page<Vault>>(ws("/v1/vaults")),
    refetchInterval: 30_000,
  });
  const create = useMutation({
    mutationFn: () => api.post<Vault>(ws("/v1/vaults"), { display_name: vaultName.trim() || "default" }),
    onSuccess: () => void qc.invalidateQueries({ queryKey: ["vaults", workspace] }),
  });
  const rows = (vaults.data?.data ?? []).filter((v) => !v.archived_at);
  return (
    <>
      <div className="row" style={{ justifyContent: "space-between", alignItems: "flex-end" }}>
        <span className="mut" style={{ flex: 1, marginInlineEnd: 10 }}>
          {uiText("Vaults group credentials; their resource type stays vault. Each credential declares its own authentication type and target.")}
        </span>
        <form className="row" style={{ alignItems: "flex-end" }} onSubmit={(event) => { event.preventDefault(); create.mutate(); }}>
          <div className="ui-field">
            <label htmlFor="new-vault-name">{uiText("Vault name")}</label>
            <input
              id="new-vault-name"
              className="ui-input"
              style={{ width: 160 }}
              value={vaultName}
              onChange={(e) => setVaultName(e.target.value)}
              placeholder={uiText("for example, Docs production")}
            />
          </div>
          <Button type="submit" variant="primary" disabled={create.isPending || !vaultName.trim()}>
            <Plus /> {uiText("Create Vault")}
          </Button>
        </form>
      </div>
      {(create.error instanceof Error || vaults.error instanceof Error) && (
        <ApiProblemNotice error={create.error || vaults.error} actions={vaults.error ? <Button onClick={() => void vaults.refetch()}>{uiText("Try again")}</Button> : undefined} />
      )}
      <div className="row" role="group" aria-label={uiText("Credential grouping")}>
        <Button onClick={() => { setGrouping("vault"); setFocusedVault(undefined); }}>{uiText("By Vault")}</Button>
        <Button onClick={() => setGrouping("service")}>{uiText("By MCP service")}</Button>
      </div>
      {(grouping === "service" ? <VaultMcpGroups onOpenVault={(id) => { setFocusedVault(id); setGrouping("vault"); }} /> : rows.filter((v) => !focusedVault || focusedVault === v.id).map((v) => <VaultCard key={v.id} id={v.id} name={v.display_name} />))}
      {!vaults.error && rows.length === 0 && (
        <div className="mut">{(vaults.isLoading ? "…" : uiText("No Vaults yet. Create one for an integration, Sandbox Environment, or shared runtime purpose."))}{!vaults.isLoading && <PageNextStep />}</div>
      )}
    </>
  );
}
