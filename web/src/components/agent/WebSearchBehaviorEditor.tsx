// @formal surface requirement=runtime.federated_tools.perception_not_authority
// @formal reason: Web-search discovery/configuration is perception-only authoring, not execution authority
// @formal reason: proof.
import { useLayoutEffect, useRef, useState } from "react";
import { text as uiText, useTranslationUpdates, RichText as UiText } from "../../i18n";
import { Box, ExternalLink, TriangleAlert } from "@awaken/ui/icons";
import { InlineNotice, Button as SharedButton } from "@awaken/ui";
import type { CredentialSource } from "../../lib/api/types";
import { SchemaForm, SelectField, type JsonSchema } from "../ui";

export interface WebSearchProviderOption {
  id: string;
  label: string;
  requiresCredential: boolean;
  optionsSchema: JsonSchema;
  realization: "host_executed" | "provider_server";
}

/** Provider choices are projected only from the runtime capability schema. */
export function webSearchProviderOptions(schema?: JsonSchema): WebSearchProviderOption[] {
  const branches = Array.isArray(schema?.oneOf) ? schema.oneOf : [];
  return branches.flatMap((raw) => {
    if (!raw || typeof raw !== "object") return [];
    const branch = raw as JsonSchema;
    const provider = branch.properties?.provider_id;
    const id = typeof provider?.const === "string" ? provider.const : "";
    if (!id) return [];
    return [{
      id,
      label: branch.title ?? (typeof provider?.title === "string" ? provider.title : id),
      requiresCredential: branch.required?.includes("credential") ?? false,
      optionsSchema: branch.properties?.options ?? { type: "object" },
      realization: branch["x-awaken-realization"] === "provider_server" ? "provider_server" : "host_executed",
    }];
  });
}

export function defaultWebSearchConfig(schema?: JsonSchema): Record<string, unknown> {
  const provider = webSearchProviderOptions(schema)[0];
  return provider ? { provider_id: provider.id, options: {} } : {};
}

