// @formal surface requirement=product.admin_console.console_workflows
// @formal reason: Navigation path generation is a finite browser routing relation not yet linked to a
// @formal reason: proof kernel.
import { text as uiText, textForLocale } from "../../i18n";
import { PROTOCOLS } from "../protocol-guide";
// Navigation SSOT. Workspace is the only public scope; groups follow the
// operator's job rather than internal implementation layers.

import type { ConfigCapabilitiesView } from "../api/types";

export type NavGroup = "workspace" | "resources" | "integrations" | "governance";

export interface NavItem {
  key: string;
  labelKey: string;
  label: string;
  labelZh: string;
  group: NavGroup;
  path: string;
  agentBadge?: boolean;
  surface?: keyof ConfigCapabilitiesView["surfaces"];
  searchTerms?: readonly string[];
  /** `false` keeps a routable, searchable page off the rail; its entry point
   * lives on another page (Quickstart on Overview/Agents, A2A on Developer integrations). */
  rail?: false;
}

// The `workspace` group is the always-visible daily rail; the other groups
// render collapsed until the current route is inside them.
export const NAV = [
  { key: "overview", labelKey: "Overview", get label() { return uiText(this.labelKey); }, get labelZh() { return textForLocale("zh", this.labelKey); }, group: "workspace", path: "/w/:ws/overview" },
  { key: "quickstart", labelKey: "Quickstart", get label() { return uiText(this.labelKey); }, get labelZh() { return textForLocale("zh", this.labelKey); }, group: "workspace", path: "/w/:ws/quickstart", rail: false },
  { key: "agents", labelKey: "Agents", get label() { return uiText(this.labelKey); }, get labelZh() { return textForLocale("zh", this.labelKey); }, group: "workspace", path: "/w/:ws/agents", agentBadge: true },
  { key: "sessions", labelKey: "Sessions", get label() { return uiText(this.labelKey); }, get labelZh() { return textForLocale("zh", this.labelKey); }, group: "workspace", path: "/w/:ws/sessions", surface: "managed_runtime" },
  { key: "environments", labelKey: "Environments", get label() { return uiText(this.labelKey); }, get labelZh() { return textForLocale("zh", this.labelKey); }, group: "workspace", path: "/w/:ws/environments", surface: "managed_runtime" },
  { key: "deployments", labelKey: "Scheduled runs", get label() { return uiText(this.labelKey); }, get labelZh() { return textForLocale("zh", this.labelKey); }, group: "workspace", path: "/w/:ws/deployments", surface: "managed_runtime" },

  { key: "skills", labelKey: "Skills", get label() { return uiText(this.labelKey); }, get labelZh() { return textForLocale("zh", this.labelKey); }, group: "resources", path: "/w/:ws/skills", surface: "managed_runtime" },
  { key: "files", labelKey: "Files", get label() { return uiText(this.labelKey); }, get labelZh() { return textForLocale("zh", this.labelKey); }, group: "resources", path: "/w/:ws/files", surface: "managed_runtime" },
  { key: "memory", labelKey: "Memory", get label() { return uiText(this.labelKey); }, get labelZh() { return textForLocale("zh", this.labelKey); }, group: "resources", path: "/w/:ws/memory", surface: "managed_runtime" },
  { key: "artifacts", labelKey: "Artifacts", get label() { return uiText(this.labelKey); }, get labelZh() { return textForLocale("zh", this.labelKey); }, group: "resources", path: "/w/:ws/artifacts", surface: "managed_runtime" },

  { key: "models", labelKey: "Models & credentials", get label() { return uiText(this.labelKey); }, get labelZh() { return textForLocale("zh", this.labelKey); }, group: "integrations", path: "/w/:ws/models" },
  { key: "mcp", labelKey: "MCP servers", get label() { return uiText(this.labelKey); }, get labelZh() { return textForLocale("zh", this.labelKey); }, group: "integrations", path: "/w/:ws/mcp", surface: "managed_runtime" },
  { key: "webhooks", labelKey: "Webhooks", get label() { return uiText(this.labelKey); }, get labelZh() { return textForLocale("zh", this.labelKey); }, group: "integrations", path: "/w/:ws/webhooks", surface: "managed_runtime" },
  { key: "protocols", labelKey: "Developer integrations", get label() { return uiText(this.labelKey); }, get labelZh() { return textForLocale("zh", this.labelKey); }, group: "integrations", path: "/w/:ws/protocols", surface: "managed_runtime", searchTerms: ["API", "SDK", ...PROTOCOLS.flatMap(protocol => [protocol.id, protocol.name])] },
  { key: "a2a", labelKey: "A2A federation", get label() { return uiText(this.labelKey); }, get labelZh() { return textForLocale("zh", this.labelKey); }, group: "integrations", path: "/w/:ws/a2a-servers", surface: "managed_runtime", rail: false },

  { key: "access", labelKey: "Access keys", get label() { return uiText(this.labelKey); }, get labelZh() { return textForLocale("zh", this.labelKey); }, group: "governance", path: "/w/:ws/access", surface: "access_management" },
  { key: "vaults", labelKey: "Runtime secrets", get label() { return uiText(this.labelKey); }, get labelZh() { return textForLocale("zh", this.labelKey); }, group: "governance", path: "/w/:ws/vaults", surface: "managed_runtime" },
  { key: "permissions", labelKey: "Permissions", get label() { return uiText(this.labelKey); }, get labelZh() { return textForLocale("zh", this.labelKey); }, group: "governance", path: "/w/:ws/permissions", surface: "managed_runtime", searchTerms: ["auto", "guardrails", "checks", "policy", "classifier"] },
  { key: "telemetry", labelKey: "Telemetry & privacy", get label() { return uiText(this.labelKey); }, get labelZh() { return textForLocale("zh", this.labelKey); }, group: "governance", path: "/w/:ws/telemetry", surface: "managed_runtime", searchTerms: ["privacy", "content capture", "gdpr", "traces", "pii"] },
] as const satisfies readonly NavItem[];

