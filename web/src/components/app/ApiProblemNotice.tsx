// @formal surface requirement=protocol.adapters.adapter_projection
// @formal reason: Localized API failure display is a browser projection, not server authorization.
import { InlineNotice, type InlineNoticeProps } from "@awaken/ui";
import { apiProblemSummary, presentApiProblem } from "../../lib/api-problem";
import { text as uiText, useTranslationUpdates } from "../../i18n";

/** One product-owned API failure view. Callers retain command identity and
 * recovery handlers; rendering never reads, retries or mutates anything. */
export default function ApiProblemNotice({ error, announce = true, intent = "command", tone = "danger", children, ...presentation }: {
  error: unknown;
  intent?: "read" | "command";
  /** A containing Toast already owns the live announcement. */
  announce?: boolean;
} & Pick<InlineNoticeProps, "actions" | "title" | "tone" | "icon" | "className" | "style" | "children">) {
  useTranslationUpdates();
  const problem = presentApiProblem(error);
  return <InlineNotice {...presentation} tone={tone} role={announce ? "alert" : undefined}>
    <div className="stack">
      <span>{apiProblemSummary(problem, intent)}</span>
      {children}
      {problem.requestId ? <small className="mut">{uiText("Correlation ID: {value0}", { values: { value0: problem.requestId } })}</small> : null}
      <details>
        <summary>{uiText("Diagnostic details")}</summary>
        <code>{problem.code}</code>
        <p>{problem.detail}</p>
      </details>
    </div>
  </InlineNotice>;
}
