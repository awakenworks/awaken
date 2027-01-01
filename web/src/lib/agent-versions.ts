// @formal surface requirement=control.agent_profiles.immutable_profile
// @formal reason: Agent version ordering and query coordinates address immutable published profiles.
import { useInfiniteQuery, type QueryClient } from "@tanstack/react-query";
import { api, isAbsent, ws } from "./api/client";
import type { ConfigAgentVersion, CursorPage } from "./api/types";
import { useApp } from "./app-state";

export function orderedAgentVersions(values: readonly ConfigAgentVersion[] | undefined): ConfigAgentVersion[] {
  return [...(values ?? [])].sort((left, right) => right.version - left.version);
}

export function safeAgentVersion(value: number): boolean {
  return Number.isSafeInteger(value) && value > 0;
}

/** URL coordinates must be exact positive integers, never coerced or rounded. */
export function agentVersionFromQuery(value: string | null | undefined): number | undefined {
  if (!value || !/^[1-9]\d*$/.test(value)) return undefined;
  const version = Number(value);
  return safeAgentVersion(version) ? version : undefined;
}

/** The configuration projection owns its lifecycle evidence; it includes only
 * durable publications and the current disabled/archived lifecycle revision. */
export function agentVersionLifecycle(version: ConfigAgentVersion) {
  if (version.archived_at) return "archived";
  if (version.disabled_at) return "disabled";
  return "published";
}

export function agentVersionRows(pages: readonly CursorPage<ConfigAgentVersion>[] | undefined): ConfigAgentVersion[] {
  const rows = new Map((pages ?? []).flatMap((page) => page.data).map((agent) => [agent.version, agent]));
  return orderedAgentVersions([...rows.values()]);
}

/** One scoped config read/cache owner for history and tests. The backend
 * guarantees newest-first paging; the first page's head is authoritative,
 * rather than guessing from the Managed API's independently ordered pages. */
export function useAgentVersions(agentId: string | undefined, enabled = true) {
  const { workspaceId } = useApp();
  const available = enabled && Boolean(agentId?.trim());
  const history = useInfiniteQuery({
    queryKey: ["config-agent-versions", workspaceId, agentId],
    initialPageParam: "",
    queryFn: ({ pageParam }) => api.get<CursorPage<ConfigAgentVersion>>(ws(`/v1/config/agents/${encodeURIComponent(agentId!)}/versions?limit=500${pageParam ? `&page=${encodeURIComponent(pageParam)}` : ""}`)),
    getNextPageParam: (page) => page.next_page ?? undefined,
    enabled: available,
    retry: (failures, error) => !isAbsent(error) && failures < 2,
  });
  const current = { ...history, data: history.data?.pages[0]?.data[0] };
  return { current, history, rows: agentVersionRows(history.data?.pages) };
}

export function usePublishedAgentVersion(agentId: string | undefined, enabled = true): number | undefined {
  const versions = useAgentVersions(agentId, enabled);
  const head = versions.current.data;
  return !versions.history.isError && head && agentVersionLifecycle(head) === "published" && safeAgentVersion(head.version)
    ? head.version
    : undefined;
}

export async function refreshAgentVersions(client: QueryClient, workspace: string, agentId: string) {
  await client.invalidateQueries({ queryKey: ["config-agent-versions", workspace, agentId] });
}
