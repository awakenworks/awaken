// @formal surface requirement=runtime.outcomes.outcome_lifecycle
// @formal reason: The shared field set for authoring an Outcome's description, rubric and iteration bound.
// @formal reason: It owns a draft only; admission belongs to the send seam. Classification only, not
// @formal reason: formal evidence.
import { text as uiText, useTranslationUpdates } from "../../i18n";
// The one Outcome authoring form. Reused by the live Session control and by the
// Quickstart first run so both paths present the same three decisions and hand
// `session-outcome.ts` the same draft shape.

import { TextAreaField, TextField } from "../ui";
import {
  OUTCOME_ITERATIONS_MAX,
  OUTCOME_ITERATIONS_MIN,
  type OutcomeDraft,
  clampOutcomeIterations,
} from "../../lib/session-outcome";

export default function OutcomeFields({
  draft,
  onChange,
  disabled,
}: {
  draft: OutcomeDraft;
  onChange: (draft: OutcomeDraft) => void;
  disabled?: boolean;
}) {
  useTranslationUpdates();
  return (
    <>
      <TextAreaField
        label={uiText("Deliverable")}
        hint={uiText("What the Agent should produce. The grader reads this as the task specification.")}
        rows={2}
        disabled={disabled}
        placeholder={uiText("A sourced brief that answers the question and names its open gaps.")}
        value={draft.description}
        onChange={(event) => onChange({ ...draft, description: event.target.value })}
      />
      <TextAreaField
        label={uiText("Grading rubric")}
        hint={uiText("Plain text or Markdown. One checkable criterion per line reads best; the grader quotes these back as feedback.")}
        rows={5}
        disabled={disabled}
        placeholder={uiText("- Every non-obvious claim carries an inline source.\n- Conflicting sources are surfaced, not smoothed over.\n- Closes with what remains uncertain.")}
        value={draft.rubric}
        onChange={(event) => onChange({ ...draft, rubric: event.target.value })}
      />
      <TextField
        label={uiText("Revision limit")}
        hint={uiText("Eval→revision cycles before the Agent gives up. Reaching the limit ends the Outcome unsatisfied rather than looping.")}
        type="number"
        min={OUTCOME_ITERATIONS_MIN}
        max={OUTCOME_ITERATIONS_MAX}
        step={1}
        disabled={disabled}
        value={draft.maxIterations}
        onChange={(event) => onChange({
          ...draft,
          maxIterations: clampOutcomeIterations(Number(event.target.value)),
        })}
      />
    </>
  );
}
