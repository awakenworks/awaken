// @formal surface requirement=product.admin_console.console_workflows
// @formal reason: Pure projection of AgentConfig into Anthropic-compatible Core + Awaken Overlay source files; zero secrets or side effects.
import type { AgentConfig } from "./api/types";
import type { AgentCapabilitySource } from "./agent-integration-code";
import { safeJsonStringify } from "./safe-json";

export interface ManagedWireCompatibility {
  readonly compatible: boolean;
  readonly reasons: readonly string[];
  readonly specEndpoint: string;
}

export interface SplitAgentConfig {
  readonly id: string;
  readonly core: Readonly<Record<string, unknown>>;
  readonly extensions: Readonly<Record<string, unknown>>;
  readonly hasExtensions: boolean;
  readonly requiresSpecEndpoint: boolean;
  readonly managedWireCompatibility: ManagedWireCompatibility;
  readonly isGitOpsManaged: boolean;
  readonly gitCommit?: string;
}

/** Detect whether an Agent config requires lossless `/v1/awaken/agents/{id}/spec` instead of standard `/v1/agents/{id}`. */
export function detectManagedWireCompatibility(
  config?: (Partial<AgentConfig> & AgentCapabilitySource & {
    readonly managed_wire_compatibility?: {
      readonly compatible?: boolean;
      readonly reasons?: readonly string[];
      readonly spec_endpoint?: string;
    };
  }) | null,
  fallbackId = "my-agent",
): ManagedWireCompatibility {
  const id = config?.id?.trim() && config.id.trim() !== "new" ? config.id.trim() : fallbackId;
  const specEndpoint = `/v1/awaken/agents/${id}/spec`;
  const serverCompat = config?.managed_wire_compatibility;
  if (serverCompat && typeof serverCompat.compatible === "boolean") {
    return {
      compatible: serverCompat.compatible,
      reasons: Array.isArray(serverCompat.reasons) ? serverCompat.reasons : [],
      specEndpoint: serverCompat.spec_endpoint?.trim() || specEndpoint,
    };
  }

  const reasons: string[] = [];
  const model = config?.model;
  if (
    model &&
    typeof model === "object" &&
    "mode" in model &&
    (model.mode === "auto" || (model.mode === "target" && Boolean(model.target.protocol_endpoint_id)))
  ) {
    reasons.push("model_selection_requires_spec");
  }
  const hasSandboxStdio = (config?.mcp_servers ?? []).some((server) => {
    if (!server || typeof server !== "object") return false;
    return (server as { type?: string }).type === "sandbox_stdio";
  });
  if (hasSandboxStdio) {
    reasons.push("sandbox_stdio_mcp_requires_spec");
  }
  return {
    compatible: reasons.length === 0,
    reasons,
    specEndpoint,
  };
}

/** Project Console structured ModelSelection into standard Anthropic/Awaken Managed Agents model selector syntax. */
export function projectModelToManagedSelector(model: AgentConfig["model"] | undefined): string {
  if (!model) return "auto";
  if (typeof model === "string") return model;
  if ("id" in model) return model.id;
  if (model.mode === "auto") return "auto";
  if (model.mode === "profile") return `profile=${model.profile_id}`;
  if (model.mode === "backend_default") {
    return model.backend_ref.startsWith("acp:") ? `executor=${model.backend_ref}` : model.backend_ref;
  }
  if (model.mode === "backend_exact") {
    return model.backend_ref.startsWith("acp:")
      ? `${model.model_ref};executor=${model.backend_ref}`
      : model.model_ref;
  }
  if (model.mode === "pinned") {
    const parts = [model.model_ref];
    if (model.provider_identity_ref) parts.push(`provider=${model.provider_identity_ref}`);
    if (model.backend_ref?.startsWith("acp:")) parts.push(`executor=${model.backend_ref}`);
    return parts.join(";");
  }
  if (model.mode === "target") {
    const parts = [model.target.model_id];
    if (model.target.provider_id) parts.push(`provider=${model.target.provider_id}`);
    if (model.target.api_dialect) parts.push(`api=${model.target.api_dialect}`);
    if (model.target.protocol_endpoint_id) parts.push(`endpoint=${model.target.protocol_endpoint_id}`);
    if (model.backend_ref?.startsWith("acp:")) parts.push(`executor=${model.backend_ref}`);
    return parts.join(";");
  }
  return "auto";
}

