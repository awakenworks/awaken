// @formal surface requirement=credential.lifecycle.credential_lifecycle
// @formal reason: Provider connection authoring coordinates credential lifecycle effects outside formal
// @formal reason: browser proof.
import { text as uiText, textForLocale, useTranslationUpdates, RichText as UiText } from "../i18n";
import ApiProblemNotice from "../components/app/ApiProblemNotice";
import { Check, ExternalLink } from "@awaken/ui/icons";
import { Button, InlineNotice } from "@awaken/ui/core";
import { useMutation, useQueryClient } from "@tanstack/react-query";
import { useEffect, useRef, useState } from "react";
import { SecretField, SelectField, TextField } from "../components/ui";
import { api, ApiClientError, workspaceFields, ws } from "../lib/api/client";
import type {
  CredentialSource,
  ProviderConnectionView,
  ProviderConnectionSummary,
  ProviderDriverDescriptor,
} from "../lib/api/types";
import { useApp, type Locale } from "../lib/app-state";

interface ProviderConnectionPanelProps {
  credentials: CredentialSource[];
  descriptors: ProviderDriverDescriptor[];
  initialProvider?: string;
  onConnected?: (connection: ProviderConnectionView) => void;
  onCommandLocked?: (locked: boolean) => void;
}

interface ProviderDraft {
  provider: string;
  endpointName: string;
  baseUrl: string;
  dialect: string;
}

export function connectionStatusLabel(
  status: ProviderConnectionSummary["status"] | undefined
) {
  switch (status) {
    case "ready": return uiText("Ready");
    case "connected": return uiText("Connected");
    case "stale": return uiText("Needs recheck");
    case "needs_attention": return uiText("Needs attention");
    case "unavailable": return uiText("Unavailable");
    default: return uiText("Not connected");
  }
}

function dialectLabel(dialect: string) {
  switch (dialect) {
    case "anthropic_messages": return uiText("Anthropic Messages");
    case "open_ai_responses": return uiText("OpenAI Responses");
    case "open_ai_chat": return uiText("OpenAI Chat Completions");
    case "gemini": return uiText("Gemini API");
    case "vertex_gemini": return uiText("Vertex AI Gemini");
    default: return dialect;
  }
}

function credentialLabel(credential: CredentialSource) {
  const parts = credential.id.split(":");
  const modelMarker = parts.lastIndexOf("model");
  const storedLabel = modelMarker >= 0 ? parts[modelMarker + 2] : undefined;
  return storedLabel?.replaceAll("-", " ") || credential.env_key || credential.provider_id || credential.id;
}

export function providerModelCountLabel(count: number, locale: Locale): string {
  return textForLocale(locale, count === 1 ? "{value0} model" : "{value0} models", { values: { value0: count } });
}

export function providerDraftDefaults(descriptor: ProviderDriverDescriptor) {
  const endpoint = descriptor.default_endpoints[0];
  return {
    provider: descriptor.provider_kind,
    endpointName: "",
    baseUrl: endpoint?.base_url ?? "",
    dialect: endpoint?.dialect ?? descriptor.supported_dialects[0],
  };
}

// A displayed template is not an operator override. Keep endpoint/discovery
// ownership in Control; submit only a URL that differs from this dialect's default.
export function providerConnectionBaseUrl(
  draft: ProviderDraft,
  descriptor: ProviderDriverDescriptor | undefined,
): string | null {
  const baseUrl = draft.baseUrl.trim();
  if (!baseUrl) return null;
  const endpoint = descriptor?.provider_kind === draft.provider
    ? descriptor.default_endpoints.find((candidate) => candidate.dialect === draft.dialect)
    : undefined;
  return endpoint?.base_url.trim() === baseUrl ? null : baseUrl;
}

export function providerConfigurationDefaults(descriptor: ProviderDriverDescriptor) {
  return Object.fromEntries(
    descriptor.configuration_fields
      .filter((field) => field.kind !== "secret")
      .map((field) => [field.key, field.placeholder ?? ""]),
  );
}

