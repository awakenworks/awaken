// @formal surface requirement=product.admin_console.console_workflows
// @formal reason: The setup journey is a presentational order over existing NAV destinations and
// @formal reason: server reads; it owns no workflow state. Classification only, not formal evidence.
import { text as uiText } from "../i18n";
import { NAV, type NavItem, type NavKey } from "./navigation/paths";

/** The one first-use journey: three fact-backed first-reply milestones, then
 * optional integration guidance. Every surface keeps these four destinations. */
export const SETUP_STEPS = ["model", "agent", "run", "integrate"] as const;
export type SetupStep = typeof SETUP_STEPS[number];

/** Facts read from existing server projections. `undefined` means unknown
 * (loading, failed or unavailable) and is never shown as done. */
export interface SetupFacts {
  readonly modelReady?: boolean;
  readonly agentPublished?: boolean;
  /** A committed reply after execution settled, not creation or human review. */
  readonly runResultAvailable?: boolean;
}

const DESTINATION: Record<SetupStep, NavKey> = {
  model: "models",
  agent: "quickstart",
  run: "sessions",
  integrate: "protocols",
};

export function setupStepLabel(step: SetupStep): string {
  return {
    model: uiText("Connect a model"),
    agent: uiText("Create an Agent"),
    run: uiText("Run it"),
    integrate: uiText("Optional: connect your app"),
  }[step];
}

export function setupStepDetail(step: SetupStep): string {
  return {
    model: uiText("Add model access so Agents have something to run on."),
    agent: uiText("Describe the work or pick a starting point, then publish the reviewed draft."),
    run: uiText("Give the published Agent a real task and check the Session result."),
    integrate: uiText("When you're ready, use the integration guide to call the same Agent from your backend."),
  }[step];
}

export function setupStepDestination(step: SetupStep): NavItem {
  const navigation: readonly NavItem[] = NAV;
  return navigation.find((item) => item.key === DESTINATION[step])!;
}

/** Only a server fact completes a step. Integration has no server receipt, so
 * it is never claimed as done. */
export function setupStepDone(step: SetupStep, facts: SetupFacts): boolean {
  if (step === "model") return facts.modelReady === true;
  if (step === "agent") return facts.agentPublished === true;
  if (step === "run") return facts.runResultAvailable === true;
  return false;
}

/** The first step that is not done among the steps this deployment offers. */
export function nextSetupStep(steps: readonly SetupStep[], facts: SetupFacts): SetupStep | undefined {
  return steps.find((step) => !setupStepDone(step, facts));
}
