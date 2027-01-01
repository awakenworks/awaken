import { describe, expect, it } from "vitest";
import { mergeDeploymentProposal, scheduleExpression, scheduleTiming } from "./schedule-timing";
import type { AssistantDeploymentProposal } from "./assistant-events";

describe("scheduleTiming and scheduleExpression", () => {
  it("round-trips daily, weekday, weekly, and monthly schedules", () => {
    expect(scheduleTiming("30 8 * * *")).toEqual({ frequency: "daily", time: "08:30", days: [1, 2, 3, 4, 5], day: 1 });
    expect(scheduleExpression("daily", "08:30")).toBe("30 8 * * *");

    expect(scheduleTiming("0 9 * * 1-5")).toEqual({ frequency: "weekdays", time: "09:00", days: [1, 2, 3, 4, 5], day: 1 });
    expect(scheduleExpression("weekdays", "09:00")).toBe("0 9 * * 1-5");

    expect(scheduleTiming("15 20 * * 1,5,7")).toEqual({ frequency: "weekly", time: "20:15", days: [0, 1, 5], day: 1 });
    expect(scheduleExpression("weekly", "20:15", 1, [5, 0, 1])).toBe("15 20 * * 0,1,5");

    expect(scheduleTiming("0 7 15 * *")).toEqual({ frequency: "monthly", time: "07:00", days: [1], day: 15 });
    expect(scheduleExpression("monthly", "07:00", 15)).toBe("0 7 15 * *");
  });

  it("returns null for interval and custom expressions so advanced timing stays honest", () => {
    expect(scheduleTiming("*/15 * * * *")).toBeNull();
    expect(scheduleTiming("0 8 31 * *")).toBeNull();
    expect(scheduleTiming("invalid")).toBeNull();
  });
});

describe("mergeDeploymentProposal", () => {
  const proposal: AssistantDeploymentProposal = {
    admitted: true,
    name: "weekday-briefing",
    agent: "release-bot",
    environmentId: "env_default",
    expression: "0 9 * * 1-5",
    timezone: "Asia/Shanghai",
    message: "Summarize open pull requests.",
    nextRuns: [],
    warnings: [],
  };

  it("fills unedited fields and protects operator-owned fields", () => {
    const result = mergeDeploymentProposal(
      {
        name: "my-custom-name",
        agentId: "",
        environmentId: null,
        expression: "0 20 * * 5",
        timezone: "UTC",
        message: "Run the scheduled task.",
      },
      proposal,
      new Set(["name", "timezone"]),
      new Set(["release-bot"]),
    );
    expect(result.agentPublished).toBe(true);
    expect(result.draft.name).toBe("my-custom-name");
    expect(result.draft.timezone).toBe("UTC");
    expect(result.draft.agentId).toBe("release-bot");
    expect(result.draft.expression).toBe("0 9 * * 1-5");
    expect(result.draft.message).toBe("Summarize open pull requests.");
    expect(result.skippedOwned).toEqual(["name", "timezone"]);
  });

  it("does not select an unpublished agent id into the form", () => {
    const result = mergeDeploymentProposal(
      { name: "", agentId: "", environmentId: null, expression: "0 20 * * 5", timezone: "UTC", message: "" },
      proposal,
      new Set(),
      new Set(["other-agent"]),
    );
    expect(result.agentPublished).toBe(false);
    expect(result.draft.agentId).toBe("");
    expect(result.draft.name).toBe("weekday-briefing");
  });
});