export type NavKey = typeof NAV[number]["key"];

function primarySurface(key: NavKey): NavItem {
  const item = NAV.find((candidate) => candidate.key === key);
  if (!item) throw new Error(`Unknown primary surface: ${key}`);
  return item;
}

/** Capability-derived navigation projection. The backend remains the security
 * boundary. Hosted model supply has no tenant credentials, so deployment
 * posture changes only the canonical model-supply label and never creates a
 * second route registry. */
export function hasSurface(
  capabilities: ConfigCapabilitiesView | undefined,
  surface: keyof ConfigCapabilitiesView["surfaces"],
): boolean {
  // During a rolling image replacement, an older backend can briefly serve a
  // newer static bundle. Missing discovery fails closed instead of crashing or
  // guessing that an unmounted API exists.
  return capabilities?.surfaces?.[surface] === true;
}

export function visibleNavigation(capabilities: ConfigCapabilitiesView | undefined): NavItem[] {
  const byokEnabled = capabilities?.models.byok_enabled === true;
  const navigation: readonly NavItem[] = NAV;
  return navigation.filter((item) => !item.surface || hasSurface(capabilities, item.surface)).map((item) =>
    !byokEnabled && item.key === "models"
      ? { ...item, labelKey: "Models", get label() { return uiText(this.labelKey); }, get labelZh() { return textForLocale("zh", this.labelKey); } }
      : item,
  );
}

/** The subset shown on the rail; hidden items stay routable and searchable. */
export function railNavigation(items: readonly NavItem[]): NavItem[] {
  return items.filter((item) => item.rail !== false);
}

export function navPath(item: NavItem, workspaceId: string, search = ""): string {
  const path = item.path.replace(":ws", workspaceId || "default");
  if (item.key !== "protocols") return path;
  const normalized = (value: string) => value.toLowerCase().replace(/[-\s]/g, "");
  const protocol = PROTOCOLS.find(candidate => [candidate.id, candidate.name].some(value => normalized(value) === normalized(search)));
  return protocol ? `${path}#protocol-${protocol.id}` : path;
}