function isNonEmptyObject(value: unknown): boolean {
  return Boolean(value && typeof value === "object" && !Array.isArray(value) && Object.keys(value as Record<string, unknown>).length > 0);
}

function isNonEmptyArray(value: unknown): boolean {
  return Array.isArray(value) && value.length > 0;
}

/** Split an authored AgentConfig into Anthropic Managed Agents Core + optional Awaken Extensions Overlay. */
export function splitAgentCoreAndOverlay(
  config?: (Partial<AgentConfig> & AgentCapabilitySource) | null,
  fallbackId = "my-agent",
): SplitAgentConfig {
  const id = config?.id?.trim() && config.id.trim() !== "new" ? config.id.trim() : fallbackId;
  const metadata = config?.metadata ?? {};
  const isGitOpsManaged = metadata.managed_by === "gitops";
  const gitCommit = metadata["git.commit"]?.trim() || undefined;

  const core: Record<string, unknown> = {
    name: config?.name?.trim() || id,
  };
  if (config?.description?.trim()) core.description = config.description.trim();
  core.model = projectModelToManagedSelector(config?.model);
  if (config?.system !== undefined) core.system = config.system;
  if (isNonEmptyArray(config?.tools)) core.tools = config!.tools;
  if (isNonEmptyArray(config?.mcp_servers)) core.mcp_servers = config!.mcp_servers;
  if (isNonEmptyArray(config?.skills)) core.skills = config!.skills;
  if (config?.multiagent && isNonEmptyArray(config.multiagent.agents)) core.multiagent = config.multiagent;
  if (isNonEmptyObject(metadata)) core.metadata = metadata;

  const extensions: Record<string, unknown> = {};
  if (isNonEmptyArray(config?.plugins)) extensions.plugins = config!.plugins;
  if (isNonEmptyObject(config?.plugin_config)) extensions.plugin_config = config!.plugin_config;
  if (isNonEmptyArray(config?.model_candidates)) extensions.model_candidates = config!.model_candidates;
  if (config?.max_steps != null) extensions.max_steps = config.max_steps;
  if (config?.context_policy && config.context_policy.kind !== "keep_all") {
    extensions.context_policy = config.context_policy;
  }
  if (isNonEmptyObject(config?.delegation_limits)) extensions.delegation_limits = config!.delegation_limits;
  if (isNonEmptyObject(config?.recovery_policies)) extensions.recovery_policies = config!.recovery_policies;
  if (config?.compaction != null) extensions.compaction = config.compaction;
  if (isNonEmptyObject(config?.tool_exposure)) extensions.tool_exposure = config!.tool_exposure;
  if (isNonEmptyObject(config?.tool_discovery)) extensions.tool_discovery = config!.tool_discovery;
  if (isNonEmptyArray(config?.tool_patterns)) extensions.tool_patterns = config!.tool_patterns;
  if (isNonEmptyArray(config?.tool_overrides)) extensions.tool_overrides = config!.tool_overrides;

  const hasExtensions = Object.keys(extensions).length > 0;
  const managedWireCompatibility = detectManagedWireCompatibility(config, id);

  return {
    id,
    core,
    extensions,
    hasExtensions,
    requiresSpecEndpoint: hasExtensions || !managedWireCompatibility.compatible,
    managedWireCompatibility,
    isGitOpsManaged,
    gitCommit,
  };
}

function escapeTemplateLiteral(value: string): string {
  return value.replaceAll("\\", "\\\\").replaceAll("`", "\\`").replaceAll("${", "\\${");
}

function toCamelIdentifier(id: string): string {
  const cleaned = id.replace(/[^a-zA-Z0-9]+/g, " ").trim().split(/\s+/).filter(Boolean);
  if (cleaned.length === 0) return "awakenAgent";
  const head = cleaned[0]!.toLowerCase();
  const tail = cleaned.slice(1).map((part) => part.charAt(0).toUpperCase() + part.slice(1));
  const candidate = `${head}${tail.join("")}`;
  return /^[a-zA-Z_$]/.test(candidate) ? candidate : `agent${candidate}`;
}

function formatJsonIndented(value: unknown, indent = 2): string {
  return safeJsonStringify(value, 2, "null")
    .split("\n")
    .map((line, index) => (index === 0 ? line : `${" ".repeat(indent)}${line}`))
    .join("\n");
}

