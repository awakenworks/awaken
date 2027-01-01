import { describe, expect, it } from "vitest";
import {
  buildSessionPermissionPatch,
  formatDurationHint,
  parseRetentionDraft,
  retentionDraftFromView,
  sessionPermissionDraftFromView,
  validateSessionPermissionDraft,
} from "./session-controls";

describe("session-controls domain helpers", () => {
  it("DT/BVA: validates retention durations and suspend < archive invariant", () => {
    // Blank strings map to null (inherit / disabled) with 0 errors
    expect(
      parseRetentionDraft({
        idle_suspend_after_secs: "",
        idle_archive_after_secs: "",
        archived_delete_after_secs: "",
      }),
    ).toEqual({
      payload: {
        idle_suspend_after_secs: null,
        idle_archive_after_secs: null,
        archived_delete_after_secs: null,
      },
      errors: [],
    });

    // Valid strictly increasing suspend < archive
    expect(
      parseRetentionDraft({
        idle_suspend_after_secs: "300",
        idle_archive_after_secs: "3600",
        archived_delete_after_secs: "86400",
      }),
    ).toEqual({
      payload: {
        idle_suspend_after_secs: 300,
        idle_archive_after_secs: 3600,
        archived_delete_after_secs: 86400,
      },
      errors: [],
    });

    // Boundary: suspend == archive and suspend > archive both rejected
    expect(
      parseRetentionDraft({
        idle_suspend_after_secs: "600",
        idle_archive_after_secs: "600",
        archived_delete_after_secs: "",
      }).errors.some((e) => e.includes("strictly less")),
    ).toBe(true);

    // Non-positive / non-integer values rejected
    for (const bad of ["0", "-10", "12.5", "abc"]) {
      expect(
        parseRetentionDraft({
          idle_suspend_after_secs: bad,
          idle_archive_after_secs: "",
          archived_delete_after_secs: "",
        }).errors.length,
      ).toBeGreaterThan(0);
    }

    // Round-trip from API view
    expect(
      retentionDraftFromView({
        object: "awaken.session_retention",
        session_id: "sesn_1",
        idle_suspend_after_secs: 120,
        idle_archive_after_secs: null,
        archived_delete_after_secs: 7200,
        effective_idle_suspend_after_secs: 120,
        inherited_environment_idle_mode: "checkpoint_and_release",
        inherited_environment_idle_suspend_after_secs: 600,
      }),
    ).toEqual({
      idle_suspend_after_secs: "120",
      idle_archive_after_secs: "",
      archived_delete_after_secs: "7200",
    });
  });

  it("formats human-friendly duration hints", () => {
    expect(formatDurationHint(null)).toBe("—");
    expect(formatDurationHint(0)).toBe("—");
    expect(formatDurationHint(45)).toBe("45s");
    expect(formatDurationHint(300)).toBe("5m");
    expect(formatDurationHint(125)).toBe("2m 5s");
    expect(formatDurationHint(7200)).toBe("2h");
    expect(formatDurationHint(5400)).toBe("1h 30m");
  });

  it("validates and serializes Session permission override drafts cleanly", () => {
    const draft = sessionPermissionDraftFromView({
      object: "awaken.session_permission",
      session_id: "sesn_1",
      revision: 2,
      mode: "observing_only",
      on_error: "deny",
      guidance: "Stay inside docs/",
      checks: [
        {
          id: "no_env",
          match_tools: ["read"],
          match_args: [{ key: "path", contains: ".env", case_insensitive: true }],
          prompt: "",
          effect: "deny",
          scope: "all_allowed",
        },
      ],
    });
    expect(validateSessionPermissionDraft(draft)).toEqual([]);
    expect(buildSessionPermissionPatch(draft)).toEqual({
      mode: "observing_only",
      on_error: "deny",
      guidance: "Stay inside docs/",
      checks: [
        {
          id: "no_env",
          match_tools: ["read"],
          match_args: [{ key: "path", contains: ".env", case_insensitive: true }],
          prompt: "",
          effect: "deny",
          scope: "all_allowed",
        },
      ],
    });

    // Empty overrides omit optional fields cleanly
    expect(
      buildSessionPermissionPatch({ mode: "", on_error: "", guidance: "   ", checks: [] }),
    ).toEqual({ checks: [] });

    // Guidance BVA: > 4096 rejected
    expect(
      validateSessionPermissionDraft({
        mode: "",
        on_error: "",
        guidance: "x".repeat(4097),
        checks: [],
      }).some((e) => e.includes("4096")),
    ).toBe(true);
  });
});