/** React Router path derived from the same item that owns rail navigation. */
export function navRoutePattern(key: NavKey): string {
  const item = primarySurface(key);
  return item.path.replace(/^\//, "");
}

/** Preserve the durable Session route while adding presentational provenance
 * for the one-time post-Quickstart integration hint. */
export function quickstartSessionPath(workspaceId: string, sessionId: string): string {
  return `/w/${encodeURIComponent(workspaceId || "default")}/sessions/${encodeURIComponent(sessionId)}?from=quickstart`;
}

export type AgentEditorSection = "instructions" | "model" | "tools" | "integrations" | "knowledge" | "orchestration" | "extensions" | "source" | "review";

/** One generated deep link into the same Agent workspace. Extra coordinates
 * are existing, caller-owned authoring intents, never credential material. */
export function agentEditorPath(workspaceId: string, agentId: string, section: AgentEditorSection, intent: Readonly<Record<string, string>> = {}): string {
  const query = new URLSearchParams(section === "review" ? { view: "review" } : { view: "design", section });
  for (const [key, value] of Object.entries(intent)) query.set(key, value);
  return `/w/${encodeURIComponent(workspaceId || "default")}/agents/${encodeURIComponent(agentId)}?${query}`;
}

export interface ProtocolHelpContext {
  agentId?: string | null;
  agentVersion?: number | null;
  environmentId?: string | null;
}

/** One canonical deep link into the protocol directory's connection help.
 * Optional execution coordinates personalize examples only; they do not own
 * Agent, Environment, or Session state. */
export function protocolHelpPath(
  workspaceId: string,
  protocolId: string,
  context: ProtocolHelpContext = {},
): string {
  const params = new URLSearchParams();
  if (context.agentId?.trim()) params.set("agent", context.agentId);
  if (context.environmentId?.trim()) params.set("environment", context.environmentId);
  if (context.agentVersion != null) params.set("version", String(context.agentVersion));
  const query = params.size ? `?${params}` : "";
  return `/w/${encodeURIComponent(workspaceId || "default")}/protocols${query}#protocol-${encodeURIComponent(protocolId)}`;
}

/** Carry only the Memory page's presentational coordinates through a Dream.
 * These values never supply Workspace authority or change the selected API. */
function memoryPresentationSearch(search: URLSearchParams): URLSearchParams {
  const next = new URLSearchParams();
  for (const key of ["view", "store", "store_tab", "dream_status", "dream_archived", "dream_after", "dream_before"]) {
    const value = search.get(key);
    if (value) next.set(key, value);
  }
  return next;
}

export function memoryReturnPath(workspaceId: string, search: URLSearchParams): string {
  const next = memoryPresentationSearch(search);
  if (!next.has("store") && !next.has("view")) next.set("view", "dreams");
  return `/w/${encodeURIComponent(workspaceId || "default")}/memory${next.size ? `?${next}` : ""}`;
}

export function memoryStorePath(workspaceId: string, storeId: string, search: URLSearchParams): string {
  const next = memoryPresentationSearch(search);
  next.set("store", storeId);
  next.delete("store_tab");
  return memoryReturnPath(workspaceId, next);
}

export function dreamDetailPath(workspaceId: string, dreamId: string, search: URLSearchParams): string {
  const next = memoryPresentationSearch(search);
  if (!next.has("store")) next.set("view", "dreams");
  return `/w/${encodeURIComponent(workspaceId || "default")}/memory/dreams/${encodeURIComponent(dreamId)}${next.size ? `?${next}` : ""}`;
}

export function titleForPath(pathname: string): { scope: string; title: string } {
  const ws = pathname.match(/^\/w\/([^/]+)\//)?.[1] ?? "";
  if (pathname.match(/^\/w\/[^/]+\/sessions\/.+/)) return { scope: ws, get title() { return uiText("Session"); } };
  if (pathname.match(/^\/w\/[^/]+\/agents\/.+/)) return { scope: ws, title: "Agent" };
  if (pathname.match(/^\/w\/[^/]+\/memory\/dreams\/.+/)) return { scope: ws, get title() { return uiText("Dream"); } };
  if (pathname.match(/^\/w\/[^/]+\/assistant$/)) return { scope: ws, get title() { return uiText("Console Assistant"); } };
  const hit = NAV.find((item) =>
    new RegExp(`^${item.path.replace(":ws", "[^/]+")}$`).test(pathname),
  );
  return hit ? { scope: ws || "Workspace", title: hit.label } : { scope: "", title: "" };
}
