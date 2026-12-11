// @formal surface requirement=credential.lifecycle.credential_lifecycle
// @formal reason: Credential creation and lifecycle requests cross provider, storage, and human
// @formal reason: boundaries.
import CredentialRotationDialog from "../components/agent/CredentialRotationDialog";
import { textForLocale } from "../i18n";
import ApiProblemNotice from "../components/app/ApiProblemNotice";
import { text as uiText, useTranslationUpdates } from "../i18n";
import { Plus } from "@awaken/ui/icons";
import { Skeleton, Button, Card } from "@awaken/ui";

// Workspace credential sources: one secret-in / secret-free-out materialization
// surface shared by model providers, MCP servers, and A2A remotes. Consumers bind
// the source by id; none of them owns OAuth refresh behavior.

import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { useState } from "react";
import { Navigate, useNavigate } from "react-router";
import { api, workspaceFields, workspaceQuery, ws } from "../lib/api/client";
import type {
  CredentialSource,
  CredentialValidation,
  ProviderCatalog,
} from "../lib/api/types";
import { useApp, type Locale } from "../lib/app-state";
import { useConfigCapabilities } from "../lib/useConfigCapabilities";
import { Modal, Pill, SecretField, TechnicalId, useConfirm, useToast } from "../components/ui";
import { credentialKindLabel, statusLabel } from "../lib/presentation";

const CLAUDE_CODE_SETUP_TOKEN_ENV = "CLAUDE_CODE_OAUTH_TOKEN";

const PROVIDER_NAMES: Record<string, string> = {
  anthropic: "Anthropic",
  deepseek: "DeepSeek",
  google_ai_studio: "Google AI Studio",
  openai: "OpenAI",
  openrouter: "OpenRouter",
  vertex_ai: "Vertex AI",
};

export function credentialSourceDisplayName(source: CredentialSource, locale: Locale): string {
  if (source.provider_id) {
    const provider = PROVIDER_NAMES[source.provider_id]
      ?? source.provider_id.replaceAll("_", " ").replace(/^./, (first) => first.toUpperCase());
    return textForLocale(locale, "{value0} model credential", { values: { value0: provider } });
  }
  if (source.env_key) return textForLocale(locale, "{value0} runtime credential", { values: { value0: source.env_key } });
  if (source.protocol_endpoint_id) return textForLocale(locale, "{value0} protocol credential", { values: { value0: source.protocol_endpoint_id } });
  return textForLocale(locale, "Worker-provided credential");
}

function SourceRow({ source, probeModel, onRotate }: { source: CredentialSource; probeModel?: string; onRotate: () => void }) {
  useTranslationUpdates();
  const app = useApp();
  const qc = useQueryClient();
  const confirm = useConfirm();
  const toast = useToast();
  const validate = useMutation({
    mutationFn: () => {
      if (!probeModel) throw new Error("No compatible active model is available");
      return api.post<CredentialValidation>(ws(`/v1/config/credentials/${source.id}/validate`), {
        workspace_id: source.workspace_id,
        model_id: probeModel,
      });
    },
  });
  const archive = useMutation({
    mutationFn: () => api.post(ws(`/v1/config/credentials/${source.id}/archive`), {
      expected_version: source.version,
    }),
    onSuccess: () => {
      for (const queryKey of ["credentials", "provider-connections", "executable-models"]) {
        void qc.invalidateQueries({ queryKey: [queryKey] });
      }
      toast.ok(uiText("Credential archived."));
    },
    onError: (cause) => toast.err(cause instanceof Error ? cause : String(cause)),
  });
  const archiveSource = async () => {
    const approved = await confirm({
      title: uiText("Archive this credential?"),
      body: uiText("New runs can no longer materialize it. The secret is not shown or copied."),
      confirmLabel: uiText("Archive"),
    });
    if (approved) archive.mutate();
  };
  const statusTone = source.status === "active" ? "ok" : "neutral";
  const isClaudeSetupToken = source.env_key === CLAUDE_CODE_SETUP_TOKEN_ENV;
  return (
    <tr>
      <td data-label={uiText("Credential")}>
        <strong>{credentialSourceDisplayName(source, app.locale)}</strong>
        <TechnicalId value={source.id} />
      </td>
      <td data-label={uiText("Kind")}>
        <Pill tone="neutral">{credentialKindLabel(source.kind, app.locale)}</Pill>
      </td>
      <td data-label={uiText("Provider / environment")}>{source.provider_id ?? source.env_key ?? "—"}</td>
      <td data-label={uiText("Status")}>
        <Pill tone={statusTone}>{statusLabel(source.status, app.locale)}</Pill>
      </td>
      <td data-label={uiText("Last probe")}>
        {validate.data && (
          <Pill
            tone={validate.data.status === "valid" ? "ok" : validate.data.status === "invalid" ? "danger" : "neutral"}
          >
            {statusLabel(validate.data.status, app.locale)} · {validate.data.adapter_kind}
          </Pill>
        )}
        {validate.error instanceof Error && <ApiProblemNotice error={validate.error} />}
      </td>
      <td className="responsive-table-actions" style={{ textAlign: "right", whiteSpace: "nowrap" }}>
        <Button
          variant="ghost"
          style={{ height: 26 }}
          disabled={
            validate.isPending || source.kind === "worker_local" || isClaudeSetupToken || !probeModel
          }
          onClick={() => validate.mutate()}
          title={
            (probeModel ? uiText("Validate with {value0}", { values: { value0: probeModel } }) : uiText("Connect a compatible model first"))
          }
        >
          {(source.kind === "worker_local" ? uiText("Worker-reported") : (isClaudeSetupToken ? uiText("Checked at ACP launch") : uiText("Validate")))}
        </Button>{" "}
        {source.kind === "vault" && (!source.descriptor || source.descriptor.material.kind === "secret") && <Button variant="ghost" disabled={source.status !== "active" || archive.isPending} onClick={onRotate}>{uiText("Update key")}</Button>}{" "}
        <Button
          variant="ghost"
          style={{ height: 26 }}
          disabled={archive.isPending || source.status !== "active"}
          onClick={() => void archiveSource()}
        >
          {(archive.isPending ? uiText("Archiving…") : uiText("Archive"))}
        </Button>
      </td>
    </tr>
  );
}

