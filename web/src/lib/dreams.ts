import type { Dream, DreamInput, ManagedModel, Session } from "./api/types";
import { isManagedSessionActiveStatus } from "@awaken/managed-session-projection";

export function dreamMemoryStoreId(dream: Dream): string | undefined {
  return (dream.inputs.find((input): input is Extract<DreamInput, { type: "memory_store" }> =>
    input.type === "memory_store"))?.memory_store_id;
}

export function dreamSessionIds(dream: Dream): string[] {
  return (dream.inputs.find((input): input is Extract<DreamInput, { type: "sessions" }> =>
    input.type === "sessions"))?.session_ids ?? [];
}

export function eligibleDreamSessions(sessions: readonly Session[]): Session[] {
  return sessions.filter((session) =>
    !isManagedSessionActiveStatus(session.status)
      && session.metadata?.["awaken.session.origin"] !== "dream"
      && !session.archived_at,
  );
}

/** Branded bare model name (e.g. `"claude-sonnet-5"`), never carrying `;key=val` qualifiers. */
export type BaseModelId = string & { readonly __brand: "BaseModelId" };

/** Branded executable Managed model reference (may carry `;provider=...;endpoint=...`). */
export type QualifiedModelRef = string & { readonly __brand: "QualifiedModelRef" };

export type DreamExecutorKind = "native" | "acp" | "remote";

/** Structured AST representation of a Managed model reference. */
export interface ParsedModelRef {
  readonly raw: QualifiedModelRef;
  readonly baseModelId: BaseModelId;
  readonly qualifiers: ReadonlyMap<string, string>;
  readonly executorKind: DreamExecutorKind;
}

/** Brand a bare model identifier after stripping any accidental whitespace or qualifiers. */
export function toBaseModelId(raw: string): BaseModelId {
  return (raw.split(";", 1)[0]?.trim() ?? "") as BaseModelId;
}

/** Parse a Managed model reference into its structured AST and executor kind. */
export function parseModelRef(raw: string): ParsedModelRef {
  const segments = raw.split(";");
  const baseModelId = (segments[0]?.trim() ?? "") as BaseModelId;
  const qualifiers = new Map<string, string>();
  let executorKind: DreamExecutorKind = "native";
  for (const segment of segments.slice(1)) {
    const eq = segment.indexOf("=");
    if (eq <= 0) continue;
    const key = segment.slice(0, eq).trim().toLowerCase();
    const value = segment.slice(eq + 1).trim();
    if (!key) continue;
    qualifiers.set(key, value);
    if (key === "executor") {
      const lower = value.toLowerCase();
      if (lower.startsWith("remote:")) executorKind = "remote";
      else if (lower.startsWith("acp:")) executorKind = "acp";
    }
  }
  return {
    raw: raw as QualifiedModelRef,
    baseModelId,
    qualifiers,
    executorKind,
  };
}

/** Extract the branded bare model name before any Managed route qualifiers (`;provider=...`). */
export function dreamBaseModelId(modelRef: string): BaseModelId {
  return parseModelRef(modelRef).baseModelId;
}

/** Remote-executed agents (e.g. `;executor=remote:...`) cannot mount local Dream inputs. */
export function isRemoteDreamModel(modelRef: string): boolean {
  return parseModelRef(modelRef).executorKind === "remote";
}

function appendIndexed<K, V>(index: Map<K, V[]>, key: K, value: V): void {
  const bucket = index.get(key);
  if (bucket) bucket.push(value);
  else index.set(key, [value]);
}

/**
 * Resolve executable local Dream models in O(N + M) via indexed `BaseModelId`
 * and exact-reference maps, preserving `supported` preference order without
 * ever comparing raw qualified refs directly against bare model names.
 */
export function readyDreamModels(
  supported: readonly string[],
  executable?: readonly ManagedModel[],
): QualifiedModelRef[] {
  if (!executable || executable.length === 0 || supported.length === 0) return [];
  const byExactId = new Map<QualifiedModelRef, QualifiedModelRef[]>();
  const byDisplayName = new Map<string, QualifiedModelRef[]>();
  const byBaseId = new Map<BaseModelId, QualifiedModelRef[]>();

  for (const model of executable) {
    const parsed = parseModelRef(model.id);
    if (parsed.executorKind === "remote") continue;
    appendIndexed(byExactId, parsed.raw, parsed.raw);
    if (model.display_name) appendIndexed(byDisplayName, model.display_name, parsed.raw);
    if (parsed.baseModelId) appendIndexed(byBaseId, parsed.baseModelId, parsed.raw);
  }

  const out: QualifiedModelRef[] = [];
  const seen = new Set<QualifiedModelRef>();
  const pushAll = (items?: readonly QualifiedModelRef[]) => {
    if (!items) return;
    for (const id of items) {
      if (!id || seen.has(id)) continue;
      seen.add(id);
      out.push(id);
    }
  };

  for (const supportedEntry of supported) {
    const exactKey = supportedEntry as QualifiedModelRef;
    pushAll(byExactId.get(exactKey));
    pushAll(byDisplayName.get(supportedEntry));
    pushAll(byBaseId.get(toBaseModelId(supportedEntry)));
  }
  return out;
}

/** Pick the first ready Dream model matching the preferred bare `BaseModelId`. */
export function selectPreferredDreamModel(
  models: readonly QualifiedModelRef[],
  preferredBase: BaseModelId,
): QualifiedModelRef | undefined {
  return models.find((id) => parseModelRef(id).baseModelId === preferredBase) ?? models[0];
}

export function isDreamTerminal(status: Dream["status"]): boolean {
  return status === "completed" || status === "failed" || status === "canceled";
}
