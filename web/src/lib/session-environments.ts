// @formal surface requirement=runtime.executable_snapshots.immutable_snapshot
// @formal reason: Session environment choices read the published Environment list.
import { useQuery } from "@tanstack/react-query";
import { api, DEFAULT_ENVIRONMENT_ID, ws } from "./api/client";
import type { DefaultEnvironmentBinding, Environment, Page } from "./api/types";
import { useApp } from "./app-state";
import { useConfigCapabilities } from "./useConfigCapabilities";
import { hasSurface } from "./navigation/paths";

export function useSessionEnvironments() {
  const { workspaceId } = useApp();
  const capabilities = useConfigCapabilities();
  return useQuery({ queryKey: ["environments", workspaceId], queryFn: () => api.get<Page<Environment>>(ws("/v1/environments")),
    enabled: hasSurface(capabilities.data, "managed_runtime") });
}

export function useDefaultEnvironment() {
  const { workspaceId } = useApp();
  const capabilities = useConfigCapabilities();
  return useQuery({
    queryKey: ["default-environment", workspaceId],
    queryFn: () => api.get<DefaultEnvironmentBinding>(ws("/v1/awaken/environments/default")),
    enabled: hasSurface(capabilities.data, "managed_runtime"),
    retry: false,
  });
}

export function sessionEnvironmentAvailable(
  id: string,
  environments: readonly Environment[] | undefined,
  defaultEnvironmentId: string = DEFAULT_ENVIRONMENT_ID,
): boolean {
  if (!environments) return id === defaultEnvironmentId;
  return Boolean(environments.some((environment) => environment.id === id && !environment.archived_at));
}

export function environmentNeedsPackages(environment: Environment | undefined): boolean {
  return Boolean(environment?.config.packages && Object.entries(environment.config.packages)
    .some(([key, packages]) => key !== "type" && Array.isArray(packages) && packages.length > 0));
}