/** Export an Agent configuration as a Git-friendly TypeScript file split into Anthropic Core + Awaken Overlay. */
export function formatAgentConfigTs({
  config,
  fallbackId,
  publishedVersion,
}: {
  readonly config?: (Partial<AgentConfig> & AgentCapabilitySource) | null;
  readonly fallbackId?: string;
  readonly publishedVersion?: number;
}): string {
  const split = splitAgentCoreAndOverlay(config, fallbackId);
  const symbolPrefix = toCamelIdentifier(split.id);
  const versionNote = publishedVersion != null ? ` (baseline: published v${publishedVersion})` : " (draft snapshot)";

  const coreEntries = Object.entries(split.core).map(([key, value]) => {
    if (key === "system" && typeof value === "string") {
      return `  system: \`${escapeTemplateLiteral(value)}\`,`;
    }
    return `  ${key}: ${formatJsonIndented(value, 2)},`;
  });

  const sections: string[] = [
    `// agents/${split.id}.agent.ts${versionNote}`,
    "// Exported for version control in your own repository (zero secrets; transient runtime fields stripped).",
    "// Standard Anthropic Managed Agents Core + optional Awaken Runtime Overlay.",
    "",
    `export const agentId = ${JSON.stringify(split.id)};`,
    "",
    "// Tier 1 · Standard Anthropic Managed Agents Core (compatible with @anthropic-ai/sdk)",
    `export const ${symbolPrefix}Core = {`,
    ...coreEntries,
    "} as const;",
  ];

  if (split.hasExtensions) {
    const extEntries = Object.entries(split.extensions).map(
      ([key, value]) => `  ${key}: ${formatJsonIndented(value, 2)},`,
    );
    sections.push(
      "",
      "// Tier 2 · Optional Awaken Runtime Overlay (pushed atomically via PUT /v1/awaken/agents/:id/spec)",
      `export const ${symbolPrefix}Extensions = {`,
      ...extEntries,
      "} as const;",
    );
  }

  return sections.join("\n");
}