/** Model credential sources. The standalone route now redirects to Models &
 * credentials, which embeds this list under Advanced. */
export default function CredentialsSurface({ embedded = false, onCommandLocked = () => {} }: { embedded?: boolean; onCommandLocked?: (locked: boolean) => void }) {
  useTranslationUpdates();
  const app = useApp();
  const workspace = app.workspaceId;
  const navigate = useNavigate();
  const qc = useQueryClient();
  const capabilities = useConfigCapabilities();
  const byokEnabled = capabilities.data?.models.byok_enabled === true;
  const [rotating, setRotating] = useState<CredentialSource>();
  const [addingSetupToken, setAddingSetupToken] = useState(false);
  const [setupToken, setSetupToken] = useState("");
  const sources = useQuery({
    queryKey: ["credentials", workspace],
    queryFn: () => api.get<CredentialSource[]>(ws(workspaceQuery("/v1/config/credentials", workspace))),
    enabled: byokEnabled,
  });
  const catalog = useQuery({
    queryKey: ["catalog", workspace],
    queryFn: () => api.get<ProviderCatalog>(ws("/v1/config/catalog")),
    enabled: byokEnabled,
  });
  const addSetupToken = useMutation({
    mutationFn: () =>
      api.post<CredentialSource>(ws("/v1/config/credentials"), {
        ...workspaceFields(workspace),
        kind: "vault",
        provider_id: "anthropic",
        env_key: CLAUDE_CODE_SETUP_TOKEN_ENV,
        secret: setupToken,
      }),
    onSuccess: () => {
      setSetupToken("");
      setAddingSetupToken(false);
      for (const queryKey of ["credentials", "provider-connections", "executable-models"]) {
        void qc.invalidateQueries({ queryKey: [queryKey, workspace] });
      }
    },
  });
  if (capabilities.isLoading) return <Skeleton height={80} />;
  if (!byokEnabled) return <Navigate replace to={`/w/${workspace}/models`} />;
  return (
    <>
      <div className="row" style={{ justifyContent: "space-between" }}>
        <span className="mut">
          {uiText("Secrets are never shown again after they are saved. This table exposes only status and last verification.")}
        </span>
        <span className="row">
          <Button variant="ghost" onClick={() => setAddingSetupToken(true)}>
            <Plus /> {uiText("Claude Code setup token")}
          </Button>
          {!embedded && <Button variant="primary" onClick={() => navigate(`/w/${workspace}/models`)}>
            <Plus /> {uiText("Connect model provider")}
          </Button>}
        </span>
      </div>
      <Card className="responsive-table-card" style={{ padding: 0 }}>
        <table className="ui-data-grid__table">
          <thead>
            <tr>
              <th>{uiText("Credential")}</th>
              <th>{uiText("Kind")}</th>
              <th>{uiText("Provider / environment")}</th>
              <th>{uiText("Status")}</th>
              <th>{uiText("Last probe")}</th>
              <th />
            </tr>
          </thead>
          <tbody>
            {(sources.data ?? []).map((s) => (
              <SourceRow
                key={s.id}
                source={s}
                onRotate={() => setRotating(s)}
                probeModel={(catalog.data?.offerings ?? []).find(
                  (offering) =>
                    (offering.status ?? "active") === "active" &&
                    (s.provider_id == null || offering.provider_id === s.provider_id),
                )?.model_id}
              />
            ))}
            {!sources.error && !sources.isPending && (sources.data ?? []).length === 0 && (
              <tr>
                <td colSpan={6} className="mut">
                  {uiText("No credential sources in this workspace yet.")}
                </td>
              </tr>
            )}
          </tbody>
        </table>
      </Card>
      {sources.error instanceof Error && <ApiProblemNotice intent="read" error={sources.error} actions={<Button onClick={() => void sources.refetch()}>{uiText("Try again")}</Button>} />}

      {rotating ? <CredentialRotationDialog key={rotating.id} source={rotating} onClose={() => setRotating(undefined)} onCommandLocked={onCommandLocked} onSaved={() => {
        for (const queryKey of ["credentials", "provider-connections", "executable-models"]) void qc.invalidateQueries({ queryKey: [queryKey, workspace] });
      }} /> : null}
      {addingSetupToken && (
        <Modal
          title={uiText("Add Claude Code setup token")}
          onClose={() => setAddingSetupToken(false)}
        >
          <p className="hint">
            {uiText("Run `claude setup-token` on a trusted machine, then paste the resulting long-lived token once. It is sealed in the Vault and is available only to managed acp:claude launches as CLAUDE_CODE_OAUTH_TOKEN.")}
          </p>
          <SecretField
            label={uiText("Setup token (write-only)")}
            hasStored={false}
            onChange={(intent) => setSetupToken(intent.value ?? "")}
          />
          {addSetupToken.error instanceof Error && (
            <ApiProblemNotice error={addSetupToken.error} />
          )}
          <div className="row" style={{ justifyContent: "flex-end" }}>
            <Button
              variant="primary"
              disabled={!setupToken || addSetupToken.isPending}
              onClick={() => addSetupToken.mutate()}
            >
              {(addSetupToken.isPending ? uiText("Saving…") : uiText("Save setup token"))}
            </Button>
          </div>
        </Modal>
      )}
    </>
  );
}
