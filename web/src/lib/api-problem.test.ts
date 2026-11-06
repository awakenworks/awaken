import { describe, expect, it } from "vitest";
import { ApiClientError } from "./api/client";
import { apiProblemSummary, presentApiProblem } from "./api-problem";

describe("API problem cause/effect classification", () => {
  it("retains a legacy SDK string as diagnosis without guessing its protocol status", () => {
    // P4 SDK-provided plain text -> original detail, client_error + inspect;
    // a string resembling a status never becomes authentication/authorization.
    expect(presentApiProblem("HTTP 403 SDK diagnostic")).toEqual({
      action: "inspect", code: "client_error", detail: "HTTP 403 SDK diagnostic",
    });
  });
  it.each([
    [401, "Your session expired. Sign in again, then retry."],
    [403, "This Workspace does not authorize the requested action."],
    [409, "The request conflicts with current data. Review the latest data before retrying."],
    [503, "A dependency is temporarily unavailable. Check the current operation status before retrying."],
    [422, "The request was rejected. Review the input before trying again."],
    [400, "The request was rejected. Review the input before trying again."],
    [500, "The request could not be completed. Inspect the diagnostic details."],
  ] as const)("HTTP %s has a localized primary explanation without erasing diagnostics", (status, summary) => {
    // P1 stable status/code -> action-specific product copy, never raw backend
    // English as the primary explanation. P2 diagnostic/message/request id ->
    // retained unchanged in the protocol projection. No retry or write occurs
    // in this pure rendering input, and 503 promises no rollback or safe retry.
    const error = new ApiClientError(status, "failure", "backend diagnostic sentinel", "request-1");
    const problem = presentApiProblem(error);
    expect(apiProblemSummary(problem)).toBe(summary);
    expect(problem.detail).toBe("backend diagnostic sentinel");
    expect(problem.requestId).toBe("request-1");
    expect(error.message).toBe("backend diagnostic sentinel");
  });
  it.each([401, 403, 409, 503])("model-unavailable code cannot override HTTP %s recovery semantics", status => {
    // P3 only a 409 model-readiness conflict selects the specialized guidance.
    // Authentication, authorization and dependency failures retain precedence;
    // an untrusted/mismatched code never offers model repair instead of login.
    const problem = presentApiProblem(new ApiClientError(status, "assistant_model_unavailable", "diagnostic"));
    const generic = presentApiProblem(new ApiClientError(status, "failure", "diagnostic"));
    expect(apiProblemSummary(problem)).toBe(status === 409
      ? "No usable model is published in this Workspace."
      : apiProblemSummary(generic));
  });
  // Decision table (FMECA generic UI error S7/O8/D8=448):
  // R1 401 -> authenticate; R2 403 -> authorize with server action/scope detail;
  // R3 409 -> refresh the exact conflicting fact before explicit retry;
  // R4 503 -> retry the named dependency; R5 every rule preserves stable code,
  // detail and correlation ID. Unknown status is inspect, never a blind retry.
  it.each([
    [401, "authenticate"],
    [403, "authorize"],
    [409, "refresh_conflict"],
    [503, "retry_dependency"],
    [500, "inspect"],
  ] as const)("maps HTTP %s to %s without losing evidence", (status, action) => {
    const problem = presentApiProblem(new ApiClientError(
      status,
      `problem_${status}`,
      `detail ${status}`,
      `request-${status}`,
    ));
    expect(problem).toEqual({
      action,
      code: `problem_${status}`,
      detail: `detail ${status}`,
      requestId: `request-${status}`,
    });
  });
});


it.each([400, 401, 403, 409, 422, 503])("read context changes only the dependency failure guidance (%s)", status => {
  // DT-READ-GUIDANCE: a read cannot have an unconfirmed command receipt. Its
  // unavailable dependency points to a read retry. Authentication, permission,
  // input and conflict semantics remain exactly those of the original mapper;
  // command callers retain their safe check-status-before-retry guidance.
  const problem = presentApiProblem(new ApiClientError(status, "test", "detail"));
  if (status === 503) expect(apiProblemSummary(problem, "read")).toBe("This data could not be loaded. Try again when the service is available.");
  else expect(apiProblemSummary(problem, "read")).toBe(apiProblemSummary(problem));
});