export function credentialReusableForProvider(
  credential: CredentialSource,
  descriptor: ProviderDriverDescriptor | undefined,
): boolean {
  if (!descriptor || credential.status !== "active") return false;
  if (credential.env_key === "CLAUDE_CODE_OAUTH_TOKEN") return false;
  // Untagged Vault entries are Runtime Secrets (environment variables, static
  // bearer tokens, or MCP OAuth material), not model API keys.  Reuse only a
  // credential that was explicitly classified for this provider.
  if (credential.provider_id !== descriptor.provider_kind) return false;
  if (credential.kind === "oauth") return descriptor.auth_methods.includes("oauth");
  return credential.kind === "vault" && descriptor.auth_methods.includes("api_key");
}

export default function ProviderConnectionPanel({
  credentials,
  descriptors,
  initialProvider,
  onConnected,
  onCommandLocked,
}: ProviderConnectionPanelProps) {
  useTranslationUpdates();
  const app = useApp();
  const workspace = app.workspaceId;
  const qc = useQueryClient();
  const [draft, setDraft] = useState<ProviderDraft>({
    provider: initialProvider ?? "",
    endpointName: "",
    baseUrl: "",
    dialect: "anthropic_messages",
  });
  const [apiKey, setApiKey] = useState("");
  const [credentialName, setCredentialName] = useState("");
  const [authMode, setAuthMode] = useState<"api_key" | "oauth" | "existing">(
    "api_key",
  );
  const [configuration, setConfiguration] = useState<Record<string, string>>({});
  const [syncCredential, setSyncCredential] = useState("");
  const [idempotencyKey, setIdempotencyKey] = useState(() => crypto.randomUUID());
  const initialized = useRef(false);
  const selectedDescriptor = descriptors.find(
    (descriptor) => descriptor.provider_kind === draft.provider,
  );

  const selectDescriptor = (descriptor: ProviderDriverDescriptor) => {
    const reusable = credentials.filter((credential) => credentialReusableForProvider(credential, descriptor));
    const existing = reusable.length === 1 ? reusable[0] : undefined;
    const defaults = providerDraftDefaults(descriptor);
    setDraft({
      ...draft,
      ...defaults,
    });
    setConfiguration(providerConfigurationDefaults(descriptor));
    setApiKey("");
    setCredentialName(`${descriptor.display_name} · primary`);
    setAuthMode(reusable.length ? "existing" : descriptor.auth_methods[0] ?? "api_key");
    setSyncCredential(existing?.id ?? "");
  };

  useEffect(() => {
    if (initialized.current || descriptors.length === 0) return;
    initialized.current = true;
    const initial = descriptors.find((descriptor) => descriptor.provider_kind === initialProvider)
      ?? (descriptors.length === 1 ? descriptors[0] : undefined);
    if (initial) selectDescriptor(initial);
  // Initialization follows the first authoritative descriptor snapshot only.
  // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [descriptors, initialProvider]);

  const command = () => ({
    idempotency_key: idempotencyKey,
    ...workspaceFields(workspace),
    provider_id: draft.provider,
    display_name: selectedDescriptor?.display_name ?? draft.provider,
    credential_name: credentialName.trim() || (draft.provider + " primary"),
    dialect: draft.dialect,
    ...(draft.endpointName ? { endpoint_name: draft.endpointName } : {}),
    base_url: providerConnectionBaseUrl(draft, selectedDescriptor),
    configuration,
    timeout_secs: 60,
    ...(authMode === "api_key" ? { secret: apiKey } : {}),
    ...(authMode === "oauth" ? { oauth_helper: "gcloud" } : {}),
    ...(authMode === "existing" && syncCredential ? { credential_source_id: syncCredential } : {}),
  });
  const attempt = useRef<ReturnType<typeof command> | null>(null);
  const connect = useMutation({
    mutationFn: () => {
      attempt.current ??= command();
      return api.post<ProviderConnectionView>(
        ws("/v1/config/provider-connections"),
        attempt.current,
      );
    },
    onError: (error) => {
      if (error instanceof ApiClientError && [400, 401, 403, 404, 409, 422].includes(error.status)) attempt.current = null;
    },
    onSuccess: async (connection) => {
      attempt.current = null;
      setIdempotencyKey(crypto.randomUUID());
      setApiKey("");
      setSyncCredential(connection.credential.id);
      setAuthMode("existing");
      await Promise.all([
        qc.invalidateQueries({ queryKey: ["catalog", workspace] }),
        qc.invalidateQueries({ queryKey: ["credentials", workspace] }),
        qc.invalidateQueries({ queryKey: ["provider-connections", workspace] }),
        qc.invalidateQueries({ queryKey: ["executable-models", workspace] }),
      ]);
      onConnected?.(connection);
    },
  });
  const unconfirmed = connect.isError && attempt.current !== null;
  const locked = connect.isPending || unconfirmed;
  useEffect(() => {
    onCommandLocked?.(locked);
    return () => onCommandLocked?.(false);
  }, [locked, onCommandLocked]);

  const reusableCredentials = credentials.filter((credential) =>
    credentialReusableForProvider(credential, selectedDescriptor),
  );
  const requiredConfigurationMissing = (
    selectedDescriptor?.configuration_fields ?? []
  )
    .filter((field) => field.kind !== "secret" && field.required)
    .some((field) => {
      if (field.key === "base_url") return !draft.baseUrl.trim();
      return !configuration[field.key]?.trim();
    });
  const newAuthenticationReady =
    authMode === "oauth" || (authMode === "api_key" && !!apiKey);
  const connectionReady =
    !!selectedDescriptor &&
    !requiredConfigurationMissing &&
    (authMode === "existing" ? !!syncCredential : newAuthenticationReady);

  const configurationFields = (advanced: boolean) =>
    (selectedDescriptor?.configuration_fields ?? [])
      .filter((field) => field.kind !== "secret" && Boolean(field.advanced) === advanced)
      .map((field) => (
        <TextField key={field.key} label={field.label} mono placeholder={field.placeholder ?? undefined}
          value={field.key === "base_url" ? draft.baseUrl : configuration[field.key] ?? ""}
          onChange={(event) => {
            if (field.key === "base_url") setDraft({ ...draft, baseUrl: event.target.value });
            else setConfiguration({ ...configuration, [field.key]: event.target.value });
          }} />
      ));

  return (
      <div className="model-connection-form">
        <p className="hint">
          {uiText("Choose a provider and authentication method. Verify & import models checks the credential and endpoint before making the models available to Agents.")}
        </p>
        <fieldset disabled={locked} className="model-connection-fields">
        <SelectField label={uiText("Provider")} value={draft.provider} onChange={(event) => {
          const descriptor = descriptors.find((entry) => entry.provider_kind === event.target.value);
          if (descriptor) selectDescriptor(descriptor);
        }}>
          <option value="">{uiText("Choose a provider")}</option>
          {descriptors.map((descriptor) => <option key={descriptor.provider_kind} value={descriptor.provider_kind}>{descriptor.display_name}</option>)}
        </SelectField>
        {selectedDescriptor && <>
          <div className="model-connection-grid">{configurationFields(false)}</div>
          <fieldset className="model-connection-auth">
            <legend>{uiText("Authentication")}</legend>
            <div className="row">
              {(selectedDescriptor?.auth_methods ?? []).map((method) => (
                <Button
                  key={method}
                  variant={authMode === method ? "primary" : "ghost"}
                  aria-pressed={authMode === method}
                  onClick={() => {
                    setAuthMode(method);
                    setSyncCredential("");
                  }}
                >
                  {(method === "oauth" ? uiText("Use gcloud login") : uiText("New API key"))}
                </Button>
              ))}
              {reusableCredentials.length > 0 && <Button
                variant={authMode === "existing" ? "primary" : "ghost"}
                aria-pressed={authMode === "existing"}
                onClick={() => setAuthMode("existing")}
              >
                {uiText("Use existing")}
              </Button>}
            </div>
          </fieldset>
          {authMode === "api_key" && (
            <div className="model-connection-secret">
              <TextField
                label={uiText("Credential name")}
                value={credentialName}
                placeholder={uiText("Provider · purpose")}
                hint={uiText("A label to identify this provider account later.")}
                onChange={(event) => setCredentialName(event.target.value)}
              />
              <p className="hint">{uiText("Create an API key in your provider's console, then paste it here. This is not an Awaken service API key.")}</p>
              <SecretField
                key={draft.provider}
                label={uiText("API key (write-only)")}
                hasStored={false}
                onChange={(intent) => setApiKey(intent.value ?? "")}
              />
              {selectedDescriptor?.documentation_url && (
                <a
                  className="protocol-help-link"
                  href={selectedDescriptor.documentation_url}
                  target="_blank"
                  rel="noreferrer"
                >
                  {uiText("Open {value0} key setup guide", { values: { value0: selectedDescriptor.display_name } })} <ExternalLink />
                </a>
              )}
            </div>
          )}
          {authMode === "oauth" && (
            <p className="hint"><UiText message="gcloud · active account" /></p>
          )}
          {authMode === "existing" && (
            <SelectField
              label={uiText("Existing credential")}
              value={syncCredential}
              onChange={(event) => setSyncCredential(event.target.value)}
            >
              <option value="">{uiText("Choose credential")}</option>
              {reusableCredentials.map((credential) => (
                <option key={credential.id} value={credential.id}>
                  {credentialLabel(credential)} · {credential.provider_id ?? uiText("Shared")}
                </option>
              ))}
            </SelectField>
          )}
        <p className="hint">
          {(selectedDescriptor?.supports_model_discovery ? uiText("Awaken reads the provider's model directory automatically. The connection, write-only credential, and discovered models are saved only after verification succeeds.") : uiText("This provider does not expose automatic model discovery. Verify the connection, then add its supported models manually."))}
        </p>
        <details className="model-connection-advanced">
          <summary className="mut">
            {uiText("Advanced connection settings")}
          </summary>
          <div className="model-connection-grid">
            <TextField
              label={uiText("Endpoint name (optional)")}
              mono
              placeholder={uiText("Only for a second endpoint using this dialect")}
              value={draft.endpointName}
              onChange={(event) =>
                setDraft({ ...draft, endpointName: event.target.value })
              }
            />
            <SelectField
              label={uiText("API format")}
              value={draft.dialect}
              onChange={(event) => {
                const dialect = event.target.value;
                const endpoint = selectedDescriptor?.default_endpoints.find(
                  (candidate) => candidate.dialect === dialect,
                );
                setDraft({ ...draft, dialect, baseUrl: endpoint?.base_url ?? draft.baseUrl });
              }}
            >
              {(selectedDescriptor?.supported_dialects ?? [draft.dialect]).map(
                (dialect) => (
                  <option key={dialect} value={dialect}>
                    {dialectLabel(dialect)}
                  </option>
                ),
              )}
            </SelectField>
            {configurationFields(true)}
          </div>
        </details>
        </>}
        </fieldset>
        <div className="row">
          <Button variant="primary" disabled={connect.isPending || (!unconfirmed && !connectionReady)} onClick={() => connect.mutate()}>
            {connect.isPending ? uiText("Verifying…") : unconfirmed ? uiText("Retry the same request") : uiText("Verify & import models")}
          </Button>
        </div>
        {unconfirmed && <InlineNotice tone="warning">{uiText("The connection result was not confirmed. Keep this request and retry it before changing the configuration.")}</InlineNotice>}
        {connect.data && (
          <InlineNotice tone="info" icon={<Check />} style={{ marginTop: 12 }}>
            <span>
              {uiText("Credential verified and models imported")}{" "}
              · {connect.data.sync.discovered} {uiText("models")}
            </span>
          </InlineNotice>
        )}
        {connect.error instanceof Error && (
          <ApiProblemNotice error={connect.error} />
        )}
      </div>
  );
}
