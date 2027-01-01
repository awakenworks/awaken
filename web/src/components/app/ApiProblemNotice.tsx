// @formal surface requirement=protocol.adapters.adapter_projection
// @formal reason: Localized API failure display is a browser projection, not server authorization.
import {
  CopyButton,
  type InlineNoticeProps,
  ProblemNotice,
  type ProblemNoticeSeverity,
} from "@awaken/ui/core";
import { apiProblemSummary, presentApiProblem } from "../../lib/api-problem";
import { text as uiText, useTranslationUpdates } from "../../i18n";

function mapToneToSeverity(tone: InlineNoticeProps["tone"]): ProblemNoticeSeverity {
  if (tone === "danger") return "danger";
  if (tone === "warning") return "warning";
  return "info";
}

/** One product-owned API failure view. Delegates presentation to @awaken/ui's
 * ProblemNotice while retaining caller-owned recovery actions, localized API
 * error parsing, correlation copy, and closed diagnostic details. */
export default function ApiProblemNotice({
  error,
  announce = true,
  intent = "command",
  tone = "danger",
  title,
  actions,
  className,
  style,
  children,
}: {
  error: unknown;
  intent?: "read" | "command";
  /** A containing Toast already owns the live announcement. */
  announce?: boolean;
} & Pick<InlineNoticeProps, "actions" | "title" | "tone" | "icon" | "className" | "style" | "children">) {
  useTranslationUpdates();
  const problem = presentApiProblem(error);
  const severity = mapToneToSeverity(tone);
  const summaryText = apiProblemSummary(problem, intent);
  // Keep a single live announcement on the outer card so callers (and screen
  // readers) find summary, actions, correlation ID, and diagnostics inside one
  // alert/status landmark without duplicating role="alert" inside ProblemNotice.
  const outerRole = announce ? (severity === "danger" ? "alert" : "status") : undefined;
  const innerSeverity: ProblemNoticeSeverity = severity === "danger" ? "warning" : severity;

  return (
    <div
      className={["api-problem-notice", className].filter(Boolean).join(" ")}
      data-severity={severity}
      data-tone={tone}
      role={outerRole}
      style={style}
    >
      <ProblemNotice
        aria-live="off"
        className="api-problem-notice__surface"
        severity={innerSeverity}
        title={title ?? summaryText}
        summary={title ? summaryText : ""}
      />
      {children ? <div className="api-problem-notice__extra">{children}</div> : null}
      {actions ? <div className="ui-problem-notice__actions">{actions}</div> : null}
      {problem.requestId ? (
        <div className="api-problem-notice__correlation">
          <small className="mut">
            {uiText("Correlation ID: {value0}", { values: { value0: problem.requestId } })}
          </small>
          <CopyButton
            value={problem.requestId}
            label={uiText("Copy")}
            copiedLabel={uiText("Copied")}
          />
        </div>
      ) : null}
      <details className="ui-problem-notice__diagnostic">
        <summary>{uiText("Diagnostic details")}</summary>
        <div className="api-problem-notice__diagnostic-body">
          <code dir="ltr">{problem.code}</code>
          <p>{problem.detail}</p>
        </div>
      </details>
    </div>
  );
}