export default function WebSearchBehaviorEditor({
  toolId = "web_search",
  schema,
  value,
  credentials,
  onChange,
  onValidityChange,
}: {
  toolId?: "web_search" | "web_fetch";
  schema: JsonSchema;
  value: Record<string, unknown>;
  credentials: CredentialSource[];
  onChange: (next: unknown) => void;
  onValidityChange?: (valid: boolean) => void;
}) {
  useTranslationUpdates();
  const [inputValidity, setInputValidity] = useState<Record<string, boolean>>({});
  const inputsValid = Object.values(inputValidity).every(Boolean);
  const reported = useRef<boolean | undefined>(undefined);
  useLayoutEffect(() => {
    if (reported.current === inputsValid) return;
    reported.current = inputsValid; onValidityChange?.(inputsValid);
  }, [inputsValid, onValidityChange]);
  const recordValidity = (key: string, valid: boolean) => setInputValidity((current) => current[key] === valid ? current : { ...current, [key]: valid });
  const providers = webSearchProviderOptions(schema);
  const selected = providers.find((provider) => provider.id === value.provider_id) ?? providers[0];
  if (!selected) {
    return <span className="err">{uiText("No WebSearch providers are installed.")}</span>;
  }
  const eligibleFor = (providerId: string) => credentials.filter((credential) =>
    credential.status === "active"
      && credential.version > 0
      && (!credential.provider_id || credential.provider_id === providerId));
  const eligible = eligibleFor(selected.id);
  const credential = value.credential && typeof value.credential === "object"
    ? value.credential as { id?: string; revision?: number }
    : undefined;
  const fallbacks = Array.isArray(value.fallbacks)
    ? value.fallbacks.filter((target): target is Record<string, unknown> => !!target && typeof target === "object")
    : [];
  const updateFallback = (index: number, next: Record<string, unknown> | null) => {
    const updated = [...fallbacks];
    if (next) updated[index] = next;
    else updated.splice(index, 1);
    onChange({ ...value, fallbacks: updated });
  };
  const providerLabel = toolId === "web_search"
    ? uiText("Search provider / account")
    : uiText("Fetch provider / account");

  return (
    <div className="schema-form">
      <SelectField
        label={providerLabel}
        value={selected.id}
        onChange={(event) => { setInputValidity({}); onChange({ provider_id: event.target.value, options: {}, fallbacks: [] }); }}
      >
        {providers.map((provider) => <option key={provider.id} value={provider.id}>{provider.label}</option>)}
      </SelectField>
      <div className={`web-execution-owner ${selected.realization === "provider_server" ? "is-provider" : "is-awaken"}`} role="status">
        <span className="web-execution-owner__icon" aria-hidden="true">{(selected.realization === "provider_server" ? <ExternalLink /> : <Box />)}</span>
        <span>
          <strong>{(selected.realization === "provider_server" ? uiText("Executed by the model provider") : uiText("Executed and governed by Awaken"))}</strong>
          <span>{(selected.realization === "provider_server" ? uiText("Uses the selected model route and account. No separate Web credential or fallback is stored here, and Awaken cannot pause each remote call for approval.") : uiText("Uses an exact Vault credential revision. Awaken applies tool permissions, audit events, and pre-dispatch fallback."))}</span>
        </span>
      </div>
      {selected.requiresCredential && eligible.length === 0 && (
        <InlineNotice tone="warning" icon={<TriangleAlert />} role="alert">
          <span>{uiText("No active credential is available for {value0}. Add and verify one under Runtime secrets before publishing.", { values: { value0: selected.label } })}</span>
        </InlineNotice>
      )}
      {selected.requiresCredential && (
        <SelectField
          label={uiText("Vault credential")}
          value={credential ? `${credential.id}@${credential.revision}` : ""}
          onChange={(event) => {
            const source = eligible.find((candidate) => `${candidate.id}@${candidate.version}` === event.target.value);
            const next = { ...value };
            if (source) next.credential = { id: source.id, revision: source.version };
            else delete next.credential;
            onChange(next);
          }}
        >
          <option value="">{uiText("Select an exact credential revision…")}</option>
          {eligible.map((source) => (
            <option key={`${source.id}@${source.version}`} value={`${source.id}@${source.version}`}><UiText message="{value0} · r{value1}" values={{ value0: source.id, value1: source.version }} /></option>
          ))}
        </SelectField>
      )}
      <SchemaForm key={selected.id} onValidityChange={(valid) => recordValidity("primary", valid)}
        schema={selected.optionsSchema}
        value={value.options ?? {}}
        onChange={(options) => onChange({ ...value, provider_id: selected.id, options })}
      />
      {selected.realization === "host_executed" && (
        <div className="schema-form">
          <div className="behavior-title">{uiText("Fallback accounts")}</div>
          {fallbacks.map((fallback, index) => {
            const fallbackProvider = providers.find((provider) => provider.id === fallback.provider_id && provider.realization === "host_executed")
              ?? providers.find((provider) => provider.realization === "host_executed");
            if (!fallbackProvider) return null;
            const fallbackCredential = fallback.credential && typeof fallback.credential === "object"
              ? fallback.credential as { id?: string; revision?: number }
              : undefined;
            const fallbackEligible = eligibleFor(fallbackProvider.id);
            return (
              <div key={index} className="ui-card" style={{ padding: 10 }}>
                <SelectField
                  label={uiText("Fallback {value0}", { values: { value0: index + 1 } })}
                  value={fallbackProvider.id}
                  onChange={(event) => updateFallback(index, { provider_id: event.target.value, options: {} })}
                >
                  {providers.filter((provider) => provider.realization === "host_executed").map((provider) => (
                    <option key={provider.id} value={provider.id}>{provider.label}</option>
                  ))}
                </SelectField>
                {fallbackProvider.requiresCredential && (
                  <SelectField
                    label={uiText("Exact account credential")}
                    value={fallbackCredential ? `${fallbackCredential.id}@${fallbackCredential.revision}` : ""}
                    onChange={(event) => {
                      const source = fallbackEligible.find((candidate) => `${candidate.id}@${candidate.version}` === event.target.value);
                      const next: Record<string, unknown> = { ...fallback, provider_id: fallbackProvider.id };
                      if (source) next.credential = { id: source.id, revision: source.version };
                      else delete next.credential;
                      updateFallback(index, next);
                    }}
                  >
                    <option value="">{uiText("Select…")}</option>
                    {fallbackEligible.map((source) => <option key={`${source.id}@${source.version}`} value={`${source.id}@${source.version}`}><UiText message="{value0} · r{value1}" values={{ value0: source.id, value1: source.version }} /></option>)}
                  </SelectField>
                )}
                <SchemaForm key={fallbackProvider.id} onValidityChange={(valid) => recordValidity(`fallback-${index}`, valid)} schema={fallbackProvider.optionsSchema} value={fallback.options ?? {}} onChange={(options) => updateFallback(index, { ...fallback, provider_id: fallbackProvider.id, options })} />
                <SharedButton type="button" className="ui-button" disabled={!inputsValid} onClick={() => updateFallback(index, null)}>{uiText("Remove fallback")}</SharedButton>
              </div>
            );
          })}
          <SharedButton
            type="button"
            className="ui-button"
            onClick={() => {
              const provider = providers.find((candidate) => candidate.realization === "host_executed");
              if (provider) onChange({ ...value, fallbacks: [...fallbacks, { provider_id: provider.id, options: {} }] });
            }}
          >
            {uiText("Add fallback account")}
          </SharedButton>
        </div>
      )}
    </div>
  );
}
