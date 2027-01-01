// @formal surface requirement=model.routing.exact_binding
// @formal reason: The directory preserves server-owned source coordinates without authoring readiness.
import { Button, InlineNotice } from "@awaken/ui/core";
import { useId, useMemo, useState } from "react";
import { text as uiText, useTranslationUpdates } from "../../i18n";
import type { AgentConfig, ExecutableModelOption, ProviderCatalog } from "../../lib/api/types";
import { executableModelKey, executableModelSelection, modelSourceLabel } from "../../lib/agent-model-selection";
import { Modal, Pill } from "../ui";

export function modelAvailabilityLabel(readiness: ExecutableModelOption["readiness"]): string {
  switch (readiness) {
    case "ready": return uiText("Ready to select");
    case "credential_unavailable": return uiText("Access required");
    case "runtime_unavailable": return uiText("Runtime unavailable");
    case "dialect_unavailable": return uiText("API format unavailable");
    default: return uiText("Offering unavailable");
  }
}

export default function ModelDirectory({ catalog, options, byok, onConnect, onSelect, onTest, onRuntimeSetup, onRefresh }: {
  catalog?: ProviderCatalog;
  options: ExecutableModelOption[];
  byok: boolean;
  onConnect: (provider?: string) => void;
  onSelect: (selection: AgentConfig["model"], option: ExecutableModelOption) => void;
  onTest: (selection: AgentConfig["model"]) => void;
  onRuntimeSetup: () => void;
  onRefresh: () => void;
}) {
  useTranslationUpdates();
  const [detail, setDetail] = useState<string>();
  const [source, setSource] = useState("");
  const sourceId = useId();
  const models = useMemo(() => [...new Set([
    ...Object.keys(catalog?.model_attributes ?? {}),
    ...(catalog?.offerings ?? []).map((offering) => offering.model_id),
    ...options.map((option) => option.model_id),
  ])].sort(), [catalog, options]);
  const optionsByModel = useMemo(() => {
    const map = new Map<string, ExecutableModelOption[]>();
    for (const option of options) {
      const bucket = map.get(option.model_id);
      if (bucket) bucket.push(option);
      else map.set(option.model_id, [option]);
    }
    return map;
  }, [options]);
  const sources = detail ? (optionsByModel.get(detail) ?? []) : [];
  const selected = sources.find((option) => executableModelKey(option) === source);
  const chooseDetail = (id: string) => {
    const ready = (optionsByModel.get(id) ?? []).filter((option) => option.readiness === "ready");
    setSource(ready.length === 1 ? executableModelKey(ready[0]) : "");
    setDetail(id);
  };
  const connect = (id: string) => {
    const providers = [...new Set((optionsByModel.get(id) ?? []).filter((option) => option.access_kind === "direct").map((option) => option.provider_id))];
    setDetail(undefined);
    onConnect(providers.length === 1 ? providers[0] : undefined);
  };
  return <section aria-label={uiText("Model directory")} className="model-access-list">
    {!models.length ? <div className="model-access-empty">
      <h2>{uiText("No models yet")}</h2>
      <p className="mut">{byok ? uiText("Connect a provider to discover models for this Workspace.") : uiText("No managed models are currently available. Contact your workspace administrator.")}</p>
      {!byok && <Button onClick={onRefresh}>{uiText("Try again")}</Button>}
    </div> : models.map((id) => {
      const choices = optionsByModel.get(id) ?? [];
      const ready = choices.filter((option) => option.readiness === "ready");
      const labels = [...new Set(choices.map((option) => modelSourceLabel(option, catalog)))];
      const needsAccess = choices.some((option) => option.access_kind === "direct" && option.readiness === "credential_unavailable");
      return <div className="model-access-row" key={id}>
        <div><button type="button" className="manage-link mono" onClick={() => chooseDetail(id)}>{id}</button>
          <p className="mut">{catalog?.model_attributes?.[id]?.context_window
            ? uiText("Context: {value0} tokens", { values: { value0: catalog.model_attributes[id].context_window } })
            : uiText("Model details")}</p></div>
        <div><p>{labels.join(" / ") || uiText("No access source")}</p>
          <Pill tone={ready.length ? "ok" : "neutral"}>{ready.length ? uiText("Ready to select") : choices.length ? modelAvailabilityLabel(choices[0].readiness) : uiText("Availability not checked")}</Pill></div>
        <Button onClick={() => !ready.length && byok && needsAccess ? connect(id) : chooseDetail(id)}>
          {ready.length ? uiText("Choose") : byok && needsAccess ? uiText("Configure access") : uiText("View details")}
        </Button>
      </div>;
    })}
    {detail && <Modal title={detail} onClose={() => setDetail(undefined)} width="min(720px, 94vw)">
      <div className="model-access-detail">
        <fieldset className="model-source-choices"><legend>{uiText("Access source")}</legend>
          {!sources.length ? <InlineNotice actions={<Button onClick={onRefresh}>{uiText("Try again")}</Button>}>{uiText("No executable source was reported. Refresh model availability before continuing.")}</InlineNotice> : sources.map((option, index) => {
            const key = executableModelKey(option);
            return <div className="model-source-choice" key={key}>
              <input id={sourceId + index} type="radio" name="model-access-source" value={key} checked={source === key} disabled={option.readiness !== "ready"} onChange={() => setSource(key)} />
              <div><label htmlFor={sourceId + index}><strong>{modelSourceLabel(option, catalog)}</strong><span className="mut">{modelAvailabilityLabel(option.readiness)}</span>
                <span className="mut">{option.access_kind === "brokered" ? uiText("Supplied through your Awaken Cloud account. No provider key is required here.") : uiText("Uses a provider connection configured in this Workspace.")}</span>
                {byok && option.access_kind === "direct" && <span className="mut">{option.backend_ref === "genai" ? uiText("Native Awaken") : option.backend_ref} · {catalog?.endpoints[option.endpoint_id]?.display_name ?? option.dialect}</span>}</label>
                {byok && option.access_kind === "direct" && option.readiness === "runtime_unavailable" && <Button variant="ghost" onClick={onRuntimeSetup}>{uiText("Execution integrations")}</Button>}
                {byok && option.access_kind === "direct" && option.readiness === "credential_unavailable" && <Button variant="ghost"
                  aria-label={uiText("Configure access for {value0}", { values: { value0: catalog?.providers[option.provider_id]?.display_name ?? option.provider_id } })}
                  onClick={() => { setDetail(undefined); onConnect(option.provider_id); }}>{uiText("Configure access")}</Button>}
                {byok && option.access_kind === "direct" && <details><summary>{uiText("Technical details")}</summary><dl><dt>{uiText("Endpoint")}</dt><dd className="mono">{option.endpoint_id}</dd><dt>{uiText("API format")}</dt><dd>{option.dialect}</dd></dl></details>}</div>
            </div>;
          })}
        </fieldset>
        {byok && <Button variant="ghost" onClick={() => connect(detail)}>{uiText("Add model access")}</Button>}
        <p className="hint">{uiText("Choose a source explicitly. Publication verifies its account and execution capabilities; selecting a model does not publish the Agent.")}</p>
        <div className="row" style={{ justifyContent: "flex-end", flexWrap: "wrap" }}>
          {byok && selected?.access_kind === "direct" && selected.backend_ref === "genai" && <Button disabled={selected.readiness !== "ready"} onClick={() => { setDetail(undefined); onTest(executableModelSelection(selected)); }}>{uiText("Test")}</Button>}
          <Button variant="primary" disabled={!selected || selected.readiness !== "ready"} onClick={() => {
            if (selected?.readiness === "ready") onSelect(executableModelSelection(selected), selected);
          }}>{uiText("Use in Agent")}</Button>
        </div>
      </div>
    </Modal>}
  </section>;
}
