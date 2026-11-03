import type { AgentConfig } from "../../lib/api/types";
import { diffConfig, type Change } from "../../lib/config-diff";

const unsafeParts = new Set(["__proto__", "prototype", "constructor"]);
export const configurationPathsOverlap = (left: string, right: string) =>
  left === right || left.startsWith(`${right}.`) || right.startsWith(`${left}.`);

function readPath(value: unknown, parts: string[]): unknown {
  for (const part of parts) {
    if (!value || typeof value !== "object" || Array.isArray(value) || !Object.hasOwn(value, part)) return undefined;
    value = (value as Record<string, unknown>)[part];
  }
  return value;
}

/** One reconciliation path for completed Assistant writes. Manual edits win;
 * the saved Draft remains authority and supplies the exact comparison baseline. */
export function mergeAssistantDraft(
  current: AgentConfig,
  saved: AgentConfig,
  hintedPaths: readonly string[],
  manualPaths: ReadonlySet<string>,
) {
  const config = structuredClone(current);
  const conflicts: string[] = [];
  const applied: string[] = [];
  const proposed = hintedPaths.length
    ? [...hintedPaths, ...(hintedPaths.some((path) => path.startsWith("plugin_config.")) ? ["plugins"] : [])]
    : [...Object.keys(current), ...Object.keys(saved)];
  for (const path of new Set(proposed)) {
    if (path === "resources" || path === "generation") continue;
    const parts = path.split(".");
    if (parts.some((part) => !part || unsafeParts.has(part))) continue;
    const value = readPath(saved, parts);
    if (JSON.stringify(readPath(current, parts)) === JSON.stringify(value)) continue;
    if ([...manualPaths].some((manual) => configurationPathsOverlap(path, manual))) {
      conflicts.push(path);
      continue;
    }
    let target = config as unknown as Record<string, unknown>;
    for (const part of parts.slice(0, -1)) {
      if (!target[part] || typeof target[part] !== "object" || Array.isArray(target[part])) target[part] = {};
      target = target[part] as Record<string, unknown>;
    }
    const leaf = parts.at(-1)!;
    if (value === undefined) delete target[leaf];
    else target[leaf] = structuredClone(value);
    applied.push(path);
  }
  config.generation = saved.generation;
  return { config, conflicts, applied };
}

/** These are comparison projections over the existing draft, never candidates
 * awaiting server approval. Arrays/unions stay whole; plugin roster and config
 * share the same edit, and resource bindings keep their separate owner. */
export function assistantReviewFieldPaths(field: string): string[] {
  return field === "plugin_config" ? ["plugin_config", "plugins"] : [field];
}

export function assistantReviewFieldValue(config: AgentConfig, field: string): unknown {
  return field === "plugin_config"
    ? { plugins: config.plugins, plugin_config: config.plugin_config }
    : readPath(config, [field]);
}

function draftFields(before: AgentConfig, after: AgentConfig): Change[] {
  const roots = new Set(diffConfig(before, after).map(change => change.path.split(".")[0]!));
  if (roots.has("plugins")) { roots.delete("plugins"); roots.add("plugin_config"); }
  return [...roots].filter(field => field && !unsafeParts.has(field)
    && !["id", "generation", "resources", "published"].includes(field)).sort().map(path => {
    const previous = assistantReviewFieldValue(before, path), next = assistantReviewFieldValue(after, path);
    return { path, kind: previous === undefined ? "added" : next === undefined ? "removed" : "changed", before: previous, after: next };
  });
}

export interface AssistantDraftReviewChange extends Change { origin: "related" | "local" | "snapshot" }

function incomingFields(before: AgentConfig, saved: AgentConfig, hintedPaths: readonly string[]): Change[] {
  const roots = new Set(hintedPaths.map(path => path.split(".")[0]!).map(path => path === "plugins" ? "plugin_config" : path));
  return draftFields(before, saved).filter(change => !hintedPaths.length || roots.has(change.path));
}

export function assistantDraftReviewChanges(before: AgentConfig, saved: AgentConfig, current: AgentConfig, hintedPaths: readonly string[] = []): AssistantDraftReviewChange[] {
  const incoming = incomingFields(before, saved, hintedPaths);
  // Manual edits outside the incoming comparison remain in this same
  // diff renderer, once each; publishing must not hide those unsaved fields.
  // A full saved snapshot may contain unrelated local differences. Known path
  // hints bound attribution; absent hints mean snapshot comparison, not proof
  // that this Assistant operation changed every differing field.
  return [...incoming.map(change => ({ ...change, origin: hintedPaths.length ? "related" as const : "snapshot" as const })),
    ...draftFields(saved, current).filter(change => !incoming.some(item => item.path === change.path))
      .map(change => ({ ...change, origin: "local" as const }))].sort((left, right) => left.path.localeCompare(right.path));
}

export function chooseAssistantDraftValue(current: AgentConfig, before: AgentConfig, saved: AgentConfig,
  field: string, source: "before" | "saved", hintedPaths: readonly string[] = []): AgentConfig {
  if (!incomingFields(before, saved, hintedPaths).some(change => change.path === field)) return current;
  const chosen = mergeAssistantDraft(current, source === "before" ? before : saved,
    assistantReviewFieldPaths(field), new Set()).config;
  // The original reconciliation already advanced this editable draft to the
  // observed saved revision. Choosing earlier VALUES never rewinds its CAS.
  chosen.generation = current.generation;
  return chosen;
}

export function assistantDraftChoice(current: AgentConfig, before: AgentConfig, saved: AgentConfig, field: string): "before" | "saved" | "local" {
  const value = JSON.stringify(assistantReviewFieldValue(current, field));
  return value === JSON.stringify(assistantReviewFieldValue(before, field)) ? "before"
    : value === JSON.stringify(assistantReviewFieldValue(saved, field)) ? "saved" : "local";
}
