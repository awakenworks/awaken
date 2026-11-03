// @formal surface requirement=product.admin_console.console_workflows
// @formal reason: This module owns presentation coordinates, never account tiers or configuration.
import { configurationFieldPath } from "./agent-field-focus";
import { useEffect, useState } from "react";
import { BUILTIN_LOCAL_ENVIRONMENT_ID } from "../../lib/api/client";
import type { AgentTestTarget } from "./AgentTestsWorkbench";
import { skillTestIntent } from "../../lib/agent-skill-reference";

/** `instructions` is the main column; model/tools/integrations/knowledge open
 * their context drawer; orchestration and the utilities live under Advanced. */
export type ConfigurationSection = "instructions" | "model" | "tools" | "integrations" | "knowledge" | "orchestration";
export type ConfigurationUtility = "extensions" | "source" | "review";
export interface EditorLocation {
  section: ConfigurationSection;
  utility?: ConfigurationUtility;
  /** Explicit presentation intent; repeated requests to the same field refocus it. */
  focus?: { path: string; sequence: number };
}

export const CONFIGURATION_SECTIONS: readonly { key: ConfigurationSection; label: string }[] = [
  { key: "instructions", label: "Instructions" },
  { key: "model", label: "Model" },
  { key: "tools", label: "Tools & permissions" },
  { key: "integrations", label: "Skills & MCP" },
  { key: "knowledge", label: "Memory & files" },
  { key: "orchestration", label: "Orchestration & sub-Agents" },
];

/** The single Advanced entry. */
export const ADVANCED_TABS: readonly { key: "orchestration" | ConfigurationUtility; label: string }[] = [
  { key: "orchestration", label: "Orchestration & sub-Agents" },
  { key: "extensions", label: "Plugin configuration" },
  { key: "source", label: "Raw configuration" },
  { key: "review", label: "Publish comparison" },
];

/** `view=test` opens the one run dialog; `view=review` selects Advanced →
 * Publish comparison (see editorLocationForQuery). Older `describe`/`design`
 * views open the single page as-is. */
export function runDialogRequested(query: URLSearchParams, managedRuntime = true): boolean {
  return managedRuntime && query.get("view") === "test";
}

/** Read-only handoff from Developer integrations. Invalid publication/version
 * coordinates stay explicit so the workbench cannot substitute latest/draft. */
export function publishedTestIntentForQuery(query: URLSearchParams) {
  if (!runDialogRequested(query) || query.get("target") !== "published") return undefined;
  return {
    version: query.get("version") ?? "",
    environment: query.get("environment") ?? "",
    protocol: query.get("protocol") === "ag-ui" ? "ag-ui" as const : "ai-sdk" as const,
  };
}

/** One presentation owner for test target/environment and URL handoffs. */
export function useAgentTestPresentation(query: URLSearchParams, scope: string, isNew = false) {
  const publishedTestIntent = publishedTestIntentForQuery(query);
  const [runEnvironmentId, setRunEnvironmentId] = useState(() => publishedTestIntent?.environment ?? BUILTIN_LOCAL_ENVIRONMENT_ID);
  const [testTarget, setTestTarget] = useState<AgentTestTarget>(() => publishedTestIntent ? "published" : "draft");
  const intentKey = JSON.stringify([scope, publishedTestIntent]);
  useEffect(() => {
    setTestTarget(publishedTestIntent ? "published" : "draft");
    setRunEnvironmentId(publishedTestIntent?.environment ?? BUILTIN_LOCAL_ENVIRONMENT_ID);
  // A new URL intent applies once; ordinary selection and refetch retain input.
  // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [intentKey]);
  return { runEnvironmentId, setRunEnvironmentId, testTarget, setTestTarget, publishedTestIntent, skillIntent: isNew ? skillTestIntent(query) : {} };
}

export function editorLocationForQuery(query: URLSearchParams): EditorLocation {
  const section = query.get("section");
  const primary = CONFIGURATION_SECTIONS.find((candidate) => candidate.key === section);
  if (primary) return { section: primary.key };
  if (section === "source") return { section: "instructions", utility: "source" };
  if (section === "review" || section === "release" || query.get("view") === "review") return { section: "instructions", utility: "review" };
  if (section === "extensions") return { section: "tools", utility: "extensions" };
  if (query.get("mcp")?.trim()) return { section: "integrations" };
  if (query.get("memory_store")?.trim()) return { section: "knowledge" };
  // Parent is creation/edit context; a returned attachment selects the roster.
  if (query.get("attach")?.trim() || query.get("stage") === "advanced") return { section: "orchestration" };
  return { section: "instructions" };
}

/** Search, custom summaries and error repair share this one destination map. */
export function editorDestinationForPath(path: string, advertisedPlugins?: readonly string[]): EditorLocation {
  const [top, plugin, member] = configurationFieldPath(path).split(".");
  const source: EditorLocation = { section: "instructions", utility: "source" };
  if (top === "plugin_config") {
    if (!plugin || (plugin !== "permission" && advertisedPlugins && !advertisedPlugins.includes(plugin))) return source;
    if (["permission", "web_search", "web_fetch"].includes(plugin)) return { section: "tools" };
    if (plugin === "background_task") return member === "tools" ? { section: "tools" } : source;
    if (plugin === "memory") return { section: "knowledge" };
    if (plugin === "compact") return { section: "model" };
    if (plugin === "state_machine") return { section: "orchestration" };
    return { section: "tools", utility: "extensions" };
  }
  if (["multiagent", "delegation_limits", "metadata"].includes(top)) return { section: "orchestration" };
  if (top === "plugins") return source;
  if (["tools", "tool_overrides", "tool_patterns", "recovery_policies"].includes(top)) return { section: "tools" };
  if (["mcp_servers", "skills"].includes(top)) return { section: "integrations" };
  if (top === "resources") return { section: "knowledge" };
  if (["id", "name", "description", "system"].includes(top)) return { section: "instructions" };
  if (["model", "inference", "model_candidates", "max_steps", "context_policy", "compaction"].includes(top)) return { section: "model" };
  return source;
}
