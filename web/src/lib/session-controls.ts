// @formal surface requirement=session.lifecycle.session_state
// @formal reason: Pure DTOs and pre-flight validation for per-Session permission, retention, and
// @formal reason: Sandbox compute controls; the Coordinator remains the sole enforcement authority.
import {
  sanitizePermissionConfigForWire,
  validatePermissionConfig,
  DEFAULT_AUTO_EVALUATION_CONFIG,
  type AutoErrorFallback,
  type AutoEvaluationMode,
  type EvaluatorBackendConfig,
  type PermissionCheckRule,
} from "./permission-config";

export interface SessionPermissionView {
  object: "awaken.session_permission";
  session_id: string;
  revision: number;
  mode?: AutoEvaluationMode;
  on_error?: AutoErrorFallback;
  primary?: EvaluatorBackendConfig;
  escalation?: EvaluatorBackendConfig;
  guidance?: string;
  checks: PermissionCheckRule[];
}

export interface SessionPermissionDraft {
  mode: "" | AutoEvaluationMode;
  on_error: "" | AutoErrorFallback;
  guidance: string;
  checks: PermissionCheckRule[];
}

export interface SessionRetentionView {
  object: "awaken.session_retention";
  session_id: string;
  idle_suspend_after_secs: number | null;
  idle_archive_after_secs: number | null;
  archived_delete_after_secs: number | null;
  effective_idle_suspend_after_secs: number | null;
  inherited_environment_idle_mode: string;
  inherited_environment_idle_suspend_after_secs: number | null;
}

export interface SessionRetentionDraft {
  idle_suspend_after_secs: string;
  idle_archive_after_secs: string;
  archived_delete_after_secs: string;
}

export interface SessionSuspendResponse {
  session_id: string;
  sandbox_state: string;
  checkpoint_id?: string | null;
}

export function sessionPermissionDraftFromView(
  view: SessionPermissionView | undefined,
): SessionPermissionDraft {
  return {
    mode: view?.mode ?? "",
    on_error: view?.on_error ?? "",
    guidance: view?.guidance ?? "",
    checks: (view?.checks ?? []).map((rule) => ({
      ...rule,
      match_tools: [...rule.match_tools],
      match_args: rule.match_args?.map((m) => ({ ...m })),
    })),
  };
}

export function validateSessionPermissionDraft(draft: SessionPermissionDraft): string[] {
  const errors: string[] = [];
  if (draft.guidance.length > 4096) {
    errors.push("Session guidance must be at most 4096 characters.");
  }
  const checkErrors = validatePermissionConfig({
    auto_evaluation: {
      ...DEFAULT_AUTO_EVALUATION_CONFIG,
      checks: draft.checks,
    },
  });
  return [...errors, ...checkErrors];
}

export function buildSessionPermissionPatch(
  draft: SessionPermissionDraft,
): Record<string, unknown> {
  const cleanChecks = sanitizePermissionConfigForWire({
    auto_evaluation: {
      ...DEFAULT_AUTO_EVALUATION_CONFIG,
      checks: draft.checks,
    },
  }).auto_evaluation.checks;

  const payload: Record<string, unknown> = { checks: cleanChecks };
  if (draft.mode) payload.mode = draft.mode;
  if (draft.on_error) payload.on_error = draft.on_error;
  if (draft.guidance.trim()) payload.guidance = draft.guidance.trim();
  return payload;
}

export function retentionDraftFromView(
  view: SessionRetentionView | undefined,
): SessionRetentionDraft {
  return {
    idle_suspend_after_secs:
      view?.idle_suspend_after_secs != null ? String(view.idle_suspend_after_secs) : "",
    idle_archive_after_secs:
      view?.idle_archive_after_secs != null ? String(view.idle_archive_after_secs) : "",
    archived_delete_after_secs:
      view?.archived_delete_after_secs != null ? String(view.archived_delete_after_secs) : "",
  };
}

function parseOptionalPositiveInt(raw: string, label: string): { value: number | null; error?: string } {
  const trimmed = raw.trim();
  if (!trimmed) return { value: null };
  if (!/^\d+$/.test(trimmed)) {
    return { value: null, error: `${label} must be a positive whole number of seconds.` };
  }
  const parsed = Number(trimmed);
  if (!Number.isSafeInteger(parsed) || parsed <= 0) {
    return { value: null, error: `${label} must be at least 1 second.` };
  }
  return { value: parsed };
}

export function parseRetentionDraft(draft: SessionRetentionDraft): {
  payload: {
    idle_suspend_after_secs: number | null;
    idle_archive_after_secs: number | null;
    archived_delete_after_secs: number | null;
  };
  errors: string[];
} {
  const suspend = parseOptionalPositiveInt(draft.idle_suspend_after_secs, "Idle suspend delay");
  const archive = parseOptionalPositiveInt(draft.idle_archive_after_secs, "Idle auto-archive delay");
  const del = parseOptionalPositiveInt(draft.archived_delete_after_secs, "Archived auto-delete delay");
  const errors = [suspend.error, archive.error, del.error].filter((e): e is string => Boolean(e));
  if (
    suspend.value != null &&
    archive.value != null &&
    suspend.value >= archive.value
  ) {
    errors.push("Idle suspend delay must be strictly less than idle auto-archive delay.");
  }
  return {
    payload: {
      idle_suspend_after_secs: suspend.value,
      idle_archive_after_secs: archive.value,
      archived_delete_after_secs: del.value,
    },
    errors,
  };
}

export function formatDurationHint(secs: number | null | undefined): string {
  if (secs == null || secs <= 0) return "—";
  if (secs < 60) return `${secs}s`;
  if (secs < 3600) {
    const mins = Math.floor(secs / 60);
    const rem = secs % 60;
    return rem ? `${mins}m ${rem}s` : `${mins}m`;
  }
  const hours = Math.floor(secs / 3600);
  const remMins = Math.floor((secs % 3600) / 60);
  return remMins ? `${hours}h ${remMins}m` : `${hours}h`;
}
