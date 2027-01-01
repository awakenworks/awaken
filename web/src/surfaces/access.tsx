// @formal surface requirement=runtime.permission.authority_never_widens
// @formal reason: Access workflows display and submit authority configuration; the browser is never the
// @formal reason: policy authority.
import { textForLocale } from "../i18n";
import ApiProblemNotice from "../components/app/ApiProblemNotice";
import { text as uiText, useTranslationUpdates } from "../i18n";
import { ArrowRight, KeyRound, LockKeyhole, X } from "@awaken/ui/icons";
import { Button, Card, CopyButton, InlineNotice } from "@awaken/ui/core";
// Workspace · Access: embedded-IAM token management. The mint response is the
// ONLY time the cleartext is visible — surfaced once with a copy affordance.

import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { useState } from "react";
import { Link, useParams, useSearchParams } from "react-router";
import { api, ApiClientError, isAbsent, workspaceFields, workspaceQuery, ws } from "../lib/api/client";
import type { IamTokenMintResponse, IamTokenView } from "../lib/api/types";
import { useApp, type Locale } from "../lib/app-state";
import { protocolHelpPath } from "../lib/navigation/paths";
import { agentVersionFromQuery } from "../lib/agent-versions";
import { entityDisplayName, identifierLabel } from "../lib/presentation";
import GatedPage from "../components/app/GatedPage";
import { Pill, TechnicalId, TextField, SelectField, useConfirm, useToast } from "../components/ui";

function roleLabel(role: string | undefined) {
  switch (role) {
    case "workspace_restricted_developer": return uiText("Read-only developer");
    case "workspace_admin": return uiText("Workspace administrator");
    case "admin": return uiText("Administrator");
    default: return role ?? uiText("Unknown role");
  }
}

export function serviceKeyRoleGuidance(role: string, locale: Locale) {
  switch (role) {
    case "workspace_restricted_developer":
      return textForLocale(locale, "Can inspect the Workspace, but cannot create Sessions through the SDK.");
    case "workspace_admin":
      return textForLocale(locale, "Can create Sessions and change Workspace configuration; the SDK quickstart currently requires this role.");
    case "admin":
      return textForLocale(locale, "Full administration in this Workspace; this role alone does not grant cross-Workspace or organization-level access.");
    default:
      return textForLocale(locale, "Choose the least-privileged role that can complete the service's work.");
  }
}

export function mintedServiceKey(response: IamTokenMintResponse) {
  const secret = response.token;
  const id = response.api_token?.id;
  if (typeof secret !== "string" || !secret.trim() || typeof id !== "string" || !id.trim()) {
    throw new Error("The server did not return a one-time service API key with its exact identity.");
  }
  return { id, secret };
}

export function serviceKeyCreationUnconfirmed(cause: unknown): boolean {
  return !(cause instanceof ApiClientError && [400, 401, 403, 404, 409, 422].includes(cause.status));
}

// A bounded UI observation, not token expiry or a server-side rollback claim.
const KEY_REQUEST_TIMEOUT_MS = 15_000;

