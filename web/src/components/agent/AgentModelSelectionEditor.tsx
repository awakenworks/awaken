// @formal surface requirement=model.routing.exact_binding
// @formal reason: The model selector authors route intent but cannot prove provider binding or
// @formal reason: availability.
import { text as uiText, useTranslationUpdates, RichText as UiText } from "../../i18n";
import { ExternalLink, LoaderCircle, TriangleAlert } from "@awaken/ui/icons";
import { Button as SharedButton, InlineNotice } from "@awaken/ui/core";
import type { AgentConfig, ExecutableModelOption, ModelSelection, RuntimeCap } from "../../lib/api/types";
import {
  acpModelChoices,
  defaultSelectionForRuntime,
  executionRuntimeId,
  executableModelSelection,
  modelSourceLabel,
  modelOptionLabel,
  modelMatchesExecutable,
  isAcpModelSelection,
  selectedModelId,
} from "../../lib/agent-model-selection";
import { useApp } from "../../lib/app-state";
import { protocolHelpPath } from "../../lib/navigation/paths";
import { runtimeStatus } from "../../lib/readiness";
import { Link } from "react-router";
import { useEffect, useId, useRef } from "react";
import RuntimeCapabilitySummary from "./RuntimeCapabilitySummary";
import { acpWorkingDirectoryIssue } from "../../lib/agent-runtime-capabilities";

interface Props {
  model: AgentConfig["model"];
  readyModels: string[];
  allModels: string[];
  modelOptions?: ExecutableModelOption[];
  modelStatus?: "loading" | "error" | "ready";
  runtimes: RuntimeCap[];
  onChange: (model: AgentConfig["model"]) => void;
  onManage: () => void;
  onRefreshRuntimes?: () => void;
  runtimeUpdatedAt?: number;
}

function selectionValue(model: AgentConfig["model"]): string {
  if (typeof model === "string") return JSON.stringify({ id: model });
  if ("id" in model) return JSON.stringify(model);
  return JSON.stringify(model);
}

function harnessModelValue(model: AgentConfig["model"]): string {
  if (typeof model !== "object" || !("mode" in model)
    || (model.mode !== "backend_default" && model.mode !== "backend_exact")) return "";
  return JSON.stringify(model.mode === "backend_default"
    ? { mode: model.mode, backend_ref: model.backend_ref }
    : { mode: model.mode, backend_ref: model.backend_ref, model_ref: model.model_ref });
}

