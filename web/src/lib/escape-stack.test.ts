import { describe, expect, it } from "vitest";
import { hasHigherPriorityOverlay } from "./escape-stack";

describe("hasHigherPriorityOverlay", () => {
  it("returns true when a higher-priority overlay selector matches and false when clear", () => {
    expect(hasHigherPriorityOverlay(null)).toBe(false);
    expect(hasHigherPriorityOverlay({ querySelector: () => null })).toBe(false);
    expect(hasHigherPriorityOverlay({ querySelector: (selector: string) => (selector.includes('[role="alertdialog"]') ? ({} as Element) : null) })).toBe(true);
    expect(hasHigherPriorityOverlay({ querySelector: (selector: string) => (selector.includes('.ui-command-palette[data-open]') ? ({} as Element) : null) })).toBe(true);
    expect(hasHigherPriorityOverlay({ querySelector: (selector: string) => (selector.includes('.ui-drawer[data-open]') ? ({} as Element) : null) })).toBe(true);
  });

  it("excludes inline/docked Console Assistant drawers from higher-priority overlay selectors", () => {
    let capturedSelector = "";
    hasHigherPriorityOverlay({
      querySelector: (selector: string) => {
        capturedSelector = selector;
        return null;
      },
    });
    expect(capturedSelector).toContain('.ui-drawer[data-open]:not([data-open="false"]):not(.assistant-fab-panel):not([data-presentation="inline"])');
    expect(capturedSelector).toContain('[role="dialog"][data-open]:not([data-open="false"]):not(.assistant-fab-panel)');
  });
});
