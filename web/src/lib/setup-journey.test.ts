import { describe, expect, it } from "vitest";
import { NAV } from "./navigation/paths";
import { SETUP_STEPS, nextSetupStep, setupStepDestination, setupStepDone, setupStepLabel } from "./setup-journey";

describe("setup journey", () => {
  it("is the one four-step order over canonical navigation", () => {
    expect(SETUP_STEPS).toEqual(["model", "agent", "run", "integrate"]);
    // Same four destinations: the last label is guidance, not a completion claim.
    expect(SETUP_STEPS.map(setupStepLabel)).toEqual(["Connect a model", "Create an Agent", "Run it", "Optional: connect your app"]);
    expect(SETUP_STEPS.map((step) => setupStepDestination(step).key)).toEqual(["models", "quickstart", "sessions", "protocols"]);
    for (const step of SETUP_STEPS) expect(NAV).toContain(setupStepDestination(step));
  });

  it("completes a step only from a server fact and never claims integration", () => {
    // Unknown (undefined) and false facts are both not done; integration has
    // no server receipt, so it stays the last open guide and contributes no
    // fact-backed milestone. A Session alone is not a result.
    expect(setupStepDone("model", {})).toBe(false);
    expect(setupStepDone("model", { modelReady: true })).toBe(true);
    expect(setupStepDone("agent", { agentPublished: false })).toBe(false);
    expect(setupStepDone("run", { runResultAvailable: true })).toBe(true);
    expect(setupStepDone("integrate", { modelReady: true, agentPublished: true, runResultAvailable: true })).toBe(false);
  });

  it("points at the first open step among the steps this deployment offers", () => {
    expect(nextSetupStep(SETUP_STEPS, {})).toBe("model");
    expect(nextSetupStep(SETUP_STEPS, { modelReady: true })).toBe("agent");
    expect(nextSetupStep(SETUP_STEPS, { modelReady: true, agentPublished: true })).toBe("run");
    expect(nextSetupStep(SETUP_STEPS, { modelReady: true, agentPublished: true, runResultAvailable: true })).toBe("integrate");
    // Without the managed runtime only model and Agent steps exist.
    expect(nextSetupStep(["model", "agent"], { modelReady: true, agentPublished: true })).toBeUndefined();
  });
});
