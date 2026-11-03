import { text as uiText, useTranslationUpdates } from "../../i18n";
import { SETUP_STEPS, setupStepLabel, type SetupStep } from "../../lib/setup-journey";

/** Quickstart shows the same four-step journey as the Overview checklist. */
export const QUICKSTART_STEPS = SETUP_STEPS;
export type QuickstartStep = SetupStep;

/** Ordinal position is navigation, not proof of a completed server action. */
export function quickstartStepIndex(step: QuickstartStep): number {
  return QUICKSTART_STEPS.indexOf(step);
}

export type QuickstartStepState = "done" | "previous" | "current" | "upcoming";

export function quickstartStepState(step: QuickstartStep, current: QuickstartStep, completed: readonly QuickstartStep[] = []): QuickstartStepState {
  const position = quickstartStepIndex(step);
  const active = quickstartStepIndex(current);
  if (position === active) return "current";
  if (position > active) return "upcoming";
  return completed.includes(step) ? "done" : "previous";
}

export default function QuickstartProgress({
  current,
  completed = [],
  className,
}: {
  current: QuickstartStep;
  /** Only steps backed by an already-read server receipt may be green. */
  completed?: readonly QuickstartStep[];
  className?: string;
}) {
  useTranslationUpdates();
  return (
    <ol
      className={className ? `quickstart-progress ${className}` : "quickstart-progress"}
      aria-label={uiText("Quickstart progress")}
    >
      {QUICKSTART_STEPS.map((step, index) => {
        const state = quickstartStepState(step, current, completed);
        return (
          <li
            key={step}
            className="quickstart-progress-step"
            data-state={state}
            aria-current={state === "current" ? "step" : undefined}
          >
            <span className="quickstart-progress-index" aria-hidden="true">{index + 1}</span>
            <span className="quickstart-progress-label">{setupStepLabel(step)}</span>
          </li>
        );
      })}
    </ol>
  );
}
