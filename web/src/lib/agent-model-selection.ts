import { text as uiText } from "../i18n";
import type { AgentConfig, ExecutableModelOption, ModelSelection, ModelCandidate, ProviderCatalog, RuntimeCap } from "./api/types";

/** One source label for the directory and every authoring picker. */
export function modelSourceLabel(option: ExecutableModelOption, catalog?: ProviderCatalog): string {
  const provider = catalog?.providers[option.provider_id]?.display_name ?? option.provider_id;
  return [provider, option.access_kind === "brokered" ? uiText("Awaken Cloud") : uiText("Your provider connection (BYOK)")].join(" · ");
}

const sourceCountKey = (option: ExecutableModelOption) =>
  `${option.model_id}\0${option.provider_id}\0${option.access_kind}`;

function buildSourceCounts(options: readonly ExecutableModelOption[]): Map<string, number> {
  const counts = new Map<string, number>();
  for (const candidate of options) {
    const k = sourceCountKey(candidate);
    counts.set(k, (counts.get(k) ?? 0) + 1);
  }
  return counts;
}

const sourceCountsCache = new WeakMap<readonly ExecutableModelOption[], Map<string, number>>();

function cachedSourceCounts(options: readonly ExecutableModelOption[]): Map<string, number> {
  let counts = sourceCountsCache.get(options);
  if (!counts) {
    counts = buildSourceCounts(options);
    sourceCountsCache.set(options, counts);
  }
  return counts;
}

export function modelOptionLabel(option: ExecutableModelOption, options: readonly ExecutableModelOption[]): string {
  const count = cachedSourceCounts(options).get(sourceCountKey(option)) ?? 0;
  return [option.model_id, modelSourceLabel(option),
    ...(option.access_kind === "direct" && count > 1 ? [option.dialect, option.endpoint_id] : []),
  ].join(" · ");
}

/** Presentation identity over the existing server-owned executable projection.
 * It preserves every route coordinate; it does not compute availability. */
export function executableModelKey(option: ExecutableModelOption): string {
  return JSON.stringify([option.model_id, option.provider_id, option.endpoint_id, option.backend_ref, option.dialect, option.access_kind]);
}

export function executableModelSelection(option: ExecutableModelOption): ModelSelection {
  return {
    mode: "target",
    backend_ref: option.backend_ref,
    target: {
      model_id: option.model_id,
      provider_id: option.provider_id,
      protocol_endpoint_id: option.endpoint_id,
      api_dialect: option.dialect,
    },
  };
}

/** Existing fallbacks carry only three binding coordinates. Offer a directory
 * choice only when those coordinates identify one complete executable route;
 * dropping a second endpoint/dialect would silently widen the user's intent. */
export function fallbackModelChoices(options: readonly ExecutableModelOption[]): Array<{ key: string; label: string; candidate: ModelCandidate }> {
  const identityKey = (option: ExecutableModelOption) =>
    `${option.provider_id}\0${option.model_id}\0${option.backend_ref ?? ""}`;
  const identityCounts = new Map<string, number>();
  const sourceCounts = cachedSourceCounts(options);
  for (const option of options) {
    const k = identityKey(option);
    identityCounts.set(k, (identityCounts.get(k) ?? 0) + 1);
  }
  const choices: Array<{ key: string; label: string; candidate: ModelCandidate }> = [];
  for (const option of options) {
    if (option.readiness !== "ready") continue;
    if (identityCounts.get(identityKey(option)) !== 1) continue;
    const count = sourceCounts.get(sourceCountKey(option)) ?? 0;
    const label = [
      option.model_id,
      modelSourceLabel(option),
      ...(option.access_kind === "direct" && count > 1 ? [option.dialect, option.endpoint_id] : []),
    ].join(" · ");
    choices.push({
      key: JSON.stringify([option.provider_id, option.model_id, option.backend_ref]),
      label,
      candidate: {
        provider_identity_ref: option.provider_id,
        model_ref: option.model_id,
        backend_ref: option.backend_ref,
      },
    });
  }
  return choices;
}

export function selectedModelId(model: AgentConfig["model"]): string {
  if (typeof model === "string") return model;
  if ("id" in model) return model.id;
  if (model.mode === "target") return model.target.model_id;
  if ("model_ref" in model) return model.model_ref;
  return "";
}

/** One model label for drafts, inventory and immutable version views. This
 * projection never changes the retained route or infers its availability. */
export function modelSelectionLabel(model: AgentConfig["model"]): string {
  if (typeof model === "object" && "mode" in model && model.mode === "profile") return `profile:${model.profile_id}`;
  return selectedModelId(model) || (typeof model === "object" && "backend_ref" in model ? model.backend_ref : uiText("Automatic"));
}

/** Match retained author intent without widening its qualifiers. Publication
 * remains the authority for account selection and capability admission. */
export function modelMatchesExecutable(model: AgentConfig["model"], option: ExecutableModelOption): boolean {
  if (selectedModelId(model) !== option.model_id) return false;
  if (typeof model === "string" || "id" in model) return option.backend_ref === "genai";
  if (!("backend_ref" in model) || model.backend_ref !== option.backend_ref) return false;
  if (model.mode === "target") {
    const target = model.target;
    // Named endpoint qualifiers require catalog resolution; do not guess from
    // an internal id suffix in a browser-only projection.
    return !target.endpoint_name
      && (!target.provider_id || target.provider_id === option.provider_id)
      && (!target.protocol_endpoint_id || target.protocol_endpoint_id === option.endpoint_id)
      && (!target.api_dialect || target.api_dialect === option.dialect);
  }
  return model.mode === "pinned" && model.provider_identity_ref === option.provider_id;
}

export interface AcpModelChoice {
  key: string;
  label: string;
  selection: Extract<ModelSelection, { mode: "backend_default" | "backend_exact" }>;
}

export function isAcpModelSelection(model: ModelSelection | { id: string } | string): boolean {
  return typeof model === "object" && "mode" in model
    && "backend_ref" in model && model.backend_ref.startsWith("acp:");
}

export function executionRuntimeId(model: ModelSelection | { id: string } | string): string {
  return typeof model === "object" && "backend_ref" in model && model.backend_ref.startsWith("acp:")
    ? model.backend_ref
    : "awaken";
}

export function defaultSelectionForRuntime(runtime: RuntimeCap): AcpModelChoice["selection"] | null {
  return acpModelChoices([runtime])[0]?.selection ?? null;
}

export function availableAcpRuntimes(runtimes: RuntimeCap[]): RuntimeCap[] {
  return runtimes.filter(
    (runtime) => runtime.kind === "acp" && runtime.local?.login_state === "available",
  );
}

export function acpModelChoices(runtimes: RuntimeCap[]): AcpModelChoice[] {
  return availableAcpRuntimes(runtimes).flatMap((runtime) => {
    const defaults: AcpModelChoice[] = [{
      key: `${runtime.id}:default`,
      get label() { return uiText("Use {value0} default", { values: { value0: runtime.label } }); },
      selection: { mode: "backend_default", backend_ref: runtime.id },
    }];
    const models = runtime.local?.negotiated?.config_options
      .find((option) => option.native_id === "model")
      ?.choices.map((choice) => ({
        key: `${runtime.id}:${choice.native_value}`,
        get label() { return uiText("{value0}: {value1}", { values: { value0: runtime.label, value1: choice.name } }); },
        selection: {
          mode: "backend_exact" as const,
          backend_ref: runtime.id,
          model_ref: choice.native_value,
        },
      })) ?? [];
    return [...defaults, ...models];
  });
}
