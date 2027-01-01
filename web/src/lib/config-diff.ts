import { text as uiText } from "../i18n";
// A pure, framework-free diff over two config objects (the domain projection behind the
// publish-preview). It recurses into plain objects and reports leaf-level changes with a
// dotted path; arrays and scalars are compared whole. Kept out of React so it is trivially
// unit-tested and reusable by any config surface (agents today, models/mcp later).

export type ChangeKind = "added" | "removed" | "changed";

export interface Change {
  /** Dotted path to the changed leaf, e.g. `plugin_config.compact.threshold`. */
  path: string;
  kind: ChangeKind;
  before?: unknown;
  after?: unknown;
}

const isPlainObject = (v: unknown): v is Record<string, unknown> =>
  typeof v === "object" && v !== null && !Array.isArray(v);

function deepEqual(a: unknown, b: unknown): boolean {
  if (Object.is(a, b)) return true;
  if (typeof a !== "object" || typeof b !== "object" || a === null || b === null) {
    return false;
  }
  if (Array.isArray(a)) {
    if (!Array.isArray(b) || a.length !== b.length) return false;
    for (let i = 0; i < a.length; i += 1) {
      if (!deepEqual(a[i], b[i])) return false;
    }
    return true;
  }
  if (Array.isArray(b)) return false;
  const aRec = a as Record<string, unknown>;
  const bRec = b as Record<string, unknown>;
  const aKeys = Object.keys(aRec);
  const bKeys = Object.keys(bRec);
  let aDefined = 0;
  for (const k of aKeys) {
    if (aRec[k] === undefined) continue;
    aDefined += 1;
    if (!deepEqual(aRec[k], bRec[k])) return false;
  }
  let bDefined = 0;
  for (const k of bKeys) {
    if (bRec[k] !== undefined) bDefined += 1;
  }
  return aDefined === bDefined;
}

function collectDiff(before: unknown, after: unknown, base: string, out: Change[]): void {
  if (Object.is(before, after)) return;
  if (isPlainObject(before) && isPlainObject(after)) {
    const keySet = new Set<string>(Object.keys(before));
    for (const k of Object.keys(after)) keySet.add(k);
    const keys = Array.from(keySet).sort();
    for (const k of keys) {
      collectDiff(before[k], after[k], base ? `${base}.${k}` : k, out);
    }
    return;
  }
  if (deepEqual(before, after)) return;
  if (before === undefined) out.push({ path: base, kind: "added", after });
  else if (after === undefined) out.push({ path: base, kind: "removed", before });
  else out.push({ path: base, kind: "changed", before, after });
}

/** The ordered leaf-level changes turning `before` into `after`. Empty when equal. */
export function diffConfig(before: unknown, after: unknown, base = ""): Change[] {
  const out: Change[] = [];
  collectDiff(before, after, base, out);
  return out;
}

/** Friendly label for a config path — the ubiquitous term, not the field name. Falls back
 * to the top-level segment's label, then to the raw path (nothing is ever hidden). */
const LABELS: Record<string, string> = {
  name: "Name",
  description: "Description",
  system: "System instructions",
  model: "Model",
  max_steps: "Max steps",
  tools: "Tools",
  plugins: "Enabled behaviors",
  plugin_config: "Behavior config",
  context_policy: "Context policy",
  tool_overrides: "Tool presentation",
  mcp_servers: "MCP servers",
  skills: "Skills",
  multiagent: "Auxiliary Agents",
  delegation_limits: "Delegation safety budget",
  inference: "Inference options",
  model_candidates: "Model candidates",
  tool_patterns: "Tool id patterns",
  recovery_policies: "Crash recovery by tool",
  compaction: "Compaction strategy",
  tool_exposure: "Tool exposure",
  tool_discovery: "Tool discovery",
  metadata: "Metadata",
  resources: "Memory & files",
};

export function labelForPath(path: string): string {
  return uiText(LABELS[path] ?? LABELS[path.split(".")[0]] ?? path);
}

/** Search and diff labels enumerate the same authoring vocabulary. */
export function labelledConfigurationPaths(): string[] {
  return Object.keys(LABELS);
}