export default function AccessSurface() {
  useTranslationUpdates();
  const app = useApp();
  const workspace = app.workspaceId;
  const { ws: wsId = "default" } = useParams();
  const [query] = useSearchParams();
  const guide = protocolHelpPath(wsId, ["managed", "ai-sdk", "ag-ui", "a2a"].includes(query.get("protocol") ?? "") ? query.get("protocol")! : "managed", {
    agentId: query.get("agent"), environmentId: query.get("environment"), agentVersion: agentVersionFromQuery(query.get("version")),
  });
  const qc = useQueryClient();
  const confirm = useConfirm();
  const toast = useToast();
  const tokens = useQuery({
    queryKey: ["iam-tokens", workspace],
    queryFn: () => api.get<IamTokenView[]>(ws(workspaceQuery("/v1/config/iam/tokens", workspace)), AbortSignal.timeout(KEY_REQUEST_TIMEOUT_MS)),
    retry: false,
  });
  const [form, setForm] = useState({
    principalId: "",
    role: "workspace_restricted_developer",
    expiresAt: "",
  });
  const [minted, setMinted] = useState<{ id: string; secret: string } | null>(null);
  const [creationUnknown, setCreationUnknown] = useState(false);
  const mint = useMutation({
    mutationFn: async () => {
      const response = await api.post<IamTokenMintResponse>(ws("/v1/config/iam/tokens"), {
        ...workspaceFields(workspace),
        ...(form.principalId.trim() ? { principal_id: form.principalId.trim() } : {}),
        role: form.role,
        ...(form.expiresAt ? { expires_at: form.expiresAt } : {}),
      }, undefined, AbortSignal.timeout(KEY_REQUEST_TIMEOUT_MS));
      return mintedServiceKey(response);
    },
    onSuccess: (r) => {
      setMinted(r);
      setCreationUnknown(false);
      void qc.invalidateQueries({ queryKey: ["iam-tokens", workspace] });
    },
    onError: (cause) => setCreationUnknown(serviceKeyCreationUnconfirmed(cause)),
  });
  const revoke = useMutation({
    mutationFn: (id: string) => api.del(ws(`/v1/config/iam/tokens/${encodeURIComponent(id)}`), AbortSignal.timeout(KEY_REQUEST_TIMEOUT_MS)),
    onSuccess: (_, id) => {
      setMinted((current) => current?.id === id ? null : current);
      void qc.invalidateQueries({ queryKey: ["iam-tokens", workspace] });
      toast.ok(uiText("Token revoked."));
    },
    onError: (cause) => toast.err(cause instanceof Error ? cause : String(cause)),
  });
  const revokeToken = async (id: string) => {
    const approved = await confirm({
      title: uiText("Revoke this token?"),
      body: uiText("Clients using it will lose access immediately. This cannot be undone."),
      confirmLabel: uiText("Revoke"),
      danger: true,
    });
    if (approved) revoke.mutate(id);
  };

  const reviewUnconfirmedCreation = async () => {
    const read = await tokens.refetch();
    if (read.isError) return;
    if (await confirm({
      title: uiText("Start a new key request?"),
      body: uiText("The earlier request may have created a key whose secret was not received. Review the keys and revoke unwanted ones. A new request creates another key, not a retry."),
      confirmLabel: uiText("Start a new request"),
    })) { setCreationUnknown(false); mint.reset(); }
  };

  if (tokens.isError && isAbsent(tokens.error)) {
    return (
      <GatedPage
        endpoint="/v1/config/iam/tokens (identity_mode=self-managed)"
        note={uiText("start all-in-one with self-managed identity to manage service API keys")}
      />
    );
  }
  return (
    <>
      <Button variant="ghost" disabled={tokens.isFetching} onClick={() => void tokens.refetch()}>{uiText("Refresh keys")}</Button>
      {creationUnknown ? <InlineNotice tone="warning" actions={<Button disabled={tokens.isFetching} onClick={() => void reviewUnconfirmedCreation()}>{uiText("Review keys before continuing")}</Button>}>
        {uiText("Key creation was not confirmed. Do not repeat it automatically; the full secret cannot be recovered from the key list.")}
      </InlineNotice> : null}
      {minted && (
        <InlineNotice
          tone="warning"
          icon={<KeyRound />}
          actions={
            <>
              <CopyButton value={minted.secret} label={uiText("Copy")} copiedLabel={uiText("Copied")} />
              <Link className="protocol-help-link" to={guide}>
                {uiText("Open SDK setup")} <ArrowRight />
              </Link>
              <Button variant="ghost" aria-label={uiText("Dismiss secret")} onClick={() => setMinted(null)}>
                <X />
              </Button>
            </>
          }
        >
          <span style={{ flex: 1 }}>
            {uiText("Cleartext shown ONCE — copy it now: ")}
            <code>{minted.secret}</code>
          </span>
        </InlineNotice>
      )}
      <InlineNotice tone="info" icon={<LockKeyhole />}>
        <span>{uiText("Create long-lived, workspace-scoped service API keys here for trusted backends. Browser/mobile clients use short-lived application access tokens described under Developer integrations.")}</span>
      </InlineNotice>
      <Card className="access-onboarding">
        <h2>{uiText("Connect a trusted backend")}</h2>
        <ol className="protocol-endpoints">
          <li>{uiText("Create a dedicated service principal. For the Managed Agents SDK quickstart, choose Workspace administrator so the client can create a Session.")}</li>
          <li>{uiText("Set an expiry, create the key, and copy the secret shown once.")}</li>
          <li>{uiText("Open the Managed Agents guide, run its SDK example from a trusted backend, then confirm the same Session in Console.")}</li>
        </ol>
        <p className="hint">
          {uiText("Application access tokens are for browser and mobile protocols. They do not replace this service key for a trusted Managed Agents backend.")}
        </p>
        <Link className="protocol-help-link" to={guide}>
          {uiText("Open Managed Agents SDK setup")} <ArrowRight />
        </Link>
      </Card>
      <Card className="responsive-table-card" style={{ padding: 0 }}>
        <table className="ui-data-grid__table">
          <thead>
            <tr>
              <th>{uiText("Service principal")}</th>
              <th>{uiText("Role")}</th>
              <th>{uiText("Lifecycle")}</th>
              <th />
            </tr>
          </thead>
          <tbody>
            {(tokens.data ?? []).map((t) => (
              <tr key={t.id}>
                <td data-label={uiText("Service principal")}>
                  <strong>{entityDisplayName(t.principal_id ? identifierLabel(t.principal_id) : "", uiText("Service account"))}</strong>
                  <TechnicalId value={`${t.principal_id ?? "unknown-principal"} · ${t.id}`} />
                </td>
                <td data-label={uiText("Role")}>
                  <Pill tone="neutral">{roleLabel(t.role)}</Pill>
                </td>
                <td data-label={uiText("Lifecycle")}>{(t.revoked_at ? <Pill tone="neutral">{uiText("revoked")}</Pill> : <span className="mut">{(t.expires_at ? uiText("{value0} {value1}", { values: { value0: uiText("expires"), value1: t.expires_at } }) : uiText("no expiry"))}</span>)}</td>
                <td className="responsive-table-actions" style={{ textAlign: "end" }}>
                  <Button variant="danger" style={{ height: 26 }} disabled={!!t.revoked_at || (revoke.isPending && revoke.variables === t.id)} onClick={() => void revokeToken(t.id)}>
                    {(t.revoked_at ? uiText("Revoked") : (revoke.isPending && revoke.variables === t.id ? uiText("Revoking…") : uiText("Revoke")))}
                  </Button>
                </td>
              </tr>
            ))}
          </tbody>
        </table>
      </Card>
      {tokens.error instanceof Error && <ApiProblemNotice error={tokens.error} />}
      <Card id="create-service-key">
        <h2>{uiText("Create service API key")}</h2>
        <div className="row">
          <TextField disabled={mint.isPending || creationUnknown} label={uiText("Service principal")} value={form.principalId} onChange={(e) => setForm({ ...form, principalId: e.target.value })} placeholder={uiText("Automatically assigned")} />
          <SelectField disabled={mint.isPending || creationUnknown} label={uiText("Role")} value={form.role} onChange={(e) => setForm({ ...form, role: e.target.value })}>
            <option value="workspace_restricted_developer">{uiText("Read-only developer")}</option>
            <option value="workspace_admin">{uiText("Workspace administrator")}</option>
            <option value="admin">{uiText("Administrator")}</option>
          </SelectField>
          <TextField disabled={mint.isPending || creationUnknown} label={uiText("Expires at · optional")} mono value={form.expiresAt} onChange={(e) => setForm({ ...form, expiresAt: e.target.value })} placeholder={uiText("2027-01-01T00:00:00Z")} />
          <Button variant="primary" style={{ alignSelf: "flex-end" }} disabled={mint.isPending || creationUnknown || minted !== null} onClick={() => {
            if (!mint.isPending && !creationUnknown && !minted) mint.mutate();
          }}>
            {uiText("Create key")}
          </Button>
        </div>
        {minted ? <p className="hint">{uiText("Copy or hide the current key before creating another.")}</p> : null}
        <p className="hint">{serviceKeyRoleGuidance(form.role, app.locale)}</p>
        <p className="hint">{uiText("Leave the principal blank for a dedicated identity. Selecting a principal requires organization-level credential management permission.")}</p>
        {mint.error instanceof Error && <ApiProblemNotice error={mint.error} />}
        <p className="mut" style={{ marginBottom: 0 }}>
          {uiText("Use read-only developer for inspection. The current self-managed policy uses Workspace administrator for clients that create Sessions; keep the principal dedicated, set an expiry, and revoke it when no longer needed.")}
        </p>
      </Card>
    </>
  );
}
