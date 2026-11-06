// @formal surface requirement=session.lifecycle.session_state
// @formal reason: Session execution evidence reads original configuration and current request records.
import { sessionExtensionPath } from "./session-resources";
import { useQuery } from "@tanstack/react-query";
import { api } from "./api/client";

export type ToolApprovalReview =
  | { kind: "arguments"; arguments_json: string }
  | { kind: "operation"; title: string | null; reported_input_json?: string | null; operation_kind: string | null;
      content: Array<{ kind: "text"; text: string } | { kind: "diff"; path: string; old_text: string | null; new_text: string } | { kind: "terminal_ref"; terminal_id: string }>;
      locations: Array<{ path: string; line: number | null }>;
      allow: ToolReviewDecision | null; deny: ToolReviewDecision | null };
export interface ToolReviewDecision { option_id: string; name: string; scope: "once" | "always" }
export interface CurrentRunRequest {
  thread_id: string; run_id: string; thread_version: number; awaiting_cursor: string;
  correlation_id: string; reason: "ToolPermission" | "UserInput" | "ExternalEvent" | "RateLimit" | "ManualPause" | "BudgetReached" | "ScheduledAction" | "Delegation";
  call_id: string | null; tool_id: string | null; deadline_ms: number | null; source_message_id: string | null;
  review: ToolApprovalReview | null;
}
export interface SessionCurrentRequest { tool_use_id: string | null; request: CurrentRunRequest }

export interface SessionConfigurationInspection {
  baseline_fingerprint: string;
  environment: { environment_id: string; revision: number; [key: string]: unknown };
  runtime_placement: unknown;
  mutation_policy: unknown;
  model_override_inference?: unknown;
  additional_instructions: string[];
  environment_variables: unknown[];
  mounts: unknown[];
  publication: {
    fingerprint: string;
    max_steps: number | null;
    delegation_limits: unknown;
    context_policy: unknown;
    plugin_ids: string[];
    plugin_config: Record<string, unknown>;
    inference: unknown;
    tool_presentation: unknown;
  } | null;
}

export interface SessionExecutionEvidence {
  primary_activity_run_id?: string;
  session_id: string;
  agent_id: string;
  agent_revision?: number;
  model: string;
  execution_model_ref: string;
  backend_ref?: string;
  configuration?: SessionConfigurationInspection;
  current_requests?: SessionCurrentRequest[];
  runs: Array<{
    run_id: string;
    state: unknown;
    model_requests: Array<{ sequence: number; is_error: boolean; retry_count: number }>;
    model_operations?: Array<{ ordinal: number; provider: string; model: string; backend: string; phase: "entered" | "returned" | "timed_out" }>;
  }>;
}

export const executionEvidencePath = (base: string, includeToolReview = false) => `${sessionExtensionPath(base, "execution-evidence")}?include_inspection=true${includeToolReview ? "&include_tool_review=true" : ""}`;
export const executionEvidenceKey = (base: string, includeToolReview = false) => includeToolReview
  ? ["session-execution-evidence", base, "tool-review"] as const : ["session-execution-evidence", base] as const;

/** The one query definition shared by the inspector and a waiting conversation. */
export function useSessionExecutionEvidence(base: string, options: { enabled?: boolean; refetchInterval?: number | false; includeToolReview?: boolean } = {}) {
  return useQuery({ queryKey: executionEvidenceKey(base, options.includeToolReview), queryFn: () => api.get<SessionExecutionEvidence>(executionEvidencePath(base, options.includeToolReview)),
    staleTime: 30_000, enabled: options.enabled ?? true, refetchInterval: options.refetchInterval ?? false,
    retry: options.includeToolReview ? false : undefined });
}

/** The original public Event/Message source, not a reused tool/correlation id,
 * binds a current review to a card. Prefix version is only a submission fence. */
export function currentToolApproval(evidence: SessionExecutionEvidence | undefined, base: string,
  source: { toolUseId: string } | { messageId: string; callId: string; threadId: string },
  expectedReason: "ToolPermission" | "ExternalEvent" = "ToolPermission"): CurrentRunRequest | undefined {
  if (evidence?.session_id !== decodeURIComponent(base.split("/").at(-1) ?? "")) return undefined;
  const matching = evidence.current_requests?.filter(item => item.request.reason === expectedReason && Boolean(item.request.call_id && item.request.tool_id)
    && typeof item.request.awaiting_cursor === "string" && /^[1-9][0-9]*$/.test(item.request.awaiting_cursor)
    && Number.isSafeInteger(item.request.thread_version) && item.request.thread_version > 0 &&
    ("toolUseId" in source ? item.tool_use_id === source.toolUseId
      : item.request.source_message_id === source.messageId && item.request.call_id === source.callId && item.request.thread_id === source.threadId)) ?? [];
  return matching.length === 1 ? matching[0]!.request : undefined;
}

