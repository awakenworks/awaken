import { describe, expect, it } from "vitest";
import {
  CONTENT_CAPTURE_OPTIONS,
  effectiveCaptureLevel,
  isCaptureAllowedUnderCeiling,
  type ContentCapture,
} from "./telemetry-policy";

describe("telemetry-policy ContentCapture lattice", () => {
  it("DT-CAPTURE-LATTICE: enforces monotonic Off < Structured < Full ceiling across all 9 pairs", () => {
    const expected: Record<ContentCapture, Record<ContentCapture, boolean>> = {
      off: { off: true, structured: false, full: false },
      structured: { off: true, structured: true, full: false },
      full: { off: true, structured: true, full: true },
    };

    for (const ceiling of ["off", "structured", "full"] as const) {
      for (const candidate of ["off", "structured", "full"] as const) {
        expect(isCaptureAllowedUnderCeiling(candidate, ceiling)).toBe(expected[ceiling][candidate]);
      }
    }
  });

  it("computes effective meet(ceiling, narrowing) and covers every option", () => {
    expect(effectiveCaptureLevel(null, "structured")).toBe("structured");
    expect(effectiveCaptureLevel("off", "structured")).toBe("off");
    expect(effectiveCaptureLevel("full", "structured")).toBe("structured");
    expect(effectiveCaptureLevel("structured", "full")).toBe("structured");
    expect(CONTENT_CAPTURE_OPTIONS.map((o) => o.level)).toEqual(["off", "structured", "full"]);
  });
});
