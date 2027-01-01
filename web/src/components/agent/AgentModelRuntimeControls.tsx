import { fallbackModelChoices } from "../../lib/agent-model-selection";
import { text as uiText, useTranslationUpdates } from "../../i18n";
import { Info, Plus, X } from "@awaken/ui/icons";
import { Button, Card, InlineNotice } from "@awaken/ui/core";
// Provider-neutral inference and fallback routing controls. These values are
// authored with the Agent and frozen into its published revision; they are not
// provider credentials and never belong on the model-connection page.

import type { AgentConfig, ExecutableModelOption, InferenceOptions, ModelCandidate } from "../../lib/api/types";
import { TextField } from "../ui";

const EFFORTS: NonNullable<InferenceOptions["effort"]>[] = ["low", "medium", "high", "xhigh", "max"];
const SPEEDS: NonNullable<InferenceOptions["speed"]>[] = ["standard", "fast"];
const GEOGRAPHIES: NonNullable<InferenceOptions["inference_geo"]>[] = ["us", "eu", "apac", "cn", "jp", "au", "ca", "uk", "hk"];

export default function AgentModelRuntimeControls({
  config,
  onPatch,
  acp = false,
  modelOptions = [],
}: {
  config: AgentConfig;
  onPatch: (patch: Partial<AgentConfig>) => void;
  acp?: boolean;
  modelOptions?: ExecutableModelOption[];
}) {
  useTranslationUpdates();
  const inference = config.inference ?? {};
  const candidates = config.model_candidates ?? [];
  const choices = fallbackModelChoices(modelOptions);
  const setInference = <K extends keyof InferenceOptions>(key: K, value: InferenceOptions[K] | "") => {
    const next = { ...inference };
    if (value === "") delete next[key];
    else next[key] = value;
    onPatch({ inference: next });
  };
  const setCandidate = (index: number, patch: Partial<ModelCandidate>) => onPatch({
    model_candidates: candidates.map((candidate, current) => current === index ? { ...candidate, ...patch } : candidate),
  });

  return (
    <details style={{ marginTop: 14 }} data-config-path="inference">
      <summary>{uiText("Model execution policy")} · {uiText(Object.keys(inference).length || candidates.length ? "Custom settings" : "Model default")}</summary>
      <Card>
        <h2 className="section-title">{uiText("Model execution policy")}</h2>
        <p className="hint">{(acp ? uiText("The selected ACP Harness owns model reasoning and session options. Awaken still owns explicit fallback routes.") : uiText("Choose reasoning, speed, processing geography, and exact fallback routes. These settings are reviewed and frozen with the Agent publication."))}</p>
        {(acp ? (
          <InlineNotice tone="info" icon={<Info />}>
            <span>{uiText("Reasoning, model, and Harness-specific options are shown under the selected ACP runtime above. Native inference settings remain in the draft but are not presented as active ACP controls.")}</span>
          </InlineNotice>
        ) : <div className="grid-3">
          <label className="ui-field">
            <span>{uiText("Reasoning effort")}</span>
            <select data-config-path="inference.effort" className="ui-input" value={inference.effort ?? ""} onChange={(event) => setInference("effort", event.target.value as InferenceOptions["effort"] | "")}>
              <option value="">{uiText("Model default")}</option>
              {EFFORTS.map((value) => <option value={value} key={value}>{value}</option>)}
            </select>
          </label>
          <label className="ui-field">
            <span>{uiText("Inference speed")}</span>
            <select data-config-path="inference.speed" className="ui-input" value={inference.speed ?? ""} onChange={(event) => setInference("speed", event.target.value as InferenceOptions["speed"] | "")}>
              <option value="">{uiText("Model default")}</option>
              {SPEEDS.map((value) => <option value={value} key={value}>{value}</option>)}
            </select>
          </label>
          <label className="ui-field">
            <span>{uiText("Processing geography")}</span>
            <select data-config-path="inference.inference_geo" className="ui-input" value={inference.inference_geo ?? ""} onChange={(event) => setInference("inference_geo", event.target.value as InferenceOptions["inference_geo"] | "")}>
              <option value="">{uiText("No extra constraint")}</option>
              {GEOGRAPHIES.map((value) => <option value={value} key={value}>{value.toUpperCase()}</option>)}
            </select>
          </label>
        </div>)}

        <div className="ui-field" style={{ marginTop: 16 }} data-config-path="model_candidates">
          <label>{uiText("Fallback model routes")}</label>
          <span className="mut">{uiText("Tried in order only after the primary route fails cleanly. Every identity is explicit; Awaken never guesses a provider account.")}</span>
          {candidates.map((candidate, index) => (
            <div className="agent-integration-row" key={index}>
              <div className="ui-stack" style={{ flex: 1, minWidth: 0 }}>
                <label className="ui-field"><span>{uiText("Fallback {value0}", { values: { value0: index + 1 } })}</span>
                  <select className="ui-input" value={choices.find(choice => choice.candidate.provider_identity_ref === candidate.provider_identity_ref && choice.candidate.model_ref === candidate.model_ref && choice.candidate.backend_ref === candidate.backend_ref)?.key ?? ""} onChange={event => {
                    const selected = choices.find(choice => choice.key === event.target.value);
                    if (selected) onPatch({ model_candidates: candidates.map((retained, current) => current === index ? selected.candidate : retained) });
                  }}>
                    <option value="">{uiText(candidate.model_ref ? "Retained route — review coordinates below" : "Choose an available model…")}</option>
                    {choices.map(choice => <option key={choice.key} value={choice.key}>{choice.label}</option>)}
                  </select>
                </label>
                <details><summary>{uiText("Route coordinates")}</summary>
              <TextField data-config-path={`model_candidates.${index}.provider_identity_ref`} label={uiText("Provider identity")} mono value={candidate.provider_identity_ref} onChange={(event) => setCandidate(index, { provider_identity_ref: event.target.value })} />
              <TextField data-config-path={`model_candidates.${index}.model_ref`} label={uiText("Model")} mono value={candidate.model_ref} onChange={(event) => setCandidate(index, { model_ref: event.target.value })} />
              <TextField data-config-path={`model_candidates.${index}.backend_ref`} label={uiText("Backend")} mono value={candidate.backend_ref} onChange={(event) => setCandidate(index, { backend_ref: event.target.value })} />
                </details>
              </div>
              <Button variant="ghost" aria-label={uiText("Remove fallback {value0}", { values: { value0: index + 1 } })} onClick={() => onPatch({ model_candidates: candidates.filter((_, current) => current !== index) })}><X /></Button>
            </div>
          ))}
          <p className="hint">{uiText("Only unambiguous published routes are offered. Routes with multiple endpoints require a more specific backend contract; existing coordinates are kept for review.")}</p>
          <Button onClick={() => onPatch({
            model_candidates: [...candidates, { provider_identity_ref: "", model_ref: "", backend_ref: "genai" }],
          })}><Plus /> {uiText("fallback route")}</Button>
        </div>
      </Card>
    </details>
  );
}
