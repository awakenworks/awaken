import { text as uiText, useTranslationUpdates } from "../../i18n";
import type { ToolApprovalReview } from "../../lib/session-execution-evidence";

/** Pure presentation of the producer's captured public proposal. It performs
 * no schema inference, file/terminal read, permission decision or command. */
export default function ToolApprovalReviewDetails({ review }: { review: ToolApprovalReview | null }) {
  useTranslationUpdates();
  if (!review) return <p role="status">{uiText("Current operation details are unavailable. Read the current request again before approving.")}</p>;
  if (review.kind === "arguments") return <pre className="pending-file-review__content" dir="ltr" tabIndex={0} aria-label={uiText("Tool input")}>{review.arguments_json}</pre>;
  const reported = review.reported_input_json != null
    ? <pre className="pending-file-review__content" dir="ltr" tabIndex={0} aria-label={uiText("Agent-reported input")}>{review.reported_input_json}</pre> : null;
  const hasTypedDetails = review.locations.length > 0 || review.content.some(item => item.kind === "text" || item.kind === "diff");
  return <div className="ui-stack">
    {review.title ? <p><small>{uiText("Agent-provided description")}</small><br />{review.title}</p> : null}
    {review.operation_kind ? <code>{review.operation_kind}</code> : null}
    {reported ? hasTypedDetails
      ? <details><summary>{uiText("Agent-reported input")}</summary>{reported}</details>
      : <section><small>{uiText("Agent-reported input")}</small>{reported}</section> : null}
    {review.content.map((content, index) => content.kind === "text"
      ? <pre key={index} className="pending-file-review__content" dir="ltr" tabIndex={0}>{content.text}</pre>
      : content.kind === "diff" ? <section key={index}>
          <code dir="ltr">{content.path}</code>
          {content.old_text !== null ? <details><summary>{uiText("Before")}</summary><pre dir="ltr" tabIndex={0}>{content.old_text}</pre></details> : null}
          <strong>{uiText("After")}</strong><pre className="pending-file-review__content" dir="ltr" tabIndex={0}>{content.new_text}</pre>
        </section>
      : <code key={index} dir="ltr">{content.terminal_id}</code>)}
    {review.locations.map((location, index) => <code key={index} dir="ltr">{location.path}{location.line ? `:${location.line}` : ""}</code>)}
    {review.allow?.scope === "always" || review.deny?.scope === "always"
      ? <p>{uiText("The Agent may remember this decision within the scope described by the option.")}</p> : null}
  </div>;
}
