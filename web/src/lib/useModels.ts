// @formal surface requirement=model.routing.exact_binding
// @formal reason: Model discovery queries supply route choices but do not establish provider health or
// @formal reason: exact execution.
// Which models the workspace can actually run. The server owns the Catalog ×
// Credential readiness join; pickers consume that projection without rebuilding
// provider compatibility rules in the browser.

import { useQuery } from "@tanstack/react-query";
import { api, workspaceQuery, ws } from "./api/client";
import type { ExecutableModelOption } from "./api/types";
import { useApp } from "./app-state";

export interface Models {
  /** Exact server-owned source choices, including actionable non-ready rows. */
  options: ExecutableModelOption[];
  /** Model ids whose provider has an active credential — safe to pick. */
  ready: string[];
  /** Every offered model id (ready or not), for context/hints. */
  all: string[];
  /** True while the executable-model projection is loading. */
  loading: boolean;
  error: Error | null;
  retry: () => void;
}

export function useModels(): Models {
  const workspace = useApp().workspaceId;
  const models = useQuery({
    queryKey: ["executable-models", workspace],
    queryFn: () => api.get<ExecutableModelOption[]>(
      ws(workspaceQuery("/v1/config/executable-models", workspace)),
    ),
  });
  const options = models.isError ? [] : models.data ?? [];

  return {
    options,
    ready: Array.from(
      new Set(options.filter((option) => option.readiness === "ready").map((option) => option.model_id)),
    ),
    all: Array.from(new Set(options.map((option) => option.model_id))),
    loading: models.isLoading,
    error: models.error,
    retry: () => { void models.refetch(); },
  };
}