export default function AgentModelSelectionEditor({
  model,
  readyModels,
  allModels,
  modelOptions = [],
  modelStatus = "ready",
  runtimes,
  onChange,
  onManage,
  onRefreshRuntimes,
  runtimeUpdatedAt,
}: Props) {
  useTranslationUpdates();
  const app = useApp();
  const runtimeSelectId = useId();
  const modelSelectId = useId();
  const workingDirectoryId = useId();
  const workingDirectoryHelpId = useId();
  const workingDirectoryErrorId = useId();
  const current = selectedModelId(model);
  const runtimeId = executionRuntimeId(model);
  const providerChoices = modelOptions.filter((option) => option.readiness === "ready"
    && option.backend_ref === (runtimeId === "awaken" ? "genai" : runtimeId));
  const matched = providerChoices.filter((option) => modelMatchesExecutable(model, option));
  const sourceValue = (option: ExecutableModelOption) => selectionValue(matched.length === 1 && matched[0] === option ? model : executableModelSelection(option));
  const selectedRuntime = runtimes.find((candidate) => candidate.id === runtimeId);
  const choices = acpModelChoices(selectedRuntime ? [selectedRuntime] : []);
  const selected =
    isAcpModelSelection(model) && typeof model === "object" && "mode" in model
      && (model.mode === "backend_default" || model.mode === "backend_exact" || model.mode === "target")
      ? model
      : null;
  const runtime = selected
    ? runtimes.find((candidate) => candidate.id === selected.backend_ref)
    : undefined;
  const workingDirectory = selected?.configuration?.working_directory ?? "";
  const workingDirectoryIssue = acpWorkingDirectoryIssue(workingDirectory);
  const rememberedSelections = useRef(new Map<string, AgentConfig["model"]>());
  useEffect(() => {
    rememberedSelections.current.set(runtimeId, model);
  }, [model, runtimeId]);
  const setConfiguration = (
    configuration: NonNullable<
      Extract<ModelSelection, { mode: "backend_default" | "backend_exact" }>["configuration"]
    >,
  ) => {
    if (selected) onChange({ ...selected, configuration });
  };

  return (
    <div className="runtime-selection-editor" data-config-path="model">
      <div className="ui-field runtime-selection-field">
      <div className="row" style={{ justifyContent: "space-between" }}>
        <label htmlFor={modelSelectId}>{uiText("Model")}</label>
        <button type="button" className="manage-link" onClick={onManage}>{uiText("Manage models")} <ExternalLink /></button>
      </div>
      <select data-config-path="model" id={modelSelectId} className="ui-input mono" aria-label={uiText("Model")} disabled={modelStatus !== "ready"}
        value={selected ? selected.mode === "target" ? selectionValue(model) : harnessModelValue(model) : selectionValue(model)}
        onChange={(event) => {
          const next = JSON.parse(event.target.value) as AgentConfig["model"];
          onChange(selected?.configuration && typeof next === "object" && "configuration" in selected && "mode" in next
            && ["target", "backend_default", "backend_exact"].includes(next.mode)
            ? { ...next, configuration: selected.configuration } as AgentConfig["model"] : next);
        }}>
        {!matched.length && current && <option value={selectionValue(model)}>{current} · {uiText("Current selection")}</option>}
        {runtimeId === "awaken" && <option value={selectionValue({ mode: "auto" })}>{uiText("Automatically choose a ready model")}</option>}
        {providerChoices.map((option) => <option key={sourceValue(option)} value={sourceValue(option)}>
          {modelOptionLabel(option, providerChoices)}
        </option>)}
        {choices.map((choice) => <option key={choice.key} value={harnessModelValue(choice.selection)}>{choice.label}</option>)}
      </select>
      {matched.length === 1 && <span className="mut" role="status">{modelSourceLabel(matched[0])}</span>}
      {modelStatus === "loading" && <InlineNotice tone="neutral" icon={<LoaderCircle />}>{uiText("Loading…")}</InlineNotice>}
      {modelStatus === "error" && <InlineNotice tone="warning">{uiText("Model availability could not be loaded. Open Models to retry without changing this draft.")}</InlineNotice>}
      {modelStatus === "ready" && !providerChoices.length && !choices.length && <InlineNotice tone="neutral" icon={<LoaderCircle />}>
        <span>{uiText("No model is ready to use. Open Models to review access and availability.")}</span>
      </InlineNotice>}
      </div>
      <details open={runtimeId !== "awaken" || undefined}>
      <summary>{uiText("Execution settings")}</summary>
      <div className="ui-field runtime-selection-field">
      <div className="row" style={{ justifyContent: "space-between" }}>
        <label htmlFor={runtimeSelectId}>{uiText("Execution runtime")}</label>
        {runtimeId !== "awaken" && (
          <Link className="manage-link" to={protocolHelpPath(app.workspaceId, "acp")}>
            {uiText("ACP setup")} <ExternalLink />
          </Link>
        )}
      </div>
      <select
        data-config-path="model.backend_ref"
        id={runtimeSelectId}
        className="ui-input"
        aria-label={uiText("Execution runtime")}
        value={runtimeId}
        onChange={(event) => {
          rememberedSelections.current.set(runtimeId, model);
          const target = event.target.value;
          const remembered = rememberedSelections.current.get(target);
          if (remembered) {
            onChange(remembered);
            return;
          }
          if (target === "awaken") {
            onChange({ mode: "auto" });
            return;
          }
          const next = runtimes.find((candidate) => candidate.id === target);
          const selection = next && defaultSelectionForRuntime(next);
          if (selection) onChange(selection);
        }}
      >
        <option value="awaken">{uiText("Native Awaken")}</option>
        {runtimes.filter((candidate) => candidate.kind === "acp").map((candidate) => {
          const status = runtimeStatus(candidate);
          const suffix = status === "ready"
            ? uiText("ready")
            : status === "login_required"
              ? uiText("login required")
              : uiText("not detected");
          return (
            <option key={candidate.id} value={candidate.id} disabled={status !== "ready"}><UiText message="{value0} · ACP · {value1}" values={{ value0: candidate.label, value1: suffix }} /></option>
          );
        })}
      </select>
      <span className="mut" style={{ fontSize: 12 }}>
        {(runtimeId === "awaken" ? uiText("Awaken runs the model loop directly. Environment and governance stay the same when you switch Harnesses.") : uiText("The selected ACP Harness runs the model loop inside the same Awaken Session and Environment."))}
      </span>
      </div>

</details>
      {selected && runtime?.local?.negotiated && (
        <div className="row" style={{ marginTop: 10, alignItems: "flex-start" }}>
          {runtime.local.negotiated.modes.length > 0 && (
            <div className="ui-field" style={{ flex: 1 }}>
              <label>{uiText("ACP mode")}</label>
              <select
                data-config-path="model.configuration.mode"
                className="ui-input mono"
                aria-label={uiText("ACP mode")}
                value={selected.configuration?.mode ?? ""}
                onChange={(event) => setConfiguration({
                  ...(selected.configuration ?? {}),
                  mode: event.target.value || null,
                })}
              >
                <option value="">{uiText("CLI default")}</option>
                {runtime.local.negotiated.modes.map((mode) => (
                  <option key={mode.native_id} value={mode.native_id}>{mode.name}</option>
                ))}
              </select>
            </div>
          )}
          {runtime.local.negotiated.config_options
            .filter((option) => option.native_id !== "model")
            .map((option) => (
              <div className="ui-field" style={{ flex: 1 }} key={option.native_id}>
                <label>{option.name}</label>
                <select
                  data-config-path={`model.configuration.options.${option.native_id}`}
                  className="ui-input mono"
                  aria-label={option.name}
                  value={selected.configuration?.options?.[option.native_id] ?? ""}
                  onChange={(event) => {
                    const options = { ...(selected.configuration?.options ?? {}) };
                    if (event.target.value) options[option.native_id] = event.target.value;
                    else delete options[option.native_id];
                    setConfiguration({ ...(selected.configuration ?? {}), options });
                  }}
                >
                  <option value="">{uiText("CLI default")}</option>
                  {option.choices.map((choice) => (
                    <option key={choice.native_value} value={choice.native_value}>
                      {choice.name}
                    </option>
                  ))}
                </select>
              </div>
            ))}
        </div>
      )}
      {selected && (
        <div className="ui-field acp-working-directory" style={{ marginTop: 10 }}>
          <div className="field-label-row">
            <label htmlFor={workingDirectoryId}>{uiText("ACP working directory")}</label>
            <span className="field-optional">{uiText("Optional")}</span>
          </div>
          <div className="input-with-action">
            <input
              data-config-path="model.configuration.working_directory"
              id={workingDirectoryId}
              className="ui-input mono"
              aria-label={uiText("ACP working directory")}
              placeholder={uiText("repo/subdirectory")}
              value={workingDirectory}
              aria-invalid={workingDirectoryIssue !== null}
              aria-describedby={workingDirectoryIssue ? `${workingDirectoryHelpId} ${workingDirectoryErrorId}` : workingDirectoryHelpId}
              onChange={(event) => {
                const workingDirectory = event.target.value;
                setConfiguration({
                  ...(selected.configuration ?? {}),
                  working_directory: workingDirectory || null,
                });
              }}
            />
            {workingDirectory && (
              <SharedButton
                type="button"
                className="ui-button compact" data-variant="ghost"
                onClick={() => setConfiguration({ ...(selected.configuration ?? {}), working_directory: null })} variant="ghost"
              >{uiText("Use workspace root")}</SharedButton>
            )}
          </div>
          <span id={workingDirectoryHelpId} className="mut" style={{ fontSize: 12 }}>
            {(workingDirectory ? uiText("Resolved inside Session workspace: /{value0}", { values: { value0: workingDirectory } }) : uiText("The Harness starts at the Session workspace root."))}
          </span>
          {workingDirectoryIssue && (
            <InlineNotice id={workingDirectoryErrorId} tone="warning" icon={<TriangleAlert />} role="alert">
              <span>{(workingDirectoryIssue === "too_long" ? uiText("Keep the working directory at 512 characters or fewer.") : (workingDirectoryIssue === "absolute" ? uiText("Use a path relative to the Session workspace, such as repo/src.") : (workingDirectoryIssue === "traversal" ? uiText("Remove . or .. segments. The working directory cannot leave its Session workspace.") : (workingDirectoryIssue === "backslash" ? uiText("Use forward slashes, for example repo/src.") : (workingDirectoryIssue === "empty_segment" ? uiText("Remove repeated or trailing slashes.") : uiText("Colons are not allowed in a portable Session working directory."))))))}</span>
            </InlineNotice>
          )}
        </div>
      )}
      {allModels.length > readyModels.length && (
        <span className="mut" style={{ fontSize: 12 }}>
          {uiText("{value0} model(s) unavailable — open Models for details.", { values: { value0: allModels.length - readyModels.length } })}
        </span>
      )}
      <RuntimeCapabilitySummary
        model={model}
        runtime={selectedRuntime}
        updatedAt={runtimeUpdatedAt}
        onRefresh={onRefreshRuntimes}
      />
    </div>
  );
}
