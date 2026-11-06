// @formal surface requirement=protocol.adapters.adapter_projection
// @formal reason: API error normalization is a browser protocol projection and is not formal proof.
import { ApiClientError } from "./api/client";
import { text as uiText } from "../i18n";

export type ApiProblemAction =
  | "authenticate"
  | "authorize"
  | "refresh_conflict"
  | "retry_dependency"
  | "review_input"
  | "inspect";

export interface ApiProblemPresentation {
  action: ApiProblemAction;
  code: string;
  detail: string;
  requestId?: string;
  environmentCommit?: ApiClientError["environmentCommit"];
}

/** Preserve protocol semantics at the UI boundary. Product surfaces translate
 * the action label, but never collapse authentication, authorization, conflict,
 * and dependency availability into one generic retry. */
export function presentApiProblem(error: unknown): ApiProblemPresentation {
  if (!(error instanceof ApiClientError)) {
    return {
      action: "inspect",
      code: "client_error",
      detail: error instanceof Error ? error.message : typeof error === "string" ? error : "Unknown error",
    };
  }
  const action: ApiProblemAction = error.status === 401
    ? "authenticate"
    : error.status === 403
      ? "authorize"
      : error.status === 409
        ? "refresh_conflict"
        : error.status === 503
          ? "retry_dependency"
          : error.status === 400 || error.status === 422
            ? "review_input"
            : "inspect";
  return { action, code: error.code, detail: error.message, requestId: error.requestId,
    ...(error.environmentCommit ? { environmentCommit: error.environmentCommit } : {}),
  };
}

/** Product copy is evaluated at render time. The protocol detail stays exact
 * for explicit diagnosis; this function neither retries nor alters a Draft. */
export function apiProblemSummary(problem: ApiProblemPresentation, intent: "read" | "command" = "command"): string {
  if (problem.environmentCommit) {
    return problem.environmentCommit.revision
      ? uiText("Environment {value0} revision {value1} was saved. Executable registration is still pending.", { values: { value0: problem.environmentCommit.id, value1: problem.environmentCommit.revision } })
      : uiText("Environment {value0} was saved. Read its current state before starting another request.", { values: { value0: problem.environmentCommit.id } });
  }
  if (problem.action === "refresh_conflict" && problem.code === "assistant_model_unavailable") {
    return uiText("No usable model is published in this Workspace.");
  }
  switch (problem.action) {
    case "authenticate": return uiText("Your session expired. Sign in again, then retry.");
    case "authorize": return uiText("This Workspace does not authorize the requested action.");
    case "refresh_conflict": return uiText("The request conflicts with current data. Review the latest data before retrying.");
    case "retry_dependency": return uiText(intent === "read" ? "This data could not be loaded. Try again when the service is available." : "A dependency is temporarily unavailable. Check the current operation status before retrying.");
    case "review_input": return uiText("The request was rejected. Review the input before trying again.");
    case "inspect": return uiText("The request could not be completed. Inspect the diagnostic details.");
  }
}