/** Generate a developer-owned CI push/dry-run/pull script over atomic /v1/awaken/agents/:id/spec (or official Anthropic SDK for pure Core). */
export function formatAgentSyncScript({
  config,
  fallbackId,
  publishedVersion,
  baseUrl,
  noLogin = false,
}: {
  readonly config?: (Partial<AgentConfig> & AgentCapabilitySource) | null;
  readonly fallbackId?: string;
  readonly publishedVersion?: number;
  readonly baseUrl?: string;
  readonly noLogin?: boolean;
}): string {
  const split = splitAgentCoreAndOverlay(config, fallbackId);
  const symbolPrefix = toCamelIdentifier(split.id);
  const importList = split.hasExtensions
    ? `agentId, ${symbolPrefix}Core, ${symbolPrefix}Extensions`
    : `agentId, ${symbolPrefix}Core`;
  const baseLine = baseUrl?.trim()
    ? `const baseURL = process.env.AWAKEN_BASE_URL ?? ${JSON.stringify(baseUrl.trim())};`
    : 'const baseURL = process.env.AWAKEN_BASE_URL ?? "http://127.0.0.1:8080";';
  const keyLine = noLogin
    ? 'const apiKey = process.env.AWAKEN_API_KEY ?? "local-no-login";'
    : 'const apiKey = process.env.AWAKEN_API_KEY; if (!apiKey) throw new Error("Set AWAKEN_API_KEY");';
  const expectedVersion = publishedVersion != null ? String(publishedVersion) : "undefined";
  const specUrl = 'new URL(`/v1/awaken/agents/${encodeURIComponent(agentId)}/spec`, baseURL)';

  if (split.requiresSpecEndpoint) {
    const extFieldLine = split.hasExtensions
      ? `\n    extensions: ${symbolPrefix}Extensions,`
      : "";
    return `// scripts/push-${split.id}.mjs (Node.js 22+ · owned by your repository/CI)
// Usage:
//   node --env-file=.env scripts/push-${split.id}.mjs --dry-run  # validate + diff in PR without mutating
//   node --env-file=.env scripts/push-${split.id}.mjs            # atomic single-version push (no-op if unchanged)
//   node --env-file=.env scripts/push-${split.id}.mjs --pull     # pull online Console edits back to inspect diff
import { ${importList} } from "../agents/${split.id}.agent.ts";

${baseLine}
${keyLine}
const headers = { Authorization: \`Bearer \${apiKey}\`, "content-type": "application/json" };
const dryRun = process.argv.includes("--dry-run");
const pull = process.argv.includes("--pull");
const expectedVersion = process.env.AWAKEN_EXPECTED_VERSION ? Number(process.env.AWAKEN_EXPECTED_VERSION) : ${expectedVersion};

if (pull) {
  const res = await fetch(${specUrl}, { headers: { Authorization: headers.Authorization } });
  if (!res.ok) throw new Error(\`Pull failed (HTTP \${res.status}): \${await res.text()}\`);
  console.log(JSON.stringify(await res.json(), null, 2));
  process.exit(0);
}

// Atomic Core + Overlay push: validates, skips version bump if unchanged, and fails with 409 if online edits diverged
const metadata = {
  ...(${symbolPrefix}Core.metadata ?? {}),
  ...(process.env.GIT_SHA ? { "git.commit": process.env.GIT_SHA } : {}),
};
const res = await fetch(${specUrl}, {
  method: "PUT",
  headers,
  body: JSON.stringify({
    core: { ...${symbolPrefix}Core, metadata },${extFieldLine}
    ...(expectedVersion != null ? { expected_version: expectedVersion } : {}),
    publish: true,
    dry_run: dryRun,
  }),
});
if (!res.ok) throw new Error(\`Push failed (HTTP \${res.status}): \${await res.text()}\`);
const result = await res.json();
console.log(dryRun ? "Dry-run diff:" : "Push result:", JSON.stringify(result, null, 2));`;
  }

  return `// scripts/push-${split.id}.mjs (Node.js 22+ · owned by your repository/CI)
// Usage:
//   node --env-file=.env scripts/push-${split.id}.mjs --dry-run  # validate + diff in PR without mutating
//   node --env-file=.env scripts/push-${split.id}.mjs            # push Core via official @anthropic-ai/sdk
//   node --env-file=.env scripts/push-${split.id}.mjs --pull     # pull online Console edits back to inspect diff
import Anthropic from "@anthropic-ai/sdk";
import { ${importList} } from "../agents/${split.id}.agent.ts";

${baseLine}
${keyLine}
const client = new Anthropic({ baseURL, apiKey, maxRetries: 0 });
const scope = { betas: ["managed-agents-2026-04-01"] };
const dryRun = process.argv.includes("--dry-run");
const pull = process.argv.includes("--pull");
const expectedVersion = process.env.AWAKEN_EXPECTED_VERSION ? Number(process.env.AWAKEN_EXPECTED_VERSION) : ${expectedVersion};

if (pull) {
  const current = await client.beta.agents.retrieve(agentId, scope);
  console.log(JSON.stringify(current, null, 2));
  process.exit(0);
}

const metadata = {
  ...(${symbolPrefix}Core.metadata ?? {}),
  ...(process.env.GIT_SHA ? { "git.commit": process.env.GIT_SHA } : {}),
};

if (dryRun) {
  // Stateless PR validation + diff (no write, no version bump)
  const res = await fetch(${specUrl}, {
    method: "PUT",
    headers: { Authorization: \`Bearer \${apiKey}\`, "content-type": "application/json" },
    body: JSON.stringify({
      core: { ...${symbolPrefix}Core, metadata },
      ...(expectedVersion != null ? { expected_version: expectedVersion } : {}),
      publish: true,
      dry_run: true,
    }),
  });
  if (!res.ok) throw new Error(\`Dry-run failed (HTTP \${res.status}): \${await res.text()}\`);
  console.log(JSON.stringify(await res.json(), null, 2));
  process.exit(0);
}

// Push standard Anthropic Managed Agent Core (fails with 409 if online version diverged)
const updated = await client.beta.agents.update(agentId, {
  ...${symbolPrefix}Core,
  metadata,
  ...(expectedVersion != null ? { version: expectedVersion } : {}),
  ...scope,
});
console.log(\`Pushed \${updated.id} -> published v\${updated.version}\`);`;
}

/** Produce a clean, deterministic, lossless JSON export stripped of transient server fields (compatible with AgentRawEditor). */
export function formatCleanAgentJson(
  config?: (Partial<AgentConfig> & AgentCapabilitySource) | null,
  fallbackId = "my-agent",
): string {
  const split = splitAgentCoreAndOverlay(config, fallbackId);
  const {
    generation: _generation,
    disabled_at: _disabledAt,
    archived_at: _archivedAt,
    managed_wire_compatibility: _compat,
    ...rest
  } = (config ?? {}) as Record<string, unknown>;
  const normalized = {
    id: split.id,
    ...rest,
    ...(split.hasExtensions ? {} : {}),
  };
  return JSON.stringify(normalized, null, 2);
}