export function toolApprovalScope(request: CurrentRunRequest): string {
  return JSON.stringify([request.thread_id, request.run_id, request.awaiting_cursor, request.call_id, request.correlation_id]);
}

/** Exact wire vocabulary from Session's original scoped Dispatch observation. */
export interface SessionRunDispatchObservation {
  session_id: string;
  run_id: string;
  phase: "unavailable" | "admission_pending" | "admitted" | "recovery_pending";
  readiness?: {
    observed_at_ms: number;
    compatible_workers: number;
    blockers: Array<{ code: "no_workers" | "worker_unavailable" | "capacity_unavailable" | "definition_unavailable" | "invalid_session_mcp_projection" | "capability_missing" | "environment_incompatible" | "protocol_incompatible" | "credential_unavailable" | "backend_unavailable" | "local_execution_required"; capability?: string }>;
  };
}

export const sessionRunDispatchPath = (base: string, run: string) => sessionExtensionPath(base, `runs/${encodeURIComponent(run)}/dispatch`);

/** An exact primary coordinate comes from Runtime or the Root's active receipt.
 * The receipt never becomes a Running state. Contradictory sources stay unknown. */
export function activeSessionRun(evidence?: SessionExecutionEvidence, base?: string): string | undefined {
  if (base && evidence?.session_id !== decodeURIComponent(base.split("/").at(-1) ?? "")) return undefined;
  const active = Array.isArray(evidence?.runs) ? evidence.runs.filter(run => run.state === "Running") : [];
  const admitted = evidence?.primary_activity_run_id || undefined;
  if (active.length > 1) return undefined;
  const committed = active[0]?.run_id || undefined;
  if (committed && admitted && committed !== admitted) return undefined;
  return committed ?? admitted;
}

export function verifySessionRunDispatch(base: string, run: string, value: SessionRunDispatchObservation): SessionRunDispatchObservation {
  const session = decodeURIComponent(base.split("/").at(-1) ?? "");
  if (value.session_id !== session || value.run_id !== run) throw new Error("Execution observation belongs to another Session or Run.");
  return value;
}

export function useSessionRunDispatch(base: string, run: string | undefined) {
  return useQuery({ queryKey: [...executionEvidenceKey(base), "dispatch", run], enabled: Boolean(run),
    queryFn: async () => verifySessionRunDispatch(base, run!, await api.get<SessionRunDispatchObservation>(sessionRunDispatchPath(base, run!))),
    refetchInterval: 5_000, retry: false });
}

export function placementBlockerMessage(code: string): string {
  const messages: Record<string, string> = {
    no_workers: "No Worker is registered for this execution.",
    worker_unavailable: "A candidate Worker is not ready or its execution authority has expired.",
    capacity_unavailable: "A candidate Worker does not have enough capacity for this request.",
    definition_unavailable: "A candidate Worker's execution manifest does not match its recorded fingerprint.",
    invalid_session_mcp_projection: "The saved MCP access requirements for this Run are invalid. Review its execution configuration.",
    capability_missing: "A candidate Worker is missing a required execution capability.",
    environment_incompatible: "A candidate Worker cannot satisfy this Run's Environment or read-only input requirements.",
    protocol_incompatible: "A candidate Worker does not support the required execution protocol.",
    credential_unavailable: "A candidate Worker does not have current verification for the required execution credentials.",
    backend_unavailable: "A candidate Worker cannot provide the selected execution backend.",
    local_execution_required: "This Run requires a local execution path; the current candidate Worker is not eligible.",
  };
  return messages[code] ?? "This deployment did not provide Worker compatibility details.";
}

/** Backend provenance must come from its owner, never parsed from model ids. */
export function sessionRuntime(evidence: Pick<SessionExecutionEvidence, "backend_ref"> | undefined): string | null {
  return evidence?.backend_ref || null;
}
